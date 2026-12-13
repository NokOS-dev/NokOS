//! OCI registry client, content store and snapshots.
//!
//! WBS 2.4 (#66), without network access or unpacking:
//!
//! - [`reference`]: image names, normalized like Docker (`nginx` is
//!   `docker.io/library/nginx:latest`)
//! - [`digest`]: `sha256`/`sha512` digests and hashing
//! - [`manifest`]: OCI and Docker v2 schema2 manifests and indexes
//! - [`config`]: the fields of an image config needed to run it
//! - [`platform`]: the manifest for this node from an index
//! - [`limits`]: sizes and counts accepted from registries
//! - [`store`]: blobs checked as they are written, and names
//!
//! The parsers take bytes and return a `Result`, never panic, and are the
//! fuzzing entry points of WBS 2.7. The registry client (2.5) and unpacking
//! (2.6) build on these.

pub mod config;
pub mod digest;
pub mod limits;
pub mod manifest;
pub mod platform;
pub mod reference;
pub mod registry;
pub mod store;
