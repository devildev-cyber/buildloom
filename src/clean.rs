//! `clean` (ARCHITECTURE.md §14): deletes outputs and records, and with
//! `--state` the state database and logs.
//!
//! Records are deleted first, in a committed transaction, and files after:
//! an interrupted `clean` leaves actions without records, which the next
//! build runs again. Only owned paths are deleted (§5.7): declared outputs,
//! `owned_outputs` paths under a current output root, and the empty
//! directories above them. Everything else is left in place and reported.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::Path;

use crate::build::BuildError;
use crate::exit_code;
use crate::fsops::{self, Cleared, FileKind, FsError, Root};
use crate::lock::{LockError, LockMode, WorkspaceLock};
use crate::manifest::{ActionId, Manifest};
use crate::path::WorkspacePath;
use crate::platform;
use crate::project::Project;
use crate::state::{Access, Store, StoreError};
use crate::statedir::{RemovableStateFile, StateDir};

#[derive(Debug, Clone, Default)]
pub struct CleanRequest {
    /// Targets to clean; empty means the whole workspace.
    pub targets: Vec<String>,
    /// Also clean every dependency of `targets`.
    pub deps: bool,
    /// Also remove the state database and logs.
    pub state: bool,
    /// Report what would be removed; remove nothing.
    pub dry_run: bool,
    /// List every removed path.
    pub verbose: bool,
}

fn failure(code: i32, message: impl ToString) -> BuildError {
    BuildError {
        code,
        message: message.to_string(),
    }
}

fn config(message: impl ToString) -> BuildError {
    failure(exit_code::CONFIGURATION, message)
}

fn store_failure(e: StoreError) -> BuildError {
    match e {
        StoreError::SchemaVersion { .. } => config(e),
        other => failure(exit_code::BUILD_FAILED, other),
    }
}

/// What `clean` did, or would do.
#[derive(Debug, Default)]
struct Report {
    removed: Vec<String>,
    /// Paths that could not be removed, with why.
    refused: Vec<(String, String)>,
    /// Entries left in place that BuildLoom does not own, with what they
    /// are.
    foreign: Vec<(String, String)>,
    directories: usize,
    records: usize,
    state_files: Vec<String>,
}

/// Runs `clean` and returns its output and exit code.
pub fn run(dir: &Path, request: &CleanRequest) -> Result<(String, i32), BuildError> {
    if request.state && !request.targets.is_empty() {
        return Err(config(
            "--state cleans the whole workspace and takes no targets",
        ));
    }
    if request.deps && request.targets.is_empty() {
        return Err(config("--deps needs at least one target"));
    }
    let project = Project::load(dir).map_err(config)?;
    let manifest = project.manifest();
    let selection: Option<BTreeSet<ActionId>> = if request.targets.is_empty() {
        None
    } else if request.deps {
        let closure = project.closure(&request.targets).map_err(config)?;
        Some(
            closure
                .iter()
                .map(|&n| project.graph().id(n).clone())
                .collect(),
        )
    } else {
        Some(
            manifest
                .resolve_targets(request.targets.iter().map(String::as_str))
                .map_err(config)?,
        )
    };
    let root = Root::open(project.root()).map_err(config)?;

    // The state directory and the lock. A dry run creates nothing.
    let state = if request.dry_run {
        StateDir::open(&root).map_err(config)?
    } else {
        Some(StateDir::create(&root).map_err(config)?)
    };
    let mode = if request.dry_run {
        LockMode::Shared
    } else {
        LockMode::Exclusive
    };
    let lock = match &state {
        Some(state) => Some(WorkspaceLock::acquire(state, mode).map_err(|e| match e {
            LockError::Busy => failure(exit_code::BUSY, e),
            other => config(other),
        })?),
        None => None,
    };
    if let (Some(state), false) = (&state, request.dry_run) {
        platform::check_workspace(state).map_err(config)?;
    }
    let access = if request.dry_run {
        Access::ReadOnly
    } else {
        Access::Update
    };
    let mut store = match &state {
        Some(state) => match Store::open(&root, state, access) {
            Ok(store) => store,
            // `clean --state` is how an incompatible database is replaced:
            // it goes without being read, and owned outputs it may list
            // are not removed.
            Err(StoreError::SchemaVersion { .. }) if request.state => None,
            Err(e) => return Err(store_failure(e)),
        },
        None => None,
    };

    let mut report = Report::default();
    let owned = match &store {
        Some(store) => store.owned_outputs().map_err(store_failure)?,
        None => Vec::new(),
    };

    // 1. Records, committed before any file is touched.
    if let Some(store) = &mut store {
        let recorded = store.record_ids().map_err(store_failure)?;
        let doomed: Vec<String> = match &selection {
            None => recorded,
            Some(selected) => recorded
                .into_iter()
                .filter(|id| selected.iter().any(|s| s.as_str() == id))
                .collect(),
        };
        report.records = doomed.len();
        if !request.dry_run {
            match &selection {
                None => store.delete_all_records(),
                Some(_) => store.delete_records(&doomed),
            }
            .map_err(store_failure)?;
        }
    }

    // 2. Files: declared outputs, plus (for the whole workspace) owned
    //    paths of targets that no longer exist.
    let mut paths: BTreeSet<WorkspacePath> = BTreeSet::new();
    match &selection {
        None => {
            paths.extend(manifest.producers.keys().cloned());
            for (path, _) in &owned {
                if let Ok(path) = WorkspacePath::parse(path)
                    && manifest.output_root_of(&path).is_some()
                {
                    paths.insert(path);
                }
            }
        }
        Some(selected) => {
            for id in selected {
                let action = manifest.action(id).expect("selected targets are actions");
                paths.extend(action.outputs.iter().cloned());
            }
        }
    }
    let mut gone: Vec<String> = Vec::new();
    for path in &paths {
        match remove(&root, path, request.dry_run) {
            Ok(Some(_)) => {
                report.removed.push(path.to_string());
                gone.push(path.to_string());
            }
            Ok(None) => gone.push(path.to_string()),
            Err(reason) => report.refused.push((path.to_string(), reason)),
        }
    }
    if !request.dry_run {
        if let Some(store) = &mut store {
            store.forget_owned(&gone).map_err(store_failure)?;
        }
        // 3. Empty directories above the paths, never an output root.
        // Deepest paths first, so nested directories go bottom-up.
        let mut deepest: Vec<&WorkspacePath> = paths.iter().collect();
        deepest.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
        for path in deepest {
            if let Some(output_root) = manifest.output_root_of(path) {
                match fsops::remove_empty_dirs(&root, path, output_root) {
                    Ok(n) => report.directories += n,
                    Err(e) => report.refused.push((path.to_string(), e.to_string())),
                }
            }
        }
    }

    // 4. Foreign entries left under the output roots.
    if selection.is_none() {
        report.foreign = foreign(&root, manifest, &paths).map_err(config)?;
    }

    // 5. State: the connection is closed first, then the files go. The
    //    lock is never removed, and is released last.
    drop(store);
    if request.state
        && let Some(state) = &state
    {
        remove_state(state, request.dry_run, &mut report)?;
    }
    drop(lock);

    let code = if report.refused.is_empty() {
        exit_code::SUCCESS
    } else {
        exit_code::BUILD_FAILED
    };
    Ok((render(&report, request), code))
}

