//! [`ProcessControl`] for a real process group on Linux.

use std::ffi::OsStr;
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use rustix::io::Errno;
use rustix::process::{
    Pid, PidfdFlags, Signal, WaitId, WaitIdOptions, kill_process_group, pidfd_open, waitid,
};

use super::cancel::CancelToken;
use super::control::{Events, GroupSignal, LeaderExit, ProcessControl, ReadOutcome};

/// What to run. `program` is the resolved tool; `arg0` is what the action
/// wrote as `argv[0]`.
#[derive(Debug, Clone)]
pub struct SpawnSpec<'a> {
    pub program: &'a Path,
    pub arg0: &'a str,
    pub args: &'a [String],
    pub env: &'a [(String, String)],
    pub cwd: &'a Path,
}

#[derive(Debug)]
pub struct LinuxProcess {
    pid: Pid,
    /// `None` only if `pidfd_open` failed after the spawn; the process is
    /// then watched by polling `waitid` on its PID, which stays reserved
    /// because it is never reaped before the drain.
    pidfd: Option<OwnedFd>,
    output: Option<OwnedFd>,
    cancel: CancelToken,
    start: Instant,
    setup_error: Option<String>,
}

/// Makes sure exited children stay waitable. An inherited `SIG_IGN` for
/// SIGCHLD would make the kernel reap children automatically, which would
/// free the leader's PID (and its group ID) while group members may still
/// be signalled.
pub fn prepare_process() {
    // SAFETY: setting SIGCHLD to its default disposition has no
    // preconditions and installs no handler.
    unsafe {
        libc::signal(libc::SIGCHLD, libc::SIG_DFL);
    }
}

/// Spawns an action as the leader of a new process group, with stdin
/// from `/dev/null` and stdout and stderr on one pipe.
///
/// Everything that can fail is set up before the spawn, except
/// `pidfd_open`. If that fails, the process is still returned, with
/// [`LinuxProcess::setup_error`] set: the caller must kill and supervise
/// it like any other action, so no child is ever left unsupervised.
pub fn spawn(spec: &SpawnSpec<'_>, cancel: CancelToken) -> io::Result<LinuxProcess> {
    spawn_with(spec, cancel, |pid| pidfd_open(pid, PidfdFlags::empty()))
}

pub(crate) fn spawn_with(
    spec: &SpawnSpec<'_>,
    cancel: CancelToken,
    open_pidfd: impl FnOnce(Pid) -> Result<OwnedFd, Errno>,
) -> io::Result<LinuxProcess> {
    let (reader, writer) = io::pipe()?;
    let output = OwnedFd::from(reader);
    let flags = fcntl_getfl(&output)?;
    fcntl_setfl(&output, flags | OFlags::NONBLOCK)?;
    let mut command = Command::new(spec.program);
    command
        .arg0(spec.arg0)
        .args(spec.args)
        .env_clear()
        .envs(spec.env.iter().map(|(k, v)| (OsStr::new(k), OsStr::new(v))))
        .current_dir(spec.cwd)
        .stdin(Stdio::null())
        .stdout(writer.try_clone()?)
        .stderr(writer)
        .process_group(0);
    let spawned = command.spawn();
    // The command holds the parent's copies of the write end; dropping it
    // leaves the children as the only writers, so EOF means they are done.
    drop(command);
    let child = spawned?;
    let pid = Pid::from_raw(child.id() as i32).expect("spawned child has a valid PID");
    // `Child` neither waits nor kills on drop; from here on the process is
    // managed only through its pidfd (or PID) and process group.
    drop(child);
    let (pidfd, setup_error) = match open_pidfd(pid) {
        Ok(fd) => (Some(fd), None),
        Err(e) => (None, Some(format!("pidfd_open: {}", io::Error::from(e)))),
    };
    Ok(LinuxProcess {
        pid,
        pidfd,
        output: Some(output),
        cancel,
        start: Instant::now(),
        setup_error,
    })
}

/// How often the leader is checked when there is no pidfd to poll.
const PID_POLL: Duration = Duration::from_millis(10);

impl LinuxProcess {
    pub fn pid(&self) -> u32 {
        self.pid.as_raw_nonzero().get() as u32
    }

