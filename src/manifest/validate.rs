//! Semantic validation: turns a [`RawManifest`] into a [`Manifest`] or a
//! complete list of diagnostics. Graph-level checks (cycles) live in
//! [`crate::graph`] because they need the validated model.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use super::desugar::{self, TemplateError};
use super::model::{Action, ActionId, Alias, MANIFEST_FILE_NAME, Manifest, STATE_DIR_NAME, Target};
use super::raw::{RawManifest, RawRule, RawTarget};
use crate::path::{PathError, WorkspacePath};

pub const SUPPORTED_MANIFEST_VERSION: i64 = 1;

/// One validation problem, anchored at a dotted manifest location such as
/// `targets.core.inputs[2]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub location: String,
    pub kind: DiagnosticKind,
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.location, self.kind)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DiagnosticKind {
    #[error("unsupported manifest_version {found} (this version of BuildLoom reads version 1)")]
    UnsupportedVersion { found: i64 },
    #[error("`external_inputs` is not supported: every input must be a file inside the workspace")]
    ExternalInputsUnsupported,
    #[error("invalid name {name:?}: names must match [A-Za-z0-9_][A-Za-z0-9_.-]*")]
    InvalidName { name: String },
    #[error("unknown target {name:?}")]
    UnknownTarget { name: String },
    #[error("alias cycle: {}", .path.join(" -> "))]
    AliasCycle { path: Vec<String> },
    #[error("an alias cannot also set `{field}`")]
    AliasWithActionField { field: &'static str },
    #[error("a target must set exactly one of `command` and `rule`")]
    CommandOrRule,
    #[error("unknown rule {name:?}")]
    UnknownRule { name: String },
    #[error("command is empty")]
    EmptyCommand,
    #[error("the program (argument 0) is empty")]
    EmptyProgram,
    #[error("argument {index} contains a NUL byte")]
    NulInArgument { index: usize },
    #[error("`outputs` is required for an action target (use `outputs = []` for none)")]
    MissingOutputs,
    #[error("{0}")]
    Template(TemplateError),
    #[error("invalid path {raw:?}: {error}")]
    InvalidPath { raw: String, error: PathError },
    #[error("{path} is declared more than once")]
    DuplicatePath { path: WorkspacePath },
    #[error("{path} is inside the state directory `.buildloom`")]
    InStateDirectory { path: WorkspacePath },
    #[error("output root {path} is the manifest file")]
    OutputRootIsManifest { path: WorkspacePath },
    #[error("output roots {first} and {second} overlap")]
    OverlappingOutputRoots {
        first: WorkspacePath,
        second: WorkspacePath,
    },
    #[error("output {path} is not inside any output root")]
    OutputOutsideRoots { path: WorkspacePath },
    #[error("output {path} is an output root itself; outputs must be files beneath it")]
    OutputIsOutputRoot { path: WorkspacePath },
    #[error("output {path} is also declared by target {other:?}")]
    ConflictingOutput { path: WorkspacePath, other: String },
    #[error("output {path} lies beneath output {ancestor} of target {other:?}")]
    NestedOutput {
        path: WorkspacePath,
        ancestor: WorkspacePath,
        other: String,
    },
    #[error("{path} is both an input and an output of this target")]
    InputIsOutput { path: WorkspacePath },
    #[error("input {path} is inside output root {root} but no target produces it")]
    UnproducedGeneratedInput {
        path: WorkspacePath,
        root: WorkspacePath,
    },
    #[error("program {program:?} is a workspace path: {error}")]
    InvalidProgramPath { program: String, error: PathError },
    #[error(
        "program {path} is a workspace file and must be listed in `inputs` or `implicit_inputs`"
    )]
    UndeclaredWorkspaceProgram { path: WorkspacePath },
    #[error("invalid environment variable name {name:?}")]
    InvalidEnvName { name: String },
    #[error("value of environment variable {name:?} contains a NUL byte")]
    NulInEnvValue { name: String },
    #[error("environment variable {name:?} is listed more than once")]
    DuplicatePassEnv { name: String },
    #[error("environment variable {name:?} is defined by both {first} and {second}")]
    ConflictingEnv {
        name: String,
        first: String,
        second: String,
    },
    #[error("`stamp = true` is only valid for targets without outputs")]
    StampWithOutputs,
    #[error("dependency cycle: {0}")]
    Cycle(String),
}