/// Removes (or, in a dry run, checks) one output path. `Ok(Some(kind))`:
/// removed; `Ok(None)`: nothing there; `Err`: refused, with why.
fn remove(root: &Root, path: &WorkspacePath, dry_run: bool) -> Result<Option<FileKind>, String> {
    let shown = |e: FsError| match e {
        FsError::NotRemovable { kind, .. } => format!("is a {kind}; only files are removed"),
        other => other.to_string(),
    };
    if dry_run {
        return match fsops::stat_entry(root, path).map_err(shown)? {
            None => Ok(None),
            Some(info) if matches!(info.kind, FileKind::Regular | FileKind::Symlink) => {
                Ok(Some(info.kind))
            }
            Some(info) => Err(format!("is a {}; only files are removed", info.kind)),
        };
    }
    match fsops::clear_output(root, path).map_err(shown)? {
        Cleared::Absent => Ok(None),
        Cleared::Removed(kind) => Ok(Some(kind)),
    }
}

/// Entries under the output roots that are not owned paths.
fn foreign(
    root: &Root,
    manifest: &Manifest,
    owned: &BTreeSet<WorkspacePath>,
) -> Result<Vec<(String, String)>, FsError> {
    let owned: BTreeSet<&str> = owned.iter().map(WorkspacePath::as_str).collect();
    let mut found = Vec::new();
    for output_root in &manifest.output_roots {
        for (path, kind) in fsops::list_tree(root, output_root)? {
            if !owned.contains(path.as_str()) {
                found.push((path, format!("{kind}; no target produces it")));
            }
        }
    }
    Ok(found)
}

fn remove_state(state: &StateDir, dry_run: bool, report: &mut Report) -> Result<(), BuildError> {
    let infra = |e: crate::statedir::StateDirError| failure(exit_code::BUILD_FAILED, e);
    for (file, name) in [
        (RemovableStateFile::Database, "state.db"),
        (RemovableStateFile::DatabaseWal, "state.db-wal"),
        (RemovableStateFile::DatabaseShm, "state.db-shm"),
    ] {
        let shown = format!("{}/{name}", crate::manifest::STATE_DIR_NAME);
        if dry_run {
            if state.has_file(file).map_err(infra)? {
                report.state_files.push(shown);
            }
        } else if state.remove_file(file).map_err(infra)? {
            report.state_files.push(shown);
        }
    }
    let (removed, left) = state.remove_logs(dry_run).map_err(infra)?;
    report.state_files.extend(removed);
    for path in left {
        report
            .foreign
            .push((path, "not a log BuildLoom wrote".to_owned()));
    }
    Ok(())
}

fn plural(n: usize, word: &str) -> String {
    format!("{n} {word}{}", if n == 1 { "" } else { "s" })
}

fn render(report: &Report, request: &CleanRequest) -> String {
    let mut out = String::new();
    let verb = if request.dry_run {
        "would remove"
    } else {
        "removed"
    };
    if request.verbose || request.dry_run {
        for path in report.removed.iter().chain(&report.state_files) {
            let _ = writeln!(out, "{verb} {path}");
        }
    }
    for (path, reason) in &report.refused {
        let _ = writeln!(out, "left in place: {path}: {reason}");
    }
    for (path, what) in &report.foreign {
        let _ = writeln!(out, "foreign: {path} ({what}); left in place");
    }
    let mut parts = vec![plural(report.removed.len(), "file")];
    if !request.dry_run {
        parts.push(plural(report.directories, "directory").replace("directorys", "directories"));
    }
    parts.push(plural(report.records, "record"));
    let mut line = format!(
        "clean: {verb} {}",
        match parts.len() {
            3 => format!("{}, {} and {}", parts[0], parts[1], parts[2]),
            _ => parts.join(" and "),
        }
    );
    if request.state {
        let _ = write!(
            line,
            "; {verb} {} of state and logs",
            plural(report.state_files.len(), "file")
        );
    }
    let _ = writeln!(out, "{line}");
    out
}
