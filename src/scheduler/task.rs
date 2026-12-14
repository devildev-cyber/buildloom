//! Executing one action: clear its outputs, spawn and supervise it, then
//! verify or discard its outputs (ARCHITECTURE.md §8).

use std::fmt;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::exec::linux::{self, SpawnSpec};
use crate::exec::tool;
use crate::exec::{
    ActionLog, CAPTURE_LIMIT, CancelToken, CapturedOutput, GroupSignal, Outcome, ProcessControl,
    ProcessFailure, Timeouts, supervise,
};
use crate::fsops::{self, FileKind, Root};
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
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionStatus {
    Succeeded,
    Failed(ActionFailure),
    /// Running when the build was cancelled.
    Cancelled,
    /// Not run because a predecessor failed.
    Skipped,
    /// Not run because the build stopped first.
    NotStarted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionFailure {
    ToolNotFound(String),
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
    /// The process group did not drain within the kill timeout.
    Unkillable {
        pids: Vec<u32>,
    },
    /// BuildLoom's own state could not be written (for example the log).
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
}

impl TaskResult {
    pub fn aborts_build(&self) -> bool {
        !self.infrastructure.is_empty()
            || matches!(&self.status, ActionStatus::Failed(f) if f.is_infrastructure())
    }
}

pub fn run_action(ctx: &TaskContext<'_>, action: &PreparedAction) -> TaskResult {
    let start = Instant::now();
    let mut result = TaskResult {
        status: ActionStatus::NotStarted,
        output: CapturedOutput::default(),
        duration: Duration::ZERO,
        notes: Vec::new(),
        infrastructure: Vec::new(),
    };
    result.status = execute(ctx, action, &mut result);
    result.duration = start.elapsed();
    result
}

fn execute(
    ctx: &TaskContext<'_>,
    action: &PreparedAction,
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
            Ok(()) => ActionStatus::Succeeded,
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
        result.notes.extend(discard_outputs(ctx.root, action));
    }
    status
}

fn spawn_message(program: &Path, e: &std::io::Error) -> String {
    format!("{}: {e}", program.display())
}

/// VERIFIED: every output exists as a regular file with a single link.
/// Each was absent at spawn, so this execution created it.
fn verify_outputs(root: &Root, outputs: &[WorkspacePath]) -> Result<(), ActionFailure> {
    for path in outputs {
        match fsops::stat_entry(root, path) {
            Ok(None) => return Err(ActionFailure::OutputNotProduced(path.clone())),
            Ok(Some(info)) if info.kind != FileKind::Regular => {
                return Err(ActionFailure::OutputNotRegularFile {
                    path: path.clone(),
                    kind: info.kind,
                });
            }
            Ok(Some(info)) if info.nlink != 1 => {
                return Err(ActionFailure::OutputHardLinked {
                    path: path.clone(),
                    nlink: info.nlink,
                });
            }
            Ok(Some(_)) => {}
            Err(e) => return Err(ActionFailure::OutputCheck(e.to_string())),
        }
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