pub(crate) fn is_valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphanumeric() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

fn is_valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Validates a parsed manifest.
pub fn validate(raw: RawManifest) -> Result<Manifest, Vec<Diagnostic>> {
    let mut v = Validator::default();
    let manifest = v.run(raw);
    if v.diagnostics.is_empty() {
        Ok(manifest)
    } else {
        Err(v.diagnostics)
    }
}

#[derive(Default)]
struct Validator {
    diagnostics: Vec<Diagnostic>,
}

/// Where an environment variable name was defined, for conflict messages.
struct EnvSources<'a> {
    workspace_env: &'a BTreeMap<String, String>,
    pass_env: &'a BTreeSet<String>,
}

impl Validator {
    fn push(&mut self, location: impl Into<String>, kind: DiagnosticKind) {
        self.diagnostics.push(Diagnostic {
            location: location.into(),
            kind,
        });
    }

    fn run(&mut self, raw: RawManifest) -> Manifest {
        let ws = &raw.workspace;
        if ws.manifest_version != SUPPORTED_MANIFEST_VERSION {
            self.push(
                "workspace.manifest_version",
                DiagnosticKind::UnsupportedVersion {
                    found: ws.manifest_version,
                },
            );
        }

        let output_roots = self.output_roots(&ws.output_roots);
        self.env_table("env", &raw.env);
        let pass_env = self.pass_env(&ws.pass_env, &raw.env);
        let env_sources = EnvSources {
            workspace_env: &raw.env,
            pass_env: &pass_env,
        };

        let valid_rules = self.rules(&raw.rules);

        let mut targets = BTreeMap::new();
        for (name, target) in &raw.targets {
            let location = format!("targets.{name}");
            if !is_valid_name(name) {
                self.push(
                    &location,
                    DiagnosticKind::InvalidName { name: name.clone() },
                );
            }
            if target.external_inputs.is_some() {
                self.push(
                    format!("{location}.external_inputs"),
                    DiagnosticKind::ExternalInputsUnsupported,
                );
            }
            let built = match &target.alias {
                Some(members) => self.alias(&location, name, members, target),
                None => self.action(
                    &location,
                    name,
                    target,
                    &raw.rules,
                    &valid_rules,
                    &env_sources,
                ),
            };
            targets.insert(name.clone(), built);
        }

        self.target_references(&raw, &targets);
        self.alias_cycles(&targets);
        let producers = self.outputs(&targets, &output_roots);
        self.generated_inputs(&targets, &output_roots, &producers);

        Manifest {
            output_roots,
            default_targets: ws.default.clone(),
            pass_env: ws.pass_env.clone(),
            env: raw.env.clone(),
            targets,
            producers,
        }
    }

    fn parse_path(&mut self, location: &str, raw: &str) -> Option<WorkspacePath> {
        match WorkspacePath::parse(raw) {
            Ok(path) => {
                if path.starts_with(&state_dir()) {
                    self.push(location, DiagnosticKind::InStateDirectory { path });
                    return None;
                }
                Some(path)
            }
            Err(error) => {
                self.push(
                    location,
                    DiagnosticKind::InvalidPath {
                        raw: raw.to_owned(),
                        error,
                    },
                );
                None
            }
        }
    }

