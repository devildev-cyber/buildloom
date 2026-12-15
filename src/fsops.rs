//! Filesystem access with BuildLoom's safety rules.
//!
//! This module is the only place that creates or deletes paths. Every
//! operation on the output side starts from a directory handle for the
//! workspace root and resolves one component at a time with `openat2`,
//! asking the kernel to refuse symlinks (`RESOLVE_NO_SYMLINKS`), mount
//! crossings including bind mounts (`RESOLVE_NO_XDEV`) and escapes
//! (`RESOLVE_BENEATH`). No mutation ever takes a path string.
//!
//! Source inputs are read-only and may be symlinks; they are observed
//! through an `O_PATH` descriptor and checked against the location and
//! mount of the file actually reached (see `observe_source`).

use std::collections::HashMap;
use std::fmt;
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

use rustix::fs::{
    AtFlags, CWD, FileType, Mode, OFlags, ResolveFlags, Statx, StatxFlags, mkdirat, openat,
    openat2, readlink, statx, unlinkat,
};
use rustix::io::Errno;

use crate::manifest::STATE_DIR_NAME;
use crate::path::WorkspacePath;

const RESOLVE: ResolveFlags = ResolveFlags::NO_SYMLINKS
    .union(ResolveFlags::NO_MAGICLINKS)
    .union(ResolveFlags::NO_XDEV)
    .union(ResolveFlags::BENEATH);

/// `openat2` may return `EAGAIN` when a concurrent rename races with
/// `RESOLVE_BENEATH`; retrying is the documented response.
const EAGAIN_RETRIES: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileKind {
    Regular,
    Directory,
    Symlink,
    Fifo,
    Socket,
    CharDevice,
    BlockDevice,
    Unknown,
}

impl FileKind {
    fn from_mode(mode: u16) -> Self {
        match FileType::from_raw_mode(mode.into()) {
            FileType::RegularFile => Self::Regular,
            FileType::Directory => Self::Directory,
            FileType::Symlink => Self::Symlink,
            FileType::Fifo => Self::Fifo,
            FileType::Socket => Self::Socket,
            FileType::CharacterDevice => Self::CharDevice,
            FileType::BlockDevice => Self::BlockDevice,
            FileType::Unknown => Self::Unknown,
        }
    }
}

pub(crate) fn kind_of_mode(mode: u16) -> FileKind {
    FileKind::from_mode(mode)
}

impl fmt::Display for FileKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Regular => "regular file",
            Self::Directory => "directory",
            Self::Symlink => "symbolic link",
            Self::Fifo => "FIFO",
            Self::Socket => "socket",
            Self::CharDevice => "character device",
            Self::BlockDevice => "block device",
            Self::Unknown => "file of unknown type",
        })
    }
}

/// Identity of a file: device and inode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileId {
    pub dev_major: u32,
    pub dev_minor: u32,
    pub ino: u64,
}

/// What `statx` reported about one directory entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntryInfo {
    pub kind: FileKind,
    pub id: FileId,
    pub nlink: u32,
    pub size: u64,
    pub mode: u16,
    pub mount_id: Option<u64>,
    /// Modification time (seconds, nanoseconds).
    pub mtime: (i64, u32),
    /// Status change time (seconds, nanoseconds). Changes on every write,
    /// even one that restores the previous contents and mtime.
    pub ctime: (i64, u32),
}

impl EntryInfo {
    fn from_statx(st: &Statx) -> Self {
        let has_mount_id = StatxFlags::from_bits_retain(st.stx_mask).contains(StatxFlags::MNT_ID);
        Self {
            kind: FileKind::from_mode(st.stx_mode),
            id: FileId {
                dev_major: st.stx_dev_major,
                dev_minor: st.stx_dev_minor,
                ino: st.stx_ino,
            },
            nlink: st.stx_nlink,
            size: st.stx_size,
            mode: st.stx_mode,
            mount_id: has_mount_id.then_some(st.stx_mnt_id),
            mtime: (st.stx_mtime.tv_sec, st.stx_mtime.tv_nsec),
            ctime: (st.stx_ctime.tv_sec, st.stx_ctime.tv_nsec),
        }
    }

    pub fn is_executable(&self) -> bool {
        self.mode & 0o111 != 0
    }
}

