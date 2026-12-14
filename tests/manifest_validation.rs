//! One or more failing manifests per validation rule (V1–V12, O1–O4,
//! AL1/AL2/AL5), plus manifests that must be accepted.

use std::path::{Path, PathBuf};

use buildloom::manifest::{self, DiagnosticKind, ManifestError};
use buildloom::path::PathError;
use buildloom::project::{LoadError, Project};

const HEADER: &str = "[workspace]\nmanifest_version = 1\noutput_roots = [\"build\"]\n";

fn with_header(body: &str) -> String {
    format!("{HEADER}{body}")
}

/// Diagnostics for a manifest that must fail validation (not parsing).
fn diagnostics(text: &str) -> Vec<(String, DiagnosticKind)> {
    match manifest::parse(text) {
        Err(ManifestError::Invalid(diags)) => {
            diags.into_iter().map(|d| (d.location, d.kind)).collect()
        }
        Err(ManifestError::Parse(message)) => {
            panic!("expected validation error, got parse error: {message}")
        }
        Ok(_) => panic!("manifest unexpectedly valid:\n{text}"),
    }
}

fn kinds(text: &str) -> Vec<DiagnosticKind> {
    diagnostics(text).into_iter().map(|(_, k)| k).collect()
}

fn parse_error(text: &str) -> String {
    match manifest::parse(text) {
        Err(ManifestError::Parse(message)) => message,
        other => panic!("expected parse error, got {other:?}"),
    }
}

fn wp(s: &str) -> buildloom::path::WorkspacePath {
    buildloom::path::WorkspacePath::parse(s).unwrap()
}

// ---------------------------------------------------------------- accepted

const EXAMPLE: &str = r#"
[workspace]
manifest_version = 1
output_roots = ["build"]
default = ["all"]
pass_env = ["PATH"]

[env]
LC_ALL = "C"

[rules.cc]
command = ["cc", "-c", "{inputs}", "-o", "{outputs}", "-DFMT={{x}}"]

[targets.genops_tool]
command = ["cc", "tools/genops.c", "-o", "build/tools/genops"]
inputs = ["tools/genops.c"]
outputs = ["build/tools/genops"]

[targets.gen_ops]
command = ["build/tools/genops", "schema/ops.def", "build/gen/ops.h"]
inputs = ["build/tools/genops", "schema/ops.def"]
outputs = ["build/gen/ops.h"]

[targets.core_ops_o]
rule = "cc"
inputs = ["libcore/src/ops.c"]
implicit_inputs = ["build/gen/ops.h"]
outputs = ["build/obj/core/ops.o"]

[targets.check_core]
command = ["sh", "-c", "awk '{print}' build/obj/core/ops.o > /dev/null"]
inputs = ["build/obj/core/ops.o"]
outputs = []
stamp = true

[targets.all]
alias = ["core_ops_o", "check_core"]
"#;

#[test]
fn example_manifest_is_valid_and_rules_expand() {
    let m = manifest::parse(EXAMPLE).unwrap();
    let core = m.actions().find(|a| a.id.as_str() == "core_ops_o").unwrap();
    assert_eq!(
        core.argv,
        [
            "cc",
            "-c",
            "libcore/src/ops.c",
            "-o",
            "build/obj/core/ops.o",
            "-DFMT={x}"
        ]
    );
    assert_eq!(core.rule.as_deref(), Some("cc"));
    // A literal command keeps its braces.
    let check = m.actions().find(|a| a.id.as_str() == "check_core").unwrap();
    assert!(check.argv[2].contains("{print}"));
    assert!(check.stamp && !check.is_always_run());
    assert_eq!(
        m.producer_of(&wp("build/gen/ops.h")).unwrap().as_str(),
        "gen_ops"
    );
    let all = m.resolve_targets(["all"]).unwrap();
    assert_eq!(all.len(), 2);
}

#[test]
fn relative_program_matches_after_normalization() {
    let text = with_header(
        r#"
        [targets.t]
        command = ["./tools//gen.sh"]
        inputs = ["tools/gen.sh"]
        outputs = []
    "#,
    );
    manifest::parse(&text).unwrap();
}