    fn output_roots(&mut self, raw_roots: &[String]) -> Vec<WorkspacePath> {
        let mut roots: Vec<WorkspacePath> = Vec::new();
        for (i, raw) in raw_roots.iter().enumerate() {
            let location = format!("workspace.output_roots[{i}]");
            let Some(root) = self.parse_path(&location, raw) else {
                continue;
            };
            if root.as_str() == MANIFEST_FILE_NAME {
                self.push(
                    &location,
                    DiagnosticKind::OutputRootIsManifest { path: root },
                );
                continue;
            }
            if let Some(other) = roots
                .iter()
                .find(|other| root.starts_with(other) || other.starts_with(&root))
            {
                self.push(
                    &location,
                    DiagnosticKind::OverlappingOutputRoots {
                        first: other.clone(),
                        second: root,
                    },
                );
                continue;
            }
            roots.push(root);
        }
        roots
    }

    fn env_table(&mut self, location: &str, env: &BTreeMap<String, String>) {
        for (name, value) in env {
            if !is_valid_env_name(name) {
                self.push(
                    format!("{location}.{name}"),
                    DiagnosticKind::InvalidEnvName { name: name.clone() },
                );
            }
            if value.contains('\0') {
                self.push(
                    format!("{location}.{name}"),
                    DiagnosticKind::NulInEnvValue { name: name.clone() },
                );
            }
        }
    }

    fn pass_env(
        &mut self,
        names: &[String],
        workspace_env: &BTreeMap<String, String>,
    ) -> BTreeSet<String> {
        let mut seen = BTreeSet::new();
        for (i, name) in names.iter().enumerate() {
            let location = format!("workspace.pass_env[{i}]");
            if !is_valid_env_name(name) {
                self.push(
                    &location,
                    DiagnosticKind::InvalidEnvName { name: name.clone() },
                );
            }
            if !seen.insert(name.clone()) {
                self.push(
                    &location,
                    DiagnosticKind::DuplicatePassEnv { name: name.clone() },
                );
            }
            if workspace_env.contains_key(name) {
                self.push(
                    &location,
                    DiagnosticKind::ConflictingEnv {
                        name: name.clone(),
                        first: "[env]".to_owned(),
                        second: "workspace.pass_env".to_owned(),
                    },
                );
            }
        }
        seen
    }

    /// Validates rules on their own; returns the names of usable rules.
    fn rules(&mut self, rules: &BTreeMap<String, RawRule>) -> BTreeSet<String> {
        let mut usable = BTreeSet::new();
        for (name, rule) in rules {
            let location = format!("rules.{name}");
            let mut ok = true;
            if !is_valid_name(name) {
                self.push(
                    &location,
                    DiagnosticKind::InvalidName { name: name.clone() },
                );
            }
            if rule.command.is_empty() {
                self.push(format!("{location}.command"), DiagnosticKind::EmptyCommand);
                ok = false;
            } else if let Err(error) = desugar::expand(&rule.command, &[], &[]) {
                self.push(
                    format!("{location}.command"),
                    DiagnosticKind::Template(error),
                );
                ok = false;
            }
            self.env_table(&format!("{location}.env"), &rule.env);
            if ok {
                usable.insert(name.clone());
            }
        }
        usable
    }

    fn alias(
        &mut self,
        location: &str,
        name: &str,
        members: &[String],
        target: &RawTarget,
    ) -> Target {
        for field in target.action_fields_present() {
            self.push(location, DiagnosticKind::AliasWithActionField { field });
        }
        Target::Alias(Alias {
            name: name.to_owned(),
            members: members.to_vec(),
        })
    }

    fn path_list(&mut self, location: &str, raw: Option<&Vec<String>>) -> Vec<WorkspacePath> {
        raw.into_iter()
            .flatten()
            .enumerate()
            .filter_map(|(i, raw)| self.parse_path(&format!("{location}[{i}]"), raw))
            .collect()
    }