#[derive(Debug, thiserror::Error)]
pub enum FsError {
    #[error("{path}: is a symbolic link; refusing to follow it")]
    Symlink { path: String },
    #[error("{path}: is on a different mount than the workspace root")]
    MountBoundary { path: String },
    #[error("{path}: is not a directory")]
    NotADirectory { path: String },
    #[error("{path}: is a {kind}; only regular files and symbolic links are removed")]
    NotRemovable { path: String, kind: FileKind },
    #[error("{path}: still present after removal")]
    StillPresent { path: String },
    #[error("{path}: changed while it was being observed")]
    Changed { path: String },
    #[error("{path}: the filesystem does not report mount IDs (Linux 5.8 or later is required)")]
    NoMountIds { path: String },
    #[error("{path}: {op}: {source}")]
    Io {
        path: String,
        op: &'static str,
        source: io::Error,
    },
}

fn io_error(path: &str, op: &'static str, errno: Errno) -> FsError {
    FsError::Io {
        path: path.to_owned(),
        op,
        source: errno.into(),
    }
}

/// Classifies `ELOOP`/`ENOTDIR` from a no-follow open of `name` in `dir`.
/// The kernel reports a symlink opened with `O_DIRECTORY | O_NOFOLLOW` as
/// `ENOTDIR`, so the entry itself is examined to name the real problem.
pub(crate) fn entry_is_symlink(dir: BorrowedFd<'_>, name: &str) -> bool {
    matches!(stat_at(dir, name), Ok(Some(info)) if info.kind == FileKind::Symlink)
}

/// Maps an `openat2` failure of `name` in `dir` to a precise error.
fn open_error(dir: BorrowedFd<'_>, name: &str, path: &str, errno: Errno) -> FsError {
    match errno {
        Errno::LOOP | Errno::NOTDIR if entry_is_symlink(dir, name) => FsError::Symlink {
            path: path.to_owned(),
        },
        other => resolve_error(path, other),
    }
}

/// Maps an `openat2` failure during traversal to an error.
fn resolve_error(path: &str, errno: Errno) -> FsError {
    match errno {
        Errno::LOOP => FsError::Symlink {
            path: path.to_owned(),
        },
        Errno::XDEV => FsError::MountBoundary {
            path: path.to_owned(),
        },
        Errno::NOTDIR => FsError::NotADirectory {
            path: path.to_owned(),
        },
        other => io_error(path, "open", other),
    }
}

/// True when an entry is on the root's mount. Equal devices are not
/// enough: a bind mount of the same filesystem keeps the device number but
/// has its own mount ID.
pub fn same_mount(root_mount_id: u64, entry_mount_id: u64) -> bool {
    root_mount_id == entry_mount_id
}

/// The workspace root, held open for the lifetime of an operation.
#[derive(Debug)]
pub struct Root {
    fd: OwnedFd,
    path: PathBuf,
    mount_id: u64,
}

impl Root {
    /// Opens the workspace root. `path` is canonicalized first.
    pub fn open(path: &Path) -> Result<Self, FsError> {
        let display = path.display().to_string();
        let path = path.canonicalize().map_err(|source| FsError::Io {
            path: display.clone(),
            op: "canonicalize",
            source,
        })?;
        let fd = openat(
            CWD,
            &path,
            OFlags::DIRECTORY | OFlags::RDONLY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| io_error(&display, "open", e))?;
        let st = statx(
            &fd,
            "",
            AtFlags::EMPTY_PATH,
            StatxFlags::BASIC_STATS | StatxFlags::MNT_ID,
        )
        .map_err(|e| io_error(&display, "statx", e))?;
        let mount_id = EntryInfo::from_statx(&st)
            .mount_id
            .ok_or(FsError::NoMountIds { path: display })?;
        Ok(Self { fd, path, mount_id })
    }

    /// The canonical path of the root.
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }

    pub fn mount_id(&self) -> u64 {
        self.mount_id
    }
}

