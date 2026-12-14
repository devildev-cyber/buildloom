//! The filesystem contract, exercised against real symlinks, hard links,
//! FIFOs, sockets and mounts. Case IDs refer to docs/TESTING.md.

use std::fs;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use buildloom::fsops::{self, Cleared, FileKind, FsError, Root, SourceError};
use buildloom::path::WorkspacePath;
use buildloom::platform::{self, CaseSensitivity};
use buildloom::preflight::{self, SourceProblem};
use buildloom::project::Project;
use buildloom::statedir::{RemovableStateFile, StateDir, StateDirError, StateFile};
use rustix::fs::{CWD, Mode, mkfifoat};
use tempfile::TempDir;

fn wp(s: &str) -> WorkspacePath {
    WorkspacePath::parse(s).unwrap()
}

/// A temporary workspace with a manifest and helpers to create files.
struct Workspace {
    dir: TempDir,
}

impl Workspace {
    fn new(manifest: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("buildloom.toml"), manifest).unwrap();
        Self { dir }
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn file(&self, rel: &str, contents: &str) -> PathBuf {
        let path = self.path().join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, contents).unwrap();
        path
    }

    fn dir(&self, rel: &str) -> PathBuf {
        let path = self.path().join(rel);
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn symlink(&self, rel: &str, target: impl AsRef<Path>) {
        let path = self.path().join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        symlink(target, path).unwrap();
    }

    fn project(&self) -> Project {
        Project::load(self.path()).unwrap()
    }

    fn root(&self) -> Root {
        Root::open(self.path()).unwrap()
    }

    /// Pre-flight source problems for the default selection.
    fn source_problems(&self) -> Vec<SourceProblem> {
        let project = self.project();
        let closure = project.closure(&[]).unwrap();
        preflight::check_sources(&self.root(), &project, &closure).unwrap()
    }
}

/// A consumer reading a lexical source `include/ops.h`, with a producer of
/// `build/gen/ops.h`, so that aliasing between the two can be staged.
const ALIAS_MANIFEST: &str = r#"
[workspace]
manifest_version = 1
output_roots = ["build"]

[targets.gen]
command = ["gen"]
outputs = ["build/gen/ops.h"]

[targets.consumer]
command = ["cc"]
inputs = ["src/main.c"]
implicit_inputs = ["include/ops.h"]
outputs = ["build/main.o"]
"#;

fn alias_workspace() -> Workspace {
    let ws = Workspace::new(ALIAS_MANIFEST);
    ws.file("src/main.c", "int main(void) { return 0; }\n");
    ws.file("build/gen/ops.h", "#define OPS 1\n");
    ws
}

fn single_problem(ws: &Workspace) -> SourceError {
    let problems = ws.source_problems();
    assert_eq!(problems.len(), 1, "{problems:#?}");
    assert_eq!(problems[0].path, wp("include/ops.h"));
    assert_eq!(problems[0].action.as_str(), "consumer");
    problems[0].error.clone()
}

// ------------------------------------------------------------ sources

#[test]
fn plain_sources_pass_and_read_the_checked_file() {
    let ws = alias_workspace();
    ws.file("include/ops.h", "#define LOCAL 1\n");
    assert!(ws.source_problems().is_empty());

    let root = ws.root();
    let source = fsops::observe_source(
        &root,
        &wp("include/ops.h"),
        &[wp("build")],
        &Default::default(),
    )
    .unwrap();
    let mut text = String::new();
    source
        .open_read()
        .unwrap()
        .read_to_string(&mut text)
        .unwrap();
    assert_eq!(text, "#define LOCAL 1\n");
}

#[test]
fn symlinked_source_inside_workspace_is_allowed() {
    let ws = alias_workspace();
    ws.file("vendor/ops.h", "#define VENDOR 1\n");
    ws.symlink("include/ops.h", "../vendor/ops.h");
    assert!(ws.source_problems().is_empty());
    let source = fsops::observe_source(
        &ws.root(),
        &wp("include/ops.h"),
        &[wp("build")],
        &Default::default(),
    )
    .unwrap();
    assert!(source.real_path().ends_with("vendor/ops.h"));
}