    fn action(
        &mut self,
        location: &str,
        name: &str,
        target: &RawTarget,
        rules: &BTreeMap<String, RawRule>,
        valid_rules: &BTreeSet<String>,
        env_sources: &EnvSources<'_>,
    ) -> Target {
        let inputs = self.path_list(&format!("{location}.inputs"), target.inputs.as_ref());
        let implicit_inputs = self.path_list(
            &format!("{location}.implicit_inputs"),
            target.implicit_inputs.as_ref(),
        );
        let outputs = self.path_list(&format!("{location}.outputs"), target.outputs.as_ref());
        if target.outputs.is_none() {
            self.push(location, DiagnosticKind::MissingOutputs);
        }

        // Duplicate declarations: across both input lists, and within outputs.
        let mut seen = BTreeSet::new();
        for (field, list) in [("inputs", &inputs), ("implicit_inputs", &implicit_inputs)] {
            for path in list {
                if !seen.insert(path.clone()) {
                    self.push(
                        format!("{location}.{field}"),
                        DiagnosticKind::DuplicatePath { path: path.clone() },
                    );
                }
            }
        }
        let mut seen_outputs = BTreeSet::new();
        for path in &outputs {
            if !seen_outputs.insert(path.clone()) {
                self.push(
                    format!("{location}.outputs"),
                    DiagnosticKind::DuplicatePath { path: path.clone() },
                );
            }
            if seen.contains(path) {
                self.push(
                    format!("{location}.outputs"),
                    DiagnosticKind::InputIsOutput { path: path.clone() },
                );
            }
        }

        let stamp = target.stamp.unwrap_or(false);
        if stamp && !outputs.is_empty() {
            self.push(
                format!("{location}.stamp"),
                DiagnosticKind::StampWithOutputs,
            );
        }

        // Command: either literal, or expanded from a rule.
        let mut env = BTreeMap::new();
        let argv = match (&target.command, &target.rule) {
            (Some(command), None) => command.clone(),
            (None, Some(rule_name)) => match rules.get(rule_name) {
                None => {
                    self.push(
                        format!("{location}.rule"),
                        DiagnosticKind::UnknownRule {
                            name: rule_name.clone(),
                        },
                    );
                    Vec::new()
                }
                Some(rule) => {
                    for (key, value) in &rule.env {
                        env.insert(
                            key.clone(),
                            (value.clone(), format!("rules.{rule_name}.env")),
                        );
                    }
                    if valid_rules.contains(rule_name) {
                        match desugar::expand(&rule.command, &inputs, &outputs) {
                            Ok(argv) => argv,
                            Err(error) => {
                                self.push(
                                    format!("{location}.rule"),
                                    DiagnosticKind::Template(error),
                                );
                                Vec::new()
                            }
                        }
                    } else {
                        Vec::new()
                    }
                }
            },
            _ => {
                self.push(location, DiagnosticKind::CommandOrRule);
                Vec::new()
            }
        };
        let command_known = matches!((&target.command, &target.rule), (Some(_), None))
            || target
                .rule
                .as_ref()
                .is_some_and(|r| valid_rules.contains(r) && target.command.is_none());
        if command_known {
            self.argv(location, &argv, &inputs, &implicit_inputs);
        }

        // Environment: rule env and target env must not overlap each other,
        // the workspace env, or pass_env.
        if let Some(target_env) = &target.env {
            self.env_table(&format!("{location}.env"), target_env);
            for (key, value) in target_env {
                if let Some((_, source)) = env.get(key) {
                    self.push(
                        format!("{location}.env.{key}"),
                        DiagnosticKind::ConflictingEnv {
                            name: key.clone(),
                            first: source.clone(),
                            second: format!("{location}.env"),
                        },
                    );
                    continue;
                }
                env.insert(key.clone(), (value.clone(), format!("{location}.env")));
            }
        }
        for (key, (_, source)) in &env {
            let other = if env_sources.workspace_env.contains_key(key) {
                Some("[env]")
            } else if env_sources.pass_env.contains(key) {
                Some("workspace.pass_env")
            } else {
                None
            };
            if let Some(other) = other {
                self.push(
                    location,
                    DiagnosticKind::ConflictingEnv {
                        name: key.clone(),
                        first: other.to_owned(),
                        second: source.clone(),
                    },
                );
            }
        }

        Target::Action(Action {
            id: ActionId::new(name),
            rule: target.rule.clone(),
            argv,
            inputs,
            implicit_inputs,
            outputs,
            stamp,
            after: target.after.clone().unwrap_or_default(),
            env: env.into_iter().map(|(k, (v, _))| (k, v)).collect(),
        })
    }

