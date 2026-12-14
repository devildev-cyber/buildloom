//! The work done for one action outside the coordinator: observing its
//! inputs, tool and outputs (evaluation), and executing it (clear outputs,
//! spawn and supervise, verify and fingerprint outputs, re-observe inputs).
//! See ARCHITECTURE.md §8 and §10.2. Nothing here touches the database.

use std::fmt;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::exec::linux::{self, SpawnSpec};
use crate::exec::tool;
use crate::exec::{
    ActionLog, CAPTURE_LIMIT, CancelToken, CapturedOutput, GroupSignal, LeaderExit, Outcome,
    ProcessControl, ProcessFailure, Timeouts, supervise,
};
use crate::fingerprint::{
    self, FileObservation, Fingerprint, GeneratedState, ToolCache, ToolObservation,
};
use crate::fsops::{self, FileKind, OutputIds, Root};
use crate::path::WorkspacePath;
use crate::statedir::LogsDir;

use super::plan::{PreparedAction, Program};

/// Shared by every task of a build.
#[derive(Debug)]
pub struct TaskContext<'a> {
    pub root: &'a Root,
    pub logs: &'a LogsDir,
    pub cancel: &'a CancelToken,
    pub timeouts: Timeouts,
    pub output_roots: &'a [WorkspacePath],
    /// Declared outputs by file identity, from pre-flight (R5).
    pub output_ids: &'a OutputIds,
    pub tools: &'a ToolCache,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionStatus {
    /// Executed, and (unless always-run) its record committed.
    Succeeded,
    /// Evaluated with no reason to run.
    UpToDate,
    Failed(ActionFailure),
    /// Running when the build was cancelled.
    Cancelled,
    /// Not run because a predecessor failed.
    Skipped,
    /// Not run because the build stopped first.
    NotStarted,
}

impl ActionStatus {
    /// Final success in this build: dependents may proceed.
    pub fn is_success(&self) -> bool {
        matches!(self, Self::Succeeded | Self::UpToDate)
    }

    /// The outcome name stored in `last_build`.
    pub fn outcome_name(&self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::UpToDate => "up_to_date",
            Self::Failed(_) => "failed",
            Self::Cancelled => "cancelled",
            Self::Skipped => "skipped",
            Self::NotStarted => "not_started",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionFailure {
    ToolNotFound(String),
    /// The external tool could not be fingerprinted.
    ToolUnreadable(String),
    /// A source input failed R1–R6 or could not be read.
    Source {
        path: WorkspacePath,
        message: String,
    },
    /// A generated input whose producer succeeded is gone or not a regular
    /// file (an FC4 or A3 violation).
    GeneratedInputVanished {
        path: WorkspacePath,
    },
    ClearOutput(String),
    Spawn(String),
    Process(ProcessFailure),
    OutputNotProduced(WorkspacePath),
    OutputNotRegularFile {
        path: WorkspacePath,
        kind: FileKind,
    },
    OutputHardLinked {
        path: WorkspacePath,
        nlink: u32,
    },
    OutputCheck(String),
    /// An input or the tool changed while the action ran (§9.4).
    InputMutationDetected {
        path: String,
    },
    /// The process group did not drain within the kill timeout.
    Unkillable {
        pids: Vec<u32>,
    },
    /// BuildLoom itself failed: state database, log, supervision setup.
    Infrastructure(String),
}

impl ActionFailure {
    /// Failures of BuildLoom itself rather than of the action. They abort
    /// the whole build (ARCHITECTURE.md §12.1).
    pub fn is_infrastructure(&self) -> bool {
        matches!(
            self,
            Self::Unkillable { .. }
                | Self::Infrastructure(_)
                | Self::Process(ProcessFailure::Supervision(_))
        )
    }
}

impl fmt::Display for ActionFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ToolNotFound(message) => write!(f, "tool {message}"),
            Self::ToolUnreadable(message) => write!(f, "cannot fingerprint tool: {message}"),
            Self::Source { path, message } => write!(f, "source {path} {message}"),
            Self::GeneratedInputVanished { path } => write!(
                f,
                "generated input {path} disappeared after its producer finished"
            ),
            Self::ClearOutput(message) => write!(f, "cannot clear output: {message}"),
            Self::Spawn(message) => write!(f, "cannot start: {message}"),
            Self::Process(ProcessFailure::Exit(code)) => write!(f, "exited with code {code}"),
            Self::Process(ProcessFailure::Signal(signal)) => {
                write!(f, "killed by signal {signal}")
            }
            Self::Process(ProcessFailure::LingeringProcesses { pids }) => write!(
                f,
                "processes were still running after the command exited (pids {}); they were killed",
                join(pids)
            ),
            Self::Process(ProcessFailure::OutputPipeHeldOpen) => write!(
                f,
                "a process outside the action's process group kept its output open"
            ),
            Self::Process(ProcessFailure::Supervision(message)) => {
                write!(f, "supervision failed: {message}")
            }
            Self::OutputNotProduced(path) => write!(f, "output {path} was not produced"),
            Self::OutputNotRegularFile { path, kind } => {
                write!(f, "output {path} is a {kind}, not a regular file")
            }
            Self::OutputHardLinked { path, nlink } => {
                write!(f, "output {path} has {nlink} hard links")
            }
            Self::OutputCheck(message) => write!(f, "cannot check outputs: {message}"),
            Self::InputMutationDetected { path } => write!(
                f,
                "input {path} changed while the action ran; nothing was recorded"
            ),
            Self::Unkillable { pids } => write!(
                f,
                "processes did not exit after SIGKILL (pids {}); giving up on them",
                join(pids)
            ),
            Self::Infrastructure(message) => write!(f, "{message}"),
        }
    }
}

