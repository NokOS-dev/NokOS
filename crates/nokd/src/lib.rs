//! Parts of nokd, as a library so that nokctl is tested against the real server.

pub mod auth;
pub mod boot;
pub mod kmsg;
pub mod machine;
pub mod network;
pub mod pki;
pub mod power;
#[cfg(target_os = "linux")]
pub mod proto;
pub mod server;
pub mod service;
#[cfg(test)]
mod test_pki;
#[cfg(test)]
mod tests;
