//! A scripted [`ProcessControl`] with simulated time, used to test the
//! supervisor's ordering rules and timeouts (PS15–PS18 in TESTING.md).

use std::io;
use std::time::Duration;

use super::control::{Events, GroupSignal, LeaderExit, ProcessControl, ReadOutcome};
use super::supervise::{Outcome, ProcessFailure, Timeouts, supervise};

const LEADER: u32 = 100;

/// How a simulated process reacts to a signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reaction {
    Dies,
    DiesAfter(Duration),
    Ignores,
}

#[derive(Debug, Clone)]
struct Proc {
    pid: u32,
    alive: bool,
    death_at: Option<Duration>,
    on_term: Reaction,
    on_kill: Reaction,
    /// Not reported by scans until the group has been sealed, to model a
    /// process that a non-atomic `/proc` walk missed.
    hidden_before_seal: bool,
}

impl Proc {
    fn new(pid: u32) -> Self {
        Self {
            pid,
            alive: true,
            death_at: None,
            on_term: Reaction::Dies,
            on_kill: Reaction::Dies,
            hidden_before_seal: false,
        }
    }

    fn react(&mut self, reaction: Reaction, now: Duration) {
        let at = match reaction {
            Reaction::Dies => now,
            Reaction::DiesAfter(d) => now + d,
            Reaction::Ignores => return,
        };
        if self.alive {
            self.death_at = Some(self.death_at.map_or(at, |t| t.min(at)));
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Call {
    Wait,
    Read,
    Close,
    Status(bool),
    Scan(Vec<u32>),
    Signal(GroupSignal, Duration),
    Reap(bool),
}

#[derive(Debug)]
struct Fake {
    now: Duration,
    leader: Proc,
    natural_exit: LeaderExit,
    killed_by: Option<i32>,
    members: Vec<Proc>,
    sealed: bool,
    reaped: bool,
    pipe_closed: bool,
    /// An escaped process holds the write end of the pipe forever.
    pipe_held: bool,
    output: Vec<Vec<u8>>,
    cancel_at: Option<Duration>,
    force_at: Option<Duration>,
    calls: Vec<Call>,
}

impl Fake {
    /// A leader that exits with `code` at time `exit_at`.
    fn new(exit_at: Duration, code: i32) -> Self {
        let mut leader = Proc::new(LEADER);
        leader.death_at = Some(exit_at);
        Self {
            now: Duration::ZERO,
            leader,
            natural_exit: LeaderExit::Code(code),
            killed_by: None,
            members: Vec::new(),
            sealed: false,
            reaped: false,
            pipe_closed: false,
            pipe_held: false,
            output: vec![b"hello\n".to_vec()],
            cancel_at: None,
            force_at: None,
            calls: Vec::new(),
        }
    }

    fn member(mut self, proc: Proc) -> Self {
        self.members.push(proc);
        self
    }

    fn procs_mut(&mut self) -> impl Iterator<Item = &mut Proc> {
        std::iter::once(&mut self.leader).chain(self.members.iter_mut())
    }

    fn tick(&mut self) {
        let now = self.now;
        for p in self.procs_mut() {
            if p.alive && p.death_at.is_some_and(|t| t <= now) {
                p.alive = false;
            }
        }
    }

    fn anyone_alive(&self) -> bool {
        self.leader.alive || self.members.iter().any(|p| p.alive)
    }

    fn pipe_eof(&self) -> bool {
        !self.anyone_alive() && !self.pipe_held
    }

    fn ready(&self, interest: Events) -> Events {
        Events {
            output: interest.output
                && !self.pipe_closed
                && (!self.output.is_empty() || self.pipe_eof()),
            leader: interest.leader && !self.leader.alive,
            cancel: interest.cancel && self.cancel_at.is_some_and(|t| t <= self.now),
            force: interest.force && self.force_at.is_some_and(|t| t <= self.now),
        }
    }

    fn next_event(&self) -> Option<Duration> {
        self.procs()
            .filter(|p| p.alive)
            .filter_map(|p| p.death_at)
            .chain(self.cancel_at)
            .chain(self.force_at)
            .filter(|&t| t > self.now)
            .min()
    }

    fn procs(&self) -> impl Iterator<Item = &Proc> {
        std::iter::once(&self.leader).chain(self.members.iter())
    }

    fn signal_index(&self, signal: GroupSignal) -> Option<usize> {
        self.calls
            .iter()
            .position(|c| matches!(c, Call::Signal(s, _) if *s == signal))
    }

    fn signal_time(&self, signal: GroupSignal) -> Option<Duration> {
        self.calls.iter().find_map(|c| match c {
            Call::Signal(s, t) if *s == signal => Some(*t),
            _ => None,
        })
    }

    /// Checks the ordering rules over the recorded calls.
    fn assert_ordering_rules(&self) {
        let reap = self.calls.iter().position(|c| matches!(c, Call::Reap(_)));
        if let Some(reap) = reap {
            // No signal after the reap.
            assert!(
                !self.calls[reap..]
                    .iter()
                    .any(|c| matches!(c, Call::Signal(..))),
                "signal after reap: {:?}",
                self.calls
            );
            // The reap follows the seal and two consecutive empty scans.
            let seal = self
                .signal_index(GroupSignal::Kill)
                .expect("reap without a seal");
            assert!(seal < reap);
            let scans: Vec<&Vec<u32>> = self.calls[seal..reap]
                .iter()
                .filter_map(|c| match c {
                    Call::Scan(m) => Some(m),
                    _ => None,
                })
                .collect();
            assert!(
                scans.len() >= 2 && scans[scans.len() - 2..].iter().all(|m| m.is_empty()),
                "reap without two empty post-seal scans: {:?}",
                self.calls
            );
        }
        // SIGCONT immediately follows SIGTERM.
        if let Some(term) = self.signal_index(GroupSignal::Term) {
            assert!(matches!(
                self.calls.get(term + 1),
                Some(Call::Signal(GroupSignal::Cont, _))
            ));
        }
    }
}

impl ProcessControl for Fake {
    fn elapsed(&self) -> Duration {
        self.now
    }

    fn wait(&mut self, interest: Events, timeout: Duration) -> io::Result<Events> {
        self.calls.push(Call::Wait);
        self.tick();
        let ready = self.ready(interest);
        if ready.any() {
            return Ok(ready);
        }
        let limit = self.now + timeout;
        self.now = self.next_event().map_or(limit, |t| t.min(limit));
        self.tick();
        Ok(self.ready(interest))
    }

    fn read_output(&mut self, buf: &mut [u8]) -> io::Result<ReadOutcome> {
        self.calls.push(Call::Read);
        assert!(!self.pipe_closed, "read after close");
        if !self.output.is_empty() {
            let chunk = self.output.remove(0);
            buf[..chunk.len()].copy_from_slice(&chunk);
            return Ok(ReadOutcome::Data(chunk.len()));
        }
        Ok(if self.pipe_eof() {
            ReadOutcome::Eof
        } else {
            ReadOutcome::WouldBlock
        })
    }

    fn close_output(&mut self) {
        self.calls.push(Call::Close);
        self.pipe_closed = true;
    }

    fn leader_status(&mut self) -> io::Result<Option<LeaderExit>> {
        self.tick();
        assert!(!self.reaped, "status query after reap");
        let exited = !self.leader.alive;
        self.calls.push(Call::Status(exited));
        let exit = match self.killed_by {
            Some(signal) => LeaderExit::Signal(signal),
            None => self.natural_exit,
        };
        Ok(exited.then_some(exit))
    }

    fn scan_group(&mut self) -> io::Result<Vec<u32>> {
        self.tick();
        let sealed = self.sealed;
        let members: Vec<u32> = self
            .procs()
            .filter(|p| p.alive && (sealed || !p.hidden_before_seal))
            .map(|p| p.pid)
            .collect();
        self.calls.push(Call::Scan(members.clone()));
        Ok(members)
    }

    fn signal_group(&mut self, signal: GroupSignal) -> io::Result<()> {
        assert!(!self.reaped, "signal after reap");
        self.calls.push(Call::Signal(signal, self.now));
        let now = self.now;
        let leader_was_alive = self.leader.alive;
        let natural_death = self.leader.death_at;
        match signal {
            GroupSignal::Term => {
                for p in self.procs_mut() {
                    let reaction = p.on_term;
                    p.react(reaction, now);
                }
            }
            GroupSignal::Cont => {}
            GroupSignal::Kill => {
                self.sealed = true;
                for p in self.procs_mut() {
                    let reaction = p.on_kill;
                    p.react(reaction, now);
                }
            }
        }
        // A leader whose death the signal brought forward was killed by it.
        if leader_was_alive && self.killed_by.is_none() && self.leader.death_at != natural_death {
            self.killed_by = match signal {
                GroupSignal::Term => Some(15),
                GroupSignal::Kill => Some(9),
                GroupSignal::Cont => None,
            };
        }
        self.tick();
        Ok(())
    }

    fn reap(&mut self) -> io::Result<bool> {
        self.tick();
        let reaped = !self.leader.alive;
        self.calls.push(Call::Reap(reaped));
        self.reaped = reaped;
        Ok(reaped)
    }
}

fn timeouts() -> Timeouts {
    Timeouts {
        grace: Duration::from_secs(3),
        kill: Duration::from_secs(10),
        pipe_eof: Duration::from_secs(2),
        scan_interval: Duration::from_millis(10),
        idle_poll: Duration::from_millis(500),
    }
}

fn secs(s: f64) -> Duration {
    Duration::from_secs_f64(s)
}

fn run(fake: &mut Fake) -> super::Supervision {
    let mut sink = Vec::new();
    let result = supervise(fake, &mut sink, &timeouts());
    fake.assert_ordering_rules();
    result
}

#[test]
fn clean_exit_seals_and_drains_before_reaping() {
    let mut fake = Fake::new(secs(1.0), 0);
    let result = run(&mut fake);
    assert_eq!(result.outcome(), Outcome::Succeeded);
    assert!(result.reaped);
    // The group is sealed even though the first scan found it empty.
    assert!(fake.signal_index(GroupSignal::Kill).is_some());
    assert!(fake.signal_index(GroupSignal::Term).is_none());
    assert!(fake.now < secs(1.1), "finished at {:?}", fake.now);
}

#[test]
fn nonzero_exit_and_signal_are_failures() {
    let mut fake = Fake::new(secs(0.5), 3);
    assert_eq!(
        run(&mut fake).outcome(),
        Outcome::Failed(ProcessFailure::Exit(3))
    );
    let mut fake = Fake::new(secs(0.5), 0);
    fake.natural_exit = LeaderExit::Signal(11);
    assert_eq!(
        run(&mut fake).outcome(),
        Outcome::Failed(ProcessFailure::Signal(11))
    );
}

// PS15: lingering members and an ignored SIGTERM.
#[test]
fn ps15_lingering_member_ignoring_term_is_killed_after_grace() {
    let mut member = Proc::new(201);
    member.on_term = Reaction::Ignores;
    let mut fake = Fake::new(secs(1.0), 0).member(member);
    let result = run(&mut fake);
    assert_eq!(
        result.outcome(),
        Outcome::Failed(ProcessFailure::LingeringProcesses { pids: vec![201] })
    );
    let term = fake.signal_time(GroupSignal::Term).unwrap();
    let kill = fake.signal_time(GroupSignal::Kill).unwrap();
    assert_eq!(term, secs(1.0));
    assert!(
        kill - term >= timeouts().grace,
        "SIGKILL after {:?}",
        kill - term
    );
    assert!(result.reaped);
}

#[test]
fn ps15_member_honouring_term_ends_grace_early() {
    let mut member = Proc::new(201);
    member.on_term = Reaction::DiesAfter(secs(0.2));
    let mut fake = Fake::new(secs(1.0), 0).member(member);
    let result = run(&mut fake);
    assert!(matches!(
        result.outcome(),
        Outcome::Failed(ProcessFailure::LingeringProcesses { .. })
    ));
    let kill = fake.signal_time(GroupSignal::Kill).unwrap();
    assert!(kill < secs(1.5), "sealed at {kill:?}");
}

// PS16: nothing dies, even after SIGKILL.
#[test]
fn ps16_unkillable_group_gives_up_without_reaping() {
    let mut fake = Fake::new(Duration::MAX, 0);
    fake.leader.on_term = Reaction::Ignores;
    fake.leader.on_kill = Reaction::Ignores;
    let mut member = Proc::new(202);
    member.on_term = Reaction::Ignores;
    member.on_kill = Reaction::Ignores;
    fake = fake.member(member);
    fake.cancel_at = Some(secs(1.0));
    let result = run(&mut fake);
    assert_eq!(
        result.outcome(),
        Outcome::Unkillable {
            pids: vec![LEADER, 202]
        }
    );
    assert!(!result.reaped);
    assert!(!fake.calls.iter().any(|c| matches!(c, Call::Reap(_))));
    assert!(fake.pipe_closed);
    // Bounded: cancellation + grace + kill timeout.
    let expected = secs(1.0) + timeouts().grace + timeouts().kill;
    assert!(
        fake.now >= expected && fake.now < expected + secs(0.1),
        "{:?}",
        fake.now
    );
    // No signal after giving up: the last signal is the seal.
    let last_signal = fake
        .calls
        .iter()
        .rev()
        .find_map(|c| match c {
            Call::Signal(s, _) => Some(*s),
            _ => None,
        })
        .unwrap();
    assert_eq!(last_signal, GroupSignal::Kill);
}

#[test]
fn ps16_unkillable_after_clean_exit_with_stuck_member() {
    let mut member = Proc::new(203);
    member.on_term = Reaction::Ignores;
    member.on_kill = Reaction::Ignores;
    let mut fake = Fake::new(secs(0.5), 0).member(member);
    let result = run(&mut fake);
    assert_eq!(result.outcome(), Outcome::Unkillable { pids: vec![203] });
    assert!(!fake.calls.iter().any(|c| matches!(c, Call::Reap(_))));
}

// PS17: the pre-seal scan misses a member.
#[test]
fn ps17_member_missed_before_seal_is_still_lingering() {
    let mut member = Proc::new(204);
    member.hidden_before_seal = true;
    member.on_kill = Reaction::DiesAfter(secs(0.05));
    let mut fake = Fake::new(secs(1.0), 0).member(member);
    let result = run(&mut fake);
    // The pre-seal scan was empty, so no SIGTERM was sent...
    assert!(fake.signal_index(GroupSignal::Term).is_none());
    // ...but the drain was not declared from it.
    assert_eq!(
        result.outcome(),
        Outcome::Failed(ProcessFailure::LingeringProcesses { pids: vec![204] })
    );
    assert!(result.reaped);
}

// PS18: a member disappears between two post-seal scans.
#[test]
fn ps18_drain_requires_two_consecutive_empty_scans() {
    let mut member = Proc::new(205);
    member.on_term = Reaction::Ignores;
    member.on_kill = Reaction::DiesAfter(secs(0.025));
    let mut fake = Fake::new(secs(1.0), 0).member(member);
    let result = run(&mut fake);
    assert!(result.reaped);
    let seal = fake.signal_index(GroupSignal::Kill).unwrap();
    let post: Vec<&Vec<u32>> = fake.calls[seal..]
        .iter()
        .filter_map(|c| match c {
            Call::Scan(m) => Some(m),
            _ => None,
        })
        .collect();
    let first_empty = post.iter().position(|m| m.is_empty()).unwrap();
    assert!(first_empty >= 1, "member seen after the seal: {post:?}");
    assert!(post.len() >= first_empty + 2);
}

// PS12: cancellation while the group drains after exit 0.
#[test]
fn ps12_cancellation_during_drain_wins() {
    let mut member = Proc::new(206);
    member.hidden_before_seal = true;
    member.on_kill = Reaction::DiesAfter(secs(0.5));
    let mut fake = Fake::new(secs(1.0), 0).member(member);
    fake.cancel_at = Some(secs(1.2));
    let result = run(&mut fake);
    assert_eq!(result.outcome(), Outcome::Cancelled);
    assert!(result.reaped);
}

#[test]
fn cancellation_while_running_terminates_the_group() {
    let mut fake = Fake::new(Duration::MAX, 0);
    fake.leader.on_term = Reaction::DiesAfter(secs(0.1));
    fake.cancel_at = Some(secs(2.0));
    let result = run(&mut fake);
    assert_eq!(result.outcome(), Outcome::Cancelled);
    assert_eq!(fake.signal_time(GroupSignal::Term), Some(secs(2.0)));
    assert!(fake.signal_time(GroupSignal::Kill).unwrap() < secs(2.2));
    assert_eq!(result.exit, Some(LeaderExit::Signal(15)));
    assert!(result.reaped);
}

#[test]
fn forced_cancellation_skips_the_grace_period() {
    let mut fake = Fake::new(Duration::MAX, 0);
    fake.leader.on_term = Reaction::Ignores;
    fake.cancel_at = Some(secs(1.0));
    fake.force_at = Some(secs(1.5));
    let result = run(&mut fake);
    assert_eq!(result.outcome(), Outcome::Cancelled);
    assert_eq!(fake.signal_time(GroupSignal::Kill), Some(secs(1.5)));
}

#[test]
fn force_before_termination_sends_kill_immediately() {
    let mut fake = Fake::new(Duration::MAX, 0);
    fake.leader.on_term = Reaction::Ignores;
    fake.cancel_at = Some(secs(1.0));
    fake.force_at = Some(secs(1.0));
    run(&mut fake);
    assert_eq!(fake.signal_time(GroupSignal::Kill), Some(secs(1.0)));
}

// PS9, modelled: an escaped process holds the pipe.
#[test]
fn ps9_held_pipe_fails_after_the_eof_deadline() {
    let mut fake = Fake::new(secs(1.0), 0);
    fake.pipe_held = true;
    let result = run(&mut fake);
    assert_eq!(
        result.outcome(),
        Outcome::Failed(ProcessFailure::OutputPipeHeldOpen)
    );
    assert!(fake.pipe_closed);
    assert!(
        fake.now >= secs(3.0) && fake.now < secs(3.1),
        "{:?}",
        fake.now
    );
    assert!(result.reaped);
}