#[test]
fn fs1_source_symlink_into_output_root() {
    let ws = alias_workspace();
    ws.symlink("include/ops.h", "../build/gen/ops.h");
    assert!(matches!(
        single_problem(&ws),
        SourceError::AliasesOutputRoot { root, target } if root == wp("build") && target == "build/gen/ops.h"
    ));
}

#[test]
fn fs2_symlinked_ancestor_into_output_root() {
    let ws = alias_workspace();
    ws.symlink("include", "build/gen");
    assert!(matches!(
        single_problem(&ws),
        SourceError::AliasesOutputRoot { .. }
    ));
}

#[test]
fn fs4_source_symlink_outside_workspace() {
    let ws = alias_workspace();
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("ops.h"), "x").unwrap();
    ws.symlink("include/ops.h", outside.path().join("ops.h"));
    assert!(matches!(
        single_problem(&ws),
        SourceError::OutsideWorkspace { .. }
    ));
}

#[test]
fn fs5_dangling_symlink_is_missing() {
    let ws = alias_workspace();
    ws.symlink("include/ops.h", "../nowhere.h");
    assert_eq!(single_problem(&ws), SourceError::Missing);
}

#[test]
fn missing_source_is_reported() {
    let ws = alias_workspace();
    assert_eq!(single_problem(&ws), SourceError::Missing);
}

#[test]
fn fs6_source_hard_linked_to_declared_output() {
    let ws = alias_workspace();
    fs::create_dir_all(ws.path().join("include")).unwrap();
    fs::hard_link(
        ws.path().join("build/gen/ops.h"),
        ws.path().join("include/ops.h"),
    )
    .unwrap();
    assert_eq!(
        single_problem(&ws),
        SourceError::HardLinkedToOutput {
            output: wp("build/gen/ops.h")
        }
    );
}

#[test]
fn hard_link_between_two_sources_is_allowed() {
    let ws = alias_workspace();
    ws.file("vendor/ops.h", "x");
    fs::create_dir_all(ws.path().join("include")).unwrap();
    fs::hard_link(
        ws.path().join("vendor/ops.h"),
        ws.path().join("include/ops.h"),
    )
    .unwrap();
    assert!(ws.source_problems().is_empty());
}

#[test]
fn fs11_source_symlink_into_state_directory() {
    let ws = alias_workspace();
    ws.file(".buildloom/secret", "x");
    ws.symlink("include/ops.h", "../.buildloom/secret");
    assert!(matches!(
        single_problem(&ws),
        SourceError::AliasesStateDir { .. }
    ));
}

#[test]
fn fs19_fifo_source_is_rejected_without_blocking() {
    let ws = alias_workspace();
    ws.dir("include");
    mkfifoat(
        CWD,
        ws.path().join("include/ops.h"),
        Mode::from_raw_mode(0o600),
    )
    .unwrap();
    let path = ws.path().to_owned();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let root = Root::open(&path).unwrap();
        let result = fsops::observe_source(
            &root,
            &wp("include/ops.h"),
            &[wp("build")],
            &Default::default(),
        );
        tx.send(result.map(|_| ())).unwrap();
    });
    // Opening a FIFO for reading with no writer would block forever.
    let result = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("observing a FIFO must not block");
    assert_eq!(
        result,
        Err(SourceError::NotRegularFile {
            kind: FileKind::Fifo
        })
    );
}

#[test]
fn fs20_device_and_directory_sources_are_rejected() {
    let ws = alias_workspace();
    ws.symlink("include/ops.h", "/dev/null");
    assert!(matches!(
        single_problem(&ws),
        SourceError::OutsideWorkspace { .. }
    ));

    let ws = alias_workspace();
    ws.dir("include/ops.h");
    assert_eq!(
        single_problem(&ws),
        SourceError::NotRegularFile {
            kind: FileKind::Directory
        }
    );
}

// ------------------------------------------------------------ output side

