//! OCI registry client, content store and snapshots.
//!
//! WBS 2.4: [`digest`] names and checks content, [`reference`] reads image
//! names.

pub mod config;
pub mod digest;
pub mod limits;
pub mod manifest;
pub mod platform;
pub mod reference;
pub mod store;
