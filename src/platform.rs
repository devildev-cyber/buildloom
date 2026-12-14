//! Startup checks for the platform requirements (FC1 in ARCHITECTURE.md):
//! Linux 5.8 or later, mount IDs from `statx`, and a case-sensitive
//! workspace filesystem.

use std::fmt;
use std::os::fd::BorrowedFd;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rustix::fs::{AtFlags, Mode, OFlags, StatxFlags, statx, unlinkat};
use rustix::io::Errno;

use crate::fsops::{FileId, open_beneath};
use crate::statedir::StateDir;

pub const MIN_KERNEL: KernelVersion = KernelVersion { major: 5, minor: 8 };

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct KernelVersion {
    pub major: u32,
    pub minor: u32,
}

impl fmt::Display for KernelVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

/// Parses the leading `major.minor` of a kernel release string such as
/// `6.8.0-45-generic`.
pub fn parse_kernel_release(release: &str) -> Option<KernelVersion> {
    let mut parts = release.split(|c: char| !c.is_ascii_digit());
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    Some(KernelVersion { major, minor })
}

#[derive(Debug, thiserror::Error)]
pub enum PlatformError {
    #[error("cannot determine the kernel version from {release:?}")]
    UnknownKernel { release: String },
    #[error("Linux {found} is not supported; BuildLoom requires Linux {MIN_KERNEL} or later")]
    KernelTooOld { found: KernelVersion },
    #[error(
        "the workspace filesystem is case-insensitive; BuildLoom requires case-sensitive names"
    )]
    CaseInsensitive,
    #[error("case-sensitivity probe failed: {0}")]
    Probe(std::io::Error),
}

/// Checks the running kernel against [`MIN_KERNEL`].
pub fn check_kernel() -> Result<KernelVersion, PlatformError> {
    let uname = rustix::system::uname();
    let release = uname.release().to_string_lossy().into_owned();
    let version = parse_kernel_release(&release).ok_or(PlatformError::UnknownKernel { release })?;
    if version < MIN_KERNEL {
        return Err(PlatformError::KernelTooOld { found: version });
    }
    Ok(version)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaseSensitivity {
    Sensitive,
    Insensitive,
}

/// Interprets a probe: a file was created under a lowercase name, then the
/// uppercase spelling was looked up. If that lookup finds the same file,
/// the filesystem folds case.
pub fn interpret_case_probe(created: FileId, other_spelling: Option<FileId>) -> CaseSensitivity {
    match other_spelling {
        Some(id) if id == created => CaseSensitivity::Insensitive,
        _ => CaseSensitivity::Sensitive,
    }
}

fn file_id(dir: BorrowedFd<'_>, name: &str) -> Result<Option<FileId>, Errno> {
    match statx(dir, name, AtFlags::SYMLINK_NOFOLLOW, StatxFlags::INO) {
        Ok(st) => Ok(Some(FileId {
            dev_major: st.stx_dev_major,
            dev_minor: st.stx_dev_minor,
            ino: st.stx_ino,
        })),
        Err(Errno::NOENT) => Ok(None),
        Err(e) => Err(e),
    }
}

/// How many unique probe names are tried before giving up.
const PROBE_ATTEMPTS: usize = 8;

/// Candidate probe names: lowercase, and unique per process and call
/// (process ID, a per-process counter and the current time), so an entry
/// left by another process is never mistaken for ours.
fn probe_names() -> impl Iterator<Item = String> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let pid = std::process::id();
    std::iter::repeat_with(move || {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        format!("probe-{pid:x}-{n:x}-{nanos:x}")
    })
}

/// Probes case sensitivity with a transient file in the state directory.
pub fn probe_case_sensitivity(state: &StateDir) -> Result<CaseSensitivity, PlatformError> {
    probe_with_names(state, probe_names().take(PROBE_ATTEMPTS))
}

/// Creates the first candidate that does not exist yet (`O_EXCL`), looks up
/// its uppercase spelling, and removes the file again. An existing entry at
/// a candidate name belongs to someone else: it is skipped, never removed.
/// Removal also checks that the entry still is the file this call created.
pub(crate) fn probe_with_names(
    state: &StateDir,
    candidates: impl IntoIterator<Item = String>,
) -> Result<CaseSensitivity, PlatformError> {
    let dir = state.fd();
    let mut created = None;
    for name in candidates {
        match open_beneath(
            dir,
            &name,
            OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY,
            Mode::from_raw_mode(0o600),
        ) {
            Ok(fd) => {
                created = Some((name, fd));
                break;
            }
            Err(Errno::EXIST) => continue,
            Err(e) => return Err(PlatformError::Probe(e.into())),
        }
    }
    let Some((lower, fd)) = created else {
        return Err(PlatformError::Probe(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "every candidate probe name is already taken",
        )));
    };
    let ours = match statx(&fd, "", AtFlags::EMPTY_PATH, StatxFlags::INO) {
        Ok(st) => FileId {
            dev_major: st.stx_dev_major,
            dev_minor: st.stx_dev_minor,
            ino: st.stx_ino,
        },
        Err(e) => return Err(PlatformError::Probe(e.into())),
    };
    drop(fd);
    let upper = lower.to_uppercase();
    let result = file_id(dir, &upper).map(|other| interpret_case_probe(ours, other));
    if matches!(file_id(dir, &lower), Ok(Some(id)) if id == ours) {
        let _ = unlinkat(dir, lower.as_str(), AtFlags::empty());
    }
    result.map_err(|e| PlatformError::Probe(e.into()))
}

