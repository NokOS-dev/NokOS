//! Node and Pod networking, CNI executor.
//!
//! Node network (docs/plan.md §5.7): loopback, one network card with DHCPv4 or
//! static settings, and resolv.conf.

pub mod config;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod lease;
#[cfg(target_os = "linux")]
mod link;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod packet;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod resolv;
#[cfg(target_os = "linux")]
mod run;

#[cfg(target_os = "linux")]
pub use run::run;

/// How the node gets its IPv4 settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    Dhcp,
    Static(config::Ipv4Config),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeNetwork {
    /// Name of the network card; the first one if not given.
    pub interface: Option<String>,
    pub mode: Mode,
}
