//! Node and Pod networking, CNI executor.
//!
//! Node network (docs/plan.md §5.7): loopback, one network card with DHCPv4 or
//! static settings, resolv.conf, and the clock (SNTP).

pub mod cni;
pub mod config;
#[cfg(target_os = "linux")]
pub mod interface_stats;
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
pub mod sntp;
#[cfg(target_os = "linux")]
pub mod time;

#[cfg(target_os = "linux")]
pub use run::run;

/// How the node gets its IPv4 settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    Dhcp,
    Static(config::Ipv4Config),
}

/// The network is configured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Online {
    /// Name of the network card.
    pub interface: String,
    /// Address with prefix length, such as `10.0.2.15/24`.
    pub address: String,
    /// Time servers from DHCP (option 42); empty for static settings.
    pub ntp: Vec<std::net::Ipv4Addr>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeNetwork {
    /// Name of the network card; the first one if not given.
    pub interface: Option<String>,
    pub mode: Mode,
}
