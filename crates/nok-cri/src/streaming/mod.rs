//! The streaming server of `Exec`, `Attach` and `PortForward` (WBS 3.11,
//! ADR-018): SPDY/3.1 on an HTTP/1.1 upgrade, with the subprotocols
//! `v4.channel.k8s.io` and `portforward.k8s.io`. Kubelet turns kubectl's
//! WebSocket into this, so nothing else is spoken.

pub mod attach;
pub mod exec;
#[cfg(target_os = "linux")]
pub(crate) mod exec_sync;
pub mod portforward;
pub mod remotecommand;
pub mod server;
pub mod spdy;
pub mod tokens;

pub use server::{Streaming, serve};
