//! The `build` command: lock the workspace, check the platform, run
//! pre-flight, open the state database, then run the plan with interrupt
//! handling.

use std::fmt::Write as _;
use std::io::Write;
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

use signal_hook::consts::{SIGINT, SIGTERM};
use signal_hook::iterator::Signals;

use crate::exec::env::process_env;
use crate::exec::linux::prepare_process;
use crate::exec::{CancelToken, Timeouts};
use crate::exit_code;
use crate::fingerprint::ToolCache;
use crate::fsops::{OutputIds, Root};
use crate::lock::{LockError, LockMode, WorkspaceLock};
use crate::path::WorkspacePath;
use crate::platform;
use crate::preflight::{self, SourceProblem};
use crate::project::Project;
use crate::render::command_line;
use crate::scheduler::{
    self, ActionStatus, BuildOptions, BuildPlan, BuildReport, Event, PreparedAction, ProcessWorker,
    Reporter, TaskContext, TaskResult, ToolProblem,
};
use crate::state::{Access, Store, StoreError};
use crate::statedir::{LogsDir, StateDir};

#[derive(Debug, Clone)]
pub struct BuildRequest {
    pub targets: Vec<String>,
    /// Concurrent tasks; `None` means the available parallelism.
    pub jobs: Option<usize>,
    pub keep_going: bool,
    pub verbose: bool,
    pub timeouts: Timeouts,
    /// Targets (actions or aliases) to run whatever their records say.
    pub force: Vec<String>,
    /// Run every action of the closure.
    pub force_all: bool,
}

/// A failure before any action ran, with its exit code.
#[derive(Debug)]
pub struct BuildError {
    pub code: i32,
    pub message: String,
}

fn config(message: impl ToString) -> BuildError {
    BuildError {
        code: exit_code::CONFIGURATION,
        message: message.to_string(),
    }
}

fn store_error(e: StoreError) -> BuildError {
    match e {
        StoreError::SchemaVersion { .. } => config(e),
        other => BuildError {
            code: exit_code::BUILD_FAILED,
            message: other.to_string(),
        },
    }
}

/// Marks the actions named by `--force` (or all, with `--force-all`).
/// Every forced action must be part of the build.
pub fn apply_force(
    project: &Project,
    plan: &mut BuildPlan,
    force: &[String],
    force_all: bool,
) -> Result<(), BuildError> {
    if force_all {
        for action in &mut plan.actions {
            action.forced = true;
        }
    }
    let forced = project
        .manifest()
        .resolve_targets(force.iter().map(String::as_str))
        .map_err(|e| config(format!("--force: {e}")))?;
    for id in forced {
        let i = plan
            .index_of(&id)
            .ok_or_else(|| config(format!("--force {id}: not part of this build")))?;
        plan.actions[i].forced = true;
    }
    Ok(())
}

/// Formats pre-flight problems; `None` when there are none.
pub fn preflight_message(
    source_problems: &[SourceProblem],
    tool_problems: &[ToolProblem],
) -> Option<String> {
    let count = source_problems.len() + tool_problems.len();
    if count == 0 {
        return None;
    }
    let mut message = format!(
        "pre-flight failed: {count} problem{} found; nothing was run",
        if count == 1 { "" } else { "s" }
    );
    for problem in source_problems {
        let _ = write!(
            message,
            "\n  {}: source {}: {}",
            problem.action, problem.path, problem.error
        );
    }
    for problem in tool_problems {
        let _ = write!(message, "\n  {problem}");
    }
    Some(message)
}

