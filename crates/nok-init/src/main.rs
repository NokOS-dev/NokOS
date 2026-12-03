//! NokOS PID 1.
//!
//! If PID 1 exits or panics the kernel panics, so this binary must never panic.
//! It uses no async runtime: a single-threaded event loop (epoll, signalfd, pidfd)
//! will be added with service supervision (WBS 1.3).

#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    clippy::unimplemented,
    clippy::indexing_slicing
)]

#[cfg(target_os = "linux")]
mod console;
#[cfg(target_os = "linux")]
mod log;
#[cfg(target_os = "linux")]
mod mounts;

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    let mut log = log::Logger::default();
    // Mounting over a running system would break it.
    if std::process::id() != 1 {
        log.error("must run as pid 1");
        return std::process::ExitCode::FAILURE;
    }

    let failed = mounts::mount_all();
    let console = console::attach();
    let kmsg = log.open_kmsg();

    // `cargo xtask test vm` checks these messages on the serial console.
    log.info(concat!(
        "version ",
        env!("CARGO_PKG_VERSION"),
        ", started as pid 1"
    ));
    if let Err(e) = console {
        log.error(&format!("cannot attach to /dev/console: {e}"));
    }
    match kmsg {
        Ok(()) => log.info("logging to /dev/kmsg"),
        Err(e) => log.error(&format!("cannot open /dev/kmsg: {e}")),
    }
    for (m, e) in &failed {
        log.error(&format!("cannot mount {} on {}: {e}", m.fstype, m.target));
    }
    log.info(&format!(
        "early mounts: {} ok, {} failed",
        mounts::MOUNTS.len().saturating_sub(failed.len()),
        failed.len()
    ));

    // Nothing to supervise yet (WBS 1.3). PID 1 must not return.
    loop {
        std::thread::park();
    }
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("nok-init runs only on Linux");
    std::process::ExitCode::FAILURE
}
