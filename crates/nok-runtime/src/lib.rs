//! Container creation, supervision and cgroup v2 management.
//!
//! [`config`] is the container configuration (a subset of the OCI runtime
//! spec), [`cgroup`] its limits and statistics [`capability`] and
//! [`seccomp`] the security defaults. On Linux, [`Runtime`]
//! creates and controls containers (ADR-004), and [`vault`] talks to
//! nok-init's vault (ADR-016).

pub mod capability;
pub mod cgroup;
pub mod config;
#[cfg(target_os = "linux")]
mod linux;
pub mod seccomp;
#[cfg(target_os = "linux")]
pub mod vault;

#[cfg(target_os = "linux")]
pub use linux::{
    CGROUP_ROOT, Container, Error, Exit, Helper, Runtime, STATE_DIR, Status, Stdio, helper_main,
};
