//! The `.buildloom` state directory.
//!
//! The directory and its known files are opened without following symlinks
//! and without leaving the root's mount. The lock file can be created but
//! never removed: if a lock file that another process holds were unlinked,
//! a third process could create and lock a fresh inode at the same path, and
//! two processes would believe they hold the lock.
//!
//! Every file BuildLoom writes here must be exclusively its own: a regular
//! file with a single link, owned by the current user.

use std::fs::File;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use rustix::fs::{AtFlags, Mode, OFlags, StatxFlags, mkdirat, statx, unlinkat};
use rustix::io::Errno;
use rustix::process::geteuid;

use crate::fsops::{FileKind, Root, entry_is_symlink, open_beneath};
use crate::manifest::STATE_DIR_NAME;

/// Files BuildLoom keeps in `.buildloom`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StateFile {
    Database,
    DatabaseWal,
    DatabaseShm,
    Lock,
}

impl StateFile {
    pub fn name(self) -> &'static str {
        match self {
            Self::Database => "state.db",
            Self::DatabaseWal => "state.db-wal",
            Self::DatabaseShm => "state.db-shm",
            Self::Lock => "lock",
        }
    }
}

/// State files that may be deleted. `Lock` is deliberately not
/// representable here; see the module documentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemovableStateFile {
    Database,
    DatabaseWal,
    DatabaseShm,
}

