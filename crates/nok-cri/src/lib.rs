//! CRI v1 gRPC server and streaming server (docs/plan.md §5.6).
//!
//! The protocol code is generated from `proto/` by `cargo xtask proto` and
//! committed, so that building does not need protoc.

pub mod containers;
#[cfg(target_os = "linux")]
mod exec_timeout_diagnostics;
pub mod images;
pub mod network;
pub mod nri;
pub mod runtime;
pub mod sandbox;
pub mod server;
mod stats;
pub mod streaming;

pub use runtime::Runtime;
pub use server::{NoImages, SOCKET, ServeError, serve};

/// CRI v1 (`runtime.v1`), from cri-api v0.37.4. Every RPC that is not
/// implemented answers `Unimplemented`.
#[allow(clippy::all, missing_debug_implementations)]
pub mod v1 {
    include!("generated/runtime.v1.rs");
}
