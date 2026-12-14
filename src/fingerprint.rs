//! File fingerprints (ARCHITECTURE.md §7.2) and observations for the
//! best-effort mutation check (§9.4).
//!
//! Every observation hashes the full contents; timestamps are never used
//! to skip hashing. They are recorded only to detect changes during an
//! action's execution.

use std::collections::HashMap;
use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::fsops::{self, EntryInfo, FileId, FileKind, FsError, OutputIds, Root, SourceError};
use crate::path::WorkspacePath;

/// `{ blake3(content), size, executable_bit }`.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Fingerprint {
    pub hash: [u8; 32],
    pub size: u64,
    pub executable: bool,
}

impl Fingerprint {
    /// The first 12 hex digits of the hash, for messages.
    pub fn short(&self) -> String {
        self.hash[..6].iter().map(|b| format!("{b:02x}")).collect()
    }
}

impl fmt::Debug for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Fingerprint({}, {} bytes{})",
            self.short(),
            self.size,
            if self.executable { ", executable" } else { "" }
        )
    }
}

/// File identity and timestamps at observation time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatSnapshot {
    pub id: FileId,
    pub size: u64,
    pub mtime: (i64, u32),
    pub ctime: (i64, u32),
}

impl StatSnapshot {
    fn of(info: &EntryInfo) -> Self {
        Self {
            id: info.id,
            size: info.size,
            mtime: info.mtime,
            ctime: info.ctime,
        }
    }
}

/// A hashed file and its state when it was hashed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileObservation {
    pub fingerprint: Fingerprint,
    pub stat: StatSnapshot,
}

/// Hashes everything readable from `file`.
pub fn hash_reader(mut file: impl Read) -> io::Result<([u8; 32], u64)> {
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0; 64 * 1024];
    let mut size = 0u64;
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                hasher.update(&buf[..n]);
                size += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok((*hasher.finalize().as_bytes(), size))
}

fn fingerprint_of(file: File, info: &EntryInfo) -> io::Result<FileObservation> {
    let (hash, size) = hash_reader(file)?;
    Ok(FileObservation {
        fingerprint: Fingerprint {
            hash,
            size,
            executable: info.is_executable(),
        },
        stat: StatSnapshot::of(info),
    })
}

/// Observes a source input: R1–R6, then the contents of the very file that
/// was checked.
pub fn observe_source(
    root: &Root,
    rel: &WorkspacePath,
    output_roots: &[WorkspacePath],
    output_ids: &OutputIds,
) -> Result<FileObservation, SourceError> {
    let source = fsops::observe_source(root, rel, output_roots, output_ids)?;
    let file = source.open_read().map_err(|e| SourceError::Io {
        message: e.to_string(),
    })?;
    fingerprint_of(file, source.info()).map_err(|e| SourceError::Io {
        message: format!("read: {e}"),
    })
}

/// The state of a generated file (an output, or a generated input).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GeneratedState {
    Missing,
    NotRegular(FileKind),
    Regular {
        observation: FileObservation,
        nlink: u32,
    },
}

impl GeneratedState {
    pub fn fingerprint(&self) -> Option<Fingerprint> {
        match self {
            Self::Regular { observation, .. } => Some(observation.fingerprint),
            _ => None,
        }
    }
}

/// Observes a generated file without following symlinks. Only a regular
/// file is opened and hashed.
pub fn observe_generated(root: &Root, rel: &WorkspacePath) -> Result<GeneratedState, FsError> {
    match fsops::open_output(root, rel)? {
        None => Ok(GeneratedState::Missing),
        Some((info, None)) => Ok(GeneratedState::NotRegular(info.kind)),
        Some((info, Some(file))) => {
            let observation = fingerprint_of(file, &info).map_err(|source| FsError::Io {
                path: rel.to_string(),
                op: "read",
                source,
            })?;
            Ok(GeneratedState::Regular {
                observation,
                nlink: info.nlink,
            })
        }
    }
}

/// The best-effort fingerprint of an external tool: its canonical path
/// and the contents of that one file (§7.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolObservation {
    pub path: PathBuf,
    pub fingerprint: Fingerprint,
    pub stat: StatSnapshot,
}

/// Hashes each canonical tool path once per build, as long as the file
/// keeps the identity and timestamps it had when it was hashed.
#[derive(Debug, Default)]
pub struct ToolCache {
    seen: Mutex<HashMap<PathBuf, ToolObservation>>,
}

