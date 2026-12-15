//! End-to-end tests over the example C workspace in `examples/calc`, built
//! with the host's `cc` and `ar`. Each test works on its own copy of the
//! example. Case IDs refer to docs/TESTING.md.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_buildloom");

/// The toolchain the example needs, or a reason to skip.
fn toolchain() -> Result<(), String> {
    for tool in ["cc", "ar"] {
        match Command::new(tool).arg("--version").output() {
            Ok(output) if output.status.success() => {}
            _ => return Err(format!("`{tool}` is not available")),
        }
    }
    Ok(())
}

macro_rules! require_toolchain {
    () => {
        if let Err(reason) = toolchain() {
            eprintln!("SKIPPED: {reason}");
            return;
        }
    };
}

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        if name == "build" || name == ".buildloom" {
            continue;
        }
        let target = to.join(&name);
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).unwrap();
        }
    }
}

struct Example {
    dir: TempDir,
}

impl Example {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/calc");
        copy_tree(&source, dir.path());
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

    /// Runs and expects exit code `code`; returns stdout.
    fn expect(&self, code: i32, args: &[&str]) -> String {
        let output = self.run(args);
        assert_eq!(
            output.status.code(),
            Some(code),
            "buildloom {args:?}\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    /// Builds everything, tests included.
    fn build(&self, extra: &[&str]) -> String {
        let mut args = vec!["build", "all", "check"];
        args.extend_from_slice(extra);
        self.expect(0, &args)
    }

    fn edit(&self, rel: &str, from: &str, to: &str) {
        let path = self.join(rel);
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains(from), "{rel} does not contain {from:?}");
        fs::write(&path, text.replacen(from, to, 1)).unwrap();
    }

    fn exec(&self, program: &str, args: &[&str]) -> String {
        let output = Command::new(self.join(program))
            .args(args)
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    /// Every file under build/, with its contents and executable bit.
    fn snapshot(&self) -> BTreeMap<String, (Vec<u8>, bool)> {
        fn walk(dir: &Path, base: &Path, out: &mut BTreeMap<String, (Vec<u8>, bool)>) {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, base, out);
                } else {
                    let rel = path
                        .strip_prefix(base)
                        .unwrap()
                        .to_string_lossy()
                        .into_owned();
                    let executable = fs::metadata(&path).unwrap().permissions().mode() & 0o111 != 0;
                    out.insert(rel, (fs::read(&path).unwrap(), executable));
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(&self.join("build"), self.dir.path(), &mut out);
        out
    }
}

/// The actions that ran successfully in a build with this output.
fn ran(out: &str) -> BTreeSet<String> {
    out.lines()
        .filter_map(|line| line.split_once("] ok        "))
        .map(|(_, rest)| rest.split(" (").next().unwrap().to_owned())
        .collect()
}

fn set(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|s| (*s).to_owned()).collect()
}

const EVERY_ACTION: usize = 20;

// E2E1: a build from scratch produces working libraries, executables and
// passing tests.
#[test]
fn e2e1_clean_build_produces_working_programs() {
    require_toolchain!();
    let ex = Example::new();
    let out = ex.build(&[]);
    assert!(
        out.contains(&format!(
            "build succeeded: {EVERY_ACTION} actions run, 0 up to date"
        )),
        "{out}"
    );
    assert!(out.contains("test_util: 16 checks, 0 failed"), "{out}");
    assert!(out.contains("test_core: 23 checks, 0 failed"), "{out}");
    assert!(out.contains("check_calc: 15 cases, 0 failed"), "{out}");
    assert_eq!(
        ex.exec("build/bin/calc", &["1 + 2 * 3", "2 ^ 0.5"]),
        "7\n1.4142135623731\n"
    );
    let ops = ex.exec("build/bin/opsinfo", &[]);
    assert_eq!(ops.lines().count(), 7, "{ops}");
    assert!(
        ops.contains("^       pow   3           right  exponentiation"),
        "{ops}"
    );
    // The executables load the shared library through their rpath.
    let ldd = Command::new("ldd").arg(ex.join("build/bin/calc")).output();
    if let Ok(ldd) = ldd {
        let text = String::from_utf8_lossy(&ldd.stdout);
        assert!(text.contains("build/bin/../lib/libcore.so"), "{text}");
    }
}

// E2E2: nothing runs when nothing changed, and outputs are untouched.
#[test]
fn e2e2_unchanged_rebuild_runs_nothing() {
    require_toolchain!();
    let ex = Example::new();
    ex.build(&[]);
    let before = ex.snapshot();
    let mtime = fs::metadata(ex.join("build/bin/calc"))
        .unwrap()
        .modified()
        .unwrap();
    let out = ex.build(&[]);
    assert!(
        out.contains(&format!("0 actions run, {EVERY_ACTION} up to date")),
        "{out}"
    );
    assert_eq!(ex.snapshot(), before);
    assert_eq!(
        fs::metadata(ex.join("build/bin/calc"))
            .unwrap()
            .modified()
            .unwrap(),
        mtime
    );
    let explained = ex.expect(0, &["explain", "all", "check"]);
    assert!(
        explained.ends_with(&format!(
            "{EVERY_ACTION} actions: {EVERY_ACTION} up to date\n"
        )),
        "{explained}"
    );
}

// E2E3: an edit recompiles exactly what depends on it; identical objects
// stop the cascade.
#[test]
fn e2e3_selective_recompilation() {
    require_toolchain!();
    let ex = Example::new();
    ex.build(&[]);

    // A source used by one executable only.
    ex.edit("app/opsinfo.c", "\"description\"", "\"meaning\"");
    assert_eq!(ran(&ex.build(&[])), set(&["opsinfo_o", "opsinfo"]));
    assert!(
        ex.exec("build/bin/opsinfo", &[])
            .starts_with("symbol  name  precedence  assoc  meaning")
    );

    // A comment in a widely included header: every includer recompiles to
    // an identical object, and nothing is relinked or retested.
    ex.edit(
        "libcore/include/core.h",
        "/* libcore:",
        "/* Public interface. */\n/* libcore:",
    );
    assert_eq!(
        ran(&ex.build(&[])),
        set(&[
            "core_eval_o",
            "core_ops_o",
            "core_ops_table_o",
            "calc_o",
            "opsinfo_o",
            "test_core_o",
        ])
    );

    // A static-library source: the archive, the shared library that bundles
    // it, the programs linked against that library (relinked to identical
    // bytes), and every test that uses either library.
    ex.edit(
        "libutil/src/numscan.c",
        "char buffer[64];",
        "char buffer[80];",
    );
    assert_eq!(
        ran(&ex.build(&[])),
        set(&[
            "util_numscan_o",
            "libutil",
            "libcore",
            "test_util",
            "check_util",
            "calc",
            "opsinfo",
            "test_core",
            "check_core",
            "check_calc",
        ])
    );
}

// E2E4: a generator rerun with identical output stops the cascade; a real
// change reaches only the consumers of the file that changed.
#[test]
fn e2e4_identical_generator_output() {
    require_toolchain!();
    let ex = Example::new();
    ex.build(&[]);

    ex.edit(
        "schema/ops.def",
        "# Binary operators",
        "# The binary operators",
    );
    let explained = ex.expect(0, &["explain", "all", "check"]);
    assert!(
        explained.contains("gen_ops: will run\n  because: source changed: schema/ops.def"),
        "{explained}"
    );
    assert!(
        explained.contains("core_ops_o: may run\n  pending: build/gen/ops.h from gen_ops (currently matches this action's record)"),
        "{explained}"
    );
    assert_eq!(ran(&ex.build(&[])), set(&["gen_ops"]));
    let last = ex.expect(0, &["explain", "--last", "all", "check"]);
    assert!(
        last.contains("core_ops_table_o: up to date\n  build/gen/ops_table.c regenerated identically by gen_ops; skipped"),
        "{last}"
    );

    // Rebuilding the generator itself to an identical binary.
    ex.edit(
        "tools/genops/genops.c",
        "/*\n * genops:",
        "/*\n * Code generator.\n * genops:",
    );
    assert_eq!(ran(&ex.build(&[])), set(&["genops"]));

    // A description changes the table source but not the header.
    ex.edit("schema/ops.def", "multiplication", "product");
    let out = ex.build(&[]);
    let actions = ran(&out);
    assert!(
        actions.contains("gen_ops") && actions.contains("core_ops_table_o"),
        "{out}"
    );
    assert!(
        !actions.contains("core_ops_o") && !actions.contains("opsinfo_o"),
        "{out}"
    );
    assert!(
        ex.exec("build/bin/opsinfo", &[])
            .contains("*       mul   2           left   product")
    );
}

// E2E5: a compile error fails that action only; independent work goes on
// with -k; fixing the error recovers to the same result as a clean build.
#[test]
fn e2e5_failed_compilation_and_recovery() {
    require_toolchain!();
    let ex = Example::new();
    ex.build(&[]);
    let good = ex.snapshot();

    ex.edit(
        "libcore/src/eval.c",
        "p->pos++;\n        if (!parse_expression(p, 1",
        "p->pos++\n        if (!parse_expression(p, 1",
    );
    ex.edit(
        "libutil/src/numscan.c",
        "char buffer[64];",
        "char buffer[72];",
    );
    let out = ex.expect(1, &["build", "all", "check", "-k"]);
    assert!(
        out.contains("FAILED    core_eval_o: exited with code 1"),
        "{out}"
    );
    assert!(
        out.contains("eval.c"),
        "the compiler's message is shown: {out}"
    );
    assert!(out.contains("skipped"), "{out}");
    let first = ran(&out);
    assert!(
        first.contains("util_numscan_o") && first.contains("check_util"),
        "{out}"
    );
    assert!(
        !first.contains("libcore") && !first.contains("calc"),
        "{out}"
    );
    assert!(!ex.join("build/obj/core/eval.o").exists());
    // The old library is still in place but stale, and known to be.
    let explained = ex.expect(0, &["explain", "all", "check"]);
    assert!(
        explained
            .contains("core_eval_o: will run\n  because: no record of a previous successful run"),
        "{explained}"
    );

    ex.edit(
        "libcore/src/eval.c",
        "p->pos++\n        if (!parse_expression(p, 1",
        "p->pos++;\n        if (!parse_expression(p, 1",
    );
    ex.edit(
        "libutil/src/numscan.c",
        "char buffer[72];",
        "char buffer[64];",
    );
    let out = ex.build(&[]);
    assert!(ran(&out).contains("core_eval_o"), "{out}");
    assert_eq!(ex.snapshot(), good);
    assert!(ex.build(&[]).contains("0 actions run"));
}

// E2E6: with several jobs, independent actions overlap, and the result is
// identical to a one-job build.
#[test]
fn e2e6_parallel_build_matches_serial_build() {
    require_toolchain!();
    let ex = Example::new();
    let out = ex.build(&["-j", "8", "-v"]);
    let first_done = out.find("] ok ").unwrap();
    let started_before =
        out[..first_done].matches("\nstart ").count() + usize::from(out.starts_with("start "));
    assert!(started_before >= 2, "no overlap with -j8:\n{out}");
    let parallel = ex.snapshot();

    ex.expect(0, &["clean"]);
    ex.build(&["-j", "1"]);
    assert_eq!(ex.snapshot(), parallel);
}

// E2E7: after a series of edits built incrementally, the outputs are
// byte-identical to a clean build of the same sources at the same path.
#[test]
fn e2e7_incremental_equals_clean_build() {
    require_toolchain!();
    let ex = Example::new();
    ex.build(&[]);
    ex.edit(
        "schema/ops.def",
        "remainder of truncated division",
        "remainder",
    );
    ex.build(&["-j", "4"]);
    ex.edit(
        "app/calc.c",
        "error: %s at column %zu",
        "error: %s at column %zu (calc)",
    );
    ex.edit(
        "tests/calc_cases.txt",
        "at column 3\n",
        "at column 3 (calc)\n",
    );
    ex.edit(
        "tests/calc_cases.txt",
        "at column 7\n",
        "at column 7 (calc)\n",
    );
    ex.edit(
        "tests/calc_cases.txt",
        "at column 6\n",
        "at column 6 (calc)\n",
    );
    ex.edit(
        "tests/calc_cases.txt",
        "at column 4\n",
        "at column 4 (calc)\n",
    );
    ex.build(&[]);
    ex.edit(
        "libutil/src/numscan.c",
        "char buffer[64];",
        "char buffer[80];",
    );
    ex.build(&["-j", "2"]);
    let incremental = ex.snapshot();

    ex.expect(0, &["clean", "--state"]);
    assert!(ex.snapshot().is_empty());
    let out = ex.build(&[]);
    assert!(
        out.contains(&format!("{EVERY_ACTION} actions run")),
        "{out}"
    );
    assert_eq!(ex.snapshot(), incremental);
}

// E2E8: a stamped test declares the shared library it loads. A library-only
// change relinks the executable to identical bytes, and the test still
// runs again.
#[test]
fn e2e8_tests_track_their_runtime_shared_library() {
    require_toolchain!();
    let ex = Example::new();
    ex.build(&[]);
    let calc = fs::read(ex.join("build/bin/calc")).unwrap();
    ex.edit(
        "libcore/src/eval.c",
        "#define MAX_DEPTH 200",
        "#define MAX_DEPTH 300",
    );
    let out = ex.build(&["-v"]);
    assert_eq!(fs::read(ex.join("build/bin/calc")).unwrap(), calc);
    let actions = ran(&out);
    assert!(
        actions.contains("check_calc") && actions.contains("check_core"),
        "{out}"
    );
    assert!(!actions.contains("check_util"), "{out}");
    assert!(
        out.contains("start   check_calc: sh tests/run_calc.sh build/bin/calc tests/calc_cases.txt\n  because: generated input changed: build/lib/libcore.so (from libcore)\n"),
        "{out}"
    );
}

// E2E9: a failing test fails the build, is not recorded, and runs until it
// passes.
#[test]
fn e2e9_failing_test_reruns_until_it_passes() {
    require_toolchain!();
    let ex = Example::new();
    ex.build(&[]);
    ex.edit("tests/calc_cases.txt", "2 ^ 10 => 1024", "2 ^ 10 => 1000");
    let out = ex.expect(1, &["build", "check"]);
    assert!(
        out.contains("FAIL: 2 ^ 10\n  expected: 1000\n  actual:   1024"),
        "{out}"
    );
    assert!(
        out.contains("FAILED    check_calc: exited with code 1"),
        "{out}"
    );
    ex.expect(1, &["build", "check"]);
    ex.edit("tests/calc_cases.txt", "2 ^ 10 => 1000", "2 ^ 10 => 1024");
    assert_eq!(ran(&ex.build(&[])), set(&["check_calc"]));
}

// E2E10: clean empties the output root and a targeted clean rebuilds only
// what it removed.
#[test]
fn e2e10_clean_and_rebuild() {
    require_toolchain!();
    let ex = Example::new();
    ex.build(&[]);
    let out = ex.expect(0, &["clean", "calc"]);
    assert!(
        out.contains("clean: removed 1 file, 0 directories and 1 record"),
        "{out}"
    );
    assert_eq!(ran(&ex.build(&[])), set(&["calc"]));
    let out = ex.expect(0, &["clean"]);
    assert!(!out.contains("foreign"), "{out}");
    assert!(ex.snapshot().is_empty());
    assert_eq!(fs::read_dir(ex.join("build")).unwrap().count(), 0);
}