    /// Set when supervision could not be fully set up after the spawn. The
    /// process must then be killed and supervised to completion, and the
    /// action fails with this message.
    pub fn setup_error(&self) -> Option<&str> {
        self.setup_error.as_deref()
    }

    fn wait_id(&self) -> WaitId<'_> {
        match &self.pidfd {
            Some(fd) => WaitId::PidFd(fd.as_fd()),
            None => WaitId::Pid(self.pid),
        }
    }
}

fn timespec(d: Duration) -> Timespec {
    Timespec {
        tv_sec: d.as_secs() as _,
        tv_nsec: d.subsec_nanos() as _,
    }
}

const READY: PollFlags = PollFlags::IN.union(PollFlags::HUP).union(PollFlags::ERR);

impl ProcessControl for LinuxProcess {
    fn elapsed(&self) -> Duration {
        self.start.elapsed()
    }

    fn wait(&mut self, interest: Events, timeout: Duration) -> io::Result<Events> {
        let mut fds = Vec::with_capacity(4);
        let mut kinds = Vec::with_capacity(4);
        if interest.output
            && let Some(output) = &self.output
        {
            fds.push(PollFd::new(output, PollFlags::IN));
            kinds.push(0);
        }
        let mut timeout = timeout;
        if interest.leader {
            match &self.pidfd {
                Some(pidfd) => {
                    fds.push(PollFd::new(pidfd, PollFlags::IN));
                    kinds.push(1);
                }
                None => timeout = timeout.min(PID_POLL),
            }
        }
        if interest.cancel {
            fds.push(PollFd::from_borrowed_fd(
                self.cancel.cancel_fd(),
                PollFlags::IN,
            ));
            kinds.push(2);
        }
        if interest.force {
            fds.push(PollFd::from_borrowed_fd(
                self.cancel.force_fd(),
                PollFlags::IN,
            ));
            kinds.push(3);
        }
        match poll(&mut fds, Some(&timespec(timeout))) {
            Ok(_) => {}
            Err(Errno::INTR) => return Ok(Events::default()),
            Err(e) => return Err(e.into()),
        }
        let mut ready = Events::default();
        for (fd, kind) in fds.iter().zip(kinds) {
            if fd.revents().intersects(READY) {
                match kind {
                    0 => ready.output = true,
                    1 => ready.leader = true,
                    2 => ready.cancel = true,
                    _ => ready.force = true,
                }
            }
        }
        drop(fds);
        if interest.leader && self.pidfd.is_none() {
            ready.leader = self.leader_status()?.is_some();
        }
        Ok(ready)
    }

    fn read_output(&mut self, buf: &mut [u8]) -> io::Result<ReadOutcome> {
        let Some(output) = &self.output else {
            return Ok(ReadOutcome::Eof);
        };
        match rustix::io::read(output, buf) {
            Ok(0) => Ok(ReadOutcome::Eof),
            Ok(n) => Ok(ReadOutcome::Data(n)),
            Err(Errno::AGAIN | Errno::INTR) => Ok(ReadOutcome::WouldBlock),
            Err(e) => Err(e.into()),
        }
    }

    fn close_output(&mut self) {
        self.output = None;
    }

    fn leader_status(&mut self) -> io::Result<Option<LeaderExit>> {
        let options = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT | WaitIdOptions::NOHANG;
        wait_status(self.wait_id(), options)
    }

    fn scan_group(&mut self) -> io::Result<Vec<u32>> {
        scan_process_group(self.pid())
    }

