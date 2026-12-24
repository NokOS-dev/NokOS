//! Containers for the CRI (WBS 3.8, #108): in a sandbox's namespaces, on an
//! image's layers.

pub mod apparmor;
pub mod backend;
pub mod convert;
pub mod error;
pub mod mounts;
pub mod record;
mod store;
pub mod user;

pub use backend::{Backend, BackendError, NoContainers, State};
pub use store::Containers;
