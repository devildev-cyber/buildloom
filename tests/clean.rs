//! `buildloom clean`: what it removes, what it leaves, and how records
//! and state follow. Case IDs refer to docs/TESTING.md.

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_buildloom");

const TARGETS: &str = r#"
[targets.gen]
command = ["sh", "-c", "cp src/spec.txt build/gen/spec.h"]
inputs = ["src/spec.txt"]
outputs = ["build/gen/spec.h"]

[targets.obj]
command = ["sh", "-c", "cat build/gen/spec.h > build/obj/a.o"]
inputs = ["build/gen/spec.h"]
outputs = ["build/obj/a.o"]

[targets.other]
command = ["sh", "-c", "echo other > build/other/x"]
outputs = ["build/other/x"]
"#;

struct Workspace {
    dir: TempDir,
}

impl Workspace {
    fn new() -> Self {
        Self::with(TARGETS)
    }

    fn with(targets: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("buildloom.toml"),
            format!(
                "[workspace]\nmanifest_version = 1\noutput_roots = [\"build\"]\npass_env = [\"PATH\"]\n{targets}"
            ),
        )
        .unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(dir.path().join("src/spec.txt"), "spec\n").unwrap();
        Self { dir }
    }

    fn join(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(BIN)
            .arg("-C")
            .arg(self.dir.path())
            .args(args)
            .output()
            .unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let output = self.run(args);
        assert_exit(&output, 0);
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    fn records(&self) -> Vec<String> {
        let db = rusqlite::Connection::open_with_flags(
            self.join(".buildloom/state.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let mut stmt = db
            .prepare("SELECT action_id FROM records ORDER BY action_id")
            .unwrap();
        stmt.query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    fn exists(&self, rel: &str) -> bool {
        fs::symlink_metadata(self.join(rel)).is_ok()
    }
}

fn assert_exit(output: &Output, code: i32) {
    assert_eq!(
        output.status.code(),
        Some(code),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

// CL1: the whole workspace.
#[test]
fn cl1_clean_removes_outputs_records_and_empty_directories() {
    let ws = Workspace::new();
    ws.ok(&["build"]);
    fs::write(ws.join("build/notes.txt"), "mine").unwrap();
    let out = ws.ok(&["clean"]);
    assert!(
        out.contains("clean: removed 3 files, 3 directories and 3 records"),
        "{out}"
    );
    assert!(
        out.contains(
            "foreign: build/notes.txt (regular file; no target produces it); left in place"
        ),
        "{out}"
    );
    for gone in ["build/gen", "build/obj", "build/other"] {
        assert!(!ws.exists(gone), "{gone}");
    }
    // The output root itself and the foreign file stay.
    assert_eq!(
        fs::read_to_string(ws.join("build/notes.txt")).unwrap(),
        "mine"
    );
    assert!(ws.records().is_empty());
    let explained = ws.ok(&["explain", "--last"]);
    assert!(
        explained.contains("gen: not in the last build"),
        "{explained}"
    );
    let out = ws.ok(&["build"]);
    assert!(out.contains("3 actions run, 0 up to date"), "{out}");
}

// CL2: selected targets, with and without their dependencies.
#[test]
fn cl2_clean_targets_and_deps() {
    let ws = Workspace::new();
    ws.ok(&["build"]);
    let out = ws.ok(&["clean", "obj", "-v"]);
    assert!(out.contains("removed build/obj/a.o"), "{out}");
    assert!(
        out.contains("clean: removed 1 file, 1 directory and 1 record"),
        "{out}"
    );
    assert!(!out.contains("foreign"), "{out}");
    assert!(ws.exists("build/gen/spec.h") && ws.exists("build/other/x"));
    assert_eq!(ws.records(), ["gen", "other"]);
    let out = ws.ok(&["build"]);
    assert!(out.contains("1 action run, 2 up to date"), "{out}");

    ws.ok(&["clean", "obj", "--deps"]);
    assert!(!ws.exists("build/gen/spec.h") && !ws.exists("build/obj/a.o"));
    assert_eq!(ws.records(), ["other"]);
}

// CL3: outputs of a target removed from the manifest are owned, and the
// full clean removes them; a targeted clean does not.
#[test]
fn cl3_owned_outputs_of_removed_targets() {
    let ws = Workspace::new();
    ws.ok(&["build"]);
    let manifest = fs::read_to_string(ws.join("buildloom.toml")).unwrap();
    let without_other = &manifest[..manifest.find("[targets.other]").unwrap()];
    fs::write(ws.join("buildloom.toml"), without_other).unwrap();
    ws.ok(&["clean", "gen"]);
    assert!(ws.exists("build/other/x"));
    let out = ws.ok(&["clean"]);
    assert!(!ws.exists("build/other/x"), "{out}");
    assert!(!out.contains("foreign"), "{out}");
}

// CL4: a dry run removes nothing and creates nothing.
#[test]
fn cl4_dry_run_changes_nothing() {
    let ws = Workspace::new();
    let out = ws.ok(&["clean", "-n"]);
    assert!(
        out.contains("clean: would remove 0 files and 0 records"),
        "{out}"
    );
    assert!(!ws.exists(".buildloom"));

    ws.ok(&["build"]);
    let out = ws.ok(&["clean", "-n", "--state"]);
    assert!(out.contains("would remove build/obj/a.o"), "{out}");
    assert!(out.contains("would remove .buildloom/state.db"), "{out}");
    assert!(
        out.contains("would remove .buildloom/logs/gen.log"),
        "{out}"
    );
    assert!(ws.exists("build/obj/a.o") && ws.exists(".buildloom/state.db"));
    assert_eq!(ws.records().len(), 3);
}

// CL5: --state removes the database and logs, never the lock.
#[test]
fn cl5_state_removes_database_and_logs_but_not_the_lock() {
    let ws = Workspace::new();
    ws.ok(&["build"]);
    fs::write(ws.join(".buildloom/logs/README"), "not a log").unwrap();
    let out = ws.ok(&["clean", "--state"]);
    assert!(out.contains("of state and logs"), "{out}");
    assert!(
        out.contains("foreign: .buildloom/logs/README (not a log BuildLoom wrote); left in place"),
        "{out}"
    );
    for gone in [
        ".buildloom/state.db",
        ".buildloom/state.db-wal",
        ".buildloom/state.db-shm",
        ".buildloom/logs/gen.log",
    ] {
        assert!(!ws.exists(gone), "{gone}");
    }
    assert!(ws.exists(".buildloom/lock"));
    assert!(ws.exists(".buildloom/logs/README"));
    let out = ws.ok(&["build"]);
    assert!(out.contains("3 actions run"), "{out}");
}

// CL8: a database from another schema version stops builds, and
// `clean --state` replaces it.
#[test]
fn cl8_clean_state_replaces_an_incompatible_database() {
    let ws = Workspace::new();
    ws.ok(&["build"]);
    let db = rusqlite::Connection::open(ws.join(".buildloom/state.db")).unwrap();
    db.pragma_update(None, "user_version", 99).unwrap();
    drop(db);
    let output = ws.run(&["build"]);
    assert_exit(&output, 2);
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(err.contains("schema version 99"), "{err}");
    assert!(err.contains("buildloom clean --state"), "{err}");
    assert_exit(&ws.run(&["clean"]), 2);
    let out = ws.ok(&["clean", "--state"]);
    assert!(out.contains("clean: removed 3 files"), "{out}");
    let out = ws.ok(&["build"]);
    assert!(out.contains("3 actions run"), "{out}");
}

// CL6: entries at output paths that are not files are left in place;
// a symlink is removed as a link, its target untouched.
#[test]
fn cl6_directories_are_refused_and_symlinks_removed_as_links() {
    let ws = Workspace::new();
    ws.ok(&["build"]);
    fs::remove_file(ws.join("build/obj/a.o")).unwrap();
    fs::create_dir(ws.join("build/obj/a.o")).unwrap();
    let outside = tempfile::tempdir().unwrap();
    let target = outside.path().join("keep");
    fs::write(&target, "keep").unwrap();
    fs::remove_file(ws.join("build/other/x")).unwrap();
    std::os::unix::fs::symlink(&target, ws.join("build/other/x")).unwrap();
    let output = ws.run(&["clean"]);
    assert_exit(&output, 1);
    let out = String::from_utf8_lossy(&output.stdout);
    assert!(
        out.contains("left in place: build/obj/a.o: is a directory; only files are removed"),
        "{out}"
    );
    assert!(ws.exists("build/obj/a.o"));
    assert!(!ws.exists("build/other/x"));
    assert_eq!(fs::read_to_string(&target).unwrap(), "keep");
}

// CL7: usage errors and a busy workspace.
#[test]
fn cl7_usage_errors_and_busy_workspace() {
    let ws = Workspace::new();
    assert_exit(&ws.run(&["clean", "gen", "--state"]), 2);
    assert_exit(&ws.run(&["clean", "--deps"]), 2);
    assert_exit(&ws.run(&["clean", "nope"]), 2);

    let ws = Workspace::with(
        r#"
[targets.slow]
command = ["sh", "-c", "sleep 2; touch build/slow"]
outputs = ["build/slow"]
"#,
    );
    let child = Command::new(BIN)
        .arg("-C")
        .arg(ws.dir.path())
        .arg("build")
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let start = Instant::now();
    while !ws.exists(".buildloom/logs/slow.log") {
        assert!(start.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_exit(&ws.run(&["clean"]), 3);
    let output = child.wait_with_output().unwrap();
    assert_exit(&output, 0);
    assert!(ws.exists("build/slow"));
}
