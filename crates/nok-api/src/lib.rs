//! Management API protocol definitions (docs/plan.md §5.9).
//!
//! The code is generated from `proto/` by `cargo xtask proto` and committed, so
//! that building does not need protoc.

/// Version 1 of the management API.
#[allow(clippy::all, missing_debug_implementations)]
pub mod v1 {
    include!("generated/nok.management.v1.rs");
}
