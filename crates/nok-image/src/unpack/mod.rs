//! Layers unpacked into directories for overlayfs (WBS 2.6, #73, ADR-005).

pub mod archive;
#[cfg(target_os = "linux")]
#[allow(dead_code)] // used by the writer in the next commit
mod fsops;
pub mod path;
pub mod stream;
pub mod tar;