    fn signal_group(&mut self, signal: GroupSignal) -> io::Result<()> {
        let signal = match signal {
            GroupSignal::Term => Signal::TERM,
            GroupSignal::Cont => Signal::CONT,
            GroupSignal::Kill => Signal::KILL,
        };
        match kill_process_group(self.pid, signal) {
            Ok(()) | Err(Errno::SRCH) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    fn reap(&mut self) -> io::Result<bool> {
        let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG;
        Ok(wait_status(self.wait_id(), options)?.is_some())
    }
}

/// The flags of every `waitid` call made here include `WNOHANG`.
fn wait_status(id: WaitId<'_>, options: WaitIdOptions) -> io::Result<Option<LeaderExit>> {
    debug_assert!(options.contains(WaitIdOptions::NOHANG));
    loop {
        match waitid(id.clone(), options) {
            Ok(None) => return Ok(None),
            Ok(Some(status)) => {
                return match (status.exit_status(), status.terminating_signal()) {
                    (Some(code), _) => Ok(Some(LeaderExit::Code(code))),
                    (None, Some(signal)) => Ok(Some(LeaderExit::Signal(signal))),
                    (None, None) => Err(io::Error::other(
                        "waitid reported a state other than termination",
                    )),
                };
            }
            Err(Errno::INTR) => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

/// Live members of process group `pgid`, from `/proc/<pid>/stat`.
/// Zombies are not members for this purpose: they run no code.
pub fn scan_process_group(pgid: u32) -> io::Result<Vec<u32>> {
    scan_process_group_in(Path::new("/proc"), pgid)
}

/// Scans a `/proc`-like directory. A process that exits during the scan
/// makes its `stat` read fail with `ENOENT` or `ESRCH`; that process is
/// gone and is skipped. Any other failure, or a `stat` that cannot be
/// parsed, is an error: the group cannot be classified, so the caller must
/// not take the result as "empty".
pub(crate) fn scan_process_group_in(proc: &Path, pgid: u32) -> io::Result<Vec<u32>> {
    scan_with(proc, pgid, |path| std::fs::read(path))
}

/// How often a stat line that cannot be parsed is read again before it is
/// treated as an error.
const STAT_ATTEMPTS: usize = 3;

/// [`scan_process_group_in`] with the stat reader as a parameter, so tests
/// can model a process that exits between two reads.
fn scan_with(
    proc: &Path,
    pgid: u32,
    mut read: impl FnMut(&Path) -> io::Result<Vec<u8>>,
) -> io::Result<Vec<u32>> {
    let mut members = Vec::new();
    for entry in std::fs::read_dir(proc)? {
        let entry = entry?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let stat_path = entry.path().join("stat");
        let (state, group) = match read_stat(&stat_path, &mut read)? {
            Stat::Parsed(state, group) => (state, group),
            Stat::Gone => continue,
            Stat::Unrecognized(content) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "{}: unrecognized format: {:?}",
                        stat_path.display(),
                        String::from_utf8_lossy(&content)
                    ),
                ));
            }
        };
        if group == pgid && state != b'Z' && state != b'X' {
            members.push(pid);
        }
    }
    members.sort_unstable();
    Ok(members)
}

enum Stat {
    Parsed(u8, u32),
    Gone,
    Unrecognized(Vec<u8>),
}

/// Reads and parses one stat file. A process that is exiting can briefly
/// give an incomplete line, so a line that cannot be parsed is read again:
/// the process is then either gone or shows a complete line. Only a line
/// that stays unrecognized, or a read error other than the process being
/// gone, is reported.
fn read_stat(path: &Path, read: &mut impl FnMut(&Path) -> io::Result<Vec<u8>>) -> io::Result<Stat> {
    let mut last = Vec::new();
    for _ in 0..STAT_ATTEMPTS {
        match read(path) {
            Ok(stat) => match parse_stat(&stat) {
                Some((state, group)) => return Ok(Stat::Parsed(state, group)),
                None => last = stat,
            },
            Err(e) if process_gone(&e) => return Ok(Stat::Gone),
            Err(e) => return Err(io::Error::new(e.kind(), format!("{}: {e}", path.display()))),
        }
    }
    Ok(Stat::Unrecognized(last))
}

/// True for the errors a `/proc/<pid>` read gives once the process is gone.
fn process_gone(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ESRCH)
}

