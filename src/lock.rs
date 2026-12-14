//! The workspace lock: `flock` on `.buildloom/lock`, held for the lifetime
//! of a command. The lock file is never unlinked (see `statedir`).

use std::fs::File;
use std::os::fd::AsFd;

use rustix::fs::{FlockOperation, flock};
use rustix::io::Errno;

use crate::statedir::{StateDir, StateDirError, StateFile};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockMode {
    /// `build` and `clean`.
    Exclusive,
    /// Commands that only read state.
    Shared,
}

#[derive(Debug, thiserror::Error)]
pub enum LockError {
    #[error("workspace is busy: another BuildLoom process holds .buildloom/lock")]
    Busy,
    #[error(transparent)]
    State(#[from] StateDirError),
    #[error(".buildloom/lock: flock: {0}")]
    Io(std::io::Error),
}

/// A held workspace lock. Dropping it closes the file, which releases the
/// lock; the file itself stays in place.
#[derive(Debug)]
pub struct WorkspaceLock {
    _file: File,
    mode: LockMode,
}

impl WorkspaceLock {
    /// Takes the lock without waiting. A conflicting holder gives
    /// [`LockError::Busy`].
    pub fn acquire(state: &StateDir, mode: LockMode) -> Result<Self, LockError> {
        let file = state.open_file(StateFile::Lock, true)?;
        let operation = match mode {
            LockMode::Exclusive => FlockOperation::NonBlockingLockExclusive,
            LockMode::Shared => FlockOperation::NonBlockingLockShared,
        };
        loop {
            match flock(file.as_fd(), operation) {
                Ok(()) => return Ok(Self { _file: file, mode }),
                Err(Errno::INTR) => continue,
                Err(Errno::WOULDBLOCK) => return Err(LockError::Busy),
                Err(e) => return Err(LockError::Io(e.into())),
            }
        }
    }

    pub fn mode(&self) -> LockMode {
        self.mode
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fsops::Root;

    // flock locks belong to the open file description, so two opens in one
    // process conflict exactly like two processes would.
    #[test]
    fn sc9_exclusive_and_shared_modes_conflict_as_documented() {
        let tmp = tempfile::tempdir().unwrap();
        let root = Root::open(tmp.path()).unwrap();
        let state = StateDir::create(&root).unwrap();

        let held = WorkspaceLock::acquire(&state, LockMode::Exclusive).unwrap();
        assert_eq!(held.mode(), LockMode::Exclusive);
        for mode in [LockMode::Exclusive, LockMode::Shared] {
            assert!(matches!(
                WorkspaceLock::acquire(&state, mode),
                Err(LockError::Busy)
            ));
        }
        drop(held);

        let a = WorkspaceLock::acquire(&state, LockMode::Shared).unwrap();
        let b = WorkspaceLock::acquire(&state, LockMode::Shared).unwrap();
        assert!(matches!(
            WorkspaceLock::acquire(&state, LockMode::Exclusive),
            Err(LockError::Busy)
        ));
        drop((a, b));
        WorkspaceLock::acquire(&state, LockMode::Exclusive).unwrap();
        assert!(tmp.path().join(".buildloom/lock").exists());
    }

    #[test]
    fn fs23_hard_linked_lock_file_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let root = Root::open(tmp.path()).unwrap();
        let state = StateDir::create(&root).unwrap();
        std::fs::write(tmp.path().join("victim"), "x").unwrap();
        std::fs::hard_link(
            tmp.path().join("victim"),
            tmp.path().join(".buildloom/lock"),
        )
        .unwrap();
        assert!(matches!(
            WorkspaceLock::acquire(&state, LockMode::Exclusive),
            Err(LockError::State(StateDirError::HardLinked { .. }))
        ));
    }
}