/// `openat2` beneath `dir` with BuildLoom's resolve flags. `name` may be a
/// single component or `"."`.
pub(crate) fn open_beneath(
    dir: BorrowedFd<'_>,
    name: &str,
    oflags: OFlags,
    mode: Mode,
) -> Result<OwnedFd, Errno> {
    let mut attempts = 0;
    loop {
        match openat2(
            dir,
            name,
            oflags | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            mode,
            RESOLVE,
        ) {
            Err(Errno::AGAIN) if attempts < EAGAIN_RETRIES => attempts += 1,
            result => return result,
        }
    }
}

/// `statx` of `name` in `dir` without following a final symlink.
fn stat_at(dir: BorrowedFd<'_>, name: &str) -> Result<Option<EntryInfo>, Errno> {
    match statx(
        dir,
        name,
        AtFlags::SYMLINK_NOFOLLOW,
        StatxFlags::BASIC_STATS | StatxFlags::MNT_ID,
    ) {
        Ok(st) => Ok(Some(EntryInfo::from_statx(&st))),
        Err(Errno::NOENT) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Opens a directory beneath the root, one component at a time. Returns
/// `None` if a component is missing and `create` is false. An empty
/// component list opens the root itself.
fn open_dir_components(
    root: &Root,
    components: &[&str],
    create: bool,
) -> Result<Option<OwnedFd>, FsError> {
    let dir_flags = OFlags::DIRECTORY | OFlags::RDONLY;
    let mut current = open_beneath(root.fd(), ".", dir_flags, Mode::empty())
        .map_err(|e| resolve_error(".", e))?;
    let mut shown = String::new();
    for component in components {
        if !shown.is_empty() {
            shown.push('/');
        }
        shown.push_str(component);
        let next = match open_beneath(current.as_fd(), component, dir_flags, Mode::empty()) {
            Ok(fd) => fd,
            Err(Errno::NOENT) if create => {
                match mkdirat(current.as_fd(), *component, Mode::from_raw_mode(0o777)) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(e) => return Err(io_error(&shown, "mkdir", e)),
                }
                open_beneath(current.as_fd(), component, dir_flags, Mode::empty())
                    .map_err(|e| open_error(current.as_fd(), component, &shown, e))?
            }
            Err(Errno::NOENT) => return Ok(None),
            Err(e) => return Err(open_error(current.as_fd(), component, &shown, e)),
        };
        current = next;
    }
    Ok(Some(current))
}

/// Opens directory `rel` beneath the root without following symlinks or
/// crossing mounts. With `create`, missing directories are created.
pub fn open_dir(
    root: &Root,
    rel: &WorkspacePath,
    create: bool,
) -> Result<Option<OwnedFd>, FsError> {
    let components: Vec<&str> = rel.components().collect();
    open_dir_components(root, &components, create)
}

/// Opens the parent directory of `rel`.
fn open_parent(root: &Root, rel: &WorkspacePath, create: bool) -> Result<Option<OwnedFd>, FsError> {
    let components: Vec<&str> = rel.components().collect();
    open_dir_components(root, &components[..components.len() - 1], create)
}

fn check_entry_mount(root: &Root, rel: &WorkspacePath, info: &EntryInfo) -> Result<(), FsError> {
    match info.mount_id {
        Some(id) if same_mount(root.mount_id, id) => Ok(()),
        Some(_) => Err(FsError::MountBoundary {
            path: rel.to_string(),
        }),
        None => Err(FsError::NoMountIds {
            path: rel.to_string(),
        }),
    }
}

/// Describes the entry at `rel` without following a final symlink.
/// Returns `None` if it, or one of its parent directories, does not exist.
pub fn stat_entry(root: &Root, rel: &WorkspacePath) -> Result<Option<EntryInfo>, FsError> {
    let Some(parent) = open_parent(root, rel, false)? else {
        return Ok(None);
    };
    let info =
        stat_at(parent.as_fd(), rel.file_name()).map_err(|e| io_error(rel.as_str(), "statx", e))?;
    if let Some(info) = &info {
        check_entry_mount(root, rel, info)?;
    }
    Ok(info)
}

/// Creates the missing parent directories of `rel`.
pub fn ensure_parent_dirs(root: &Root, rel: &WorkspacePath) -> Result<(), FsError> {
    open_parent(root, rel, true).map(|_| ())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cleared {
    /// Nothing was there.
    Absent,
    /// A regular file or symlink was unlinked.
    Removed(FileKind),
}

/// Removes the entry at an output path so that it is verifiably absent.
/// Only regular files and symlinks (the link itself) are removed; any other
/// type is refused and left untouched.
pub fn clear_output(root: &Root, rel: &WorkspacePath) -> Result<Cleared, FsError> {
    let Some(parent) = open_parent(root, rel, false)? else {
        return Ok(Cleared::Absent);
    };
    let name = rel.file_name();
    let Some(info) =
        stat_at(parent.as_fd(), name).map_err(|e| io_error(rel.as_str(), "statx", e))?
    else {
        return Ok(Cleared::Absent);
    };
    check_entry_mount(root, rel, &info)?;
    match info.kind {
        FileKind::Regular | FileKind::Symlink => {}
        kind => {
            return Err(FsError::NotRemovable {
                path: rel.to_string(),
                kind,
            });
        }
    }
    match unlinkat(parent.as_fd(), name, AtFlags::empty()) {
        Ok(()) | Err(Errno::NOENT) => {}
        Err(e) => return Err(io_error(rel.as_str(), "unlink", e)),
    }
    match stat_at(parent.as_fd(), name) {
        Ok(None) => Ok(Cleared::Removed(info.kind)),
        Ok(Some(_)) => Err(FsError::StillPresent {
            path: rel.to_string(),
        }),
        Err(e) => Err(io_error(rel.as_str(), "statx", e)),
    }
}

/// Removes now-empty directories above `file`, nearest first, stopping
/// before `stop_at` (which is never removed) or at the first directory that
/// is not empty. Returns how many directories were removed.
pub fn remove_empty_dirs(
    root: &Root,
    file: &WorkspacePath,
    stop_at: &WorkspacePath,
) -> Result<usize, FsError> {
    let mut removed = 0;
    for dir in file.ancestors() {
        if !dir.is_strictly_under(stop_at) {
            break;
        }
        let Some(parent) = open_parent(root, &dir, false)? else {
            continue;
        };
        let name = dir.file_name();
        match stat_at(parent.as_fd(), name).map_err(|e| io_error(dir.as_str(), "statx", e))? {
            None => continue,
            Some(info) if info.kind == FileKind::Directory => {
                check_entry_mount(root, &dir, &info)?;
            }
            // A symlink or file where a directory was expected: leave it.
            Some(_) => break,
        }
        match unlinkat(parent.as_fd(), name, AtFlags::REMOVEDIR) {
            Ok(()) => removed += 1,
            Err(Errno::NOENT) => continue,
            Err(Errno::NOTEMPTY | Errno::EXIST | Errno::BUSY) => break,
            Err(e) => return Err(io_error(dir.as_str(), "rmdir", e)),
        }
    }
    Ok(removed)
}

/// Every entry below directory `rel` that is not a directory, found
/// without following symlinks or leaving the root's mount, with its kind.
/// Paths are relative to the workspace root; a name that is not valid
/// UTF-8 is shown lossily. A missing `rel` gives an empty list. A
/// subdirectory that cannot be opened (for example a mount point) is listed
/// as a directory.
pub fn list_tree(root: &Root, rel: &WorkspacePath) -> Result<Vec<(String, FileKind)>, FsError> {
    let mut found = Vec::new();
    if let Some(dir) = open_dir(root, rel, false)? {
        walk(dir, rel.as_str(), &mut found)?;
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(found)
}

fn walk(dir: OwnedFd, shown: &str, found: &mut Vec<(String, FileKind)>) -> Result<(), FsError> {
    let entries = rustix::fs::Dir::read_from(&dir).map_err(|e| io_error(shown, "opendir", e))?;
    for entry in entries {
        let entry = entry.map_err(|e| io_error(shown, "readdir", e))?;
        let bytes = entry.file_name().to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        let name = String::from_utf8_lossy(bytes).into_owned();
        let path = format!("{shown}/{name}");
        let kind = match std::str::from_utf8(bytes) {
            Ok(name) => match stat_at(dir.as_fd(), name) {
                Ok(Some(info)) => info.kind,
                Ok(None) => continue,
                Err(e) => return Err(io_error(&path, "statx", e)),
            },
            Err(_) => FileKind::from_mode(entry.file_type().as_raw_mode() as u16),
        };
        if kind != FileKind::Directory {
            found.push((path, kind));
            continue;
        }
        let opened = std::str::from_utf8(bytes).ok().and_then(|name| {
            open_beneath(
                dir.as_fd(),
                name,
                OFlags::DIRECTORY | OFlags::RDONLY,
                Mode::empty(),
            )
            .ok()
        });
        match opened {
            Some(sub) => walk(sub, &path, found)?,
            None => found.push((path, FileKind::Directory)),
        }
    }
    Ok(())
}

/// Opens a regular output file for reading, never following symlinks and
/// never blocking. Returns `None` if the path does not exist; any type
/// other than a regular file is reported through the returned info with no
/// file.
pub fn open_output(
    root: &Root,
    rel: &WorkspacePath,
) -> Result<Option<(EntryInfo, Option<File>)>, FsError> {
    let Some(parent) = open_parent(root, rel, false)? else {
        return Ok(None);
    };
    let name = rel.file_name();
    let Some(info) =
        stat_at(parent.as_fd(), name).map_err(|e| io_error(rel.as_str(), "statx", e))?
    else {
        return Ok(None);
    };
    check_entry_mount(root, rel, &info)?;
    if info.kind != FileKind::Regular {
        return Ok(Some((info, None)));
    }
    let fd = open_beneath(
        parent.as_fd(),
        name,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY,
        Mode::empty(),
    )
    .map_err(|e| open_error(parent.as_fd(), name, rel.as_str(), e))?;
    verify_identity(&fd, &info, rel.as_str())?;
    Ok(Some((info, Some(File::from(fd)))))
}

fn verify_identity(fd: &OwnedFd, expected: &EntryInfo, path: &str) -> Result<(), FsError> {
    let st = statx(fd, "", AtFlags::EMPTY_PATH, StatxFlags::BASIC_STATS)
        .map_err(|e| io_error(path, "statx", e))?;
    let actual = EntryInfo::from_statx(&st);
    if actual.id != expected.id || actual.kind != FileKind::Regular {
        return Err(FsError::Changed {
            path: path.to_owned(),
        });
    }
    Ok(())
}

/// Why a source input cannot be used.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SourceError {
    #[error("does not exist")]
    Missing,
    #[error("cannot be resolved: {reason}")]
    Unresolvable { reason: String },
    #[error("resolves outside the workspace (to {target})")]
    OutsideWorkspace { target: String },
    #[error(
        "resolves into output root {root} (to {target}); declare the generated file as the input instead"
    )]
    AliasesOutputRoot { root: WorkspacePath, target: String },
    #[error("resolves into the state directory .buildloom (to {target})")]
    AliasesStateDir { target: String },
    #[error("is on a different mount than the workspace root (resolves to {target})")]
    OnOtherMount { target: String },
    #[error("is a {kind}, not a regular file")]
    NotRegularFile { kind: FileKind },
    #[error("is a hard link of output {output}")]
    HardLinkedToOutput { output: WorkspacePath },
    #[error("cannot be observed: {message}")]
    Io { message: String },
}

