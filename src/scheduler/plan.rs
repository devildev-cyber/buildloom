//! The build plan: every action of the requested closure, prepared before
//! anything runs (identity, resolved tool, effective environment,
//! dependencies and scheduling priority).

use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;

use crate::exec::env::effective_env;
use crate::exec::tool::{self, ResolvedTool, ToolError};
use crate::graph::NodeIx;
use crate::identity::{ActionKey, Definition};
use crate::manifest::ActionId;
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
    /// Could not be resolved; the action cannot run.
    Unresolved(ToolError),
}

/// A declared input and, for a generated input, the plan index of its
/// producer (always a data predecessor in the plan).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanInput {
    pub path: WorkspacePath,
    pub producer: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct PreparedAction {
    pub id: ActionId,
    pub program: Program,
    /// The external tool to fingerprint (best effort). `None` for a
    /// workspace tool, which is a declared input.
    pub tool: Option<ResolvedTool>,
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
    pub inputs: Vec<PlanInput>,
    pub outputs: Vec<WorkspacePath>,
    pub definition: Definition,
    pub key: ActionKey,
    /// No outputs and not stamped: runs on every build, never recorded.
    pub always_run: bool,
    /// Forced by `--force` or `--force-all`.
    pub forced: bool,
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
    /// own environment for `pass_env`. Actions whose tool cannot be
    /// resolved are kept, with [`Program::Unresolved`].
    pub fn prepare(
        project: &Project,
        closure: &[NodeIx],
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Self {
        let manifest = project.manifest();
        let graph = project.graph();
        let index: HashMap<NodeIx, usize> =
            closure.iter().enumerate().map(|(i, &n)| (n, i)).collect();
        let mut actions = Vec::with_capacity(closure.len());
        for &node in closure {
            let action = manifest
                .action(graph.id(node))
                .expect("graph nodes are actions");
            let env = effective_env(manifest, action, &lookup);
            let definition = Definition::of(action, &env);
            let (program, tool) = program_of(project, &action.argv[0], &env);
            let inputs = action
                .declared_inputs()
                .map(|(_, path)| PlanInput {
                    path: path.clone(),
                    producer: manifest
                        .producer_of(path)
                        .and_then(|id| graph.node(id))
                        .map(|n| index[&n]),
                })
                .collect();
            actions.push(PreparedAction {
                id: action.id.clone(),
                program,
                tool,
                argv: action.argv.clone(),
                env: env.into_iter().collect(),
                inputs,
                outputs: action.outputs.clone(),
                key: definition.key(),
                definition,
                always_run: action.is_always_run(),
                forced: false,
            });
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
        Self {
            actions,
            dependencies,
            dependents,
            priority,
        }
    }

    /// Every action whose tool could not be resolved.
    pub fn tool_problems(&self) -> Vec<ToolProblem> {
        self.actions
            .iter()
            .filter_map(|a| match &a.program {
                Program::Unresolved(error) => Some(ToolProblem {
                    action: a.id.clone(),
                    error: error.clone(),
                }),
                _ => None,
            })
            .collect()
    }

    pub fn len(&self) -> usize {
        self.actions.len()
    }

    pub fn is_empty(&self) -> bool {
        self.actions.is_empty()
    }

    pub fn index_of(&self, id: &ActionId) -> Option<usize> {
        self.actions.iter().position(|a| &a.id == id)
    }
}

fn program_of(
    project: &Project,
    argv0: &str,
    env: &std::collections::BTreeMap<String, String>,
) -> (Program, Option<ResolvedTool>) {
    if !argv0.starts_with('/')
        && argv0.contains('/')
        && let Ok(path) = WorkspacePath::parse(argv0)
        && project.manifest().output_root_of(&path).is_some()
    {
        return (Program::Generated(path), None);
    }
    match tool::resolve(argv0, env.get("PATH").map(String::as_str), project.root()) {
        Ok(tool) if tool.in_workspace => (Program::Resolved(tool.path), None),
        Ok(tool) => (Program::Resolved(tool.path.clone()), Some(tool)),
        Err(error) => (Program::Unresolved(error), None),
    }
}
