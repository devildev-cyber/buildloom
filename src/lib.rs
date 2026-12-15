//! BuildLoom: an incremental build execution engine for multi-component
//! C/C++ workspaces.
//!
//! See `docs/ARCHITECTURE.md` for the design, guarantees and invariants.

#[cfg(not(target_os = "linux"))]
compile_error!("BuildLoom supports Linux only");

pub mod build;
pub mod clean;
pub mod decide;
pub mod exec;
pub mod explain;
pub mod fingerprint;
pub mod fsops;
pub mod graph;
pub mod identity;
pub mod lock;
pub mod manifest;
pub mod path;
pub mod platform;
pub mod preflight;
pub mod project;
pub mod render;
pub mod scheduler;
pub mod state;
pub mod statedir;

/// Process exit codes shared by every command.
pub mod exit_code {
    pub const SUCCESS: i32 = 0;
    pub const BUILD_FAILED: i32 = 1;
    pub const CONFIGURATION: i32 = 2;
    pub const BUSY: i32 = 3;
    /// 128 + SIGINT.
    pub const INTERRUPTED: i32 = 130;
    /// 128 + SIGTERM.
    pub const TERMINATED: i32 = 143;
}
