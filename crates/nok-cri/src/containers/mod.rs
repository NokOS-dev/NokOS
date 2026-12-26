//! Containers for the CRI (WBS 3.8, #108): in a sandbox's namespaces, on an
//! image's layers.

pub mod apparmor;
pub mod backend;
pub mod convert;
pub mod error;
#[cfg(any(target_os = "linux", test))]
mod exec_sync_test;
pub mod mounts;
pub mod record;
mod store;
pub mod user;

#[cfg(target_os = "linux")]
pub use backend::ExecSyncCommand;
pub use backend::{Backend, BackendError, NoContainers, State};
pub use store::Containers;
