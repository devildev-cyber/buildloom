//! Pre-flight checks over a requested closure, run before anything executes.

use std::collections::BTreeMap;

use crate::fsops::{self, FileKind, FsError, OutputIds, Root, SourceError};
use crate::graph::NodeIx;
use crate::manifest::ActionId;
use crate::path::WorkspacePath;
use crate::project::Project;

/// A source input of some action that cannot be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceProblem {
    pub action: ActionId,
    pub path: WorkspacePath,
    pub error: SourceError,
}

/// Indexes the declared outputs that currently exist as regular files, by
/// file identity, for the hard-link check (R5).
pub fn output_ids(root: &Root, project: &Project) -> Result<OutputIds, FsError> {
    let mut ids = OutputIds::new();
    for path in project.manifest().producers.keys() {
        if let Some(info) = fsops::stat_entry(root, path)?
            && info.kind == FileKind::Regular
        {
            ids.insert(info.id, path.clone());
        }
    }
    Ok(ids)
}

/// Observes every source input of the actions in `closure` and reports all
/// problems. Each source path is observed once even if several actions
/// declare it. An `Err` means the output side of the workspace itself
/// violates the filesystem contract (for example a symlinked output root).
pub fn check_sources(
    root: &Root,
    project: &Project,
    closure: &[NodeIx],
) -> Result<Vec<SourceProblem>, FsError> {
    let manifest = project.manifest();
    let ids = output_ids(root, project)?;
    let mut observed: BTreeMap<&WorkspacePath, Result<(), SourceError>> = BTreeMap::new();
    let mut problems = Vec::new();
    for &node in closure {
        let id = project.graph().id(node);
        let action = manifest.action(id).expect("graph nodes are actions");
        for (_, path) in action.declared_inputs() {
            if manifest.output_root_of(path).is_some() {
                continue; // generated input: checked through its producer
            }
            let result = observed.entry(path).or_insert_with(|| {
                fsops::observe_source(root, path, &manifest.output_roots, &ids).map(|_| ())
            });
            if let Err(error) = result {
                problems.push(SourceProblem {
                    action: id.clone(),
                    path: path.clone(),
                    error: error.clone(),
                });
            }
        }
    }
    Ok(problems)
}