/// Runs the build and returns the process exit code. Progress goes to
/// stdout; errors that stop the build before it starts are returned.
pub fn run(dir: &Path, request: &BuildRequest) -> Result<i32, BuildError> {
    let project = Project::load(dir).map_err(config)?;
    let closure = project.closure(&request.targets).map_err(config)?;
    let root = Root::open(project.root()).map_err(config)?;
    let state = StateDir::create(&root).map_err(config)?;
    // Declared before the store, so it is released after the store's
    // connection is closed.
    let _lock = WorkspaceLock::acquire(&state, LockMode::Exclusive).map_err(|e| match e {
        LockError::Busy => BuildError {
            code: exit_code::BUSY,
            message: e.to_string(),
        },
        other => config(other),
    })?;
    platform::check_workspace(&state).map_err(config)?;

    // Pre-flight: every problem is reported and nothing runs.
    let source_problems = preflight::check_sources(&root, &project, &closure).map_err(config)?;
    let mut plan = BuildPlan::prepare(&project, &closure, process_env);
    if let Some(message) = preflight_message(&source_problems, &plan.tool_problems()) {
        return Err(BuildError {
            code: exit_code::BUILD_FAILED,
            message,
        });
    }
    apply_force(&project, &mut plan, &request.force, request.force_all)?;
    if plan.is_empty() {
        print(b"nothing to build\n");
        return Ok(exit_code::SUCCESS);
    }
    let output_ids = preflight::output_ids(&root, &project).map_err(config)?;
    let mut store = Store::open(&root, &state, Access::ReadWrite)
        .map_err(store_error)?
        .expect("a read-write store is created when missing");
    store.begin_build().map_err(store_error)?;
    let logs = state.logs().map_err(config)?;
    let jobs = request.jobs.unwrap_or_else(|| {
        std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get)
    });
    let tools = ToolCache::default();
    let env = Environment {
        root: &root,
        logs: &logs,
        output_roots: &project.manifest().output_roots,
        output_ids: &output_ids,
        tools: &tools,
    };
    let started = std::time::Instant::now();
    let report = execute(&plan, &env, &mut store, jobs, request)?;
    for error in &report.errors {
        let _ = writeln!(std::io::stderr(), "error: {error}");
    }
    print_summary(&plan, &report, started.elapsed());
    Ok(report.exit_code())
}

struct Environment<'a> {
    root: &'a Root,
    logs: &'a LogsDir,
    output_roots: &'a [WorkspacePath],
    output_ids: &'a OutputIds,
    tools: &'a ToolCache,
}

fn execute(
    plan: &BuildPlan,
    env: &Environment<'_>,
    store: &mut Store,
    jobs: usize,
    request: &BuildRequest,
) -> Result<BuildReport, BuildError> {
    prepare_process();
    let infra = |what: &str, e: std::io::Error| BuildError {
        code: exit_code::BUILD_FAILED,
        message: format!("{what}: {e}"),
    };
    let cancel = CancelToken::new().map_err(|e| infra("eventfd", e))?;
    let (sender, events) = mpsc::channel();
    let mut signals = Signals::new([SIGINT, SIGTERM]).map_err(|e| infra("signals", e))?;
    let signal_handle = signals.handle();
    let forward = sender.clone();
    let signal_thread = std::thread::spawn(move || {
        for signal in signals.forever() {
            if forward.send(Event::Interrupt(signal)).is_err() {
                break;
            }
        }
    });
    let worker = ProcessWorker {
        plan,
        ctx: TaskContext {
            root: env.root,
            logs: env.logs,
            cancel: &cancel,
            timeouts: request.timeouts,
            output_roots: env.output_roots,
            output_ids: env.output_ids,
            tools: env.tools,
        },
    };
    let options = BuildOptions {
        jobs,
        keep_going: request.keep_going,
    };
    let mut reporter = TerminalReporter {
        verbose: request.verbose,
    };
    let report = scheduler::run(
        plan,
        &worker,
        store,
        &cancel,
        options,
        &sender,
        &events,
        &mut reporter,
    );
    signal_handle.close();
    let _ = signal_thread.join();
    Ok(report)
}

fn print(bytes: &[u8]) {
    // A closed stdout (for example `| head`) must not stop the build.
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(bytes);
    let _ = out.flush();
}

struct TerminalReporter {
    verbose: bool,
}

impl Reporter for TerminalReporter {
    fn started(&mut self, action: &PreparedAction, reasons: &[String]) {
        if self.verbose {
            let mut line = format!("start   {}: {}\n", action.id, command_line(&action.argv));
            for reason in reasons {
                let _ = writeln!(line, "  because: {reason}");
            }
            print(line.as_bytes());
        }
    }

    fn finished(
        &mut self,
        action: &PreparedAction,
        result: &TaskResult,
        done: usize,
        total: usize,
    ) {
        if result.status == ActionStatus::UpToDate && !self.verbose {
            return;
        }
        print(&finished_block(action, result, done, total, self.verbose));
    }

    fn interrupted(&mut self, signal: i32, forced: bool) {
        let name = if signal == SIGTERM {
            "SIGTERM"
        } else {
            "SIGINT"
        };
        let message = if forced {
            format!("{name}: killing running actions now\n")
        } else {
            format!("{name}: stopping running actions (interrupt again to kill them immediately)\n")
        };
        let _ = std::io::stderr().write_all(message.as_bytes());
    }
}

