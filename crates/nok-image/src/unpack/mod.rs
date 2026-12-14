//! Layers unpacked into directories for overlayfs (WBS 2.6, #73, ADR-005).

#[cfg(target_os = "linux")]
pub mod apply;
pub mod archive;
#[cfg(target_os = "linux")]
mod fsops;
#[cfg(target_os = "linux")]
pub mod layers;
pub mod path;
pub mod stream;
pub mod tar;
