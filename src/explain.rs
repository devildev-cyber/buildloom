//! `explain` (ARCHITECTURE.md §9.5): what a build of the selected targets
//! would do, without running anything or writing state. Also the state
//! part of `inspect TARGET`, and `explain --last`.
//!
//! Each action gets one verdict, computed in topological order. A
//! generated input whose producer will or may run is **pending**: it is
//! never a definite reason, because the producer may regenerate it
//! identically (early cutoff). It is reported with how its current
//! contents compare with this action's record.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::Path;

use crate::build::{BuildError, apply_force, preflight_message};
use crate::decide::{PendingInput, ProducerState, Reason};
use crate::exec::env::process_env;
use crate::exit_code;
use crate::fingerprint::{Fingerprint, ToolCache};
use crate::fsops::{OutputIds, Root};
use crate::lock::{LockError, LockMode, WorkspaceLock};
use crate::manifest::{ActionId, Target};
use crate::preflight::{self, SourceProblem};
use crate::project::Project;
use crate::scheduler::{BuildPlan, Program, decide_action, observe_action};
use crate::state::{Access, LastBuild, Record, Store, StoreError};
use crate::statedir::StateDir;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    UpToDate,
    /// At least one definite reason; pending inputs are listed as notes.
    WillRun {
        reasons: Vec<Reason>,
        pending: Vec<PendingInput>,
    },
    /// No definite reason, but generated inputs whose producers may run.
    MayRun {
        pending: Vec<PendingInput>,
    },
    /// The action has pre-flight problems of its own.
    Blocked {
        problems: Vec<String>,
    },
    /// A data or order predecessor is blocked.
    BlockedUpstream {
        via: ActionId,
    },
}

impl Verdict {
    fn label(&self) -> String {
        match self {
            Self::UpToDate => "up to date".to_owned(),
            Self::WillRun { .. } => "will run".to_owned(),
            Self::MayRun { .. } => "may run".to_owned(),
            Self::Blocked { .. } => "blocked".to_owned(),
            Self::BlockedUpstream { via } => format!("blocked upstream (via {via})"),
        }
    }

    /// The action will or may run, so its outputs may still change.
    fn pending(&self) -> bool {
        matches!(self, Self::WillRun { .. } | Self::MayRun { .. })
    }

