//! Container creation, supervision and cgroup v2 management.
//!
//! [`config`] is the container configuration (a subset of the OCI runtime
//! spec). On Linux, [`Runtime`] creates and controls containers (ADR-004).

pub mod config;
#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "linux")]
pub use linux::{
    CGROUP_ROOT, Container, Error, Exit, Helper, Runtime, STATE_DIR, Status, Stdio, helper_main,
};
