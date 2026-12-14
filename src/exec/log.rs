//! An action's output: streamed to its log file, with a bounded copy in
//! memory for the terminal.

use std::fs::File;
use std::io::{self, Write};

use super::supervise::OutputSink;

/// How much output per action is kept in memory for the terminal.
pub const CAPTURE_LIMIT: usize = 1024 * 1024;

#[derive(Debug)]
pub struct ActionLog {
    file: Option<File>,
    captured: Vec<u8>,
    limit: usize,
    total: u64,
    write_error: Option<io::Error>,
}

/// What an action printed, as kept for the terminal.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CapturedOutput {
    /// The first bytes of the output, at most the capture limit.
    pub head: Vec<u8>,
    /// Total bytes the action wrote.
    pub total: u64,
}

impl CapturedOutput {
    pub fn truncated(&self) -> bool {
        self.total > self.head.len() as u64
    }
}

impl ActionLog {
    pub fn new(file: Option<File>, limit: usize) -> Self {
        Self {
            file,
            captured: Vec::new(),
            limit,
            total: 0,
            write_error: None,
        }
    }

    /// Finishes the log. A write error is returned only after all output
    /// has been consumed, so a failing log never blocks the action.
    pub fn finish(mut self) -> (CapturedOutput, Option<io::Error>) {
        if let (Some(file), None) = (&mut self.file, &self.write_error)
            && let Err(e) = file.flush()
        {
            self.write_error = Some(e);
        }
        (
            CapturedOutput {
                head: self.captured,
                total: self.total,
            },
            self.write_error,
        )
    }
}

impl OutputSink for ActionLog {
    fn write(&mut self, data: &[u8]) {
        self.total += data.len() as u64;
        let room = self.limit.saturating_sub(self.captured.len());
        self.captured
            .extend_from_slice(&data[..room.min(data.len())]);
        if self.write_error.is_none()
            && let Some(file) = &mut self.file
            && let Err(e) = file.write_all(data)
        {
            self.write_error = Some(e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_is_bounded_and_file_gets_everything() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("a.log");
        let mut log = ActionLog::new(Some(File::create(&path).unwrap()), 10);
        log.write(b"0123456");
        log.write(b"789abcdef");
        let (captured, error) = log.finish();
        assert!(error.is_none());
        assert_eq!(captured.head, b"0123456789");
        assert_eq!(captured.total, 16);
        assert!(captured.truncated());
        assert_eq!(std::fs::read(&path).unwrap(), b"0123456789abcdef");
    }
}
