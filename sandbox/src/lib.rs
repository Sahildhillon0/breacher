//! `breacher-sandbox` — executes actions and returns observations.
//!
//! Backends: [`fake::FakeSandbox`] (in memory, for `--fake` and tests), [`host::HostSandbox`]
//! (the real files of one directory, not isolated, for "This directory") and
//! [`bwrap::BwrapSandbox`] (`breacher-sandboxd` out of process under bubblewrap on Linux, or in a
//! podman or docker container planned by [`container`] on Linux, macOS and Windows, D-175,
//! D-178). The daemon itself is Linux-only. All three run
//! background jobs under [`JobLimits`], and open the user's terminal (`ctrl+t`) in the same
//! place as the agent's commands: a PTY job in the daemon, the user's shell on the host (Unix),
//! a scripted one in the fake. A service (D-147) runs in that same place too, spoken to over
//! a byte stream: a supervised program in the daemon (Unix host, scripted echo in the fake).

pub mod bwrap;
pub mod checkpoint;
pub mod container;
mod cut;
mod events;
pub mod fake;
#[cfg(all(test, unix))]
mod fake_program;
#[cfg(any(unix, windows))]
mod foreground;
mod group;
pub mod host;
mod host_service;
#[cfg(unix)]
mod host_terminal;
mod job;
mod lsp;
pub mod network;
mod patch;
mod protect;
mod protocol;
#[cfg(target_os = "linux")]
mod proxy;
/// Off Linux the proxy's Unix socket can't reach a container in the engine's VM: no network.
#[cfg(not(target_os = "linux"))]
#[path = "proxy_off.rs"]
mod proxy;
mod repomap;
pub mod seatbelt;
pub mod toolkit;
#[cfg(windows)]
pub mod windows;
// Pure, so its tests run everywhere; only the Windows backend calls it.
#[cfg_attr(not(windows), allow(dead_code))]
mod winplan;

pub use lsp::{LspConfig, LspLanguage};

use std::time::Duration;

/// Limits on background jobs, for every backend that runs them. The harness sets them; the
/// defaults are 30 minutes per job (2 hours at most), the last 1 MiB of each output stream, and
/// 4 jobs at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JobLimits {
    /// The time limit of a job that asks for none.
    pub default_timeout: Duration,
    /// The most time any job gets, whatever it asks for.
    pub max_timeout: Duration,
    /// Bytes kept from the end of each of a job's stdout and stderr.
    pub output_cap: u64,
    /// Jobs running at once.
    pub max_running: u64,
}

impl Default for JobLimits {
    fn default() -> Self {
        Self {
            default_timeout: Duration::from_secs(30 * 60),
            max_timeout: Duration::from_secs(2 * 60 * 60),
            output_cap: 1024 * 1024,
            max_running: 4,
        }
    }
}
