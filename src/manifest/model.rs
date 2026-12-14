//! The validated manifest model. Every value here has passed validation.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::path::WorkspacePath;

/// Name of the state directory at the workspace root. No declared path may
/// be or lie beneath it.
pub const STATE_DIR_NAME: &str = ".buildloom";

/// File name of the manifest at the workspace root.
pub const MANIFEST_FILE_NAME: &str = "buildloom.toml";

/// Identity of an action slot. Equal to the target name today; kept as a
/// distinct type so that build configurations can extend it later.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ActionId(String);

impl ActionId {
    pub(crate) fn new(name: impl Into<String>) -> Self {
        Self(name.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ActionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for ActionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, f)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum InputRole {
    /// Listed in `inputs`; substituted for `{inputs}` in rule templates.
    Explicit,
    /// Listed in `implicit_inputs`; fingerprinted but never substituted.
    Implicit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Action {
    pub id: ActionId,
    /// The rule the command was expanded from, kept for display only.
    pub rule: Option<String>,
    pub argv: Vec<String>,
    pub inputs: Vec<WorkspacePath>,
    pub implicit_inputs: Vec<WorkspacePath>,
    pub outputs: Vec<WorkspacePath>,
    pub stamp: bool,
    /// Order predecessors as written; aliases are expanded by the graph.
    pub after: Vec<String>,
    /// Per-target environment, including variables contributed by the rule.
    pub env: BTreeMap<String, String>,
}

impl Action {
    /// All declared inputs with their roles, explicit inputs first.
    pub fn declared_inputs(&self) -> impl Iterator<Item = (InputRole, &WorkspacePath)> {
        self.inputs.iter().map(|p| (InputRole::Explicit, p)).chain(
            self.implicit_inputs
                .iter()
                .map(|p| (InputRole::Implicit, p)),
        )
    }

    /// True for an output-less action that has not opted into stamping.
    pub fn is_always_run(&self) -> bool {
        self.outputs.is_empty() && !self.stamp
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Alias {
    pub name: String,
    pub members: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Action(Action),
    Alias(Alias),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    pub output_roots: Vec<WorkspacePath>,
    pub default_targets: Vec<String>,
    pub pass_env: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub targets: BTreeMap<String, Target>,
    /// Which action declares each output.
    pub producers: BTreeMap<WorkspacePath, ActionId>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown target {0:?}")]
pub struct UnknownTarget(pub String);

impl Manifest {
    pub fn action(&self, id: &ActionId) -> Option<&Action> {
        match self.targets.get(id.as_str()) {
            Some(Target::Action(action)) => Some(action),
            _ => None,
        }
    }

    pub fn actions(&self) -> impl Iterator<Item = &Action> {
        self.targets.values().filter_map(|t| match t {
            Target::Action(action) => Some(action),
            Target::Alias(_) => None,
        })
    }

    /// The output root containing (or equal to) `path`, if any.
    pub fn output_root_of(&self, path: &WorkspacePath) -> Option<&WorkspacePath> {
        self.output_roots.iter().find(|root| path.starts_with(root))
    }

    /// The action that declares `path` as an output.
    pub fn producer_of(&self, path: &WorkspacePath) -> Option<&ActionId> {
        self.producers.get(path)
    }

    /// Expands target names (actions or aliases) into the set of actions
    /// they denote. Validation guarantees alias graphs are acyclic.
    pub fn resolve_targets<'a>(
        &self,
        names: impl IntoIterator<Item = &'a str>,
    ) -> Result<BTreeSet<ActionId>, UnknownTarget> {
        let mut resolved = BTreeSet::new();
        let mut stack: Vec<&str> = names.into_iter().collect();
        let mut seen_aliases = BTreeSet::new();
        while let Some(name) = stack.pop() {
            match self.targets.get(name) {
                Some(Target::Action(action)) => {
                    resolved.insert(action.id.clone());
                }
                Some(Target::Alias(alias)) => {
                    if seen_aliases.insert(alias.name.as_str()) {
                        stack.extend(alias.members.iter().map(String::as_str));
                    }
                }
                None => return Err(UnknownTarget(name.to_owned())),
            }
        }
        Ok(resolved)
    }

    /// The targets a command uses when none are named: `workspace.default`,
    /// or every action if no default is declared.
    pub fn default_selection(&self) -> BTreeSet<ActionId> {
        if self.default_targets.is_empty() {
            self.actions().map(|a| a.id.clone()).collect()
        } else {
            self.resolve_targets(self.default_targets.iter().map(String::as_str))
                .expect("default targets are validated")
        }
    }
}