#[test]
fn absolute_and_bare_programs_are_allowed() {
    let text = with_header(
        r#"
        [targets.a]
        command = ["/usr/bin/cc", "x.c"]
        inputs = ["x.c"]
        outputs = ["build/a"]
        [targets.b]
        command = ["cc"]
        outputs = ["build/b"]
    "#,
    );
    manifest::parse(&text).unwrap();
}

#[test]
fn all_problems_are_reported_together() {
    let text = with_header(
        r#"
        [targets.a]
        command = ["x"]
        inputs = ["/abs", "../up"]
        outputs = ["elsewhere/a"]
        stamp = true
        after = ["missing"]
    "#,
    );
    let found = kinds(&text);
    assert!(found.len() >= 5, "{found:#?}");
}

// ---------------------------------------------------------------- V1

#[test]
fn v1_unknown_keys_are_parse_errors() {
    let message = parse_error(&with_header(
        "[targets.a]\ncommand = [\"x\"]\noutputs = []\ncommnd = []\n",
    ));
    assert!(message.contains("commnd"), "{message}");
    let message = parse_error(&format!("{HEADER}[mystery]\nx = 1\n"));
    assert!(message.contains("mystery"), "{message}");
}

#[test]
fn v1_unsupported_version() {
    let text = "[workspace]\nmanifest_version = 2\noutput_roots = [\"build\"]\n";
    assert_eq!(
        kinds(text),
        [DiagnosticKind::UnsupportedVersion { found: 2 }]
    );
}

#[test]
fn v1_external_inputs_have_a_dedicated_error() {
    let text = with_header(
        "[targets.a]\ncommand = [\"x\"]\noutputs = []\nexternal_inputs = [\"/usr/lib/gcc/cc1\"]\n",
    );
    let diags = diagnostics(&text);
    assert_eq!(diags.len(), 1);
    assert_eq!(diags[0].0, "targets.a.external_inputs");
    assert_eq!(diags[0].1, DiagnosticKind::ExternalInputsUnsupported);
}

// ---------------------------------------------------------------- V2

#[test]
fn v2_invalid_target_and_rule_names() {
    let text = with_header(
        r#"
        [rules."bad rule"]
        command = ["x"]
        [targets."-bad"]
        command = ["x"]
        outputs = []
    "#,
    );
    let found = kinds(&text);
    assert!(found.contains(&DiagnosticKind::InvalidName {
        name: "-bad".into()
    }));
    assert!(found.contains(&DiagnosticKind::InvalidName {
        name: "bad rule".into()
    }));
}

#[test]
fn v2_unknown_alias_member_and_default() {
    let text = "[workspace]\nmanifest_version = 1\noutput_roots = [\"build\"]\ndefault = [\"nope\"]\n\
                [targets.all]\nalias = [\"ghost\"]\n";
    let diags = diagnostics(text);
    assert!(diags.contains(&(
        "workspace.default[0]".into(),
        DiagnosticKind::UnknownTarget {
            name: "nope".into()
        }
    )));
    assert!(diags.contains(&(
        "targets.all.alias[0]".into(),
        DiagnosticKind::UnknownTarget {
            name: "ghost".into()
        }
    )));
}

#[test]
fn v2_alias_cycle() {
    let text = with_header(
        r#"
        [targets.a]
        alias = ["b"]
        [targets.b]
        alias = ["c"]
        [targets.c]
        alias = ["a"]
    "#,
    );
    let found = kinds(&text);
    assert_eq!(
        found,
        [DiagnosticKind::AliasCycle {
            path: vec!["a".into(), "b".into(), "c".into(), "a".into()]
        }]
    );
}

#[test]
fn v2_alias_cannot_have_action_fields() {
    let text = with_header("[targets.a]\nalias = []\ncommand = [\"x\"]\noutputs = []\n");
    let found = kinds(&text);
    assert!(found.contains(&DiagnosticKind::AliasWithActionField { field: "command" }));
    assert!(found.contains(&DiagnosticKind::AliasWithActionField { field: "outputs" }));
}

// ---------------------------------------------------------------- V3

#[test]
fn v3_command_and_rule_are_exclusive_and_required() {
    let both = with_header(
        "[rules.r]\ncommand = [\"x\"]\n[targets.a]\ncommand = [\"x\"]\nrule = \"r\"\noutputs = []\n",
    );
    assert_eq!(kinds(&both), [DiagnosticKind::CommandOrRule]);
    let neither = with_header("[targets.a]\noutputs = []\n");
    assert_eq!(kinds(&neither), [DiagnosticKind::CommandOrRule]);
}

