//! Supervision of one action's process group (ARCHITECTURE.md §11.3 and
//! §11.4).
//!
//! The ordering rules:
//!
//! - the leader is never reaped before the group has drained, so its PID
//!   (and with it the group ID) stays reserved and `killpg` is always safe;
//! - no signal is sent after the reap;
//! - a drain is declared only after the group was sealed with SIGKILL and
//!   two consecutive scans then found no live member;
//! - nothing blocks without a bound: if the group does not drain within the
//!   kill timeout, supervision gives up with `unkillable` and returns
//!   without reaping.

use std::time::Duration;

use super::control::{Events, GroupSignal, LeaderExit, ProcessControl, ReadOutcome};

/// Supervision timing. The defaults are the documented values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timeouts {
    /// Time between SIGTERM and SIGKILL.
    pub grace: Duration,
    /// Time allowed after SIGKILL for the group to drain.
    pub kill: Duration,
    /// Time allowed after the drain for the output pipe to reach EOF.
    pub pipe_eof: Duration,
    /// Interval between process-group scans while waiting for a drain.
    pub scan_interval: Duration,
    /// Upper bound on a single wait while the leader runs.
    pub idle_poll: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            grace: Duration::from_secs(3),
            kill: Duration::from_secs(10),
            pipe_eof: Duration::from_secs(2),
            scan_interval: Duration::from_millis(10),
            idle_poll: Duration::from_millis(500),
        }
    }
}

/// Receives the action's combined stdout and stderr.
pub trait OutputSink {
    fn write(&mut self, data: &[u8]);
}

impl OutputSink for Vec<u8> {
    fn write(&mut self, data: &[u8]) {
        self.extend_from_slice(data);
    }
}

/// Everything supervision observed.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Supervision {
    /// The leader's exit status, if it was observed.
    pub exit: Option<LeaderExit>,
    /// Group members found alive after the leader had exited.
    pub lingering: Vec<u32>,
    /// The pipe did not reach EOF within its deadline after the drain.
    pub pipe_held_open: bool,
    /// Cancellation arrived while the action was supervised.
    pub cancelled: bool,
    /// The group did not drain within the kill timeout; these were the
    /// members still alive. The leader was not reaped.
    pub unkillable: Option<Vec<u32>>,
    /// The leader was reaped.
    pub reaped: bool,
    /// Failures of the supervision calls themselves.
    pub errors: Vec<String>,
}

/// The classified result of supervision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Succeeded,
    Failed(ProcessFailure),
    Cancelled,
    Unkillable { pids: Vec<u32> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessFailure {
    Exit(i32),
    Signal(i32),
    LingeringProcesses { pids: Vec<u32> },
    OutputPipeHeldOpen,
    Supervision(String),
}

impl Supervision {
    pub fn outcome(&self) -> Outcome {
        if let Some(pids) = &self.unkillable {
            return Outcome::Unkillable { pids: pids.clone() };
        }
        if self.cancelled {
            return Outcome::Cancelled;
        }
        if !self.errors.is_empty() {
            return Outcome::Failed(ProcessFailure::Supervision(self.errors.join("; ")));
        }
        match self.exit {
            Some(LeaderExit::Code(0)) if !self.lingering.is_empty() => {
                Outcome::Failed(ProcessFailure::LingeringProcesses {
                    pids: self.lingering.clone(),
                })
            }
            Some(LeaderExit::Code(0)) if self.pipe_held_open => {
                Outcome::Failed(ProcessFailure::OutputPipeHeldOpen)
            }
            Some(LeaderExit::Code(0)) => Outcome::Succeeded,
            Some(LeaderExit::Code(code)) => Outcome::Failed(ProcessFailure::Exit(code)),
            Some(LeaderExit::Signal(signal)) => Outcome::Failed(ProcessFailure::Signal(signal)),
            None => Outcome::Failed(ProcessFailure::Supervision(
                "the leader's exit status was not observed".to_owned(),
            )),
        }
    }
}

/// Reads at most this many chunks per readiness event, so that a process
/// writing continuously cannot starve the rest of the loop.
const READS_PER_EVENT: usize = 16;
const READ_CHUNK: usize = 64 * 1024;

/// Supervises a spawned action until it is complete or found unkillable.
pub fn supervise<C: ProcessControl>(
    ctl: &mut C,
    sink: &mut dyn OutputSink,
    timeouts: &Timeouts,
) -> Supervision {
    let mut supervisor = Supervisor {
        ctl,
        sink,
        t: *timeouts,
        result: Supervision::default(),
        pipe_open: true,
        forced: false,
        buf: vec![0; READ_CHUNK],
    };
    supervisor.run();
    supervisor.result
}

struct Supervisor<'a, C: ProcessControl> {
    ctl: &'a mut C,
    sink: &'a mut dyn OutputSink,
    t: Timeouts,
    result: Supervision,
    pipe_open: bool,
    forced: bool,
    buf: Vec<u8>,
}