#[test]
fn clear_output_removes_files_and_symlinks_only() {
    let ws = alias_workspace();
    let root = ws.root();
    assert_eq!(
        fsops::clear_output(&root, &wp("build/gen/ops.h")).unwrap(),
        Cleared::Removed(FileKind::Regular)
    );
    assert!(!ws.path().join("build/gen/ops.h").exists());
    assert_eq!(
        fsops::clear_output(&root, &wp("build/gen/ops.h")).unwrap(),
        Cleared::Absent
    );
    assert_eq!(
        fsops::clear_output(&root, &wp("build/none/x")).unwrap(),
        Cleared::Absent
    );

    // A symlink output: the link goes, its target stays.
    let target = ws.file("src/keep.txt", "keep");
    ws.symlink("build/link", "../src/keep.txt");
    assert_eq!(
        fsops::clear_output(&root, &wp("build/link")).unwrap(),
        Cleared::Removed(FileKind::Symlink)
    );
    assert_eq!(fs::read_to_string(target).unwrap(), "keep");
}

#[test]
fn fs21_non_removable_output_types_are_left_alone() {
    let ws = alias_workspace();
    let root = ws.root();

    ws.dir("build/dir/sub");
    ws.file("build/dir/sub/f", "x");
    assert!(matches!(
        fsops::clear_output(&root, &wp("build/dir")),
        Err(FsError::NotRemovable {
            kind: FileKind::Directory,
            ..
        })
    ));
    assert!(ws.path().join("build/dir/sub/f").exists());

    mkfifoat(
        CWD,
        ws.path().join("build/fifo"),
        Mode::from_raw_mode(0o600),
    )
    .unwrap();
    assert!(matches!(
        fsops::clear_output(&root, &wp("build/fifo")),
        Err(FsError::NotRemovable {
            kind: FileKind::Fifo,
            ..
        })
    ));
    assert!(ws.path().join("build/fifo").exists());

    let _listener = UnixListener::bind(ws.path().join("build/sock")).unwrap();
    assert!(matches!(
        fsops::clear_output(&root, &wp("build/sock")),
        Err(FsError::NotRemovable {
            kind: FileKind::Socket,
            ..
        })
    ));
}

#[test]
fn hard_linked_output_is_unlinked_without_touching_the_other_link() {
    let ws = alias_workspace();
    let backup = ws.path().join("backup.h");
    fs::hard_link(ws.path().join("build/gen/ops.h"), &backup).unwrap();
    let root = ws.root();
    let info = fsops::stat_entry(&root, &wp("build/gen/ops.h"))
        .unwrap()
        .unwrap();
    assert_eq!(info.nlink, 2);
    fsops::clear_output(&root, &wp("build/gen/ops.h")).unwrap();
    assert_eq!(fs::read_to_string(&backup).unwrap(), "#define OPS 1\n");
    assert_eq!(fs::metadata(&backup).unwrap().nlink(), 1);
}

#[test]
fn fs13_symlinked_output_root_is_refused() {
    let ws = Workspace::new(ALIAS_MANIFEST);
    let elsewhere = ws.dir("elsewhere");
    ws.file("elsewhere/victim", "do not touch");
    ws.symlink("build", "elsewhere");
    let root = ws.root();

    assert!(matches!(
        fsops::ensure_parent_dirs(&root, &wp("build/gen/ops.h")),
        Err(FsError::Symlink { path }) if path == "build"
    ));
    assert!(matches!(
        fsops::clear_output(&root, &wp("build/victim")),
        Err(FsError::Symlink { .. })
    ));
    assert!(matches!(
        fsops::stat_entry(&root, &wp("build/victim")),
        Err(FsError::Symlink { .. })
    ));
    // Pre-flight refuses to index outputs through the symlink.
    let project = ws.project();
    assert!(preflight::output_ids(&root, &project).is_err());

    let entries: Vec<_> = fs::read_dir(&elsewhere)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(entries, ["victim"]);
    assert_eq!(
        fs::read_to_string(elsewhere.join("victim")).unwrap(),
        "do not touch"
    );
}

#[test]
fn fs13_symlinked_ancestor_of_output_root_is_refused() {
    let ws = Workspace::new(
        "[workspace]\nmanifest_version = 1\noutput_roots = [\"out/build\"]\n\
         [targets.a]\ncommand = [\"x\"]\noutputs = [\"out/build/a\"]\n",
    );
    ws.dir("real/build");
    ws.symlink("out", "real");
    let root = ws.root();
    assert!(matches!(
        fsops::ensure_parent_dirs(&root, &wp("out/build/a")),
        Err(FsError::Symlink { path }) if path == "out"
    ));
    assert!(matches!(
        fsops::clear_output(&root, &wp("out/build/a")),
        Err(FsError::Symlink { .. })
    ));
}

