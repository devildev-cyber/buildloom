//! Incremental builds: records, rebuild decisions, early cutoff, the commit
//! protocol and `explain`. The database is checked through an independent
//! SQLite reader. Case IDs refer to docs/TESTING.md.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant, SystemTime};

use rusqlite::{Connection, OpenFlags, OptionalExtension};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_buildloom");

struct Workspace {
    dir: TempDir,
    /// Outside the workspace: tools, barriers and markers.
    outside: TempDir,
}

impl Workspace {
    fn new(targets: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let targets = targets.replace("@OUT@", outside.path().to_str().unwrap());
        let manifest = format!(
            "[workspace]\nmanifest_version = 1\noutput_roots = [\"build\"]\npass_env = [\"PATH\"]\n\n{targets}"
        );
        fs::write(dir.path().join("buildloom.toml"), manifest).unwrap();
        Self { dir, outside }
    }

    fn join(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    fn out(&self, rel: &str) -> PathBuf {
        self.outside.path().join(rel)
    }

    fn write(&self, rel: &str, contents: &str) {
        let path = self.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn read(&self, rel: &str) -> String {
        fs::read_to_string(self.join(rel)).unwrap()
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(BIN);
        command.arg("-C").arg(self.dir.path()).args(args);
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn build(&self, args: &[&str]) -> Output {
        let mut all = vec!["build"];
        all.extend_from_slice(args);
        self.run(&all)
    }

    /// Builds and expects success.
    fn built(&self, args: &[&str]) -> String {
        let output = self.build(args);
        assert_exit(&output, 0);
        stdout(&output)
    }

    fn explain(&self, args: &[&str]) -> String {
        let mut all = vec!["explain"];
        all.extend_from_slice(args);
        let output = self.run(&all);
        assert_exit(&output, 0);
        stdout(&output)
    }

    fn spawn_build(&self, args: &[&str]) -> Child {
        let mut all = vec!["build"];
        all.extend_from_slice(args);
        self.command(&all)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    // ---------------------------------------------- independent reader

    fn db(&self) -> Connection {
        Connection::open_with_flags(
            self.join(".buildloom/state.db"),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap()
    }

    fn has_record(&self, action: &str) -> bool {
        self.db()
            .query_row(
                "SELECT count(*) FROM records WHERE action_id = ?1",
                [action],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
            == 1
    }

    fn finished_at(&self, action: &str) -> Option<i64> {
        self.db()
            .query_row(
                "SELECT finished_at FROM records WHERE action_id = ?1",
                [action],
                |row| row.get(0),
            )
            .optional()
            .unwrap()
    }

    fn outcome(&self, action: &str) -> Option<String> {
        self.db()
            .query_row(
                "SELECT outcome FROM last_build WHERE action_id = ?1",
                [action],
                |row| row.get(0),
            )
            .optional()
            .unwrap()
    }

    /// (role, path, executable) rows of an action's record.
    fn record_files(&self, action: &str) -> Vec<(String, String, bool)> {
        let db = self.db();
        let mut stmt = db
            .prepare(
                "SELECT role, path, executable FROM record_files WHERE action_id = ?1 ORDER BY role, path",
            )
            .unwrap();
        stmt.query_map([action], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    fn sql(&self, statement: &str) {
        let db = Connection::open(self.join(".buildloom/state.db")).unwrap();
        db.execute_batch(statement).unwrap();
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn assert_exit(output: &Output, code: i32) {
    assert_eq!(
        output.status.code(),
        Some(code),
        "stdout:\n{}\nstderr:\n{}",
        stdout(output),
        stderr(output)
    );
}

/// The action ran (and succeeded) in a build with this output.
fn ran(out: &str, action: &str) -> bool {
    out.lines()
        .any(|line| line.ends_with("s)") && line.contains(&format!("] ok        {action} (")))
}

fn wait_for(path: &Path) {
    let start = Instant::now();
    while !path.exists() {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "{} never appeared",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

/// A generator that drops comment lines, and its consumer.
const CUTOFF: &str = r#"
[targets.gen]
command = ["sh", "-c", "grep -v '^#' src/spec.txt > build/gen.h"]
inputs = ["src/spec.txt"]
outputs = ["build/gen.h"]

[targets.use]
command = ["sh", "-c", "cat src/main.txt build/gen.h > build/use.txt"]
inputs = ["src/main.txt", "build/gen.h"]
outputs = ["build/use.txt"]
"#;

fn cutoff() -> Workspace {
    let ws = Workspace::new(CUTOFF);
    ws.write("src/spec.txt", "# version 1\nint x;\n");
    ws.write("src/main.txt", "main\n");
    let out = ws.built(&[]);
    assert!(ran(&out, "gen") && ran(&out, "use"), "{out}");
    ws
}

// ------------------------------------------------------------ basics

#[test]
fn is1_noop_rebuild_runs_nothing() {
    let ws = cutoff();
    let out = ws.built(&[]);
    assert!(
        out.contains("build succeeded: 0 actions run, 2 up to date"),
        "{out}"
    );
    assert_eq!(ws.outcome("use").as_deref(), Some("up_to_date"));
    let out = ws.built(&["-v"]);
    assert!(out.contains("up to date gen"), "{out}");
}

#[test]
fn is7_records_hold_inputs_outputs_and_the_external_tool() {
    let ws = cutoff();
    assert!(ws.has_record("gen") && ws.has_record("use"));
    let files = ws.record_files("use");
    assert!(files.contains(&("explicit".into(), "build/gen.h".into(), false)));
    assert!(files.contains(&("explicit".into(), "src/main.txt".into(), false)));
    assert!(files.contains(&("output".into(), "build/use.txt".into(), false)));
    // `sh` is found through PATH outside the workspace: one tool row.
    let tools: Vec<_> = files.iter().filter(|(role, ..)| role == "tool").collect();
    assert_eq!(tools.len(), 1, "{files:?}");
}

#[test]
fn is2_mtime_only_touch_stays_up_to_date() {
    let ws = cutoff();
    let later = SystemTime::now() + Duration::from_secs(5);
    for rel in ["src/spec.txt", "src/main.txt", "build/gen.h"] {
        fs::File::options()
            .write(true)
            .open(ws.join(rel))
            .unwrap()
            .set_modified(later)
            .unwrap();
    }
    let out = ws.built(&[]);
    assert!(out.contains("0 actions run, 2 up to date"), "{out}");
}

#[test]
fn is3_source_change_reruns_only_its_consumer() {
    let ws = cutoff();
    ws.write("src/main.txt", "main v2\n");
    let out = ws.built(&["-v"]);
    assert!(!ran(&out, "gen") && ran(&out, "use"), "{out}");
    assert!(
        out.contains("because: source changed: src/main.txt"),
        "{out}"
    );
    assert_eq!(ws.read("build/use.txt"), "main v2\nint x;\n");
}

#[test]
fn is4_definition_change_reruns_with_a_diff() {
    let ws = cutoff();
    let manifest = fs::read_to_string(ws.join("buildloom.toml")).unwrap();
    fs::write(
        ws.join("buildloom.toml"),
        manifest.replace(
            "cat src/main.txt build/gen.h",
            "cat  src/main.txt build/gen.h",
        ),
    )
    .unwrap();
    let out = ws.built(&["-v"]);
    assert!(ran(&out, "use") && !ran(&out, "gen"), "{out}");
    assert!(out.contains("because: definition changed: argv"), "{out}");
}

// GQ2: the effective environment is part of the definition.
#[test]
fn gq2_path_change_is_a_definition_change() {
    let ws = cutoff();
    let path = format!("{}:/nonexistent", std::env::var("PATH").unwrap());
    let output = ws
        .command(&["build", "-v"])
        .env("PATH", path)
        .output()
        .unwrap();
    assert_exit(&output, 0);
    let out = stdout(&output);
    assert!(ran(&out, "gen") && ran(&out, "use"), "{out}");
    assert!(out.contains("definition changed: env PATH"), "{out}");
}

// ------------------------------------------------------------ early cutoff

// EX4: a comment-only edit regenerates identical bytes; the consumer is
// skipped and the last build says why.
#[test]
fn ex4_identical_regeneration_skips_the_consumer() {
    let ws = cutoff();
    ws.write("src/spec.txt", "# version 2\nint x;\n");
    let explained = ws.explain(&[]);
    assert!(
        explained.contains("gen: will run\n  because: source changed: src/spec.txt"),
        "{explained}"
    );
    assert!(
        explained.contains("use: may run\n  pending: build/gen.h from gen (currently matches this action's record), which may run first"),
        "{explained}"
    );
    let out = ws.built(&[]);
    assert!(ran(&out, "gen") && !ran(&out, "use"), "{out}");
    assert!(out.contains("1 action run, 1 up to date"), "{out}");
    let last = ws.explain(&["--last"]);
    assert!(
        last.contains("use: up to date\n  build/gen.h regenerated identically by gen; skipped"),
        "{last}"
    );
}

// EX5: a semantic edit changes the generated input; the consumer runs.
#[test]
fn ex5_changed_regeneration_reruns_the_consumer() {
    let ws = cutoff();
    ws.write("src/spec.txt", "# version 1\nint y;\n");
    let explained = ws.explain(&[]);
    // Before the producer runs, the file on disk still matches: pending,
    // not a reason.
    assert!(explained.contains("use: may run"), "{explained}");
    let out = ws.built(&["-v"]);
    assert!(ran(&out, "use"), "{out}");
    assert!(
        out.contains("because: generated input changed: build/gen.h (from gen)"),
        "{out}"
    );
}

// EX6: the previous build stopped before the consumer ran.
#[test]
fn ex6_consumer_left_behind_is_a_definite_reason() {
    let ws = cutoff();
    ws.write("src/spec.txt", "int z;\n");
    let out = ws.built(&["gen"]);
    assert!(ran(&out, "gen"), "{out}");
    let explained = ws.explain(&[]);
    assert!(explained.contains("gen: up to date"), "{explained}");
    assert!(
        explained
            .contains("use: will run\n  because: generated input changed: build/gen.h (from gen)"),
        "{explained}"
    );
}

// EX2: a deleted generated input is pending (missing), not a reason.
#[test]
fn ex2_deleted_generated_input() {
    let ws = cutoff();
    fs::remove_file(ws.join("build/gen.h")).unwrap();
    let explained = ws.explain(&[]);
    assert!(
        explained.contains("gen: will run\n  because: output missing: build/gen.h"),
        "{explained}"
    );
    assert!(explained.contains("(currently missing)"), "{explained}");
    assert!(explained.contains("use: may run"), "{explained}");
    let out = ws.built(&[]);
    assert!(ran(&out, "gen") && !ran(&out, "use"), "{out}");
}

// EX3: a hand-edited generated input is restored by its producer.
#[test]
fn ex3_hand_edited_generated_input() {
    let ws = cutoff();
    ws.write("build/gen.h", "edited by hand\n");
    let explained = ws.explain(&[]);
    assert!(
        explained.contains("because: output modified: build/gen.h"),
        "{explained}"
    );
    assert!(
        explained.contains("(currently differs from this action's record)"),
        "{explained}"
    );
    let out = ws.built(&[]);
    assert!(ran(&out, "gen") && !ran(&out, "use"), "{out}");
    assert_eq!(ws.read("build/gen.h"), "int x;\n");
}

// EX9: an own source change plus a pending generated input.
#[test]
fn ex9_definite_reason_with_pending_note() {
    let ws = cutoff();
    ws.write("src/spec.txt", "# version 3\nint x;\n");
    ws.write("src/main.txt", "main v3\n");
    let explained = ws.explain(&[]);
    assert!(
        explained.contains("use: will run\n  because: source changed: src/main.txt\n  pending: build/gen.h from gen"),
        "{explained}"
    );
    let out = ws.built(&[]);
    assert!(ran(&out, "use"), "{out}");
}

// ------------------------------------------------------------ failed rebuilds

// A consumer that fails after its generated input changed loses its record,
// so restoring the old input does not make it look up to date.
#[test]
fn is5_failed_rebuild_is_not_cut_off_by_an_old_record() {
    let ws = Workspace::new(
        r#"
[targets.gen]
command = ["sh", "-c", "cp src/spec.txt build/gen.h"]
inputs = ["src/spec.txt"]
outputs = ["build/gen.h"]

[targets.use]
command = ["sh", "-c", "grep -q good build/gen.h && cp build/gen.h build/use.txt"]
inputs = ["build/gen.h"]
outputs = ["build/use.txt"]
"#,
    );
    ws.write("src/spec.txt", "good\n");
    ws.built(&[]);
    ws.write("src/spec.txt", "bad\n");
    let output = ws.build(&[]);
    assert_exit(&output, 1);
    assert!(!ws.has_record("use"));
    assert_eq!(ws.outcome("use").as_deref(), Some("failed"));
    assert!(!ws.join("build/use.txt").exists());
    // gen.h goes back to the bytes `use` was last recorded with.
    ws.write("src/spec.txt", "good\n");
    let out = ws.built(&["-v"]);
    assert!(ran(&out, "gen") && ran(&out, "use"), "{out}");
    assert!(
        out.contains("no record of a previous successful run"),
        "{out}"
    );
}

#[test]
fn is6_failed_action_runs_again_until_it_succeeds() {
    let ws = Workspace::new(
        r#"
[targets.a]
command = ["sh", "-c", "test -e @OUT@/ok && touch build/a"]
outputs = ["build/a"]
"#,
    );
    assert_exit(&ws.build(&[]), 1);
    assert_exit(&ws.build(&[]), 1);
    fs::write(ws.out("ok"), "").unwrap();
    let out = ws.built(&[]);
    assert!(ran(&out, "a"), "{out}");
    let out = ws.built(&[]);
    assert!(!ran(&out, "a"), "{out}");
}

// ------------------------------------------------------------ generated executables

const TOOL: &str = r#"
[targets.tool]
command = ["sh", "-c", "cp src/tool.sh build/bin/tool && chmod $(cat src/mode) build/bin/tool"]
inputs = ["src/tool.sh", "src/mode"]
outputs = ["build/bin/tool"]

[targets.use]
command = ["build/bin/tool", "build/out.txt"]
inputs = ["build/bin/tool"]
outputs = ["build/out.txt"]
"#;

fn tool_workspace() -> Workspace {
    let ws = Workspace::new(TOOL);
    ws.write("src/tool.sh", "#!/bin/sh\necho v1 > \"$1\"\n");
    ws.write("src/mode", "755\n");
    ws.built(&[]);
    ws
}

#[test]
fn is8_generated_tool_is_an_input_with_its_executable_bit() {
    let ws = tool_workspace();
    let files = ws.record_files("use");
    assert_eq!(
        files,
        [
            ("explicit".into(), "build/bin/tool".into(), true),
            ("output".into(), "build/out.txt".into(), false),
        ],
        "a workspace tool has no tool row"
    );
}

#[test]
fn is9_identically_regenerated_tool_does_not_rerun_its_users() {
    let ws = tool_workspace();
    let out = ws.built(&["--force", "tool"]);
    assert!(ran(&out, "tool") && !ran(&out, "use"), "{out}");
}

#[test]
fn is10_changed_tool_reruns_its_users() {
    let ws = tool_workspace();
    ws.write("src/tool.sh", "#!/bin/sh\necho v2 > \"$1\"\n");
    let out = ws.built(&["-v"]);
    assert!(ran(&out, "tool") && ran(&out, "use"), "{out}");
    assert!(
        out.contains("generated input changed: build/bin/tool (from tool)"),
        "{out}"
    );
    assert_eq!(ws.read("build/out.txt"), "v2\n");
}

// The executable bit is part of the fingerprint: removing it by hand makes
// the producer run again, and it restores identical bytes and mode.
#[test]
fn is11_chmod_on_a_generated_tool_reruns_its_producer_only() {
    let ws = tool_workspace();
    set_mode(&ws.join("build/bin/tool"), 0o644);
    let explained = ws.explain(&[]);
    assert!(
        explained.contains("because: output modified: build/bin/tool"),
        "{explained}"
    );
    let out = ws.built(&[]);
    assert!(ran(&out, "tool") && !ran(&out, "use"), "{out}");
}

// A producer change that only flips the executable bit changes the input.
#[test]
fn is12_executable_bit_change_from_the_producer_reruns_users() {
    let ws = tool_workspace();
    ws.write("src/mode", "700\n");
    let out = ws.built(&["-v"]);
    assert!(ran(&out, "tool"), "{out}");
    // 755 -> 700 keeps the owner's executable bit: identical fingerprint.
    assert!(!ran(&out, "use"), "{out}");
    ws.write("src/mode", "600\n");
    let output = ws.build(&["-v"]);
    // Not executable any more: `use` runs (and fails to execute it).
    assert_exit(&output, 1);
    let out = stdout(&output);
    assert!(
        out.contains("generated input changed: build/bin/tool"),
        "{out}"
    );
}

// ------------------------------------------------------------ stamped and always-run

const STAMPED: &str = r#"
[targets.check]
command = ["sh", "-c", "grep -q good src/in.txt"]
inputs = ["src/in.txt"]
outputs = []
stamp = true

[targets.always]
command = ["true"]
outputs = []
"#;

// EX10
#[test]
fn ex10_stamped_is_skipped_and_always_run_runs() {
    let ws = Workspace::new(STAMPED);
    ws.write("src/in.txt", "good\n");
    ws.built(&[]);
    assert!(ws.has_record("check"));
    assert!(!ws.has_record("always"));
    let explained = ws.explain(&[]);
    assert!(explained.contains("check: up to date"), "{explained}");
    assert!(
        explained.contains("always: will run\n  because: always runs (no outputs, not stamped)"),
        "{explained}"
    );
    let out = ws.built(&[]);
    assert!(ran(&out, "always") && !ran(&out, "check"), "{out}");
    assert_eq!(ws.outcome("always").as_deref(), Some("succeeded"));
    ws.write("src/in.txt", "good again\n");
    let out = ws.built(&[]);
    assert!(ran(&out, "check"), "{out}");
}

// A stamped action that becomes always-run loses its record when it runs:
// the old record must not outlive the definition it was made for.
#[test]
fn is21_always_run_action_drops_a_record_from_a_stamped_definition() {
    let ws = Workspace::new(STAMPED);
    ws.write("src/in.txt", "good\n");
    ws.built(&["check"]);
    assert!(ws.has_record("check"));
    let manifest = fs::read_to_string(ws.join("buildloom.toml")).unwrap();
    fs::write(
        ws.join("buildloom.toml"),
        manifest.replacen("stamp = true", "stamp = false", 1),
    )
    .unwrap();
    let out = ws.built(&["check"]);
    assert!(ran(&out, "check"), "{out}");
    assert!(!ws.has_record("check"));
    assert_eq!(ws.outcome("check").as_deref(), Some("succeeded"));
}

// OL2: a stamped action that fails has no record and runs next time.
#[test]
fn ol2_failed_stamped_action_is_not_recorded() {
    let ws = Workspace::new(STAMPED);
    ws.write("src/in.txt", "good\n");
    ws.built(&["check"]);
    ws.write("src/in.txt", "bad\n");
    assert_exit(&ws.build(&["check"]), 1);
    assert!(!ws.has_record("check"));
    assert_eq!(ws.outcome("check").as_deref(), Some("failed"));
    ws.write("src/in.txt", "good\n");
    let out = ws.built(&["check", "-v"]);
    assert!(ran(&out, "check"), "{out}");
    assert!(out.contains("no record"), "{out}");
}

// ------------------------------------------------------------ outputs

#[test]
fn is13_modified_hard_linked_and_deleted_outputs_rerun_the_producer() {
    let ws = cutoff();
    for (change, reason) in [
        ("modify", "output modified: build/use.txt"),
        ("link", "output has other hard links: build/use.txt"),
        ("delete", "output missing: build/use.txt"),
        ("symlink", "output is a symbolic link: build/use.txt"),
    ] {
        let path = ws.join("build/use.txt");
        match change {
            "modify" => fs::write(&path, "tampered").unwrap(),
            "link" => fs::hard_link(&path, ws.join("build/extra")).unwrap(),
            "delete" => fs::remove_file(&path).unwrap(),
            _ => {
                fs::remove_file(&path).unwrap();
                std::os::unix::fs::symlink("gen.h", &path).unwrap();
            }
        }
        let out = ws.built(&["-v"]);
        assert!(ran(&out, "use") && !ran(&out, "gen"), "{change}: {out}");
        assert!(out.contains(reason), "{change}: {out}");
        assert_eq!(ws.read("build/use.txt"), "main\nint x;\n");
        let _ = fs::remove_file(ws.join("build/extra"));
    }
}

// ------------------------------------------------------------ tools

// GQ1: the best-effort tool fingerprint covers the tool's own file only.
#[test]
fn gq1_tool_fingerprint_is_best_effort() {
    let ws = Workspace::new(
        r#"
[targets.compile]
command = ["mycc", "build/out"]
outputs = ["build/out"]

[targets.other]
command = ["sh", "-c", "echo other > build/other"]
outputs = ["build/other"]
"#,
    );
    let bin = ws.out("bin");
    fs::create_dir(&bin).unwrap();
    let data = ws.out("data");
    fs::write(&data, "data v1\n").unwrap();
    let script = bin.join("mycc");
    fs::write(
        &script,
        format!("#!/bin/sh\ncat {} > \"$1\"\n", data.display()),
    )
    .unwrap();
    set_mode(&script, 0o755);
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let build = |args: &[&str]| {
        let mut all = vec!["build", "-v"];
        all.extend_from_slice(args);
        let output = ws.command(&all).env("PATH", &path).output().unwrap();
        assert_exit(&output, 0);
        stdout(&output)
    };
    build(&[]);
    let files = ws.record_files("compile");
    assert!(
        files
            .iter()
            .any(|(role, p, exec)| role == "tool" && p.ends_with("/bin/mycc") && *exec),
        "{files:?}"
    );

    // A file the tool reads is not tracked: no re-run (known limitation).
    fs::write(&data, "data v2\n").unwrap();
    let out = build(&[]);
    assert!(!ran(&out, "compile"), "{out}");

    // The tool's own content is.
    fs::write(
        &script,
        format!("#!/bin/sh\n# v2\ncat {} > \"$1\"\n", data.display()),
    )
    .unwrap();
    let out = build(&[]);
    assert!(ran(&out, "compile") && !ran(&out, "other"), "{out}");
    assert!(out.contains("because: tool changed: mycc"), "{out}");

    let out = build(&["--force-all"]);
    assert!(ran(&out, "compile") && ran(&out, "other"), "{out}");
    assert!(out.contains("because: forced"), "{out}");
}

#[test]
fn is16_force_must_name_a_target_of_the_build() {
    let ws = cutoff();
    let output = ws.build(&["gen", "--force", "use"]);
    assert_exit(&output, 2);
    assert!(stderr(&output).contains("--force use: not part of this build"));
    assert_exit(&ws.build(&["--force", "nope"]), 2);
}

#[test]
fn is17_dry_run_explains_and_runs_nothing() {
    let ws = cutoff();
    ws.write("src/main.txt", "changed\n");
    let output = ws.build(&["-n"]);
    assert_exit(&output, 0);
    let out = stdout(&output);
    assert!(out.contains("use: will run"), "{out}");
    assert_eq!(ws.read("build/use.txt"), "main\nint x;\n");
    let out = stdout(&ws.build(&["-n", "--force", "gen"]));
    assert!(out.contains("gen: will run\n  because: forced"), "{out}");
}

// ------------------------------------------------------------ mutation detection

// MD1
#[test]
fn md1_action_modifying_its_input_is_detected() {
    let ws = Workspace::new(
        r#"
[targets.a]
command = ["sh", "-c", "echo more >> src/in.txt; cp src/in.txt build/out"]
inputs = ["src/in.txt"]
outputs = ["build/out"]
"#,
    );
    ws.write("src/in.txt", "x\n");
    let output = ws.build(&[]);
    assert_exit(&output, 1);
    assert!(
        stdout(&output)
            .contains("input src/in.txt changed while the action ran; nothing was recorded"),
        "{}",
        stdout(&output)
    );
    assert!(!ws.has_record("a"));
    assert!(!ws.join("build/out").exists());
}

// MD2: a write that restores the content still changes ctime.
#[test]
fn md2_modify_and_restore_is_detected() {
    let ws = Workspace::new(
        r#"
[targets.a]
command = ["sh", "-c", "c=$(cat src/in.txt); echo other > src/in.txt; printf '%s\n' \"$c\" > src/in.txt; cp src/in.txt build/out"]
inputs = ["src/in.txt"]
outputs = ["build/out"]
"#,
    );
    ws.write("src/in.txt", "x\n");
    let output = ws.build(&[]);
    assert_exit(&output, 1);
    assert!(stdout(&output).contains("changed while the action ran"));
    assert_eq!(ws.read("src/in.txt"), "x\n");
}

// ------------------------------------------------------------ order edges

const ORDER: &str = r#"
[targets.pre]
command = ["sh", "-c", "test ! -e @OUT@/fail"]
outputs = []

[targets.cons]
command = ["sh", "-c", "echo cons > build/cons"]
outputs = ["build/cons"]
after = ["pre"]
"#;

// EX7: an order predecessor that will run creates no pending input.
#[test]
fn ex7_order_predecessor_only_adds_a_note() {
    let ws = Workspace::new(ORDER);
    ws.built(&[]);
    let explained = ws.explain(&[]);
    assert!(explained.contains("pre: will run"), "{explained}");
    assert!(
        explained.contains("cons: up to date\n  note: waits for pre (order-only)"),
        "{explained}"
    );
    let out = ws.built(&[]);
    assert!(ran(&out, "pre") && !ran(&out, "cons"), "{out}");
}

// EX8: a failing order predecessor skips the consumer; its record stays.
#[test]
fn ex8_failed_order_predecessor_skips_and_keeps_the_record() {
    let ws = Workspace::new(ORDER);
    ws.built(&[]);
    let finished = ws.finished_at("cons").unwrap();
    fs::write(ws.out("fail"), "").unwrap();
    let output = ws.build(&[]);
    assert_exit(&output, 1);
    assert_eq!(ws.outcome("cons").as_deref(), Some("skipped"));
    assert_eq!(ws.finished_at("cons"), Some(finished));
    assert!(ws.explain(&["--last"]).contains("cons: skipped"));
}

// ------------------------------------------------------------ explain

// EX1: a missing source blocks its consumer and everything downstream.
#[test]
fn ex1_missing_source_blocks() {
    let ws = cutoff();
    fs::remove_file(ws.join("src/spec.txt")).unwrap();
    let explained = ws.explain(&[]);
    assert!(
        explained.contains("gen: blocked\n  problem: source src/spec.txt"),
        "{explained}"
    );
    assert!(
        explained.contains("use: blocked upstream (via gen)"),
        "{explained}"
    );
    assert!(
        explained.contains("a build would stop at pre-flight failed"),
        "{explained}"
    );
    assert_exit(&ws.build(&[]), 1);
}

#[test]
fn ex11_explain_without_state_writes_nothing() {
    let ws = Workspace::new(CUTOFF);
    ws.write("src/spec.txt", "int x;\n");
    ws.write("src/main.txt", "main\n");
    let explained = ws.explain(&[]);
    assert!(
        explained.contains("gen: will run\n  because: no record of a previous successful run"),
        "{explained}"
    );
    // No record is a definite reason; the pending input is a note.
    assert!(
        explained.contains("use: will run\n  because: no record of a previous successful run"),
        "{explained}"
    );
    assert!(
        explained
            .contains("  pending: build/gen.h from gen (currently missing), which may run first"),
        "{explained}"
    );
    assert!(
        explained.ends_with("2 actions: 2 will run\n"),
        "{explained}"
    );
    assert!(!ws.join(".buildloom").exists());
    assert!(!ws.join("build").exists());
}

#[test]
fn ex12_inspect_shows_the_record_and_last_outcome() {
    let ws = cutoff();
    let output = ws.run(&["inspect", "use"]);
    assert_exit(&output, 0);
    let out = stdout(&output);
    assert!(out.contains("record\n  key       "), "{out}");
    assert!(out.contains("  input     build/gen.h  "), "{out}");
    assert!(out.contains("  output    build/use.txt  "), "{out}");
    assert!(out.contains("last build\n  use: succeeded"), "{out}");
}

// ------------------------------------------------------------ commit protocol

const BLOCKER: &str = r#"
[targets.block]
command = ["sh", "-c", "echo $$ > @OUT@/pid; while [ ! -e @OUT@/release ]; do sleep 0.05; done; echo done > build/out"]
outputs = ["build/out"]
"#;

// RA1 and RA2: while an action runs it has no record, and its outcome is
// `started`; readers of state are refused.
#[test]
fn ra1_ra2_running_action_has_no_record_and_readers_are_refused() {
    let ws = Workspace::new(BLOCKER);
    fs::write(ws.out("release"), "").unwrap();
    ws.built(&[]);
    fs::remove_file(ws.out("release")).unwrap();
    fs::remove_file(ws.out("pid")).unwrap();
    assert!(ws.has_record("block"));

    let child = ws.spawn_build(&["--force", "block"]);
    wait_for(&ws.out("pid"));
    assert!(!ws.has_record("block"));
    assert_eq!(ws.outcome("block").as_deref(), Some("started"));
    // RA2
    assert_exit(&ws.run(&["inspect", "block"]), 3);
    assert_exit(&ws.run(&["explain"]), 3);

    fs::write(ws.out("release"), "").unwrap();
    let output = child.wait_with_output().unwrap();
    assert_exit(&output, 0);
    assert!(ws.has_record("block"));
    assert_eq!(ws.outcome("block").as_deref(), Some("succeeded"));
}

// RA3: BuildLoom is killed while the action runs: no record remains.
#[test]
fn ra3_killed_build_leaves_no_record() {
    let ws = Workspace::new(BLOCKER);
    fs::write(ws.out("release"), "").unwrap();
    ws.built(&[]);
    fs::remove_file(ws.out("release")).unwrap();
    fs::remove_file(ws.out("pid")).unwrap();

    let mut child = ws.spawn_build(&["--force", "block"]);
    wait_for(&ws.out("pid"));
    let pid: i32 = fs::read_to_string(ws.out("pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    // SAFETY: plain kill(2) of the orphaned action's process group.
    unsafe {
        libc::kill(-pid, libc::SIGKILL);
    }
    assert!(!ws.has_record("block"));

    fs::write(ws.out("release"), "").unwrap();
    let out = ws.built(&["-v"]);
    assert!(ran(&out, "block"), "{out}");
    assert!(out.contains("no record"), "{out}");
}

// A failed invalidation commit: the action is not spawned.
#[test]
fn is14_invalidation_failure_aborts_before_spawning() {
    let ws = Workspace::new(
        r#"
[targets.a]
command = ["sh", "-c", "touch @OUT@/spawned; cp src/in.txt build/a"]
inputs = ["src/in.txt"]
outputs = ["build/a"]
"#,
    );
    ws.write("src/in.txt", "1\n");
    ws.built(&[]);
    fs::remove_file(ws.out("spawned")).unwrap();
    ws.sql(
        "CREATE TRIGGER fail BEFORE INSERT ON owned_outputs BEGIN SELECT RAISE(ABORT, 'injected'); END;",
    );
    ws.write("src/in.txt", "2\n");
    let output = ws.build(&[]);
    assert_exit(&output, 1);
    let out = stdout(&output);
    assert!(out.contains("cannot invalidate the record"), "{out}");
    assert!(out.contains("build aborted"), "{out}");
    assert!(!ws.out("spawned").exists());
    // The old record and output are intact.
    assert!(ws.has_record("a"));
    assert_eq!(ws.read("build/a"), "1\n");
}

// A failed record commit: outputs stay unrecorded, dependents do not run,
// and the next build runs the action again.
#[test]
fn is15_record_failure_aborts_and_reruns_next_time() {
    let ws = cutoff();
    ws.sql(
        "CREATE TRIGGER fail BEFORE INSERT ON records BEGIN SELECT RAISE(ABORT, 'injected'); END;",
    );
    ws.write("src/spec.txt", "int changed;\n");
    let output = ws.build(&[]);
    assert_exit(&output, 1);
    let out = stdout(&output);
    assert!(out.contains("cannot commit the record"), "{out}");
    assert!(out.contains("build aborted"), "{out}");
    assert!(!ws.has_record("gen"));
    assert_eq!(ws.read("build/gen.h"), "int changed;\n");
    assert!(ws.has_record("use"), "use never ran");
    assert_eq!(ws.read("build/use.txt"), "main\nint x;\n");

    ws.sql("DROP TRIGGER fail;");
    let out = ws.built(&["-v"]);
    assert!(ran(&out, "gen") && ran(&out, "use"), "{out}");
}

#[test]
fn is18_state_files_are_exclusive_after_builds_and_reads() {
    let ws = cutoff();
    ws.explain(&[]);
    for name in ["state.db", "state.db-wal", "state.db-shm"] {
        if let Ok(meta) = fs::symlink_metadata(ws.join(".buildloom").join(name)) {
            use std::os::unix::fs::MetadataExt;
            assert!(meta.is_file() && meta.nlink() == 1, "{name}");
        }
    }
}
