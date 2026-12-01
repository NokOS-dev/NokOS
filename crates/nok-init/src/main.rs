//! NokOS PID 1.
//!
//! If PID 1 exits or panics the kernel panics, so this binary must never panic.
//! It uses no async runtime: a single-threaded event loop (epoll, signalfd, pidfd)
//! will be added in Phase 1 (WBS 1.2–1.4).

#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    clippy::unimplemented,
    clippy::indexing_slicing
)]

fn main() {
    // Phase 1 (WBS 1.2): initial mounts, console and /dev/kmsg logging.
    eprintln!(
        "nok-init {}: skeleton, nothing to do yet",
        env!("CARGO_PKG_VERSION")
    );
}