#[test]
fn parent_dirs_are_created_and_empty_ones_removed() {
    let ws = alias_workspace();
    let root = ws.root();
    fsops::ensure_parent_dirs(&root, &wp("build/obj/core/deep/x.o")).unwrap();
    assert!(ws.path().join("build/obj/core/deep").is_dir());

    ws.file("build/obj/keep.o", "x");
    let removed =
        fsops::remove_empty_dirs(&root, &wp("build/obj/core/deep/x.o"), &wp("build")).unwrap();
    assert_eq!(removed, 2); // deep, core; obj still holds keep.o
    assert!(ws.path().join("build/obj/keep.o").exists());
    assert!(!ws.path().join("build/obj/core").exists());

    fs::remove_file(ws.path().join("build/obj/keep.o")).unwrap();
    fs::remove_dir_all(ws.path().join("build/gen")).unwrap();
    let removed = fsops::remove_empty_dirs(&root, &wp("build/obj/keep.o"), &wp("build")).unwrap();
    assert_eq!(removed, 1);
    assert!(
        ws.path().join("build").is_dir(),
        "the output root itself is never removed"
    );
}

#[test]
fn open_output_reads_regular_files_and_reports_others() {
    let ws = alias_workspace();
    let root = ws.root();
    let (info, file) = fsops::open_output(&root, &wp("build/gen/ops.h"))
        .unwrap()
        .unwrap();
    assert_eq!(info.kind, FileKind::Regular);
    let mut text = String::new();
    file.unwrap().read_to_string(&mut text).unwrap();
    assert_eq!(text, "#define OPS 1\n");

    ws.symlink("build/link", "gen/ops.h");
    let (info, file) = fsops::open_output(&root, &wp("build/link"))
        .unwrap()
        .unwrap();
    assert_eq!(info.kind, FileKind::Symlink);
    assert!(file.is_none());

    mkfifoat(
        CWD,
        ws.path().join("build/fifo"),
        Mode::from_raw_mode(0o600),
    )
    .unwrap();
    let (info, file) = fsops::open_output(&root, &wp("build/fifo"))
        .unwrap()
        .unwrap();
    assert_eq!(info.kind, FileKind::Fifo);
    assert!(file.is_none());

    assert!(
        fsops::open_output(&root, &wp("build/absent"))
            .unwrap()
            .is_none()
    );
}

// ------------------------------------------------------------ mounts (FS17)

#[test]
fn fs17a_traversal_refuses_to_cross_a_mount() {
    // `/proc` is always a separate mount beneath `/`.
    let root = Root::open(Path::new("/")).unwrap();
    assert!(matches!(
        fsops::open_dir(&root, &wp("proc/self"), false),
        Err(FsError::MountBoundary { path }) if path == "proc"
    ));
    assert!(matches!(
        fsops::stat_entry(&root, &wp("proc")),
        Err(FsError::MountBoundary { .. })
    ));
}

/// Finds a mount point whose parent directory is on the same device but a
/// different mount: a bind mount (or similar) that `st_dev` cannot reveal.
fn find_same_device_mount() -> Option<(PathBuf, String)> {
    let mountinfo = fs::read_to_string("/proc/self/mountinfo").ok()?;
    for line in mountinfo.lines() {
        let fields: Vec<&str> = line.split(' ').collect();
        let mount_point = PathBuf::from(fields.get(4)?.replace("\\040", " "));
        let (Some(parent), Some(name)) = (mount_point.parent(), mount_point.file_name()) else {
            continue;
        };
        let (Ok(here), Ok(above)) = (fs::metadata(&mount_point), fs::metadata(parent)) else {
            continue;
        };
        if here.dev() != above.dev()
            || !name
                .to_str()
                .is_some_and(|n| WorkspacePath::parse(n).is_ok())
        {
            continue;
        }
        // The parent must be readable and on a different mount itself.
        if Root::open(parent).is_ok() {
            return Some((parent.to_owned(), name.to_str()?.to_owned()));
        }
    }
    None
}

