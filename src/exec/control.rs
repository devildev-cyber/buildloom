//! The operations the supervisor needs from a running process group.
//!
//! The interface has no blocking operation: `wait` takes a timeout, and the
//! two status queries correspond to `waitid` with `WNOHANG`. This is what
//! keeps every supervision path bounded, and it lets the supervisor be
//! tested against a scripted implementation.

use std::fmt;
use std::io;
use std::time::Duration;

/// Signals the supervisor sends to an action's process group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupSignal {
    Term,
    Cont,
    Kill,
}

/// Event sources the supervisor waits on. The same type reports which of
/// them are ready.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Events {
    /// The output pipe is readable (data, EOF or error).
    pub output: bool,
    /// The leader has exited.
    pub leader: bool,
    /// The build is being cancelled.
    pub cancel: bool,
    /// A second interrupt asked to skip the grace period.
    pub force: bool,
}

impl Events {
    pub fn any(self) -> bool {
        self.output || self.leader || self.cancel || self.force
    }
}

/// Result of one non-blocking read from the output pipe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadOutcome {
    Data(usize),
    WouldBlock,
    Eof,
}

/// How the group leader ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaderExit {
    Code(i32),
    Signal(i32),
}

impl fmt::Display for LeaderExit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Code(code) => write!(f, "exit code {code}"),
            Self::Signal(signal) => write!(f, "signal {signal}"),
        }
    }
}

pub trait ProcessControl {
    /// Monotonic time since the action was spawned.
    fn elapsed(&self) -> Duration;

    /// Waits until one of `interest` is ready or `timeout` passes, and
    /// reports what is ready. An interrupted wait reports nothing ready.
    fn wait(&mut self, interest: Events, timeout: Duration) -> io::Result<Events>;

    /// Reads from the output pipe without blocking.
    fn read_output(&mut self, buf: &mut [u8]) -> io::Result<ReadOutcome>;

    /// Closes the read end of the output pipe.
    fn close_output(&mut self);

    /// The leader's exit status if it has exited, **without reaping it**
    /// (`waitid(WEXITED | WNOWAIT | WNOHANG)`).
    fn leader_status(&mut self) -> io::Result<Option<LeaderExit>>;

    /// Live (non-zombie) processes in the action's process group. The
    /// result only classifies; it is never proof that the group is empty.
    fn scan_group(&mut self) -> io::Result<Vec<u32>>;

    /// Sends a signal to the whole process group. A group that no longer
    /// exists is not an error.
    fn signal_group(&mut self, signal: GroupSignal) -> io::Result<()>;

    /// Reaps the leader if it has exited (`waitid(WEXITED | WNOHANG)`).
    /// Returns whether it was reaped.
    fn reap(&mut self) -> io::Result<bool>;
}