impl SourceError {
    fn io(op: &str, errno: Errno) -> Self {
        Self::Io {
            message: format!("{op}: {}", io::Error::from(errno)),
        }
    }
}

/// A source input that passed every check. It holds an `O_PATH`
/// descriptor for the file that was checked, so reading it later reads
/// that same file.
#[derive(Debug)]
pub struct SourceFile {
    fd: OwnedFd,
    info: EntryInfo,
    real_path: PathBuf,
}

impl SourceFile {
    pub fn info(&self) -> &EntryInfo {
        &self.info
    }

    /// The canonical path of the file reached.
    pub fn real_path(&self) -> &Path {
        &self.real_path
    }

    /// Opens the checked file for reading and confirms it is still the same
    /// inode.
    pub fn open_read(&self) -> Result<File, FsError> {
        let proc_path = format!("/proc/self/fd/{}", self.fd.as_raw_fd());
        let shown = self.real_path.display().to_string();
        let fd = openat(
            CWD,
            proc_path.as_str(),
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| io_error(&shown, "open", e))?;
        verify_identity(&fd, &self.info, &shown)?;
        Ok(File::from(fd))
    }
}

/// Index of declared outputs by file identity, for the hard-link check.
pub type OutputIds = HashMap<FileId, WorkspacePath>;

