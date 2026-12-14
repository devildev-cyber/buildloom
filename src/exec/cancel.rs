//! Build-wide cancellation, visible to every supervisor's `poll`.
//!
//! Two eventfds are written once and never read, so they stay readable:
//! one for cancellation, one for a forced cancellation that skips the grace
//! period.

use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rustix::event::{EventfdFlags, eventfd};

#[derive(Debug, Clone)]
pub struct CancelToken {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    cancel_fd: OwnedFd,
    force_fd: OwnedFd,
    cancelled: AtomicBool,
    forced: AtomicBool,
}

impl CancelToken {
    pub fn new() -> io::Result<Self> {
        let flags = EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK;
        Ok(Self {
            inner: Arc::new(Inner {
                cancel_fd: eventfd(0, flags)?,
                force_fd: eventfd(0, flags)?,
                cancelled: AtomicBool::new(false),
                forced: AtomicBool::new(false),
            }),
        })
    }

    /// Starts cancellation. Idempotent.
    pub fn cancel(&self) {
        if !self.inner.cancelled.swap(true, Ordering::SeqCst) {
            signal(&self.inner.cancel_fd);
        }
    }

    /// Cancels and asks supervisors to skip the grace period. Idempotent.
    pub fn force(&self) {
        self.cancel();
        if !self.inner.forced.swap(true, Ordering::SeqCst) {
            signal(&self.inner.force_fd);
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::SeqCst)
    }

    pub fn is_forced(&self) -> bool {
        self.inner.forced.load(Ordering::SeqCst)
    }

    pub(crate) fn cancel_fd(&self) -> BorrowedFd<'_> {
        self.inner.cancel_fd.as_fd()
    }

    pub(crate) fn force_fd(&self) -> BorrowedFd<'_> {
        self.inner.force_fd.as_fd()
    }
}

fn signal(fd: &OwnedFd) {
    // Writing 1 to an eventfd only fails if the counter would overflow,
    // which a single write cannot cause.
    let _ = rustix::io::write(fd, &1u64.to_ne_bytes());
}
