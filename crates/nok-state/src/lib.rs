//! Prepares the STATE partition and mounts it on `/var` (ADR-014).
//!
//! nok-init runs the `nok-state` program once before any service. Its exit code
//! tells nok-init what happened; see [`exit`].
//!
//! Everything read from a disk is untrusted: the parsers here are pure
//! functions that never panic, so they can be fuzzed.

#![forbid(unsafe_code)]

pub mod crc;
#[cfg(target_os = "linux")]
pub mod disk;
pub mod ext4;
pub mod gpt;
pub mod mount_cmd;

/// Exit codes of the `nok-state` program. nok-init has its own copy.
pub mod exit {
    /// `/var` is mounted on the STATE partition.
    pub const MOUNTED: u8 = 0;
    /// No STATE partition was found.
    pub const NOT_FOUND: u8 = 3;
    /// The partition table was changed; the kernel reads it on the next boot.
    pub const REBOOT: u8 = 10;
}
