//! The build plan: every action of the requested closure, prepared before
//! anything runs (resolved tool, effective environment, dependencies and
//! scheduling priority).

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::{Path, PathBuf};

use crate::exec::env::effective_env;
use crate::exec::tool::{self, ToolError};
use crate::graph::NodeIx;
use crate::manifest::{Action, ActionId};
use crate::path::WorkspacePath;
use crate::project::Project;

/// The program an action runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Program {
    /// Resolved at pre-flight.
    Resolved(PathBuf),
    /// A tool produced by another action of the build; it is resolved when
    /// the action starts, after its producer has run.
    Generated(WorkspacePath),
}

#[derive(Debug, Clone)]
pub struct PreparedAction {
    pub id: ActionId,
    pub program: Program,
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
    pub outputs: Vec<WorkspacePath>,
}

impl PreparedAction {
    pub fn path_var(&self) -> Option<&str> {
        self.env
            .iter()
            .find(|(k, _)| k == "PATH")
            .map(|(_, v)| v.as_str())
    }
}

/// An `argv[0]` that cannot be resolved at pre-flight.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolProblem {
    pub action: ActionId,
    pub error: ToolError,
}

impl fmt::Display for ToolProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: tool {}", self.action, self.error)
    }
}

#[derive(Debug, Clone)]
pub struct BuildPlan {
    pub actions: Vec<PreparedAction>,
    /// Plan indices of each action's predecessors (data and order).
    pub dependencies: Vec<Vec<usize>>,
    /// Plan indices of each action's successors within the plan.
    pub dependents: Vec<Vec<usize>>,
    /// Length of the longest chain of actions starting at each action;
    /// ready actions with longer chains start first.
    pub priority: Vec<u32>,
}

impl BuildPlan {
    /// Prepares `closure` (in topological order). `lookup` reads BuildLoom's
    /// own environment for `pass_env`.
    pub fn prepare(
        project: &Project,
        closure: &[NodeIx],
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, Vec<ToolProblem>> {
        let manifest = project.manifest();
        let graph = project.graph();
        let index: HashMap<NodeIx, usize> =
            closure.iter().enumerate().map(|(i, &n)| (n, i)).collect();
        let mut actions = Vec::with_capacity(closure.len());
        let mut problems = Vec::new();
        for &node in closure {
            let action = manifest
                .action(graph.id(node))
                .expect("graph nodes are actions");
            let env = effective_env(manifest, action, &lookup);
            match program_of(project, action, &env, project.root()) {
                Ok(program) => actions.push(PreparedAction {
                    id: action.id.clone(),
                    program,
                    argv: action.argv.clone(),
                    env: env.into_iter().collect(),
                    outputs: action.outputs.clone(),
                }),
                Err(error) => problems.push(ToolProblem {
                    action: action.id.clone(),
                    error,
                }),
            }
        }
        if !problems.is_empty() {
            return Err(problems);
        }
        let mut dependencies = vec![Vec::new(); closure.len()];
        let mut dependents = vec![Vec::new(); closure.len()];
        for (i, &node) in closure.iter().enumerate() {
            for dep in graph.dependencies(node) {
                let d = index[&dep.node];
                dependencies[i].push(d);
                dependents[d].push(i);
            }
        }
        // The closure is topologically ordered, so a reverse pass sees
        // every successor before its predecessors.
        let mut priority = vec![1u32; closure.len()];
        for i in (0..closure.len()).rev() {
            if let Some(longest) = dependents[i].iter().map(|&s| priority[s]).max() {
                priority[i] = longest + 1;
            }
        }
        Ok(Self {
            actions,
            dependencies,
            dependents,
            priority,
        })
    }

    pub fn len(&self) -> usize {
        self.actions.len()
    }

    pub fn is_empty(&self) -> bool {
        self.actions.is_empty()
    }
}

fn program_of(
    project: &Project,
    action: &Action,
    env: &BTreeMap<String, String>,
    root: &Path,
) -> Result<Program, ToolError> {
    let argv0 = &action.argv[0];
    if !argv0.starts_with('/')
        && argv0.contains('/')
        && let Ok(path) = WorkspacePath::parse(argv0)
        && project.manifest().output_root_of(&path).is_some()
    {
        return Ok(Program::Generated(path));
    }
    tool::resolve(argv0, env.get("PATH").map(String::as_str), root)
        .map(|t| Program::Resolved(t.path))
}