#[test]
fn v3_unknown_rule() {
    let text = with_header("[targets.a]\nrule = \"nope\"\noutputs = []\n");
    assert_eq!(
        kinds(&text),
        [DiagnosticKind::UnknownRule {
            name: "nope".into()
        }]
    );
}

#[test]
fn v3_empty_command_program_and_nul() {
    assert_eq!(
        kinds(&with_header("[targets.a]\ncommand = []\noutputs = []\n")),
        [DiagnosticKind::EmptyCommand]
    );
    assert_eq!(
        kinds(&with_header(
            "[targets.a]\ncommand = [\"\"]\noutputs = []\n"
        )),
        [DiagnosticKind::EmptyProgram]
    );
    assert_eq!(
        kinds(&with_header(
            "[targets.a]\ncommand = [\"x\", \"a\\u0000b\"]\noutputs = []\n"
        )),
        [DiagnosticKind::NulInArgument { index: 1 }]
    );
    assert_eq!(
        kinds(&with_header("[rules.r]\ncommand = []\n")),
        [DiagnosticKind::EmptyCommand]
    );
}

#[test]
fn v3_outputs_are_required_for_actions() {
    let text = with_header("[targets.a]\ncommand = [\"x\"]\n");
    assert_eq!(kinds(&text), [DiagnosticKind::MissingOutputs]);
}

#[test]
fn v3_rule_template_errors_are_reported_at_the_rule() {
    let text = with_header("[rules.r]\ncommand = [\"cc\", \"-o{outputs}\"]\n");
    let diags = diagnostics(&text);
    assert_eq!(diags.len(), 1);
    assert_eq!(diags[0].0, "rules.r.command");
    assert!(matches!(diags[0].1, DiagnosticKind::Template(_)));
}

// ---------------------------------------------------------------- V4