    fn blocked(&self) -> bool {
        matches!(self, Self::Blocked { .. } | Self::BlockedUpstream { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Explanation {
    pub action: ActionId,
    pub verdict: Verdict,
    /// For example "waits for X (order-only)".
    pub notes: Vec<String>,
}

/// Explains every action of `plan` (in plan order, which is topological).
pub fn explain_plan(
    root: &Root,
    project: &Project,
    plan: &BuildPlan,
    source_problems: &[SourceProblem],
    store: Option<&Store>,
    output_ids: &OutputIds,
) -> Result<Vec<Explanation>, StoreError> {
    let tools = ToolCache::default();
    let output_roots = &project.manifest().output_roots;
    let mut verdicts: Vec<Verdict> = Vec::with_capacity(plan.len());
    let mut explanations = Vec::with_capacity(plan.len());
    for (i, action) in plan.actions.iter().enumerate() {
        let mut problems: Vec<String> = source_problems
            .iter()
            .filter(|p| p.action == action.id)
            .map(|p| format!("source {}: {}", p.path, p.error))
            .collect();
        if let Program::Unresolved(error) = &action.program {
            problems.push(format!("tool {error}"));
        }
        let data: BTreeSet<usize> = action.inputs.iter().filter_map(|i| i.producer).collect();
        let mut notes = Vec::new();
        let verdict = if !problems.is_empty() {
            Verdict::Blocked { problems }
        } else if let Some(&p) = plan.dependencies[i]
            .iter()
            .find(|&&p| verdicts[p].blocked())
        {
            Verdict::BlockedUpstream {
                via: plan.actions[p].id.clone(),
            }
        } else {
            for &p in &plan.dependencies[i] {
                // Order predecessors never create pending inputs.
                if !data.contains(&p) && verdicts[p].pending() {
                    notes.push(format!("waits for {} (order-only)", plan.actions[p].id));
                }
            }
            match observe_action(root, output_roots, output_ids, &tools, action) {
                Err(failure) => Verdict::Blocked {
                    problems: vec![failure.to_string()],
                },
                Ok(observation) => {
                    let record = match store {
                        Some(store) => store.record(&action.id)?,
                        None => None,
                    };
                    let decision = decide_action(plan, i, &observation, record.as_ref(), |p| {
                        if verdicts[p].pending() {
                            ProducerState::Pending
                        } else {
                            ProducerState::Final
                        }
                    });
                    if !decision.reasons.is_empty() {
                        Verdict::WillRun {
                            reasons: decision.reasons,
                            pending: decision.pending,
                        }
                    } else if !decision.pending.is_empty() {
                        Verdict::MayRun {
                            pending: decision.pending,
                        }
                    } else {
                        Verdict::UpToDate
                    }
                }
            }
        };
        verdicts.push(verdict.clone());
        explanations.push(Explanation {
            action: action.id.clone(),
            verdict,
            notes,
        });
    }
    Ok(explanations)
}

pub fn render(explanations: &[Explanation]) -> String {
    let mut out = String::new();
    for e in explanations {
        let _ = writeln!(out, "{}: {}", e.action, e.verdict.label());
        match &e.verdict {
            Verdict::WillRun { reasons, pending } => {
                for reason in reasons {
                    let _ = writeln!(out, "  because: {reason}");
                }
                for input in pending {
                    let _ = writeln!(out, "  pending: {input}");
                }
            }
            Verdict::MayRun { pending } => {
                for input in pending {
                    let _ = writeln!(out, "  pending: {input}");
                }
            }
            Verdict::Blocked { problems } => {
                for problem in problems {
                    let _ = writeln!(out, "  problem: {problem}");
                }
            }
            Verdict::UpToDate | Verdict::BlockedUpstream { .. } => {}
        }
        for note in &e.notes {
            let _ = writeln!(out, "  note: {note}");
        }
    }
    let count = |f: fn(&Verdict) -> bool| explanations.iter().filter(|e| f(&e.verdict)).count();
    let mut parts = Vec::new();
    for (n, label) in [
        (count(|v| *v == Verdict::UpToDate), "up to date"),
        (count(|v| matches!(v, Verdict::WillRun { .. })), "will run"),
        (count(|v| matches!(v, Verdict::MayRun { .. })), "may run"),
        (count(Verdict::blocked), "blocked"),
    ] {
        if n > 0 {
            parts.push(format!("{n} {label}"));
        }
    }
    let total = explanations.len();
    let _ = writeln!(
        out,
        "{total} action{}: {}",
        if total == 1 { "" } else { "s" },
        if parts.is_empty() {
            "nothing to do".to_owned()
        } else {
            parts.join(", ")
        }
    );
    out
}

#[derive(Debug, Clone, Default)]
pub struct ExplainRequest {
    pub targets: Vec<String>,
    pub force: Vec<String>,
    pub force_all: bool,
    /// Report the outcomes of the last build instead.
    pub last: bool,
}

fn failure(code: i32, message: impl ToString) -> BuildError {
    BuildError {
        code,
        message: message.to_string(),
    }
}

fn store_failure(e: StoreError) -> BuildError {
    let code = match e {
        StoreError::SchemaVersion { .. } => exit_code::CONFIGURATION,
        _ => exit_code::BUILD_FAILED,
    };
    failure(code, e)
}

/// The state directory under a shared lock, if it exists, and the store
/// in it, if a build has created one. Never creates anything.
pub struct ReadState {
    store: Option<Store>,
    lock: Option<WorkspaceLock>,
}

impl ReadState {
    pub fn store(&self) -> Option<&Store> {
        self.store.as_ref()
    }
}

impl Drop for ReadState {
    /// The SQLite connection is closed while the shared lock is still
    /// held, so no exclusive holder ever finds it open.
    fn drop(&mut self) {
        drop(self.store.take());
        drop(self.lock.take());
    }
}

pub fn read_state(root: &Root) -> Result<ReadState, BuildError> {
    let config = |e: &dyn ToString| failure(exit_code::CONFIGURATION, e.to_string());
    let Some(state) = StateDir::open(root).map_err(|e| config(&e))? else {
        return Ok(ReadState {
            store: None,
            lock: None,
        });
    };
    let lock = WorkspaceLock::acquire(&state, LockMode::Shared).map_err(|e| match e {
        LockError::Busy => failure(exit_code::BUSY, e),
        other => config(&other),
    })?;
    let store = Store::open(root, &state, Access::ReadOnly).map_err(store_failure)?;
    Ok(ReadState {
        store,
        lock: Some(lock),
    })
}

/// `explain [TARGETS] [--last]`, and `build -n`.
pub fn run(dir: &Path, request: &ExplainRequest) -> Result<String, BuildError> {
    let config = |e: &dyn ToString| failure(exit_code::CONFIGURATION, e.to_string());
    let project = Project::load(dir).map_err(|e| config(&e))?;
    let closure = project.closure(&request.targets).map_err(|e| config(&e))?;
    let root = Root::open(project.root()).map_err(|e| config(&e))?;
    let state = read_state(&root)?;
    let mut plan = BuildPlan::prepare(&project, &closure, process_env);
    if request.last {
        let last = match state.store() {
            Some(store) => store.last_build().map_err(store_failure)?,
            None => Default::default(),
        };
        let mut out = String::new();
        for action in &plan.actions {
            render_last(&mut out, action.id.as_str(), last.get(action.id.as_str()));
        }
        return Ok(out);
    }
    apply_force(&project, &mut plan, &request.force, request.force_all)?;
    let source_problems =
        preflight::check_sources(&root, &project, &closure).map_err(|e| config(&e))?;
    let output_ids = preflight::output_ids(&root, &project).map_err(|e| config(&e))?;
    let explanations = explain_plan(
        &root,
        &project,
        &plan,
        &source_problems,
        state.store(),
        &output_ids,
    )
    .map_err(store_failure)?;
    let mut out = render(&explanations);
    if let Some(message) = preflight_message(&source_problems, &plan.tool_problems()) {
        let _ = writeln!(out, "a build would stop at {message}");
    }
    Ok(out)
}

fn outcome_label(outcome: &str) -> String {
    outcome.replace('_', " ")
}

fn render_last(out: &mut String, action: &str, last: Option<&LastBuild>) {
    let Some(last) = last else {
        let _ = writeln!(out, "{action}: not in the last build");
        return;
    };
    let mut status = outcome_label(&last.outcome);
    match (last.exit_status, last.signal) {
        (Some(code), _) if last.outcome != "succeeded" => {
            let _ = write!(status, " (exit code {code})");
        }
        (_, Some(signal)) => {
            let _ = write!(status, " (signal {signal})");
        }
        _ => {}
    }
    let _ = writeln!(out, "{action}: {status}");
    for reason in &last.reasons {
        let _ = writeln!(out, "  {reason}");
    }
}

fn describe(f: &Fingerprint) -> String {
    format!(
        "{} {} bytes{}",
        f.short(),
        f.size,
        if f.executable { ", executable" } else { "" }
    )
}

/// The state part of `inspect TARGET`: the action's record and its outcome
/// in the last build. Empty for an alias.
pub fn inspect_state(project: &Project, name: &str) -> Result<String, BuildError> {
    let config = |e: &dyn ToString| failure(exit_code::CONFIGURATION, e.to_string());
    let Some(Target::Action(action)) = project.manifest().targets.get(name) else {
        return Ok(String::new());
    };
    let root = Root::open(project.root()).map_err(|e| config(&e))?;
    let state = read_state(&root)?;
    let mut out = String::new();
    let _ = writeln!(out, "record");
    let Some(store) = state.store() else {
        let _ = writeln!(out, "  (no state yet)");
        return Ok(out);
    };
    match store.record(&action.id).map_err(store_failure)? {
        None => {
            let _ = writeln!(out, "  (none)");
        }
        Some(record) => render_record(&mut out, &record),
    }
    let last = store.last_build().map_err(store_failure)?;
    let _ = writeln!(out, "last build");
    let mut block = String::new();
    render_last(&mut block, action.id.as_str(), last.get(action.id.as_str()));
    for line in block.lines() {
        let _ = writeln!(out, "  {line}");
    }
    Ok(out)
}

fn render_record(out: &mut String, record: &Record) {
    let _ = writeln!(out, "  key       {}", record.key);
    let _ = writeln!(
        out,
        "  finished  {} ({} ms)",
        utc(record.finished_at),
        record.duration_ms
    );
    for (path, f) in &record.inputs {
        let _ = writeln!(out, "  input     {path}  {}", describe(f));
    }
    if let Some((path, f)) = &record.tool {
        let _ = writeln!(out, "  tool      {path}  {}", describe(f));
    }
    for (path, f) in &record.outputs {
        let _ = writeln!(out, "  output    {path}  {}", describe(f));
    }
}

/// Seconds since the epoch as `YYYY-MM-DD HH:MM:SS UTC`.
pub fn utc(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    // Days to civil date (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02} UTC",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_formats_known_instants() {
        assert_eq!(utc(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(utc(951_782_400), "2000-02-29 00:00:00 UTC");
        assert_eq!(utc(1_781_481_723), "2026-06-15 00:02:03 UTC");
    }
}