#[test]
fn fs17b_bind_mount_with_same_device_is_refused() {
    let Some((parent, name)) = find_same_device_mount() else {
        eprintln!("SKIPPED: fs17b: no same-device mount point found in /proc/self/mountinfo");
        return;
    };
    let root = Root::open(&parent).unwrap();
    let result = fsops::open_dir(&root, &wp(&name), false);
    assert!(
        matches!(result, Err(FsError::MountBoundary { .. })),
        "{}/{name}: expected a mount boundary, got {result:?}",
        parent.display()
    );
    eprintln!("fs17b: refused bind mount {}/{name}", parent.display());
}

#[test]
fn fs24_source_on_another_mount_is_refused() {
    // `/proc/version` is a regular file on the separate procfs mount.
    let root = Root::open(Path::new("/")).unwrap();
    let result = fsops::observe_source(&root, &wp("proc/version"), &[], &Default::default());
    assert!(
        matches!(result, Err(SourceError::OnOtherMount { ref target }) if target == "proc/version"),
        "{result:?}"
    );
}

/// A regular file directly inside a same-device mount point, with the
/// mount point's parent: a bind-mounted file that `st_dev` cannot reveal.
fn find_file_in_same_device_mount() -> Option<(PathBuf, String)> {
    let (parent, name) = find_same_device_mount()?;
    for entry in fs::read_dir(parent.join(&name)).ok()?.flatten() {
        let Ok(meta) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        let file_name = entry.file_name().into_string().ok()?;
        if meta.is_file()
            && meta.dev() == fs::metadata(parent.join(&name)).ok()?.dev()
            && fs::File::open(entry.path()).is_ok()
        {
            return Some((parent, format!("{name}/{file_name}")));
        }
    }
    None
}

#[test]
fn fs24_source_in_same_device_bind_mount_is_refused() {
    let Some((parent, rel)) = find_file_in_same_device_mount() else {
        eprintln!("SKIPPED: fs24: no regular file inside a same-device mount point found");
        return;
    };
    let root = Root::open(&parent).unwrap();
    let result = fsops::observe_source(&root, &wp(&rel), &[], &Default::default());
    assert!(
        matches!(result, Err(SourceError::OnOtherMount { .. })),
        "{}/{rel}: expected a mount refusal, got {result:?}",
        parent.display()
    );
    eprintln!("fs24: refused source {}/{rel}", parent.display());
}

#[test]
fn fs24_symlink_to_file_on_another_mount_is_refused() {
    // A symlink inside the workspace that resolves onto another mount that
    // is still under the root.
    let root = Root::open(Path::new("/")).unwrap();
    let ws = tempfile::tempdir().unwrap();
    symlink("/proc/version", ws.path().join("link")).unwrap();
    let rel = ws.path().join("link");
    let rel = rel.strip_prefix("/").unwrap().to_str().unwrap();
    let result = fsops::observe_source(&root, &wp(rel), &[], &Default::default());
    assert!(
        matches!(result, Err(SourceError::OnOtherMount { .. })),
        "{result:?}"
    );
}

// ------------------------------------------------------------ state directory