/// Parses the state and process group from a `/proc/<pid>/stat` line. The
/// command name is in parentheses and may contain spaces or parentheses,
/// so fields are counted from the last `)`.
pub fn parse_stat(stat: &[u8]) -> Option<(u8, u32)> {
    let close = stat.iter().rposition(|&b| b == b')')?;
    let rest = std::str::from_utf8(&stat[close + 1..]).ok()?;
    let mut fields = rest.split_ascii_whitespace();
    let state = fields.next()?.as_bytes().first().copied()?;
    let _ppid = fields.next()?;
    let pgrp = fields.next()?.parse().ok()?;
    Some((state, pgrp))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_stat() {
        assert_eq!(
            parse_stat(b"1234 (sh) S 1 1234 1234 0 -1 4194304"),
            Some((b'S', 1234))
        );
        // A command name with spaces and a closing parenthesis.
        assert_eq!(parse_stat(b"77 (a b) c)) Z 5 70 70 0"), Some((b'Z', 70)));
        assert_eq!(parse_stat(b"garbage"), None);
    }

    #[test]
    fn sc16_scan_skips_vanished_processes_but_reports_read_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let proc = tmp.path();
        let entry = |pid: &str, stat: Option<&str>| {
            std::fs::create_dir(proc.join(pid)).unwrap();
            if let Some(stat) = stat {
                std::fs::write(proc.join(pid).join("stat"), stat).unwrap();
            }
        };
        entry("10", Some("10 (sh) S 1 10 10 0"));
        entry("11", Some("11 (sleep) Z 10 10 10 0"));
        entry("12", Some("12 (other) R 1 12 12 0"));
        entry("13", None); // exited between readdir and read: ENOENT
        entry("self", None); // not a PID
        assert_eq!(scan_process_group_in(proc, 10).unwrap(), vec![10]);

        // An unreadable stat is not a vanished process.
        entry("14", None);
        std::fs::create_dir(proc.join("14/stat")).unwrap();
        let err = scan_process_group_in(proc, 10).unwrap_err();
        assert!(err.to_string().contains("14/stat"), "{err}");
        std::fs::remove_dir(proc.join("14/stat")).unwrap();

        // Neither is a stat line that cannot be parsed.
        std::fs::write(proc.join("14/stat"), "garbage").unwrap();
        let err = scan_process_group_in(proc, 10).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        // A missing /proc is an error, never an empty group.
        assert!(scan_process_group_in(&proc.join("missing"), 10).is_err());
    }

    // SC16: an exiting process may give an incomplete stat line once; it is
    // read again and then found complete, or gone.
    #[test]
    fn sc16_incomplete_stat_line_is_read_again() {
        let tmp = tempfile::tempdir().unwrap();
        let proc = tmp.path();
        for pid in ["20", "21"] {
            std::fs::create_dir(proc.join(pid)).unwrap();
        }
        let mut reads: std::collections::HashMap<String, usize> = Default::default();
        let members = scan_with(proc, 20, |path| {
            let pid = path
                .parent()
                .unwrap()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let n = reads.entry(pid.clone()).or_default();
            *n += 1;
            match (pid.as_str(), *n) {
                (_, 1) => Ok(Vec::new()),
                ("20", _) => Ok(b"20 (cc1) R 1 20 20 0".to_vec()),
                _ => Err(io::Error::from_raw_os_error(libc::ESRCH)),
            }
        })
        .unwrap();
        assert_eq!(members, vec![20]);
        assert_eq!(reads["20"], 2);
        assert_eq!(reads["21"], 2);
    }

    #[test]
    fn sc17_pidfd_failure_returns_a_process_that_can_be_killed_and_drained() {
        use crate::exec::supervise::{Outcome, ProcessFailure, Timeouts, supervise};
        let tmp = tempfile::tempdir().unwrap();
        let args = vec!["-c".to_owned(), "sleep 30 & sleep 30".to_owned()];
        let spec = SpawnSpec {
            program: Path::new("/bin/sh"),
            arg0: "sh",
            args: &args,
            env: &[],
            cwd: tmp.path(),
        };
        let cancel = CancelToken::new().unwrap();
        let mut process = spawn_with(&spec, cancel, |_| Err(Errno::MFILE)).unwrap();
        let pgid = process.pid();
        assert!(process.setup_error().unwrap().starts_with("pidfd_open:"));
        // What the task does with such a process: kill, then supervise.
        process.signal_group(GroupSignal::Kill).unwrap();
        let mut sink = Vec::new();
        let result = supervise(&mut process, &mut sink, &Timeouts::default());
        assert_eq!(
            result.outcome(),
            Outcome::Failed(ProcessFailure::Signal(libc::SIGKILL))
        );
        assert!(result.reaped);
        assert!(scan_process_group(pgid).unwrap().is_empty());
    }

    #[test]
    fn scan_finds_own_group() {
        let own = rustix::process::getpgrp().as_raw_nonzero().get() as u32;
        let members = scan_process_group(own).unwrap();
        assert!(members.contains(&std::process::id()));
    }
}
