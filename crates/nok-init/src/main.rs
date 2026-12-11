//! NokOS PID 1.
//!
//! If PID 1 exits or panics the kernel panics, so this binary must never panic.
//! It uses no async runtime: one thread runs an event loop (epoll, signalfd) that
//! starts services, restarts them when they fail, reaps ended processes and shuts
//! the machine down.

#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    clippy::unimplemented,
    clippy::indexing_slicing
)]

#[cfg(any(target_os = "linux", test))]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod boot;
// Wired into the main loop in a later commit of WBS 2.3.
#[cfg(target_os = "linux")]
#[allow(dead_code)]
mod channel;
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
mod shutdown;
#[cfg(any(target_os = "linux", test))]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod state;
#[cfg(any(target_os = "linux", test))]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod supervisor;
#[cfg(target_os = "linux")]
mod system;
// Wired into the main loop in a later commit of WBS 2.3.
#[cfg(any(target_os = "linux", test))]
#[allow(dead_code)]
mod vault;

/// Started in this order.
#[cfg(target_os = "linux")]
const SERVICES: &[supervisor::Spec] = &[supervisor::Spec {
    name: "nokd",
    path: "/usr/bin/nokd",
}];

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    let mut boot = boot::BootLog::new(boot::now());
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
    let detail = match failed.len() {
        0 => String::new(),
        n => format!("{n} failed"),
    };
    boot.record(nok_common::boot::stage::INIT_MOUNTS, &detail, &mut log);
    // On a disk image this is the read-only erofs root (ADR-015).
    match std::fs::read("/proc/self/mountinfo").map(|info| shutdown::root_mount(&info)) {
        Ok(Some((fstype, access))) => log.info(&format!("root is {fstype} ({access})")),
        Ok(None) => log.warning("root filesystem not found in mountinfo"),
        Err(e) => log.warning(&format!("cannot read mountinfo: {e}")),
    }

    supervise(&mut log, &mut boot)
}

/// Runs services until a shutdown is requested; PID 1 must not return.
#[cfg(target_os = "linux")]
fn supervise(log: &mut log::Logger, boot: &mut boot::BootLog) -> ! {
    use std::time::Instant;

    let (mut waiter, error) = events::Waiter::new();
    if let Some(e) = error {
        log.error(&format!(
            "event loop unavailable, polling and ignoring shutdown signals: {e}"
        ));
    }
    if let Err(e) = system::disable_instant_reboot() {
        log.error(&format!("cannot disable Ctrl-Alt-Del reboot: {e}"));
    }
    // /var must be ready before any service.
    let (state, request) = state::prepare(&mut waiter, log);
    boot.record(
        nok_common::boot::stage::STATE_DONE,
        &boot::state_detail(&state),
        log,
    );
    let mut wait_failed = false;
    let mut supervisor = supervisor::Supervisor::new(SERVICES, Instant::now());
    if let Some(action) = request {
        shut_down(action, &supervisor, &mut waiter, log);
    }
    if state == state::Verdict::Reboot {
        shut_down(shutdown::Action::Reboot, &supervisor, &mut waiter, log);
    }
    loop {
        while let Some((pid, exit)) = process::reap() {
            supervisor.on_exit(pid, exit, Instant::now(), log);
        }
        supervisor.start_due(Instant::now(), log, process::spawn);

        let (request, waited) = waiter.wait(supervisor.next_start(Instant::now()));
        if let Err(e) = waited {
            // Logged once: this repeats on every iteration.
            if !wait_failed {
                log.error(&format!("event loop failed, polling instead: {e}"));
                wait_failed = true;
            }
        }
        if let Some(action) = request {
            shut_down(action, &supervisor, &mut waiter, log);
        }
    }
}

/// Services are not restarted from here on: only this function runs.
#[cfg(target_os = "linux")]
fn shut_down(
    action: shutdown::Action,
    supervisor: &supervisor::Supervisor,
    waiter: &mut events::Waiter,
    log: &mut log::Logger,
) -> ! {
    log.info(&format!("shutdown: {action:?} requested"));
    let mut machine = system::Machine { waiter };
    shutdown::prepare(&mut machine, supervisor.running(), log);
    loop {
        shutdown::finish(&mut machine, action, log);
        // Keeps a quickly failing call from filling the log.
        std::thread::sleep(std::time::Duration::from_secs(10));
    }
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("nok-init runs only on Linux");
    std::process::ExitCode::FAILURE
}