#[test]
fn state_dir_is_created_private() {
    let ws = alias_workspace();
    let root = ws.root();
    assert!(StateDir::open(&root).unwrap().is_none());
    StateDir::create(&root).unwrap();
    let mode = fs::metadata(ws.path().join(".buildloom"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o700);
    assert!(StateDir::open(&root).unwrap().is_some());
}

#[test]
fn fs10_symlinked_state_directory_is_refused() {
    let ws = alias_workspace();
    let target = ws.dir("elsewhere");
    ws.file("elsewhere/state.db", "precious");
    ws.symlink(".buildloom", "elsewhere");
    let root = ws.root();
    assert!(matches!(
        StateDir::open(&root),
        Err(StateDirError::Symlink { .. })
    ));
    assert!(matches!(
        StateDir::create(&root),
        Err(StateDirError::Symlink { .. })
    ));
    assert_eq!(
        fs::read_to_string(target.join("state.db")).unwrap(),
        "precious"
    );
}

#[test]
fn fs10_symlinked_state_files_are_refused() {
    let ws = alias_workspace();
    let root = ws.root();
    let state = StateDir::create(&root).unwrap();
    let victim = ws.file("victim", "precious");
    ws.symlink(".buildloom/state.db", "../victim");
    ws.symlink(".buildloom/lock", "../victim");

    for file in [StateFile::Database, StateFile::Lock] {
        assert!(matches!(
            state.open_file(file, true),
            Err(StateDirError::Symlink { .. })
        ));
    }
    assert!(matches!(
        state.remove_file(RemovableStateFile::Database),
        Err(StateDirError::Symlink { .. })
    ));
    assert_eq!(fs::read_to_string(&victim).unwrap(), "precious");
    assert!(ws.path().join(".buildloom/state.db").is_symlink());
}

#[test]
fn removing_state_files_never_touches_the_lock() {
    let ws = alias_workspace();
    let root = ws.root();
    let state = StateDir::create(&root).unwrap();
    let lock = state.open_file(StateFile::Lock, true).unwrap();
    let lock_ino = lock.metadata().unwrap().ino();
    for file in [
        StateFile::Database,
        StateFile::DatabaseWal,
        StateFile::DatabaseShm,
    ] {
        state.open_file(file, true).unwrap();
    }
    ws.file(".buildloom/notes.txt", "foreign");

    for file in [
        RemovableStateFile::Database,
        RemovableStateFile::DatabaseWal,
        RemovableStateFile::DatabaseShm,
    ] {
        assert!(state.remove_file(file).unwrap());
    }
    let lock_path = ws.path().join(".buildloom/lock");
    assert_eq!(fs::metadata(&lock_path).unwrap().ino(), lock_ino);
    assert!(ws.path().join(".buildloom/notes.txt").exists());
    assert!(!ws.path().join(".buildloom/state.db").exists());
}

#[test]
fn fs23_hard_linked_state_files_are_refused() {
    let ws = alias_workspace();
    let root = ws.root();
    let state = StateDir::create(&root).unwrap();
    let victim = ws.file("victim", "precious");
    fs::hard_link(&victim, ws.path().join(".buildloom/state.db")).unwrap();
    fs::hard_link(&victim, ws.path().join(".buildloom/lock")).unwrap();

    for file in [StateFile::Database, StateFile::Lock] {
        for create in [false, true] {
            let result = state.open_file(file, create);
            assert!(
                matches!(result, Err(StateDirError::HardLinked { nlink: 3, .. })),
                "{file:?}: {result:?}"
            );
        }
    }
    assert_eq!(fs::read_to_string(&victim).unwrap(), "precious");
}

#[test]
fn fs23_state_file_with_single_link_is_accepted_and_kept_intact() {
    use std::io::Write;
    let ws = alias_workspace();
    let root = ws.root();
    let state = StateDir::create(&root).unwrap();
    let mut db = state.open_file(StateFile::Database, true).unwrap();
    db.write_all(b"data").unwrap();
    drop(db);
    // Reopening does not truncate.
    let mut db = state.open_file(StateFile::Database, false).unwrap();
    let mut contents = String::new();
    db.read_to_string(&mut contents).unwrap();
    assert_eq!(contents, "data");
    let mode = fs::metadata(ws.path().join(".buildloom/state.db"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
}

// ------------------------------------------------------------ platform (FS18)

#[test]
fn fs18_real_filesystem_is_case_sensitive_and_probe_cleans_up() {
    let ws = alias_workspace();
    let root = ws.root();
    let state = StateDir::create(&root).unwrap();
    assert_eq!(
        platform::probe_case_sensitivity(&state).unwrap(),
        CaseSensitivity::Sensitive
    );
    platform::check_workspace(&state).unwrap();
    let leftovers: Vec<_> = fs::read_dir(ws.path().join(".buildloom"))
        .unwrap()
        .collect();
    assert!(leftovers.is_empty(), "probe file left behind");
}

#[test]
fn running_kernel_is_supported() {
    let version = platform::check_kernel().unwrap();
    assert!(version >= platform::MIN_KERNEL);
}