/// Runs the startup checks that need the workspace: the kernel version and
/// case sensitivity of the filesystem holding the state directory. Mount-ID
/// support is checked when the root is opened ([`crate::fsops::Root::open`]).
pub fn check_workspace(state: &StateDir) -> Result<(), PlatformError> {
    check_kernel()?;
    match probe_case_sensitivity(state)? {
        CaseSensitivity::Sensitive => Ok(()),
        CaseSensitivity::Insensitive => Err(PlatformError::CaseInsensitive),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_kernel_releases() {
        assert_eq!(
            parse_kernel_release("7.0.0-44-generic"),
            Some(KernelVersion { major: 7, minor: 0 })
        );
        assert_eq!(
            parse_kernel_release("5.15.167.4-microsoft-standard-WSL2"),
            Some(KernelVersion {
                major: 5,
                minor: 15
            })
        );
        assert_eq!(
            parse_kernel_release("6.1"),
            Some(KernelVersion { major: 6, minor: 1 })
        );
        assert_eq!(parse_kernel_release("garbage"), None);
        assert_eq!(parse_kernel_release("6"), None);
    }

    #[test]
    fn minimum_kernel_comparison() {
        assert!(KernelVersion { major: 5, minor: 7 } < MIN_KERNEL);
        assert!(KernelVersion { major: 5, minor: 8 } >= MIN_KERNEL);
        assert!(KernelVersion { major: 6, minor: 0 } > MIN_KERNEL);
    }

    #[test]
    fn interprets_case_probe() {
        let a = FileId {
            dev_major: 8,
            dev_minor: 2,
            ino: 10,
        };
        let b = FileId { ino: 11, ..a };
        assert_eq!(
            interpret_case_probe(a, Some(a)),
            CaseSensitivity::Insensitive
        );
        assert_eq!(interpret_case_probe(a, None), CaseSensitivity::Sensitive);
        // A different file that happens to exist under the other spelling.
        assert_eq!(interpret_case_probe(a, Some(b)), CaseSensitivity::Sensitive);
    }

    #[test]
    fn probe_names_are_unique_and_lowercase() {
        let names: Vec<String> = probe_names().take(100).collect();
        let unique: std::collections::HashSet<&String> = names.iter().collect();
        assert_eq!(unique.len(), names.len());
        for name in &names {
            assert_eq!(name, &name.to_lowercase());
            assert_ne!(name, &name.to_uppercase());
        }
    }

    fn state_dir(tmp: &tempfile::TempDir) -> StateDir {
        let root = crate::fsops::Root::open(tmp.path()).unwrap();
        StateDir::create(&root).unwrap()
    }

    // FS22: a foreign entry at a candidate name is skipped, not removed.
    #[test]
    fn fs22_probe_collision_leaves_foreign_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let state = state_dir(&tmp);
        let foreign = tmp.path().join(".buildloom/probe-taken");
        std::fs::write(&foreign, b"not ours").unwrap();
        let result =
            probe_with_names(&state, ["probe-taken".to_owned(), "probe-free".to_owned()]).unwrap();
        assert_eq!(result, CaseSensitivity::Sensitive);
        assert_eq!(std::fs::read(&foreign).unwrap(), b"not ours");
        assert!(!tmp.path().join(".buildloom/probe-free").exists());
    }

    #[test]
    fn fs22_probe_fails_when_every_name_is_taken() {
        let tmp = tempfile::tempdir().unwrap();
        let state = state_dir(&tmp);
        let foreign = tmp.path().join(".buildloom/probe-taken");
        std::fs::write(&foreign, b"not ours").unwrap();
        let err = probe_with_names(&state, ["probe-taken".to_owned()]).unwrap_err();
        assert!(matches!(err, PlatformError::Probe(_)), "{err}");
        assert_eq!(std::fs::read(&foreign).unwrap(), b"not ours");
    }

    #[test]
    fn fs22_probe_does_not_follow_symlink_at_candidate() {
        let tmp = tempfile::tempdir().unwrap();
        let state = state_dir(&tmp);
        let victim = tmp.path().join("victim");
        std::fs::write(&victim, b"keep").unwrap();
        std::os::unix::fs::symlink(&victim, tmp.path().join(".buildloom/probe-link")).unwrap();
        let result =
            probe_with_names(&state, ["probe-link".to_owned(), "probe-ok".to_owned()]).unwrap();
        assert_eq!(result, CaseSensitivity::Sensitive);
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep");
        assert!(tmp.path().join(".buildloom/probe-link").is_symlink());
    }
}