/// Observes a source input (R1–R6) without reading it. Symlinks are
/// followed, but the checks apply to the file actually reached, and FIFOs
/// and devices are never opened for reading.
pub fn observe_source(
    root: &Root,
    rel: &WorkspacePath,
    output_roots: &[WorkspacePath],
    output_ids: &OutputIds,
) -> Result<SourceFile, SourceError> {
    let fd = match openat(
        root.fd(),
        rel.as_str(),
        OFlags::PATH | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Err(SourceError::Missing),
        Err(Errno::LOOP) => {
            return Err(SourceError::Unresolvable {
                reason: "too many levels of symbolic links".to_owned(),
            });
        }
        Err(Errno::NOTDIR) => {
            return Err(SourceError::Unresolvable {
                reason: "a path component is not a directory".to_owned(),
            });
        }
        Err(e) => return Err(SourceError::io("open", e)),
    };
    let st = statx(
        &fd,
        "",
        AtFlags::EMPTY_PATH,
        StatxFlags::BASIC_STATS | StatxFlags::MNT_ID,
    )
    .map_err(|e| SourceError::io("statx", e))?;
    let info = EntryInfo::from_statx(&st);
    if info.nlink == 0 && info.kind != FileKind::Directory {
        return Err(SourceError::Missing);
    }
    let link = readlink(format!("/proc/self/fd/{}", fd.as_raw_fd()), Vec::new())
        .map_err(|e| SourceError::io("readlink", e))?;
    let real_path = PathBuf::from(std::ffi::OsStr::from_bytes(link.as_bytes()));

    // R1: inside the workspace.
    let Ok(relative) = real_path.strip_prefix(root.path()) else {
        return Err(SourceError::OutsideWorkspace {
            target: real_path.display().to_string(),
        });
    };
    let shown = relative.display().to_string();
    // R2: not inside an output root.
    if let Some(output_root) = output_roots.iter().find(|r| path_starts_with(relative, r)) {
        return Err(SourceError::AliasesOutputRoot {
            root: output_root.clone(),
            target: shown,
        });
    }
    // R3: not inside the state directory.
    if relative.components().next() == Some(Component::Normal(STATE_DIR_NAME.as_ref())) {
        return Err(SourceError::AliasesStateDir { target: shown });
    }
    // R6: on the root's mount. A bind mount inside the workspace could
    // expose another action's output (or anything else) under a source
    // path; the real path alone cannot reveal that.
    match info.mount_id {
        Some(id) if same_mount(root.mount_id(), id) => {}
        Some(_) => return Err(SourceError::OnOtherMount { target: shown }),
        None => {
            return Err(SourceError::Io {
                message: "the filesystem does not report mount IDs".to_owned(),
            });
        }
    }
    // R4: a regular file.
    if info.kind != FileKind::Regular {
        return Err(SourceError::NotRegularFile { kind: info.kind });
    }
    // R5: not a hard link of a declared output.
    if info.nlink > 1
        && let Some(output) = output_ids.get(&info.id)
    {
        return Err(SourceError::HardLinkedToOutput {
            output: output.clone(),
        });
    }
    Ok(SourceFile {
        fd,
        info,
        real_path,
    })
}

/// Component-wise prefix test between a filesystem path and a workspace path.
fn path_starts_with(path: &Path, prefix: &WorkspacePath) -> bool {
    let mut components = path.components();
    prefix
        .components()
        .all(|expected| components.next() == Some(Component::Normal(expected.as_ref())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_device_is_not_same_mount() {
        // A bind mount keeps st_dev but gets its own mount ID; only the
        // mount ID decides.
        assert!(same_mount(42, 42));
        assert!(!same_mount(42, 43));
    }

    #[test]
    fn workspace_prefix_matching_is_component_wise() {
        let build = WorkspacePath::parse("build").unwrap();
        assert!(path_starts_with(Path::new("build/gen/x.h"), &build));
        assert!(path_starts_with(Path::new("build"), &build));
        assert!(!path_starts_with(Path::new("build2/x"), &build));
        assert!(!path_starts_with(Path::new("buil"), &build));
    }
}
