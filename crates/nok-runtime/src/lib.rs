//! Container creation, supervision and cgroup v2 management.
//!
//! [`config`] is the container configuration (a subset of the OCI runtime
//! spec), [`cgroup`] its limits and statistics [`capability`] and
//! [`seccomp`] the security defaults. [`state`] is what nokd writes about each
//! container to find it again after a restart (WBS 2.11). [`log`] writes and
//! reads container logs in the CRI format (WBS 2.12). [`kernel`] checks that
//! the kernel shows what containers need (WBS 2.2). On Linux,
//! [`Runtime`] creates and controls containers (ADR-004), and [`vault`] talks
//! to nok-init's vault (ADR-016).

pub mod apparmor;
pub mod capability;
pub mod cgroup;
pub mod config;
#[cfg(target_os = "linux")]
pub mod exec_sync;
pub mod kernel;
#[cfg(target_os = "linux")]
mod linux;
pub mod log;
pub mod process_metrics;
pub mod recover;
pub mod sandbox;
pub mod seccomp;
pub mod state;
#[cfg(target_os = "linux")]
pub mod vault;

#[cfg(target_os = "linux")]
pub use linux::{
    CGROUP_ROOT, Container, Error, Helper, Recovered, Recovery, Runtime, SANDBOX_DIR, STATE_DIR,
    Sandboxes, Stdio, helper_main, key_container, vault_key,
};
pub use state::{Exit, Status};