/// One contiguous block per finished action: status line, then its output.
pub fn finished_block(
    action: &PreparedAction,
    result: &TaskResult,
    done: usize,
    total: usize,
    verbose: bool,
) -> Vec<u8> {
    let mut block = String::new();
    let time = seconds(result.duration);
    let failed = !result.status.is_success();
    let _ = match &result.status {
        ActionStatus::UpToDate => {
            writeln!(block, "[{done}/{total}] up to date {}", action.id)
        }
        ActionStatus::Succeeded => {
            writeln!(block, "[{done}/{total}] ok        {} ({time})", action.id)
        }
        ActionStatus::Failed(failure) => {
            writeln!(
                block,
                "[{done}/{total}] FAILED    {}: {failure} ({time})",
                action.id
            )
        }
        ActionStatus::Cancelled => {
            writeln!(block, "[{done}/{total}] cancelled {} ({time})", action.id)
        }
        ActionStatus::Skipped | ActionStatus::NotStarted => Ok(()),
    };
    if failed && !verbose {
        let _ = writeln!(block, "  $ {}", command_line(&action.argv));
    }
    let mut bytes = block.into_bytes();
    let output = &result.output;
    if !output.head.is_empty() {
        bytes.extend_from_slice(&output.head);
        if !output.head.ends_with(b"\n") {
            bytes.push(b'\n');
        }
    }
    let log = LogsDir::display_path(action.id.as_str());
    let mut tail = String::new();
    if output.truncated() {
        let _ = writeln!(
            tail,
            "  [output truncated: showed {} of {} bytes; full output in {log}]",
            output.head.len(),
            output.total
        );
    } else if failed && output.total > 0 {
        let _ = writeln!(tail, "  log: {log}");
    }
    if result.status == ActionStatus::UpToDate {
        for note in &result.reasons {
            let _ = writeln!(tail, "  note: {note}");
        }
    }
    for note in &result.notes {
        let _ = writeln!(tail, "  note: {note}");
    }
    for error in &result.infrastructure {
        let _ = writeln!(tail, "  error: {error}");
    }
    bytes.extend_from_slice(tail.as_bytes());
    bytes
}

fn seconds(d: Duration) -> String {
    format!("{:.2}s", d.as_secs_f64())
}

fn plural(n: usize, word: &str) -> String {
    format!("{n} {word}{}", if n == 1 { "" } else { "s" })
}

fn print_summary(plan: &BuildPlan, report: &BuildReport, elapsed: Duration) {
    let failed = report.count(|s| matches!(s, ActionStatus::Failed(_)));
    let skipped = report.count(|s| matches!(s, ActionStatus::Skipped));
    let not_started = report.count(|s| matches!(s, ActionStatus::NotStarted));
    let cancelled = report.count(|s| matches!(s, ActionStatus::Cancelled));
    let succeeded = report.count(|s| matches!(s, ActionStatus::Succeeded));
    let up_to_date = report.count(|s| matches!(s, ActionStatus::UpToDate));
    let mut line = if report.succeeded() {
        format!(
            "build succeeded: {} run, {up_to_date} up to date",
            plural(succeeded, "action")
        )
    } else {
        let verdict = if report.interrupted.is_some() {
            "build interrupted"
        } else if report.aborted {
            "build aborted"
        } else {
            "build failed"
        };
        let mut parts = vec![format!("{succeeded} succeeded")];
        for (n, label) in [
            (up_to_date, "up to date"),
            (failed, "failed"),
            (cancelled, "cancelled"),
            (skipped, "skipped"),
            (not_started, "not started"),
        ] {
            if n > 0 {
                parts.push(format!("{n} {label}"));
            }
        }
        format!("{verdict}: {}", parts.join(", "))
    };
    let _ = write!(line, " in {}", seconds(elapsed));
    if !report.succeeded() {
        let names: Vec<&str> = report
            .statuses
            .iter()
            .enumerate()
            .filter(|(_, s)| matches!(s, ActionStatus::Failed(_)))
            .map(|(i, _)| plan.actions[i].id.as_str())
            .collect();
        if !names.is_empty() {
            let _ = write!(line, "\n  failed: {}", names.join(", "));
        }
    }
    line.push('\n');
    print(line.as_bytes());
}
