//! Pod sandboxes for the CRI (WBS 3.5, ADR-006, #94 decision 3).

pub mod convert;
mod pods;
pub mod record;

pub use pods::{Backend, NoSandboxes, Pods};
pub(crate) use pods::{new_id, now};
