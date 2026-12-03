//! NokOS PID 1.
//!
//! If PID 1 exits or panics the kernel panics, so this binary must never panic.
//! It uses no async runtime: one thread runs an event loop (epoll, signalfd) that
//! starts services, restarts them when they fail and reaps ended processes.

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
mod events;
#[cfg(any(target_os = "linux", test))]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod log;
#[cfg(target_os = "linux")]
mod mounts;
#[cfg(target_os = "linux")]
mod process;
#[cfg(any(target_os = "linux", test))]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod supervisor;

/// Started in this order.
#[cfg(target_os = "linux")]
const SERVICES: &[supervisor::Spec] = &[supervisor::Spec {
    name: "nokd",
    path: "/usr/bin/nokd",
}];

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

    supervise(&mut log)
}

/// Runs services forever; PID 1 must not return.
#[cfg(target_os = "linux")]
fn supervise(log: &mut log::Logger) -> ! {
    use std::time::{Duration, Instant};

    /// Polling interval when the event loop does not work.
    const FALLBACK: Duration = Duration::from_millis(500);

    let events = events::Events::new();
    if let Err(e) = &events {
        log.error(&format!("event loop unavailable, polling instead: {e}"));
    }
    let mut wait_failed = false;
    let mut supervisor = supervisor::Supervisor::new(SERVICES, Instant::now());
    loop {
        while let Some((pid, exit)) = process::reap() {
            supervisor.on_exit(pid, exit, Instant::now(), log);
        }
        supervisor.start_due(Instant::now(), log, process::spawn);

        let timeout = supervisor.next_start(Instant::now());
        let waited = match &events {
            Ok(events) => events.wait(timeout),
            Err(_) => Err(std::io::ErrorKind::Unsupported.into()),
        };
        if let Err(e) = waited {
            // Logged once: this repeats on every iteration.
            if events.is_ok() && !wait_failed {
                log.error(&format!("event loop failed, polling instead: {e}"));
                wait_failed = true;
            }
            std::thread::sleep(timeout.map_or(FALLBACK, |t| t.min(FALLBACK)));
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("nok-init runs only on Linux");
    std::process::ExitCode::FAILURE
}