impl<C: ProcessControl> Supervisor<'_, C> {
    fn run(&mut self) {
        let terminate = !self.run_until_leader_exits() || self.classify_after_exit();
        if terminate {
            self.signal(GroupSignal::Term);
            self.signal(GroupSignal::Cont);
            if !self.forced {
                self.grace_period();
            }
        }
        // The seal: after this the group can only shrink.
        self.signal(GroupSignal::Kill);
        let exited_before_seal = self.result.exit.is_some();
        if let Err(members) = self.drain_after_seal(exited_before_seal) {
            // Bounded give-up: no reap, no further signals.
            self.close_output();
            self.result.unkillable = Some(members);
            return;
        }
        self.wait_for_pipe_eof();
        match self.ctl.reap() {
            Ok(true) => self.result.reaped = true,
            Ok(false) => self.error("reap", "the leader was not reapable after the drain"),
            Err(e) => self.error("reap", e),
        }
    }

    /// Step 1: wait for the leader. Returns true when the leader exited on
    /// its own, false when termination must start (cancellation or a
    /// supervision error).
    fn run_until_leader_exits(&mut self) -> bool {
        loop {
            let interest = Events {
                output: self.pipe_open,
                leader: true,
                cancel: true,
                force: true,
            };
            let ready = match self.ctl.wait(interest, self.t.idle_poll) {
                Ok(ready) => ready,
                Err(e) => {
                    self.error("poll", e);
                    return false;
                }
            };
            if ready.output {
                self.drain_output();
            }
            if self.note_cancellation(ready) {
                return false;
            }
            if ready.leader {
                match self.ctl.leader_status() {
                    Ok(Some(exit)) => {
                        self.result.exit = Some(exit);
                        return true;
                    }
                    Ok(None) => {}
                    Err(e) => {
                        self.error("waitid", e);
                        return false;
                    }
                }
            }
        }
    }

    /// Step 2: one scan to classify. Returns true if members are still
    /// alive (or the scan failed), meaning termination must run.
    fn classify_after_exit(&mut self) -> bool {
        match self.ctl.scan_group() {
            Ok(members) if members.is_empty() => false,
            Ok(members) => {
                self.add_lingering(&members);
                true
            }
            Err(e) => {
                self.error("scan", e);
                true
            }
        }
    }

    /// Waits up to the grace period after SIGTERM for the leader to exit
    /// and the group to look empty. Ends early on a forced cancellation.
    fn grace_period(&mut self) {
        let deadline = self.ctl.elapsed() + self.t.grace;
        loop {
            let now = self.ctl.elapsed();
            if now >= deadline {
                return;
            }
            let interest = Events {
                output: self.pipe_open,
                leader: self.result.exit.is_none(),
                cancel: !self.result.cancelled,
                force: !self.forced,
            };
            let timeout = (deadline - now).min(self.t.scan_interval);
            let ready = match self.ctl.wait(interest, timeout) {
                Ok(ready) => ready,
                Err(e) => {
                    self.error("poll", e);
                    return;
                }
            };
            if ready.output {
                self.drain_output();
            }
            self.note_cancellation(ready);
            if self.forced {
                return;
            }
            self.poll_leader();
            // An empty scan here only means the seal can come early; the
            // drain itself is established after the seal.
            if self.result.exit.is_some() && matches!(self.ctl.scan_group(), Ok(m) if m.is_empty())
            {
                return;
            }
        }
    }

    /// Step 3, after the seal: scans until two consecutive scans find no
    /// live member and the leader's exit has been observed. Returns the
    /// last members seen if the kill timeout expires first.
    fn drain_after_seal(&mut self, exited_before_seal: bool) -> Result<(), Vec<u32>> {
        let deadline = self.ctl.elapsed() + self.t.kill;
        let mut consecutive_empty = 0;
        let mut last_members = Vec::new();
        loop {
            self.poll_leader();
            match self.ctl.scan_group() {
                Ok(members) if members.is_empty() => consecutive_empty += 1,
                Ok(members) => {
                    consecutive_empty = 0;
                    if exited_before_seal {
                        // Membership only shrinks after the seal, so these
                        // were alive (and possibly missed) before it.
                        self.add_lingering(&members);
                    }
                    last_members = members;
                }
                Err(e) => {
                    consecutive_empty = 0;
                    self.error("scan", e);
                }
            }
            if consecutive_empty >= 2 && self.result.exit.is_some() {
                return Ok(());
            }
            let now = self.ctl.elapsed();
            if now >= deadline {
                return Err(last_members);
            }
            let interest = Events {
                output: self.pipe_open,
                leader: self.result.exit.is_none(),
                cancel: !self.result.cancelled,
                force: false,
            };
            let timeout = (deadline - now).min(self.t.scan_interval);
            match self.ctl.wait(interest, timeout) {
                Ok(ready) => {
                    if ready.output {
                        self.drain_output();
                    }
                    self.note_cancellation(ready);
                }
                Err(e) => self.error("poll", e),
            }
        }
    }

    /// Step 4: reads the pipe to EOF, giving up after the deadline. A
    /// process that left the group can hold the pipe open forever.
    fn wait_for_pipe_eof(&mut self) {
        let deadline = self.ctl.elapsed() + self.t.pipe_eof;
        while self.pipe_open {
            let now = self.ctl.elapsed();
            if now >= deadline {
                self.close_output();
                self.result.pipe_held_open = true;
                return;
            }
            let interest = Events {
                output: true,
                cancel: !self.result.cancelled,
                ..Events::default()
            };
            match self.ctl.wait(interest, deadline - now) {
                Ok(ready) => {
                    if ready.output {
                        self.drain_output();
                    }
                    self.note_cancellation(ready);
                }
                Err(e) => {
                    self.error("poll", e);
                    self.close_output();
                    return;
                }
            }
        }
    }

    /// Records cancellation or force. Returns true if cancellation is set.
    fn note_cancellation(&mut self, ready: Events) -> bool {
        if ready.force {
            self.forced = true;
            self.result.cancelled = true;
        }
        if ready.cancel {
            self.result.cancelled = true;
        }
        self.result.cancelled
    }

    fn poll_leader(&mut self) {
        if self.result.exit.is_none() {
            match self.ctl.leader_status() {
                Ok(Some(exit)) => self.result.exit = Some(exit),
                Ok(None) => {}
                Err(e) => self.error("waitid", e),
            }
        }
    }

    fn drain_output(&mut self) {
        for _ in 0..READS_PER_EVENT {
            match self.ctl.read_output(&mut self.buf) {
                Ok(ReadOutcome::Data(n)) => self.sink.write(&self.buf[..n]),
                Ok(ReadOutcome::WouldBlock) => return,
                Ok(ReadOutcome::Eof) => {
                    self.close_output();
                    return;
                }
                Err(e) => {
                    self.error("read", e);
                    self.close_output();
                    return;
                }
            }
        }
    }

    fn close_output(&mut self) {
        if self.pipe_open {
            self.ctl.close_output();
            self.pipe_open = false;
        }
    }

    fn signal(&mut self, signal: GroupSignal) {
        if let Err(e) = self.ctl.signal_group(signal) {
            self.error("kill", e);
        }
    }

    fn add_lingering(&mut self, members: &[u32]) {
        for &pid in members {
            if !self.result.lingering.contains(&pid) {
                self.result.lingering.push(pid);
            }
        }
    }

    fn error(&mut self, op: &str, e: impl ToString) {
        let message = format!("{op}: {}", e.to_string());
        if !self.result.errors.contains(&message) {
            self.result.errors.push(message);
        }
    }
}
