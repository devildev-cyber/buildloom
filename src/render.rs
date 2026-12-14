//! Human-readable and DOT renderings of manifest definitions.

use std::fmt::Write;

use crate::graph::NodeIx;
use crate::manifest::{Action, InputRole, Target};
use crate::project::Project;

/// Quotes an argument for display the way a POSIX shell would need it.
pub fn shell_quote(arg: &str) -> String {
    let safe = !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./=:,+@%".contains(c));
    if safe {
        arg.to_owned()
    } else {
        format!("'{}'", arg.replace('\'', r"'\''"))
    }
}

pub fn command_line(argv: &[String]) -> String {
    argv.iter()
        .map(|a| shell_quote(a))
        .collect::<Vec<_>>()
        .join(" ")
}

/// One block per action in `nodes` (topological order), listing its
/// dependencies.
pub fn graph_text(project: &Project, nodes: &[NodeIx]) -> String {
    let graph = project.graph();
    let mut out = String::new();
    for &node in nodes {
        writeln!(out, "{}", graph.id(node)).unwrap();
        for dep in graph.dependencies(node) {
            let mut labels: Vec<String> = dep
                .data_paths
                .iter()
                .map(|p| format!("input {p}"))
                .collect();
            if dep.order {
                labels.push("after".to_owned());
            }
            writeln!(out, "  <- {}  ({})", graph.id(dep.node), labels.join(", ")).unwrap();
        }
    }
    out
}

fn dot_id(name: &str) -> String {
    format!("\"{}\"", name.replace('\\', "\\\\").replace('"', "\\\""))
}

/// A Graphviz digraph with edges from producer to consumer. Order-only
/// edges are dashed.
pub fn graph_dot(project: &Project, nodes: &[NodeIx]) -> String {
    let graph = project.graph();
    let mut out = String::from("digraph buildloom {\n  rankdir=LR;\n  node [shape=box];\n");
    for &node in nodes {
        writeln!(out, "  {};", dot_id(graph.id(node).as_str())).unwrap();
    }
    for &node in nodes {
        for dep in graph.dependencies(node) {
            let from = dot_id(graph.id(dep.node).as_str());
            let to = dot_id(graph.id(node).as_str());
            if dep.is_data() {
                let label: Vec<&str> = dep.data_paths.iter().map(|p| p.as_str()).collect();
                writeln!(
                    out,
                    "  {from} -> {to} [label={}];",
                    dot_id(&label.join("\\n"))
                )
                .unwrap();
            }
            if dep.order {
                writeln!(out, "  {from} -> {to} [style=dashed, label=\"after\"];").unwrap();
            }
        }
    }
    out.push_str("}\n");
    out
}

/// A one-line-per-target overview.
pub fn target_list(project: &Project) -> String {
    let manifest = project.manifest();
    let width = manifest.targets.keys().map(String::len).max().unwrap_or(0);
    let mut out = String::new();
    for (name, target) in &manifest.targets {
        let summary = match target {
            Target::Alias(alias) => format!("alias of {}", alias.members.join(", ")),
            Target::Action(action) => {
                let outputs = match action.outputs.len() {
                    0 if action.stamp => "no outputs, stamped".to_owned(),
                    0 => "no outputs, always runs".to_owned(),
                    1 => "1 output".to_owned(),
                    n => format!("{n} outputs"),
                };
                match &action.rule {
                    Some(rule) => format!("action (rule {rule}), {outputs}"),
                    None => format!("action, {outputs}"),
                }
            }
        };
        writeln!(out, "{name:<width$}  {summary}").unwrap();
    }
    out
}

/// Full definition of one target, with its edges.
pub fn inspect_target(project: &Project, name: &str) -> Option<String> {
    let manifest = project.manifest();
    let mut out = String::new();
    match manifest.targets.get(name)? {
        Target::Alias(alias) => {
            writeln!(out, "target   {name}").unwrap();
            writeln!(out, "kind     alias").unwrap();
            writeln!(out, "members  {}", alias.members.join(", ")).unwrap();
            let actions = manifest
                .resolve_targets([name])
                .expect("alias members are validated");
            let actions: Vec<String> = actions.iter().map(|a| a.to_string()).collect();
            writeln!(out, "actions  {}", actions.join(", ")).unwrap();
        }
        Target::Action(action) => inspect_action(project, action, &mut out),
    }
    Some(out)
}

fn inspect_action(project: &Project, action: &Action, out: &mut String) {
    let manifest = project.manifest();
    let graph = project.graph();
    writeln!(out, "target   {}", action.id).unwrap();
    match &action.rule {
        Some(rule) => writeln!(out, "kind     action (rule {rule})").unwrap(),
        None => writeln!(out, "kind     action").unwrap(),
    }
    writeln!(out, "command  {}", command_line(&action.argv)).unwrap();

    writeln!(out, "inputs").unwrap();
    if action.inputs.is_empty() && action.implicit_inputs.is_empty() {
        writeln!(out, "  (none)").unwrap();
    }
    for (role, path) in action.declared_inputs() {
        let mut notes = vec![match manifest.producer_of(path) {
            Some(producer) => format!("generated by {producer}"),
            None => "source".to_owned(),
        }];
        if role == InputRole::Implicit {
            notes.push("implicit".to_owned());
        }
        writeln!(out, "  {path}  ({})", notes.join(", ")).unwrap();
    }

    writeln!(out, "outputs").unwrap();
    if action.outputs.is_empty() {
        let mode = if action.stamp {
            "none; stamped: skipped while its inputs and definition are unchanged"
        } else {
            "none; runs on every build"
        };
        writeln!(out, "  ({mode})").unwrap();
    }
    for path in &action.outputs {
        writeln!(out, "  {path}").unwrap();
    }

    if !action.after.is_empty() {
        writeln!(out, "after    {}  (order only)", action.after.join(", ")).unwrap();
    }

    let mut env: Vec<String> = Vec::new();
    for (key, value) in &manifest.env {
        env.push(format!("{key}={}  (workspace)", shell_quote(value)));
    }
    for key in &manifest.pass_env {
        env.push(format!("{key}  (passed through)"));
    }
    for (key, value) in &action.env {
        env.push(format!("{key}={}  (target)", shell_quote(value)));
    }
    writeln!(out, "env").unwrap();
    if env.is_empty() {
        writeln!(out, "  (empty)").unwrap();
    }
    for line in env {
        writeln!(out, "  {line}").unwrap();
    }

    let node = graph.node(&action.id).expect("actions are graph nodes");
    let dependents = graph.dependents(node);
    writeln!(out, "dependents").unwrap();
    if dependents.is_empty() {
        writeln!(out, "  (none)").unwrap();
    }
    for &dependent in dependents {
        let dep = graph
            .dependencies(dependent)
            .iter()
            .find(|d| d.node == node)
            .expect("dependency edges are symmetric");
        let mut labels: Vec<String> = dep
            .data_paths
            .iter()
            .map(|p| format!("input {p}"))
            .collect();
        if dep.order {
            labels.push("after".to_owned());
        }
        writeln!(out, "  {}  ({})", graph.id(dependent), labels.join(", ")).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_only_when_needed() {
        assert_eq!(shell_quote("-O2"), "-O2");
        assert_eq!(shell_quote("build/a.o"), "build/a.o");
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
        assert_eq!(shell_quote("$ORIGIN"), "'$ORIGIN'");
    }
}