impl From<RemovableStateFile> for StateFile {
    fn from(file: RemovableStateFile) -> Self {
        match file {
            RemovableStateFile::Database => Self::Database,
            RemovableStateFile::DatabaseWal => Self::DatabaseWal,
            RemovableStateFile::DatabaseShm => Self::DatabaseShm,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum StateDirError {
    #[error("{path}: is a symbolic link; refusing to use it")]
    Symlink { path: String },
    #[error("{path}: is not a directory")]
    NotADirectory { path: String },
    #[error("{path}: is on a different mount than the workspace root")]
    MountBoundary { path: String },
    #[error("{path}: is a {kind}, not a regular file")]
    NotRegularFile { path: String, kind: FileKind },
    #[error("{path}: has {nlink} hard links; state files must not be shared with other paths")]
    HardLinked { path: String, nlink: u32 },
    #[error("{path}: is owned by uid {owner}, not by the current user (uid {current})")]
    ForeignOwner {
        path: String,
        owner: u32,
        current: u32,
    },
    #[error("{path}: {op}: {source}")]
    Io {
        path: String,
        op: &'static str,
        source: io::Error,
    },
}

fn shown(file: Option<StateFile>) -> String {
    match file {
        Some(file) => format!("{STATE_DIR_NAME}/{}", file.name()),
        None => STATE_DIR_NAME.to_owned(),
    }
}

/// Maps a failed no-follow open of `name` in `dir`. A symlink opened with
/// `O_DIRECTORY | O_NOFOLLOW` fails with `ENOTDIR`, so the entry is examined.
fn map_open_error(
    dir: BorrowedFd<'_>,
    name: &str,
    file: Option<StateFile>,
    errno: Errno,
) -> StateDirError {
    let path = shown(file);
    match errno {
        Errno::LOOP | Errno::NOTDIR if entry_is_symlink(dir, name) => {
            StateDirError::Symlink { path }
        }
        Errno::LOOP => StateDirError::Symlink { path },
        Errno::NOTDIR => StateDirError::NotADirectory { path },
        Errno::XDEV => StateDirError::MountBoundary { path },
        other => StateDirError::Io {
            path,
            op: "open",
            source: other.into(),
        },
    }
}

/// Checks that an open file may be written without affecting anything
/// else: a regular file, with exactly one link, owned by the effective
/// user. A hard link planted at a state-file name (for example to a file
/// elsewhere in the workspace) would otherwise turn BuildLoom's writes
/// into writes to that other file.
pub(crate) fn check_exclusive(fd: BorrowedFd<'_>, path: &str) -> Result<(), StateDirError> {
    let st = statx(
        fd,
        "",
        AtFlags::EMPTY_PATH,
        StatxFlags::TYPE | StatxFlags::NLINK | StatxFlags::UID,
    )
    .map_err(|e| StateDirError::Io {
        path: path.to_owned(),
        op: "statx",
        source: e.into(),
    })?;
    let kind = crate::fsops::kind_of_mode(st.stx_mode);
    if kind != FileKind::Regular {
        return Err(StateDirError::NotRegularFile {
            path: path.to_owned(),
            kind,
        });
    }
    if st.stx_nlink != 1 {
        return Err(StateDirError::HardLinked {
            path: path.to_owned(),
            nlink: st.stx_nlink,
        });
    }
    let current = geteuid().as_raw();
    if st.stx_uid != current {
        return Err(StateDirError::ForeignOwner {
            path: path.to_owned(),
            owner: st.stx_uid,
            current,
        });
    }
    Ok(())
}

/// Name of the per-action log directory inside `.buildloom`.
pub const LOGS_DIR_NAME: &str = "logs";

fn rename_path(error: &mut StateDirError, new: String) {
    match error {
        StateDirError::Symlink { path }
        | StateDirError::NotADirectory { path }
        | StateDirError::MountBoundary { path }
        | StateDirError::NotRegularFile { path, .. }
        | StateDirError::HardLinked { path, .. }
        | StateDirError::ForeignOwner { path, .. }
        | StateDirError::Io { path, .. } => *path = new,
    }
}

/// `.buildloom/logs`, holding one log file per action.
#[derive(Debug)]
pub struct LogsDir {
    fd: OwnedFd,
}

impl LogsDir {
    /// The log path of an action, relative to the workspace root.
    pub fn display_path(name: &str) -> String {
        format!("{STATE_DIR_NAME}/{LOGS_DIR_NAME}/{name}.log")
    }

    /// Opens `<name>.log` for writing, creating it with mode 0600. The file
    /// must be exclusively ours ([`check_exclusive`]); only then is it
    /// truncated. `name` is a target name, which validation restricts to
    /// `[A-Za-z0-9_][A-Za-z0-9_.-]*`.
    pub fn create_log(&self, name: &str) -> Result<File, StateDirError> {
        debug_assert!(!name.starts_with('.') && !name.contains('/'));
        let file_name = format!("{name}.log");
        let path = Self::display_path(name);
        let fd = open_beneath(
            self.fd.as_fd(),
            &file_name,
            OFlags::WRONLY | OFlags::CREATE,
            Mode::from_raw_mode(0o600),
        )
        .map_err(|e| {
            let mut error = map_open_error(self.fd.as_fd(), &file_name, None, e);
            rename_path(&mut error, path.clone());
            error
        })?;
        check_exclusive(fd.as_fd(), &path)?;
        rustix::fs::ftruncate(&fd, 0).map_err(|e| StateDirError::Io {
            path,
            op: "truncate",
            source: e.into(),
        })?;
        Ok(File::from(fd))
    }
}

#[derive(Debug)]
pub struct StateDir {
    fd: OwnedFd,
}

impl StateDir {
    /// Opens `.buildloom` if it exists.
    pub fn open(root: &Root) -> Result<Option<Self>, StateDirError> {
        match open_beneath(
            root.fd(),
            STATE_DIR_NAME,
            OFlags::DIRECTORY | OFlags::RDONLY,
            Mode::empty(),
        ) {
            Ok(fd) => Ok(Some(Self { fd })),
            Err(Errno::NOENT) => Ok(None),
            Err(e) => Err(map_open_error(root.fd(), STATE_DIR_NAME, None, e)),
        }
    }

    /// Opens `.buildloom`, creating it with mode 0700 if it does not exist.
    pub fn create(root: &Root) -> Result<Self, StateDirError> {
        match mkdirat(root.fd(), STATE_DIR_NAME, Mode::from_raw_mode(0o700)) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(e) => {
                return Err(StateDirError::Io {
                    path: shown(None),
                    op: "mkdir",
                    source: e.into(),
                });
            }
        }
        Self::open(root)?.ok_or_else(|| StateDirError::Io {
            path: shown(None),
            op: "open",
            source: io::ErrorKind::NotFound.into(),
        })
    }

    pub fn fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }

    /// Opens a known file read-write, optionally creating it (mode 0600).
    /// The file must be exclusively ours (see [`check_exclusive`]); a
    /// symlink at that name is refused. Nothing is truncated or written
    /// before the check passes.
    pub fn open_file(&self, file: StateFile, create: bool) -> Result<File, StateDirError> {
        // `openat2` rejects a mode without `O_CREAT`.
        let (flags, mode) = if create {
            (OFlags::RDWR | OFlags::CREATE, Mode::from_raw_mode(0o600))
        } else {
            (OFlags::RDWR, Mode::empty())
        };
        let fd = open_beneath(self.fd(), file.name(), flags, mode)
            .map_err(|e| map_open_error(self.fd(), file.name(), Some(file), e))?;
        check_exclusive(fd.as_fd(), &shown(Some(file)))?;
        Ok(File::from(fd))
    }

    /// Opens `.buildloom/logs`, creating it with mode 0700 if needed. A
    /// symlink at that name is refused.
    pub fn logs(&self) -> Result<LogsDir, StateDirError> {
        let path = format!("{STATE_DIR_NAME}/{LOGS_DIR_NAME}");
        match mkdirat(self.fd(), LOGS_DIR_NAME, Mode::from_raw_mode(0o700)) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(e) => {
                return Err(StateDirError::Io {
                    path,
                    op: "mkdir",
                    source: e.into(),
                });
            }
        }
        let fd = open_beneath(
            self.fd(),
            LOGS_DIR_NAME,
            OFlags::DIRECTORY | OFlags::RDONLY,
            Mode::empty(),
        )
        .map_err(|e| {
            let mut error = map_open_error(self.fd(), LOGS_DIR_NAME, None, e);
            rename_path(&mut error, path);
            error
        })?;
        Ok(LogsDir { fd })
    }