fn join(pids: &[u32]) -> String {
    pids.iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

/// What evaluation observed: every declared input (in plan order; `None`
/// for a generated input that does not exist), the external tool, and
/// every output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observation {
    pub inputs: Vec<(WorkspacePath, Option<FileObservation>)>,
    pub tool: Option<ToolObservation>,
    pub outputs: Vec<(WorkspacePath, GeneratedState)>,
}

impl Observation {
    pub fn input_fingerprint(&self, path: &WorkspacePath) -> Option<Fingerprint> {
        self.inputs
            .iter()
            .find(|(p, _)| p == path)
            .and_then(|(_, o)| o.map(|o| o.fingerprint))
    }
}

/// Observes `action`'s inputs, tool and outputs. Sources pass R1–R6 and
/// are hashed through the descriptor that was checked; generated files are
/// observed without following symlinks. A missing generated input is
/// reported as `None`, not as an error.
pub fn observe_action(
    root: &Root,
    output_roots: &[WorkspacePath],
    output_ids: &OutputIds,
    tools: &ToolCache,
    action: &PreparedAction,
) -> Result<Observation, ActionFailure> {
    let mut inputs = Vec::with_capacity(action.inputs.len());
    for input in &action.inputs {
        let observed = if input.producer.is_some() {
            match fingerprint::observe_generated(root, &input.path) {
                Ok(GeneratedState::Regular { observation, .. }) => Some(observation),
                Ok(_) => None,
                Err(e) => return Err(ActionFailure::OutputCheck(e.to_string())),
            }
        } else {
            let observation =
                fingerprint::observe_source(root, &input.path, output_roots, output_ids).map_err(
                    |e| ActionFailure::Source {
                        path: input.path.clone(),
                        message: e.to_string(),
                    },
                )?;
            Some(observation)
        };
        inputs.push((input.path.clone(), observed));
    }
    let tool = match &action.tool {
        Some(resolved) => Some(
            tools
                .observe(&resolved.canonical)
                .map_err(ActionFailure::ToolUnreadable)?,
        ),
        None => None,
    };
    let mut outputs = Vec::with_capacity(action.outputs.len());
    for path in &action.outputs {
        let state = fingerprint::observe_generated(root, path)
            .map_err(|e| ActionFailure::OutputCheck(e.to_string()))?;
        outputs.push((path.clone(), state));
    }
    Ok(Observation {
        inputs,
        tool,
        outputs,
    })
}

/// Evaluation during a build: every producer has finished, so a missing
/// generated input is a failure.
pub fn evaluate_action(
    ctx: &TaskContext<'_>,
    action: &PreparedAction,
) -> Result<Observation, ActionFailure> {
    let observation = observe_action(
        ctx.root,
        ctx.output_roots,
        ctx.output_ids,
        ctx.tools,
        action,
    )?;
    if let Some((path, _)) = observation.inputs.iter().find(|(_, o)| o.is_none()) {
        return Err(ActionFailure::GeneratedInputVanished { path: path.clone() });
    }
    Ok(observation)
}