impl ToolCache {
    /// The tool's observation. A cached one is reused only if a fresh stat
    /// still matches its snapshot; otherwise the tool is hashed again.
    pub fn observe(&self, canonical: &Path) -> Result<ToolObservation, String> {
        let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cached) = seen.get(canonical)
            && restat_tool(canonical).is_ok_and(|stat| stat == cached.stat)
        {
            return Ok(cached.clone());
        }
        match observe_tool(canonical) {
            Ok(observation) => {
                seen.insert(canonical.to_owned(), observation.clone());
                Ok(observation)
            }
            Err(e) => {
                seen.remove(canonical);
                Err(e)
            }
        }
    }
}

fn observe_tool(path: &Path) -> Result<ToolObservation, String> {
    let shown = |e: io::Error| format!("{}: {e}", path.display());
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
        .map_err(shown)?;
    let meta = file.metadata().map_err(shown)?;
    if !meta.is_file() {
        return Err(format!("{}: not a regular file", path.display()));
    }
    let stat = tool_stat(&meta);
    let (hash, size) = hash_reader(&file).map_err(shown)?;
    Ok(ToolObservation {
        path: path.to_owned(),
        fingerprint: Fingerprint {
            hash,
            size,
            executable: meta.mode() & 0o111 != 0,
        },
        stat,
    })
}

/// The current identity and timestamps of a tool, for the check after
/// execution.
pub fn restat_tool(path: &Path) -> io::Result<StatSnapshot> {
    Ok(tool_stat(&std::fs::metadata(path)?))
}

fn tool_stat(meta: &std::fs::Metadata) -> StatSnapshot {
    let dev = meta.dev();
    StatSnapshot {
        id: FileId {
            dev_major: libc::major(dev),
            dev_minor: libc::minor(dev),
            ino: meta.ino(),
        },
        size: meta.size(),
        mtime: (meta.mtime(), meta.mtime_nsec() as u32),
        ctime: (meta.ctime(), meta.ctime_nsec() as u32),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn fingerprint_covers_content_size_and_executable_bit() {
        let tmp = tempfile::tempdir().unwrap();
        let root = Root::open(tmp.path()).unwrap();
        std::fs::write(tmp.path().join("a"), "hello").unwrap();
        let rel = WorkspacePath::parse("a").unwrap();
        let first = observe_source(&root, &rel, &[], &OutputIds::new()).unwrap();
        assert_eq!(first.fingerprint.size, 5);
        assert_eq!(first.fingerprint.hash, *blake3::hash(b"hello").as_bytes());
        assert!(!first.fingerprint.executable);

        std::fs::set_permissions(tmp.path().join("a"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        let second = observe_source(&root, &rel, &[], &OutputIds::new()).unwrap();
        assert!(second.fingerprint.executable);
        assert_ne!(first.fingerprint, second.fingerprint);
        // A permission change is a status change.
        assert_ne!(first.stat.ctime, second.stat.ctime);
    }

    #[test]
    fn generated_states() {
        let tmp = tempfile::tempdir().unwrap();
        let root = Root::open(tmp.path()).unwrap();
        let rel = WorkspacePath::parse("build/x").unwrap();
        assert_eq!(
            observe_generated(&root, &rel).unwrap(),
            GeneratedState::Missing
        );
        std::fs::create_dir_all(tmp.path().join("build")).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", tmp.path().join("build/x")).unwrap();
        assert_eq!(
            observe_generated(&root, &rel).unwrap(),
            GeneratedState::NotRegular(FileKind::Symlink)
        );
        std::fs::remove_file(tmp.path().join("build/x")).unwrap();
        std::fs::write(tmp.path().join("build/x"), "data").unwrap();
        std::fs::hard_link(tmp.path().join("build/x"), tmp.path().join("build/y")).unwrap();
        match observe_generated(&root, &rel).unwrap() {
            GeneratedState::Regular { observation, nlink } => {
                assert_eq!(nlink, 2);
                assert_eq!(observation.fingerprint.size, 4);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn is22_tool_cache_reuses_only_unchanged_observations() {
        let tmp = tempfile::tempdir().unwrap();
        let tool = tmp.path().join("tool");
        std::fs::write(&tool, "v1").unwrap();
        let cache = ToolCache::default();
        let first = cache.observe(&tool).unwrap();
        // Unchanged: the cached observation is reused.
        assert_eq!(cache.observe(&tool).unwrap(), first);
        std::fs::write(&tool, "v2 changed").unwrap();
        // The re-stat sees the change, so the tool is hashed again.
        assert_ne!(restat_tool(&tool).unwrap(), first.stat);
        let second = cache.observe(&tool).unwrap();
        assert_ne!(second.fingerprint, first.fingerprint);
        assert_eq!(second.fingerprint.size, 10);
        std::fs::remove_file(&tool).unwrap();
        assert!(cache.observe(&tool).is_err());
        assert!(
            ToolCache::default()
                .observe(&tmp.path().join("missing"))
                .is_err()
        );
    }
}
