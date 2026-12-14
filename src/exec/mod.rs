//! Running one action: tool resolution, environment, spawning into its own
//! process group, and supervision until every process of the group is
//! gone. Nothing here knows about the graph or about recorded state.

pub mod cancel;
pub mod control;
pub mod env;
pub mod linux;
pub mod log;
pub mod supervise;
pub mod tool;

#[cfg(test)]
mod fake;

pub use cancel::CancelToken;
pub use control::{Events, GroupSignal, LeaderExit, ProcessControl, ReadOutcome};
pub use log::{ActionLog, CAPTURE_LIMIT, CapturedOutput};
pub use supervise::{Outcome, OutputSink, ProcessFailure, Supervision, Timeouts, supervise};