#[derive(Debug, Clone)]
pub struct TaskResult {
    pub status: ActionStatus,
    pub output: CapturedOutput,
    pub duration: Duration,
    /// Problems that did not change the status, such as an output that
    /// could not be discarded.
    pub notes: Vec<String>,
    /// Infrastructure failures that occurred alongside the status, such as
    /// a log write error while the command itself failed. Any entry aborts
    /// the build.
    pub infrastructure: Vec<String>,
    /// Fingerprints of the verified outputs, for the record.
    pub outputs: Vec<(WorkspacePath, Fingerprint)>,
    /// How the leader ended, if it ran.
    pub exit: Option<LeaderExit>,
    /// Why the action ran, or the notes of an up-to-date action; filled in
    /// by the coordinator.
    pub reasons: Vec<String>,
}

impl TaskResult {
    pub fn new(status: ActionStatus) -> Self {
        Self {
            status,
            output: CapturedOutput::default(),
            duration: Duration::ZERO,
            notes: Vec::new(),
            infrastructure: Vec::new(),
            outputs: Vec::new(),
            exit: None,
            reasons: Vec::new(),
        }
    }

    pub fn aborts_build(&self) -> bool {
        !self.infrastructure.is_empty()
            || matches!(&self.status, ActionStatus::Failed(f) if f.is_infrastructure())
    }
}

/// Executes `action` (§10.2 steps 3–9). `Succeeded` here means the outputs
/// were verified and the inputs found unchanged: a success **pending** the
/// coordinator's decision and record commit.
pub fn run_action(
    ctx: &TaskContext<'_>,
    action: &PreparedAction,
    before: &Observation,
) -> TaskResult {
    let start = Instant::now();
    let mut result = TaskResult::new(ActionStatus::NotStarted);
    result.status = execute(ctx, action, before, &mut result);
    result.duration = start.elapsed();
    result
}

fn execute(
    ctx: &TaskContext<'_>,
    action: &PreparedAction,
    before: &Observation,
    result: &mut TaskResult,
) -> ActionStatus {
    if ctx.cancel.is_cancelled() {
        return ActionStatus::Cancelled;
    }
    // CLEARED: every output is verifiably absent before the spawn.
    for path in &action.outputs {
        let cleared = fsops::clear_output(ctx.root, path)
            .and_then(|_| fsops::ensure_parent_dirs(ctx.root, path));
        if let Err(e) = cleared {
            // Nothing ran: outputs cleared so far are absent, and the one
            // that could not be cleared is left as it was.
            return ActionStatus::Failed(ActionFailure::ClearOutput(e.to_string()));
        }
    }
    let program = match &action.program {
        Program::Resolved(path) => path.clone(),
        Program::Generated(path) => match tool::resolve(path.as_str(), None, ctx.root.path()) {
            Ok(tool) => tool.path,
            Err(e) => {
                return ActionStatus::Failed(ActionFailure::ToolNotFound(e.to_string()));
            }
        },
        Program::Unresolved(e) => {
            return ActionStatus::Failed(ActionFailure::ToolNotFound(e.to_string()));
        }
    };
    let log_file = match ctx.logs.create_log(action.id.as_str()) {
        Ok(file) => file,
        Err(e) => return ActionStatus::Failed(ActionFailure::Infrastructure(e.to_string())),
    };
    let spec = SpawnSpec {
        program: &program,
        arg0: &action.argv[0],
        args: &action.argv[1..],
        env: &action.env,
        cwd: ctx.root.path(),
    };
    let mut process = match linux::spawn(&spec, ctx.cancel.clone()) {
        Ok(process) => process,
        Err(e) => {
            // Nothing ran, and every output was cleared above.
            return ActionStatus::Failed(ActionFailure::Spawn(spawn_message(&program, &e)));
        }
    };
    // A process whose supervision could not be fully set up is killed at
    // once and then supervised to completion like any other.
    let setup_error = process.setup_error().map(str::to_owned);
    if setup_error.is_some()
        && let Err(e) = process.signal_group(GroupSignal::Kill)
    {
        result.infrastructure.push(format!("kill: {e}"));
    }
    let mut log = ActionLog::new(Some(log_file), CAPTURE_LIMIT);
    let supervision = supervise(&mut process, &mut log, &ctx.timeouts);
    let (output, log_error) = log.finish();
    result.output = output;
    result.exit = supervision.exit;
    if let Some(e) = log_error {
        // Kept whatever the command's own outcome is.
        result.infrastructure.push(format!(
            "{}: write: {e}",
            LogsDir::display_path(action.id.as_str())
        ));
    }
    let status = match supervision.outcome() {
        // Unkillable: processes may still write, so outputs are left alone.
        Outcome::Unkillable { pids } => {
            return ActionStatus::Failed(ActionFailure::Unkillable { pids });
        }
        _ if setup_error.is_some() => ActionStatus::Failed(ActionFailure::Infrastructure(
            setup_error.unwrap_or_default(),
        )),
        Outcome::Cancelled => ActionStatus::Cancelled,
        Outcome::Failed(failure) => ActionStatus::Failed(ActionFailure::Process(failure)),
        Outcome::Succeeded => match verify_outputs(ctx.root, &action.outputs) {
            Ok(outputs) => match check_unchanged(ctx, action, before) {
                Ok(()) => {
                    result.outputs = outputs;
                    ActionStatus::Succeeded
                }
                Err(failure) => ActionStatus::Failed(failure),
            },
            Err(failure) => ActionStatus::Failed(failure),
        },
    };
    let status = match status {
        // An action whose log could not be written is not a success.
        ActionStatus::Succeeded if !result.infrastructure.is_empty() => ActionStatus::Failed(
            ActionFailure::Infrastructure(result.infrastructure.remove(0)),
        ),
        status => status,
    };
    if status != ActionStatus::Succeeded {
        result.outputs.clear();
        result.notes.extend(discard_outputs(ctx.root, action));
    }
    status
}

