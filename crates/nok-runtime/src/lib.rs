//! Container creation, supervision and cgroup v2 management.
//!
//! [`config`] is the container configuration (a subset of the OCI runtime
//! spec).

pub mod config;
// Used by the runtime API, which comes in a later commit of WBS 2.8.
#[cfg(target_os = "linux")]
#[allow(dead_code)]
mod linux;