    fn argv(
        &mut self,
        location: &str,
        argv: &[String],
        inputs: &[WorkspacePath],
        implicit_inputs: &[WorkspacePath],
    ) {
        let command_location = format!("{location}.command");
        let Some(program) = argv.first() else {
            self.push(&command_location, DiagnosticKind::EmptyCommand);
            return;
        };
        if program.is_empty() {
            self.push(&command_location, DiagnosticKind::EmptyProgram);
        }
        for (index, arg) in argv.iter().enumerate() {
            if arg.contains('\0') {
                self.push(&command_location, DiagnosticKind::NulInArgument { index });
            }
        }
        // A relative program containing `/` is a workspace file and must be
        // declared so that changes to it are tracked.
        if program.contains('/') && !program.starts_with('/') {
            match WorkspacePath::parse(program) {
                Ok(path) => {
                    if !inputs.contains(&path) && !implicit_inputs.contains(&path) {
                        self.push(
                            &command_location,
                            DiagnosticKind::UndeclaredWorkspaceProgram { path },
                        );
                    }
                }
                Err(error) => self.push(
                    &command_location,
                    DiagnosticKind::InvalidProgramPath {
                        program: program.clone(),
                        error,
                    },
                ),
            }
        }
    }

    /// `after`, alias members and `workspace.default` must name targets.
    fn target_references(&mut self, raw: &RawManifest, targets: &BTreeMap<String, Target>) {
        for (i, name) in raw.workspace.default.iter().enumerate() {
            if !targets.contains_key(name) {
                self.push(
                    format!("workspace.default[{i}]"),
                    DiagnosticKind::UnknownTarget { name: name.clone() },
                );
            }
        }
        for (target_name, target) in targets {
            let (field, names) = match target {
                Target::Alias(alias) => ("alias", &alias.members),
                Target::Action(action) => ("after", &action.after),
            };
            for (i, name) in names.iter().enumerate() {
                if !targets.contains_key(name) {
                    self.push(
                        format!("targets.{target_name}.{field}[{i}]"),
                        DiagnosticKind::UnknownTarget { name: name.clone() },
                    );
                }
            }
        }
    }

    fn alias_cycles(&mut self, targets: &BTreeMap<String, Target>) {
        #[derive(Clone, Copy, PartialEq)]
        enum Mark {
            Visiting,
            Done,
        }
        let mut marks: BTreeMap<&str, Mark> = BTreeMap::new();
        let aliases: Vec<&Alias> = targets
            .values()
            .filter_map(|t| match t {
                Target::Alias(a) => Some(a),
                Target::Action(_) => None,
            })
            .collect();
        for start in &aliases {
            if marks.contains_key(start.name.as_str()) {
                continue;
            }
            // Iterative DFS over alias -> alias-member edges.
            let mut stack: Vec<(&Alias, usize)> = vec![(start, 0)];
            marks.insert(&start.name, Mark::Visiting);
            while let Some((alias, next)) = stack.last_mut() {
                let alias: &Alias = alias;
                if *next == alias.members.len() {
                    marks.insert(&alias.name, Mark::Done);
                    stack.pop();
                    continue;
                }
                let member = alias.members[*next].as_str();
                *next += 1;
                let Some(Target::Alias(member_alias)) = targets.get(member) else {
                    continue;
                };
                match marks.get(member) {
                    None => {
                        marks.insert(&member_alias.name, Mark::Visiting);
                        stack.push((member_alias, 0));
                    }
                    Some(Mark::Visiting) => {
                        let start_at = stack
                            .iter()
                            .position(|(a, _)| a.name == member)
                            .expect("visiting alias is on the stack");
                        let mut path: Vec<String> = stack[start_at..]
                            .iter()
                            .map(|(a, _)| a.name.clone())
                            .collect();
                        path.push(member.to_owned());
                        self.push(
                            format!("targets.{}", path[0]),
                            DiagnosticKind::AliasCycle { path },
                        );
                    }
                    Some(Mark::Done) => {}
                }
            }
        }
    }

