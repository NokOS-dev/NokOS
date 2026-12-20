//! Parts of nokd, as a library so that nokctl is tested against the real server.

pub mod audit;
pub mod auth;
pub mod boot;
pub mod containers;
pub mod kmsg;
pub mod kubelet;
pub mod machine;
pub mod machine_id;
pub mod network;
pub mod pki;
pub mod pod_network;
pub mod power;
pub mod server;
pub mod service;
#[cfg(target_os = "linux")]
pub mod supervision;
#[cfg(test)]
mod test_pki;
#[cfg(test)]
mod tests;