#[test]
fn v4_invalid_paths() {
    let text = with_header(
        r#"
        [targets.a]
        command = ["x"]
        inputs = ["/etc/passwd", "a/../b", "dir/", "a\\b", ""]
        outputs = []
    "#,
    );
    let errors: Vec<PathError> = kinds(&text)
        .into_iter()
        .map(|k| match k {
            DiagnosticKind::InvalidPath { error, .. } => error,
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    assert_eq!(
        errors,
        [
            PathError::Absolute,
            PathError::ParentSegment,
            PathError::TrailingSlash,
            PathError::Backslash,
            PathError::Empty
        ]
    );
}

#[test]
fn v4_duplicates_within_and_across_input_lists() {
    let text = with_header(
        r#"
        [targets.a]
        command = ["x"]
        inputs = ["a.c", "./a.c"]
        implicit_inputs = ["b.h", "a.c"]
        outputs = ["build/o", "build/./o"]
    "#,
    );
    let found = kinds(&text);
    let dup = |p: &str| DiagnosticKind::DuplicatePath { path: wp(p) };
    assert_eq!(found.iter().filter(|k| **k == dup("a.c")).count(), 2);
    assert!(found.contains(&dup("build/o")));
}

// ---------------------------------------------------------------- V5 (output roots)

#[test]
fn v5_output_root_rules() {
    let text = "[workspace]\nmanifest_version = 1\n\
                output_roots = [\"build\", \"build/sub\", \"build\", \".buildloom\", \"buildloom.toml\", \".\", \"out\"]\n";
    let found = kinds(text);
    assert!(found.contains(&DiagnosticKind::OverlappingOutputRoots {
        first: wp("build"),
        second: wp("build/sub")
    }));
    assert!(found.contains(&DiagnosticKind::OverlappingOutputRoots {
        first: wp("build"),
        second: wp("build")
    }));
    assert!(found.contains(&DiagnosticKind::InStateDirectory {
        path: wp(".buildloom")
    }));
    assert!(found.contains(&DiagnosticKind::OutputRootIsManifest {
        path: wp("buildloom.toml")
    }));
    assert!(found.contains(&DiagnosticKind::InvalidPath {
        raw: ".".into(),
        error: PathError::Empty
    }));
    assert_eq!(found.len(), 5, "{found:#?}");
}

// ---------------------------------------------------------------- O1–O4

#[test]
fn o1_conflicting_outputs() {
    let text = with_header(
        r#"
        [targets.a]
        command = ["x"]
        outputs = ["build/same"]
        [targets.b]
        command = ["y"]
        outputs = ["build/same"]
    "#,
    );
    assert_eq!(
        kinds(&text),
        [DiagnosticKind::ConflictingOutput {
            path: wp("build/same"),
            other: "a".into()
        }]
    );
}

#[test]
fn o2_nested_outputs_across_and_within_targets() {
    let across = with_header(
        r#"
        [targets.a]
        command = ["x"]
        outputs = ["build/lib"]
        [targets.b]
        command = ["y"]
        outputs = ["build/lib/x.o"]
    "#,
    );
    assert_eq!(
        kinds(&across),
        [DiagnosticKind::NestedOutput {
            path: wp("build/lib/x.o"),
            ancestor: wp("build/lib"),
            other: "a".into()
        }]
    );
    let within =
        with_header("[targets.a]\ncommand = [\"x\"]\noutputs = [\"build/d/f\", \"build/d\"]\n");
    assert_eq!(kinds(&within).len(), 1);
}

#[test]
fn o3_outputs_must_be_strictly_under_a_root() {
    let text = with_header(
        r#"
        [targets.a]
        command = ["x"]
        outputs = ["src/gen.h", "build"]
    "#,
    );
    let found = kinds(&text);
    assert!(found.contains(&DiagnosticKind::OutputOutsideRoots {
        path: wp("src/gen.h")
    }));
    assert!(found.contains(&DiagnosticKind::OutputIsOutputRoot { path: wp("build") }));
}

#[test]
fn o4_and_fs9_nothing_may_be_declared_in_the_state_directory() {
    let text = with_header(
        r#"
        [targets.a]
        command = ["x"]
        inputs = [".buildloom/state.db"]
        implicit_inputs = ["./.buildloom"]
        outputs = [".buildloom/lock"]
    "#,
    );
    let found = kinds(&text);
    for p in [".buildloom/state.db", ".buildloom", ".buildloom/lock"] {
        assert!(
            found.contains(&DiagnosticKind::InStateDirectory { path: wp(p) }),
            "{p}: {found:#?}"
        );
    }
}

// ---------------------------------------------------------------- AL1, AL2

#[test]
fn al1_input_and_output_of_same_target() {
    let text = with_header(
        "[targets.a]\ncommand = [\"x\"]\ninputs = [\"build/x\"]\noutputs = [\"build/x\"]\n",
    );
    let found = kinds(&text);
    assert!(found.contains(&DiagnosticKind::InputIsOutput {
        path: wp("build/x")
    }));
}

#[test]
fn al2_and_fs16_unproduced_generated_input() {
    let text = with_header(
        r#"
        [targets.a]
        command = ["x"]
        inputs = ["build/stale.o", "build"]
        outputs = []
    "#,
    );
    let found = kinds(&text);
    assert!(found.contains(&DiagnosticKind::UnproducedGeneratedInput {
        path: wp("build/stale.o"),
        root: wp("build")
    }));
    assert!(found.contains(&DiagnosticKind::UnproducedGeneratedInput {
        path: wp("build"),
        root: wp("build")
    }));
}

// ---------------------------------------------------------------- V8

#[test]
fn v8_workspace_program_must_be_declared() {
    let text = with_header("[targets.a]\ncommand = [\"tools/gen.sh\"]\noutputs = []\n");
    assert_eq!(
        kinds(&text),
        [DiagnosticKind::UndeclaredWorkspaceProgram {
            path: wp("tools/gen.sh")
        }]
    );
    let text = with_header("[targets.a]\ncommand = [\"tools/../gen.sh\"]\noutputs = []\n");
    assert!(matches!(
        kinds(&text)[..],
        [DiagnosticKind::InvalidProgramPath {
            error: PathError::ParentSegment,
            ..
        }]
    ));
}

// ---------------------------------------------------------------- V9

#[test]
fn v9_after_must_name_targets() {
    let text = with_header("[targets.a]\ncommand = [\"x\"]\noutputs = []\nafter = [\"ghost\"]\n");
    let diags = diagnostics(&text);
    assert_eq!(
        diags,
        [(
            "targets.a.after[0]".into(),
            DiagnosticKind::UnknownTarget {
                name: "ghost".into()
            }
        )]
    );
}

// ---------------------------------------------------------------- V10

fn load(text: &str) -> Result<Project, LoadError> {
    Project::from_text(PathBuf::from("/ws"), Path::new("/ws/buildloom.toml"), text)
}

#[test]
fn v10_cycles_are_reported_with_exact_path() {
    let text = with_header(
        r#"
        [targets.calc]
        command = ["ld"]
        inputs = ["build/libcore.so"]
        outputs = ["build/calc"]
        [targets.libcore]
        command = ["ld"]
        inputs = ["build/obj.o"]
        outputs = ["build/libcore.so"]
        [targets.obj]
        command = ["cc"]
        outputs = ["build/obj.o"]
        after = ["group"]
        [targets.group]
        alias = ["calc"]
    "#,
    );
    match load(&text) {
        Err(LoadError::Invalid { diagnostics, .. }) => {
            assert_eq!(diagnostics.len(), 1);
            assert_eq!(
                diagnostics[0].kind,
                DiagnosticKind::Cycle(
                    "calc -[input build/libcore.so]-> libcore -[input build/obj.o]-> obj -[after]-> calc"
                        .into()
                )
            );
        }
        other => panic!("expected a cycle, got {other:?}"),
    }
}

// ---------------------------------------------------------------- V11

#[test]
fn v11_environment_rules() {
    let text = r#"
        [workspace]
        manifest_version = 1
        output_roots = ["build"]
        pass_env = ["PATH", "PATH", "LANG", "1BAD"]

        [env]
        LANG = "C"
        "BAD-NAME" = "x"
        NULVAL = "a\u0000b"

        [rules.r]
        command = ["x"]
        env = { CFLAGS = "-O2" }

        [targets.a]
        rule = "r"
        outputs = []
        env = { CFLAGS = "-O0", PATH = "/bin" }
    "#;
    let found = kinds(text);
    assert!(found.contains(&DiagnosticKind::DuplicatePassEnv {
        name: "PATH".into()
    }));
    assert!(found.contains(&DiagnosticKind::InvalidEnvName {
        name: "1BAD".into()
    }));
    assert!(found.contains(&DiagnosticKind::InvalidEnvName {
        name: "BAD-NAME".into()
    }));
    assert!(found.contains(&DiagnosticKind::NulInEnvValue {
        name: "NULVAL".into()
    }));
    assert!(found.iter().any(|k| matches!(k,
        DiagnosticKind::ConflictingEnv { name, .. } if name == "LANG")));
    assert!(found.iter().any(|k| matches!(k,
        DiagnosticKind::ConflictingEnv { name, first, .. } if name == "CFLAGS" && first == "rules.r.env")));
    assert!(found.iter().any(|k| matches!(k,
        DiagnosticKind::ConflictingEnv { name, first, .. } if name == "PATH" && first == "workspace.pass_env")));
}

#[test]
fn rule_env_is_merged_into_the_action() {
    let text = with_header(
        "[rules.r]\ncommand = [\"x\"]\nenv = { A = \"1\" }\n[targets.t]\nrule = \"r\"\noutputs = []\nenv = { B = \"2\" }\n",
    );
    let m = manifest::parse(&text).unwrap();
    let t = m.actions().next().unwrap();
    assert_eq!(t.env.get("A").map(String::as_str), Some("1"));
    assert_eq!(t.env.get("B").map(String::as_str), Some("2"));
}

// ---------------------------------------------------------------- V12

#[test]
fn v12_and_ol1_stamp_requires_no_outputs() {
    let text =
        with_header("[targets.a]\ncommand = [\"x\"]\noutputs = [\"build/x\"]\nstamp = true\n");
    assert_eq!(kinds(&text), [DiagnosticKind::StampWithOutputs]);
}

#[test]
fn output_less_actions_always_run_unless_stamped() {
    let text = with_header(
        "[targets.a]\ncommand = [\"x\"]\noutputs = []\n[targets.b]\ncommand = [\"x\"]\noutputs = []\nstamp = true\n",
    );
    let m = manifest::parse(&text).unwrap();
    let a = m.actions().find(|a| a.id.as_str() == "a").unwrap();
    let b = m.actions().find(|a| a.id.as_str() == "b").unwrap();
    assert!(a.is_always_run());
    assert!(!b.is_always_run());
}