    /// O1–O3. Returns the output → producer index.
    fn outputs(
        &mut self,
        targets: &BTreeMap<String, Target>,
        roots: &[WorkspacePath],
    ) -> BTreeMap<WorkspacePath, ActionId> {
        let mut producers: BTreeMap<WorkspacePath, ActionId> = BTreeMap::new();
        for target in targets.values() {
            let Target::Action(action) = target else {
                continue;
            };
            let location = format!("targets.{}.outputs", action.id);
            for path in &action.outputs {
                match roots.iter().find(|root| path.starts_with(root)) {
                    None => self.push(
                        &location,
                        DiagnosticKind::OutputOutsideRoots { path: path.clone() },
                    ),
                    Some(root) if root == path => self.push(
                        &location,
                        DiagnosticKind::OutputIsOutputRoot { path: path.clone() },
                    ),
                    Some(_) => {}
                }
                match producers.get(path) {
                    Some(other) if other != &action.id => self.push(
                        &location,
                        DiagnosticKind::ConflictingOutput {
                            path: path.clone(),
                            other: other.to_string(),
                        },
                    ),
                    Some(_) => {}
                    None => {
                        producers.insert(path.clone(), action.id.clone());
                    }
                }
            }
        }
        // O2: no output beneath another output, within or across actions.
        for target in targets.values() {
            let Target::Action(action) = target else {
                continue;
            };
            for path in &action.outputs {
                for ancestor in path.ancestors() {
                    if let Some(other) = producers.get(&ancestor) {
                        self.push(
                            format!("targets.{}.outputs", action.id),
                            DiagnosticKind::NestedOutput {
                                path: path.clone(),
                                ancestor,
                                other: other.to_string(),
                            },
                        );
                    }
                }
            }
        }
        producers
    }

    /// AL2: an input at or under an output root must be produced by a target.
    fn generated_inputs(
        &mut self,
        targets: &BTreeMap<String, Target>,
        roots: &[WorkspacePath],
        producers: &BTreeMap<WorkspacePath, ActionId>,
    ) {
        for target in targets.values() {
            let Target::Action(action) = target else {
                continue;
            };
            for (_, path) in action.declared_inputs() {
                let Some(root) = roots.iter().find(|root| path.starts_with(root)) else {
                    continue;
                };
                if !producers.contains_key(path) {
                    self.push(
                        format!("targets.{}", action.id),
                        DiagnosticKind::UnproducedGeneratedInput {
                            path: path.clone(),
                            root: root.clone(),
                        },
                    );
                }
            }
        }
    }
}

fn state_dir() -> WorkspacePath {
    WorkspacePath::parse(STATE_DIR_NAME).expect("state directory name is a valid path")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_rules() {
        for ok in ["a", "A1", "_x", "lib.core", "x-y", "0abc"] {
            assert!(is_valid_name(ok), "{ok}");
        }
        for bad in ["", "-x", ".x", "a b", "a/b", "é"] {
            assert!(!is_valid_name(bad), "{bad}");
        }
    }

    #[test]
    fn env_name_rules() {
        for ok in ["PATH", "_X", "a1"] {
            assert!(is_valid_env_name(ok), "{ok}");
        }
        for bad in ["", "1A", "A-B", "A=B"] {
            assert!(!is_valid_env_name(bad), "{bad}");
        }
    }
}
