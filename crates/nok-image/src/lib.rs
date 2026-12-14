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
//! WBS 2.5 (#69): [`registry`] pulls images over HTTPS, with tokens, basic
//! authentication, mirrors, retries and a few layers at a time.
//!
//! WBS 2.6 (#73): [`unpack`] reads tar layers (gzip, zstd) into directories
//! that cannot be escaped, with whiteouts in overlayfs form, and `snapshot`
//! (Linux) mounts them for a container with overlayfs (ADR-005).
//!
//! The parsers take bytes and return a `Result`, never panic, and are the
//! fuzzing entry points of WBS 2.7.

pub mod config;
pub mod digest;
pub mod limits;
pub mod manifest;
pub mod platform;
pub mod reference;
pub mod registry;
#[cfg(target_os = "linux")]
pub mod snapshot;
pub mod store;
pub mod unpack;