fn spawn_message(program: &Path, e: &std::io::Error) -> String {
    format!("{}: {e}", program.display())
}

/// VERIFIED: every output exists as a regular file with a single link.
/// Each was absent at spawn, so this execution created it. Returns the
/// output fingerprints for the record.
fn verify_outputs(
    root: &Root,
    outputs: &[WorkspacePath],
) -> Result<Vec<(WorkspacePath, Fingerprint)>, ActionFailure> {
    let mut fingerprints = Vec::with_capacity(outputs.len());
    for path in outputs {
        match fingerprint::observe_generated(root, path) {
            Ok(GeneratedState::Missing) => {
                return Err(ActionFailure::OutputNotProduced(path.clone()));
            }
            Ok(GeneratedState::NotRegular(kind)) => {
                return Err(ActionFailure::OutputNotRegularFile {
                    path: path.clone(),
                    kind,
                });
            }
            Ok(GeneratedState::Regular { nlink, .. }) if nlink != 1 => {
                return Err(ActionFailure::OutputHardLinked {
                    path: path.clone(),
                    nlink,
                });
            }
            Ok(GeneratedState::Regular { observation, .. }) => {
                fingerprints.push((path.clone(), observation.fingerprint));
            }
            Err(e) => return Err(ActionFailure::OutputCheck(e.to_string())),
        }
    }
    Ok(fingerprints)
}

/// The best-effort mutation check (§9.4): observes every input and the tool
/// again and compares contents, identity and timestamps with the
/// observation taken before execution.
fn check_unchanged(
    ctx: &TaskContext<'_>,
    action: &PreparedAction,
    before: &Observation,
) -> Result<(), ActionFailure> {
    for (input, (path, earlier)) in action.inputs.iter().zip(&before.inputs) {
        let now = if input.producer.is_some() {
            match fingerprint::observe_generated(ctx.root, path) {
                Ok(GeneratedState::Regular { observation, .. }) => Some(observation),
                _ => None,
            }
        } else {
            fingerprint::observe_source(ctx.root, path, ctx.output_roots, ctx.output_ids).ok()
        };
        if now != *earlier {
            return Err(ActionFailure::InputMutationDetected {
                path: path.to_string(),
            });
        }
    }
    if let Some(tool) = &before.tool
        && fingerprint::restat_tool(&tool.path).ok() != Some(tool.stat)
    {
        return Err(ActionFailure::InputMutationDetected {
            path: tool.path.display().to_string(),
        });
    }
    Ok(())
}

/// DISCARDED: regular files and symlinks at output paths are removed;
/// anything else is left in place and reported.
pub fn discard_outputs(root: &Root, action: &PreparedAction) -> Vec<String> {
    let mut notes = Vec::new();
    for path in &action.outputs {
        if let Err(e) = fsops::clear_output(root, path) {
            notes.push(format!("output left in place: {e}"));
        }
    }
    notes
}