    /// Whether a known state file exists (as any kind of entry).
    pub fn has_file(&self, file: RemovableStateFile) -> Result<bool, StateDirError> {
        let file = StateFile::from(file);
        match statx(
            self.fd(),
            file.name(),
            AtFlags::SYMLINK_NOFOLLOW,
            StatxFlags::TYPE,
        ) {
            Ok(_) => Ok(true),
            Err(Errno::NOENT) => Ok(false),
            Err(e) => Err(StateDirError::Io {
                path: shown(Some(file)),
                op: "statx",
                source: e.into(),
            }),
        }
    }

    /// Removes `logs/<name>.log` files (regular files and symlinks only)
    /// and then `logs/` itself if it is empty. Returns the removed paths
    /// and the entries left in place, relative to the workspace root. With
    /// `dry_run`, nothing is removed and the paths that would be are
    /// returned.
    pub fn remove_logs(&self, dry_run: bool) -> Result<(Vec<String>, Vec<String>), StateDirError> {
        let dir_path = format!("{STATE_DIR_NAME}/{LOGS_DIR_NAME}");
        let io = |op: &'static str, e: Errno| StateDirError::Io {
            path: dir_path.clone(),
            op,
            source: e.into(),
        };
        let fd = match open_beneath(
            self.fd(),
            LOGS_DIR_NAME,
            OFlags::DIRECTORY | OFlags::RDONLY,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => return Ok((Vec::new(), Vec::new())),
            Err(e) => {
                let mut error = map_open_error(self.fd(), LOGS_DIR_NAME, None, e);
                rename_path(&mut error, dir_path);
                return Err(error);
            }
        };
        let mut removed = Vec::new();
        let mut left = Vec::new();
        let entries = rustix::fs::Dir::read_from(&fd).map_err(|e| io("opendir", e))?;
        for entry in entries {
            let entry = entry.map_err(|e| io("readdir", e))?;
            let bytes = entry.file_name().to_bytes();
            if bytes == b"." || bytes == b".." {
                continue;
            }
            let shown = format!("{dir_path}/{}", String::from_utf8_lossy(bytes));
            let name = match std::str::from_utf8(bytes) {
                Ok(name) if name.len() > 4 && name.ends_with(".log") => name,
                _ => {
                    left.push(shown);
                    continue;
                }
            };
            let kind = match statx(
                fd.as_fd(),
                name,
                AtFlags::SYMLINK_NOFOLLOW,
                StatxFlags::TYPE,
            ) {
                Ok(st) => crate::fsops::kind_of_mode(st.stx_mode),
                Err(Errno::NOENT) => continue,
                Err(e) => return Err(io("statx", e)),
            };
            if !matches!(kind, FileKind::Regular | FileKind::Symlink) {
                left.push(shown);
                continue;
            }
            if dry_run {
                removed.push(shown);
                continue;
            }
            match unlinkat(fd.as_fd(), name, AtFlags::empty()) {
                Ok(()) | Err(Errno::NOENT) => removed.push(shown),
                Err(e) => return Err(io("unlink", e)),
            }
        }
        drop(fd);
        if !dry_run {
            match unlinkat(self.fd(), LOGS_DIR_NAME, AtFlags::REMOVEDIR) {
                Ok(()) | Err(Errno::NOENT | Errno::NOTEMPTY | Errno::EXIST) => {}
                Err(e) => return Err(io("rmdir", e)),
            }
        }
        removed.sort();
        left.sort();
        Ok((removed, left))
    }

    /// Removes a known state file if it exists. Symlinks and other
    /// non-regular entries are refused and left in place.
    pub fn remove_file(&self, file: RemovableStateFile) -> Result<bool, StateDirError> {
        let file = StateFile::from(file);
        let st = match statx(
            self.fd(),
            file.name(),
            AtFlags::SYMLINK_NOFOLLOW,
            StatxFlags::TYPE,
        ) {
            Ok(st) => st,
            Err(Errno::NOENT) => return Ok(false),
            Err(e) => {
                return Err(StateDirError::Io {
                    path: shown(Some(file)),
                    op: "statx",
                    source: e.into(),
                });
            }
        };
        match crate::fsops::kind_of_mode(st.stx_mode) {
            FileKind::Regular => {}
            FileKind::Symlink => {
                return Err(StateDirError::Symlink {
                    path: shown(Some(file)),
                });
            }
            kind => {
                return Err(StateDirError::NotRegularFile {
                    path: shown(Some(file)),
                    kind,
                });
            }
        }
        match unlinkat(self.fd(), file.name(), AtFlags::empty()) {
            Ok(()) => Ok(true),
            Err(Errno::NOENT) => Ok(false),
            Err(e) => Err(StateDirError::Io {
                path: shown(Some(file)),
                op: "unlink",
                source: e.into(),
            }),
        }
    }
}
