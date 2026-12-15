//! `buildloom build` against real processes: supervision, scheduling,
//! failure policy, cancellation, locking and output checks. Case IDs refer
//! to docs/TESTING.md.

use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use buildloom::exec::linux::scan_process_group;
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_buildloom");

struct Workspace {
    dir: TempDir,
}

impl Workspace {
    /// A workspace with output root `build`, `PATH` passed through, and
    /// the given targets.
    fn new(targets: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let manifest = format!(
            "[workspace]\nmanifest_version = 1\noutput_roots = [\"build\"]\npass_env = [\"PATH\"]\n\n{targets}"
        );
        fs::write(dir.path().join("buildloom.toml"), manifest).unwrap();
        Self { dir }
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn join(&self, rel: &str) -> PathBuf {
        self.path().join(rel)
    }

    fn write(&self, rel: &str, contents: &str) {
        let path = self.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(BIN);
        command.arg("-C").arg(self.path()).arg("build").args(args);
        command
    }

    fn build(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn spawn(&self, args: &[&str]) -> Child {
        self.command(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    /// The independent reader: whether `action` has a record.
    fn has_record(&self, action: &str) -> bool {
        let db = rusqlite::Connection::open_with_flags(
            self.join(".buildloom/state.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        db.query_row(
            "SELECT count(*) FROM records WHERE action_id = ?1",
            [action],
            |row| row.get::<_, i64>(0),
        )
        .unwrap()
            == 1
    }

    /// The independent reader: `action`'s outcome in the last build.
    fn outcome(&self, action: &str) -> Option<String> {
        let db = rusqlite::Connection::open_with_flags(
            self.join(".buildloom/state.db"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        db.query_row(
            "SELECT outcome FROM last_build WHERE action_id = ?1",
            [action],
            |row| row.get(0),
        )
        .ok()
    }

    fn log(&self, action: &str) -> String {
        fs::read_to_string(self.join(&format!(".buildloom/logs/{action}.log"))).unwrap()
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

/// Waits until `path` exists and holds a PID.
fn wait_for_pid(path: &Path) -> u32 {
    let start = Instant::now();
    loop {
        if let Ok(text) = fs::read_to_string(path)
            && let Ok(pid) = text.trim().parse()
        {
            return pid;
        }
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "{} never appeared",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn process_alive(pid: u32) -> bool {
    match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => buildloom::exec::linux::parse_stat(stat.as_bytes())
            .is_some_and(|(state, _)| state != b'Z' && state != b'X'),
        Err(_) => false,
    }
}

fn kill(pid: u32, signal: i32) {
    // SAFETY: plain kill(2) on a PID this test started.
    unsafe {
        libc::kill(pid as i32, signal);
    }
}

fn wait_with_output(child: Child) -> (Output, Duration) {
    let start = Instant::now();
    let output = child.wait_with_output().unwrap();
    (output, start.elapsed())
}

/// How long BuildLoom waits after SIGTERM before it kills an action's group.
fn grace() -> Duration {
    buildloom::exec::Timeouts::default().grace
}

/// Fails, showing the build's output, unless it took less than `limit`.
fn assert_within(elapsed: Duration, limit: Duration, output: &Output) {
    assert!(
        elapsed < limit,
        "took {elapsed:?}, limit {limit:?}\n--- stdout\n{}--- stderr\n{}",
        stdout(output),
        stderr(output)
    );
}

// ------------------------------------------------------------ basics

#[test]
fn sc2_builds_in_dependency_order() {
    let ws = Workspace::new(
        r#"
[targets.gen]
command = ["sh", "-c", "echo 'int x;' > build/gen/x.h"]
outputs = ["build/gen/x.h"]

[targets.use]
command = ["sh", "-c", "cat build/gen/x.h > build/use.txt && echo used"]
inputs = ["build/gen/x.h"]
outputs = ["build/use.txt"]
"#,
    );
    let output = ws.build(&["use"]);
    assert_exit(&output, 0);
    assert_eq!(
        fs::read_to_string(ws.join("build/use.txt")).unwrap(),
        "int x;\n"
    );
    let out = stdout(&output);
    let gen_line = out.find("ok        gen").unwrap();
    let use_line = out.find("ok        use").unwrap();
    assert!(gen_line < use_line, "{out}");
    assert!(out.contains("used\n"));
    assert!(out.contains("build succeeded: 2 actions run"));
    assert_eq!(ws.log("use"), "used\n");
}

#[test]
fn sc11_environment_is_exactly_the_declared_one_and_stdin_is_null() {
    let ws = Workspace::new(
        r#"
[env]
LC_ALL = "C"

[targets.env]
command = ["sh", "-c", "env > build/env.txt; cat > build/stdin.txt"]
outputs = ["build/env.txt", "build/stdin.txt"]
env = { GREETING = "hello" }
"#,
    );
    let output = ws
        .command(&[])
        .env("BUILDLOOM_TEST_UNDECLARED", "leak")
        .output()
        .unwrap();
    assert_exit(&output, 0);
    let env = fs::read_to_string(ws.join("build/env.txt")).unwrap();
    assert!(env.contains("LC_ALL=C\n"), "{env}");
    assert!(env.contains("GREETING=hello\n"), "{env}");
    assert!(env.contains("PATH="), "{env}");
    assert!(!env.contains("BUILDLOOM_TEST_UNDECLARED"), "{env}");
    assert!(!env.contains("HOME="), "{env}");
    assert_eq!(fs::read_to_string(ws.join("build/stdin.txt")).unwrap(), "");
}

#[test]
fn sc12_generated_tool_is_resolved_after_its_producer_runs() {
    let ws = Workspace::new(
        r#"
[targets.tool]
command = ["sh", "-c", "printf '#!/bin/sh\necho from-tool > \"$1\"\n' > build/bin/tool && chmod +x build/bin/tool"]
outputs = ["build/bin/tool"]

[targets.use]
command = ["build/bin/tool", "build/out.txt"]
inputs = ["build/bin/tool"]
outputs = ["build/out.txt"]
"#,
    );
    let output = ws.build(&["use"]);
    assert_exit(&output, 0);
    assert_eq!(
        fs::read_to_string(ws.join("build/out.txt")).unwrap(),
        "from-tool\n"
    );
}

// ------------------------------------------------------------ pre-flight

#[test]
fn sc10_preflight_reports_every_problem_and_runs_nothing() {
    let ws = Workspace::new(
        r#"
[targets.a]
command = ["sh", "-c", "touch build/a"]
inputs = ["src/missing.c"]
outputs = ["build/a"]

[targets.b]
command = ["no-such-tool-for-buildloom"]
outputs = []

[targets.c]
command = ["sh", "-c", "touch build/c"]
outputs = ["build/c"]
"#,
    );
    let output = ws.build(&[]);
    assert_exit(&output, 1);
    let err = stderr(&output);
    assert!(
        err.contains("pre-flight failed: 2 problems found; nothing was run"),
        "{err}"
    );
    assert!(
        err.contains("a: source src/missing.c: does not exist"),
        "{err}"
    );
    assert!(
        err.contains("b: tool no-such-tool-for-buildloom: not found in PATH"),
        "{err}"
    );
    assert!(!ws.join("build/c").exists());
}

// SC13: a bare command must not be found in a workspace directory.
#[test]
fn sc13_workspace_path_entry_is_refused_at_preflight() {
    let ws = Workspace::new("");
    ws.write(
        "buildloom.toml",
        r#"
[workspace]
manifest_version = 1
output_roots = ["build"]

[env]
PATH = "build/bin:/usr/bin:/bin"

[targets.a]
command = ["sh", "-c", "touch ran"]
outputs = []
"#,
    );
    let output = ws.build(&[]);
    assert_exit(&output, 1);
    let err = stderr(&output);
    assert!(
        err.contains("a: tool sh: PATH entry \"build/bin\" is inside the workspace"),
        "{err}"
    );
    assert!(!ws.join("ran").exists());
}

#[test]
fn unknown_target_is_a_configuration_error() {
    let ws = Workspace::new("[targets.a]\ncommand = [\"true\"]\noutputs = []\n");
    let output = ws.build(&["nope"]);
    assert_exit(&output, 2);
    assert!(stderr(&output).contains("unknown target \"nope\""));
}

// ------------------------------------------------------------ lock

#[test]
fn sc9_concurrent_build_is_refused_with_exit_3() {
    let ws = Workspace::new("[targets.a]\ncommand = [\"true\"]\noutputs = []\n");
    assert_exit(&ws.build(&[]), 0);
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(ws.join(".buildloom/lock"))
        .unwrap();
    rustix::fs::flock(
        lock.as_fd(),
        rustix::fs::FlockOperation::NonBlockingLockShared,
    )
    .unwrap();
    let output = ws.build(&[]);
    assert_exit(&output, 3);
    assert!(stderr(&output).contains("workspace is busy"));
    drop(lock);
    assert_exit(&ws.build(&[]), 0);
}

#[test]
fn sc9_lock_is_held_for_the_whole_build_and_never_replaced() {
    let ws = Workspace::new(
        r#"
[targets.slow]
command = ["sh", "-c", "echo $$ > slow.pid; sleep 2"]
outputs = []
"#,
    );
    // The action's working directory is the workspace root.
    let child = ws.spawn(&[]);
    wait_for_pid(&ws.join("slow.pid"));
    let lock_ino = fs::metadata(ws.join(".buildloom/lock")).unwrap();
    let busy = ws.build(&[]);
    assert_exit(&busy, 3);
    let (output, _) = wait_with_output(child);
    assert_exit(&output, 0);
    use std::os::unix::fs::MetadataExt;
    assert_eq!(
        fs::metadata(ws.join(".buildloom/lock")).unwrap().ino(),
        lock_ino.ino()
    );
}

// ------------------------------------------------------------ scheduling

/// Actions that append `+name` when they start and `-name` when they end
/// to a shared journal, so concurrency can be reconstructed.
fn journal_targets(names: &[&str], extra: &str) -> String {
    let mut targets = String::new();
    for name in names {
        targets.push_str(&format!(
            "[targets.{name}]\ncommand = [\"sh\", \"-c\", \"echo +{name} >> journal; sleep 0.3; echo -{name} >> journal\"]\noutputs = []\n{extra}\n"
        ));
    }
    targets
}

fn max_concurrency(journal: &str) -> usize {
    let mut running = 0usize;
    let mut max = 0;
    for line in journal.lines() {
        if line.starts_with('+') {
            running += 1;
            max = max.max(running);
        } else {
            running -= 1;
        }
    }
    max
}

#[test]
fn sc1_at_most_jobs_actions_run_at_once() {
    let names = ["a1", "a2", "a3", "a4", "a5", "a6"];
    let ws = Workspace::new(&journal_targets(&names, ""));
    assert_exit(&ws.build(&["-j", "2"]), 0);
    let journal = fs::read_to_string(ws.join("journal")).unwrap();
    assert_eq!(journal.lines().count(), 12);
    assert_eq!(max_concurrency(&journal), 2, "{journal}");

    fs::remove_file(ws.join("journal")).unwrap();
    assert_exit(&ws.build(&["-j", "6"]), 0);
    let journal = fs::read_to_string(ws.join("journal")).unwrap();
    assert_eq!(max_concurrency(&journal), 6, "{journal}");
}

#[test]
fn sc2_order_edges_are_respected_with_parallelism() {
    let mut targets = journal_targets(&["first"], "");
    targets.push_str(&journal_targets(&["second"], "after = [\"first\"]"));
    targets.push_str(&journal_targets(&["third"], "after = [\"second\"]"));
    let ws = Workspace::new(&targets);
    assert_exit(&ws.build(&["-j", "8"]), 0);
    let journal = fs::read_to_string(ws.join("journal")).unwrap();
    assert_eq!(
        journal,
        "+first\n-first\n+second\n-second\n+third\n-third\n"
    );
}

#[test]
fn sc3_longest_chain_starts_first() {
    // With one job, the head of the three-action chain starts before the
    // independent action, although its name sorts later.
    let mut targets = journal_targets(&["a_short"], "");
    targets.push_str(&journal_targets(&["z1"], ""));
    targets.push_str(&journal_targets(&["z2"], "after = [\"z1\"]"));
    targets.push_str(&journal_targets(&["z3"], "after = [\"z2\"]"));
    let ws = Workspace::new(&targets);
    assert_exit(&ws.build(&["-j", "1"]), 0);
    let journal = fs::read_to_string(ws.join("journal")).unwrap();
    assert!(journal.starts_with("+z1\n"), "{journal}");
}

#[test]
fn jobs_must_be_positive() {
    let ws = Workspace::new("[targets.a]\ncommand = [\"true\"]\noutputs = []\n");
    assert_exit(&ws.build(&["-j", "0"]), 2);
}

// ------------------------------------------------------------ failure policy

// PS13: A fails while sibling B runs; B completes; C never starts.
#[test]
fn ps13_stop_on_failure_lets_running_siblings_finish() {
    let ws = Workspace::new(
        r#"
[targets.a_fail]
command = ["sh", "-c", "sleep 0.2; echo broken; exit 1"]
outputs = []

[targets.b_slow]
command = ["sh", "-c", "sleep 1; echo done > build/b"]
outputs = ["build/b"]

[targets.c_later]
command = ["sh", "-c", "touch build/c"]
outputs = ["build/c"]
"#,
    );
    let output = ws.build(&["-j", "2"]);
    assert_exit(&output, 1);
    let out = stdout(&output);
    assert!(
        out.contains("FAILED    a_fail: exited with code 1"),
        "{out}"
    );
    assert!(out.contains("broken\n"), "{out}");
    assert!(out.contains("ok        b_slow"), "{out}");
    assert!(
        out.contains("build failed: 1 succeeded, 1 failed, 1 not started"),
        "{out}"
    );
    assert!(ws.join("build/b").exists());
    assert!(!ws.join("build/c").exists());
    // The independent reader: B is recorded, A and C are not.
    assert!(ws.has_record("b_slow"));
    assert!(!ws.has_record("a_fail") && !ws.has_record("c_later"));
    assert_eq!(ws.outcome("b_slow").as_deref(), Some("succeeded"));
    assert_eq!(ws.outcome("c_later").as_deref(), Some("not_started"));
}

#[test]
fn sc4_keep_going_runs_independent_actions_and_skips_dependents() {
    let ws = Workspace::new(
        r#"
[targets.a_fail]
command = ["sh", "-c", "exit 2"]
outputs = ["build/a"]

[targets.b_dep]
command = ["sh", "-c", "touch build/b"]
inputs = ["build/a"]
outputs = ["build/b"]

[targets.c_order]
command = ["sh", "-c", "touch build/c"]
outputs = ["build/c"]
after = ["a_fail"]

[targets.d_free]
command = ["sh", "-c", "sleep 0.3; touch build/d"]
outputs = ["build/d"]
"#,
    );
    let output = ws.build(&["-j", "1", "-k"]);
    assert_exit(&output, 1);
    let out = stdout(&output);
    assert!(
        out.contains("build failed: 1 succeeded, 1 failed, 2 skipped"),
        "{out}"
    );
    assert!(ws.join("build/d").exists());
    assert!(!ws.join("build/b").exists());
    assert!(!ws.join("build/c").exists());
}

#[test]
fn sc5_failed_action_discards_outputs_including_stale_ones() {
    let ws = Workspace::new(
        r#"
[targets.a]
command = ["sh", "-c", "echo partial > build/a; exit 1"]
outputs = ["build/a", "build/stale"]
"#,
    );
    ws.write("build/stale", "from an earlier build");
    let output = ws.build(&[]);
    assert_exit(&output, 1);
    assert!(!ws.join("build/a").exists());
    assert!(!ws.join("build/stale").exists());
}

// ------------------------------------------------------------ output checks

#[test]
fn sc6_missing_hard_linked_and_symlinked_outputs_fail() {
    let ws = Workspace::new(
        r#"
[targets.missing]
command = ["true"]
outputs = ["build/m"]

[targets.linked]
command = ["sh", "-c", "echo x > build/l && ln build/l build/l2"]
outputs = ["build/l"]

[targets.symlinked]
command = ["sh", "-c", "ln -s ../keep.txt build/s"]
outputs = ["build/s"]
"#,
    );
    ws.write("keep.txt", "keep");
    let output = ws.build(&["-k"]);
    assert_exit(&output, 1);
    let out = stdout(&output);
    assert!(
        out.contains("missing: output build/m was not produced"),
        "{out}"
    );
    assert!(
        out.contains("linked: output build/l has 2 hard links"),
        "{out}"
    );
    assert!(
        out.contains("symlinked: output build/s is a symbolic link, not a regular file"),
        "{out}"
    );
    // Discarded: the link itself, never its target or the other hard link.
    assert!(!ws.join("build/l").exists());
    assert!(ws.join("build/l2").exists());
    assert!(fs::symlink_metadata(ws.join("build/s")).is_err());
    assert_eq!(fs::read_to_string(ws.join("keep.txt")).unwrap(), "keep");
}

#[test]
fn sc7_directory_at_output_path_fails_before_spawning() {
    let ws = Workspace::new(
        r#"
[targets.a]
command = ["sh", "-c", "touch ran"]
outputs = ["build/a"]
"#,
    );
    ws.write("build/a/inside", "precious");
    let output = ws.build(&[]);
    assert_exit(&output, 1);
    assert!(
        stdout(&output).contains("cannot clear output"),
        "{}",
        stdout(&output)
    );
    assert!(!ws.join("ran").exists());
    assert_eq!(
        fs::read_to_string(ws.join("build/a/inside")).unwrap(),
        "precious"
    );
}

#[test]
fn sc8_hard_linked_log_file_aborts_without_touching_the_other_file() {
    let ws = Workspace::new("[targets.a]\ncommand = [\"echo\", \"hi\"]\noutputs = []\n");
    assert_exit(&ws.build(&[]), 0);
    fs::remove_file(ws.join(".buildloom/logs/a.log")).unwrap();
    ws.write("victim", "precious");
    fs::hard_link(ws.join("victim"), ws.join(".buildloom/logs/a.log")).unwrap();
    let output = ws.build(&[]);
    assert_exit(&output, 1);
    let out = stdout(&output);
    assert!(out.contains("hard links"), "{out}");
    assert!(out.contains("build aborted"), "{out}");
    assert_eq!(fs::read_to_string(ws.join("victim")).unwrap(), "precious");
}

// ------------------------------------------------------------ supervision

// PS1: a background child outlives the leader.
#[test]
fn ps1_lingering_background_process_fails_and_is_killed() {
    let ws = Workspace::new(
        r#"
[targets.a]
command = ["sh", "-c", "sleep 30 & echo $! > bg.pid; exit 0"]
outputs = []
"#,
    );
    let start = Instant::now();
    let output = ws.build(&[]);
    let elapsed = start.elapsed();
    assert_exit(&output, 1);
    assert!(
        stdout(&output).contains("processes were still running after the command exited"),
        "{}",
        stdout(&output)
    );
    assert!(elapsed < Duration::from_secs(4), "took {elapsed:?}");
    let pid = wait_for_pid(&ws.join("bg.pid"));
    assert!(!process_alive(pid), "background process {pid} survived");
    assert!(!ws.has_record("a"));
    assert_eq!(ws.outcome("a").as_deref(), Some("failed"));
}

// PS2: the late output of a lingering child never appears.
#[test]
fn ps2_lingering_child_output_does_not_hang_the_build() {
    let ws = Workspace::new(
        r#"
[targets.a]
command = ["sh", "-c", "(sleep 30; echo late) & echo done"]
outputs = []
"#,
    );
    let start = Instant::now();
    let output = ws.build(&[]);
    assert_exit(&output, 1);
    assert!(start.elapsed() < Duration::from_secs(4));
    let log = ws.log("a");
    assert!(log.contains("done"), "{log}");
    assert!(!log.contains("late"), "{log}");
}

// PS3: a background child would write the output after the leader exits.
#[test]
fn ps3_output_written_by_lingering_child_is_discarded() {
    let ws = Workspace::new(
        r#"
[targets.a]
command = ["sh", "-c", "(sleep 0.3; echo late > build/out) & exit 0"]
outputs = ["build/out"]
"#,
    );
    let output = ws.build(&[]);
    assert_exit(&output, 1);
    std::thread::sleep(Duration::from_millis(500));
    assert!(!ws.join("build/out").exists());
    assert!(!ws.has_record("a"));
}

/// Peak RSS of a finished child, in KiB, via wait4.
fn wait_peak_rss(child: &mut Child) -> (i32, i64) {
    let mut status = 0;
    // SAFETY: zeroed rusage is a valid value; wait4 fills it in.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: waits for a child this test spawned and has not waited for.
    let pid = unsafe { libc::wait4(child.id() as i32, &mut status, 0, &mut usage) };
    assert_eq!(pid, child.id() as i32);
    (libc::WEXITSTATUS(status), usage.ru_maxrss)
}

// PS4: 64 MiB of output.
#[test]
fn ps4_large_output_streams_to_log_with_bounded_memory() {
    let ws = Workspace::new(
        r#"
[targets.big]
command = ["sh", "-c", "head -c 67108864 /dev/zero | tr '\\0' 'x'"]
outputs = []
"#,
    );
    let mut child = ws
        .command(&[])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let (code, peak_kib) = wait_peak_rss(&mut child);
    assert_eq!(code, 0);
    let log = fs::metadata(ws.join(".buildloom/logs/big.log")).unwrap();
    assert_eq!(log.len(), 64 * 1024 * 1024);
    let mut bytes = Vec::new();
    fs::File::open(ws.join(".buildloom/logs/big.log"))
        .unwrap()
        .read_to_end(&mut bytes)
        .unwrap();
    assert!(bytes.iter().all(|&b| b == b'x'));
    // The capture is 1 MiB; the whole output never sits in memory.
    assert!(peak_kib < 32 * 1024, "peak RSS {peak_kib} KiB");

    let output = ws.build(&[]);
    let out = stdout(&output);
    assert!(
        out.contains("[output truncated: showed 1048576 of 67108864 bytes; full output in .buildloom/logs/big.log]"),
        "{}",
        &out[out.len().saturating_sub(300)..]
    );
}

// PS5: parallel output stays in contiguous blocks.
#[test]
fn ps5_parallel_output_blocks_are_contiguous() {
    let mut targets = String::new();
    for c in ["p", "q", "r", "s"] {
        targets.push_str(&format!(
            "[targets.{c}]\ncommand = [\"sh\", \"-c\", \"head -c 2097152 /dev/zero | tr '\\\\0' '{c}'\"]\noutputs = []\n\n"
        ));
    }
    let ws = Workspace::new(&targets);
    let output = ws.build(&["-j", "4"]);
    assert_exit(&output, 0);
    // Every action's captured output (1 MiB of its letter) must appear
    // as one uninterrupted run.
    let mut runs = Vec::new();
    let mut start = 0;
    let out = &output.stdout;
    for i in 1..=out.len() {
        if i == out.len() || out[i] != out[start] {
            if i - start >= 1000 {
                runs.push((out[start], i - start));
            }
            start = i;
        }
    }
    let mut letters: Vec<u8> = runs.iter().map(|&(c, _)| c).collect();
    letters.sort_unstable();
    assert_eq!(letters, b"pqrs", "runs: {runs:?}");
    assert!(
        runs.iter().all(|&(_, len)| len == 1024 * 1024),
        "runs: {runs:?}"
    );
}

/// Starts a build whose action writes its shell PID to `pid` and then
/// runs `script`; returns the child and the action leader's PID.
fn start_and_wait(ws: &Workspace, script: &str) -> (Child, u32) {
    ws.write(
        "buildloom.toml",
        &format!(
            "[workspace]\nmanifest_version = 1\noutput_roots = [\"build\"]\npass_env = [\"PATH\"]\n\n[targets.a]\ncommand = [\"sh\", \"-c\", '''echo $$ > leader.pid; {script}''']\noutputs = [\"build/a\"]\n"
        ),
    );
    let child = ws.spawn(&[]);
    let leader = wait_for_pid(&ws.join("leader.pid"));
    // Let the script get past its setup.
    std::thread::sleep(Duration::from_millis(300));
    (child, leader)
}

fn assert_group_gone(pgid: u32) {
    let members = scan_process_group(pgid).unwrap();
    assert!(members.is_empty(), "group {pgid} still has {members:?}");
}

// PS6: the action ignores SIGTERM; SIGINT to BuildLoom.
#[test]
fn ps6_interrupt_kills_action_ignoring_term() {
    let ws = Workspace::new("");
    let (child, leader) = start_and_wait(&ws, r#"trap "" TERM; echo partial > build/a; sleep 60"#);
    kill(child.id(), libc::SIGINT);
    let (output, elapsed) = wait_with_output(child);
    assert_exit(&output, 130);
    // The action is killed when the grace period ends.
    assert_within(elapsed, grace() + Duration::from_secs(3), &output);
    assert!(
        stdout(&output).contains("cancelled a"),
        "{}",
        stdout(&output)
    );
    assert!(stdout(&output).contains("build interrupted"));
    assert!(stderr(&output).contains("SIGINT: stopping running actions"));
    assert_group_gone(leader);
    assert!(!ws.join("build/a").exists());
    assert!(!ws.has_record("a"));
    assert_eq!(ws.outcome("a").as_deref(), Some("cancelled"));
}

// PS6 with SIGTERM and a second interrupt that skips the grace period.
#[test]
fn ps6_sigterm_exits_143_and_second_interrupt_forces() {
    let ws = Workspace::new("");
    let (child, leader) = start_and_wait(&ws, r#"trap "" TERM; sleep 60"#);
    let start = Instant::now();
    kill(child.id(), libc::SIGTERM);
    std::thread::sleep(Duration::from_millis(200));
    kill(child.id(), libc::SIGTERM);
    let (output, _) = wait_with_output(child);
    let elapsed = start.elapsed();
    assert_exit(&output, 143);
    assert!(
        stderr(&output).contains("killing running actions now"),
        "{}",
        stderr(&output)
    );
    // Without the second signal the action, which ignores SIGTERM, would
    // be killed only when the grace period ends.
    assert_within(elapsed, grace(), &output);
    assert_group_gone(leader);
}

// PS7: the leader honours SIGTERM but a grandchild ignores it.
#[test]
fn ps7_grandchild_ignoring_term_is_killed() {
    let ws = Workspace::new("");
    let (child, leader) = start_and_wait(&ws, r#"(trap "" TERM; sleep 60) & wait"#);
    kill(child.id(), libc::SIGINT);
    let (output, elapsed) = wait_with_output(child);
    assert_exit(&output, 130);
    // The grandchild is killed when the grace period ends.
    assert_within(elapsed, grace() + Duration::from_secs(3), &output);
    assert_group_gone(leader);
}

// PS8: a stopped action is continued so it can act on SIGTERM.
#[test]
fn ps8_stopped_action_is_terminated() {
    let ws = Workspace::new("");
    let (child, leader) = start_and_wait(&ws, "kill -STOP $$");
    kill(child.id(), libc::SIGINT);
    let (output, elapsed) = wait_with_output(child);
    assert_exit(&output, 130);
    // SIGCONT lets the shell die from SIGTERM before the grace period ends;
    // a stopped shell would only be killed at its end.
    assert_within(elapsed, grace(), &output);
    assert_group_gone(leader);
}

// PS9: a process that left the group holds the output pipe.
#[test]
fn ps9_escaped_process_holding_pipe_fails_after_deadline() {
    let ws = Workspace::new(
        r#"
[targets.a]
command = ["sh", "-c", "setsid sh -c 'echo $$ > escaped.pid; exec sleep 30' & sleep 0.3"]
outputs = []
"#,
    );
    let start = Instant::now();
    let output = ws.build(&[]);
    let elapsed = start.elapsed();
    let escaped = wait_for_pid(&ws.join("escaped.pid"));
    kill(escaped, libc::SIGKILL);
    assert_exit(&output, 1);
    assert!(
        stdout(&output)
            .contains("a process outside the action's process group kept its output open"),
        "{}",
        stdout(&output)
    );
    assert!(
        elapsed >= Duration::from_secs(2) && elapsed < Duration::from_secs(5),
        "took {elapsed:?}"
    );
}

// PS10: an escaped process that does not hold the pipe is not detected.
#[test]
fn ps10_escaped_process_without_pipe_is_a_known_limitation() {
    let ws = Workspace::new(
        r#"
[targets.a]
command = ["sh", "-c", "setsid sh -c 'echo $$ > escaped.pid; exec sleep 30' >/dev/null 2>&1 & sleep 0.3"]
outputs = []
"#,
    );
    let output = ws.build(&[]);
    let escaped = wait_for_pid(&ws.join("escaped.pid"));
    let survived = process_alive(escaped);
    kill(escaped, libc::SIGKILL);
    assert_exit(&output, 0);
    assert!(
        survived,
        "documented limitation: the escaped process is not tracked"
    );
}

// PS11: the leader dies from a signal.
#[test]
fn ps11_leader_killed_by_signal_fails_and_discards_outputs() {
    let ws = Workspace::new(
        r#"
[targets.a]
command = ["sh", "-c", "echo x > build/a; kill -SEGV $$"]
outputs = ["build/a"]
"#,
    );
    let output = ws.build(&[]);
    assert_exit(&output, 1);
    assert!(
        stdout(&output).contains("killed by signal 11"),
        "{}",
        stdout(&output)
    );
    assert!(!ws.join("build/a").exists());
}

// PS14: BuildLoom's stdout is closed early.
#[test]
fn ps14_closed_stdout_does_not_panic() {
    let mut targets = String::new();
    for i in 0..20 {
        targets.push_str(&format!(
            "[targets.t{i}]\ncommand = [\"sh\", \"-c\", \"seq 1 2000\"]\noutputs = []\n\n"
        ));
    }
    let ws = Workspace::new(&targets);
    let mut child = ws.spawn(&["-j", "4"]);
    let mut first = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut first)
        .unwrap();
    // The reader is dropped here, closing the pipe.
    let output = child.wait_with_output().unwrap();
    assert_exit(&output, 0);
    assert!(!stderr(&output).contains("panicked"), "{}", stderr(&output));
}
