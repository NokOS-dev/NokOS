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
mod args;
#[cfg(any(target_os = "linux", test))]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod boot;
#[cfg(target_os = "linux")]
mod channel;
#[cfg(target_os = "linux")]
mod console;
#[cfg(target_os = "linux")]
mod events;
#[cfg(any(target_os = "linux", test))]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod host;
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
#[cfg(any(target_os = "linux", test))]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod vault;

/// Started in this order and stopped in the reverse order. kubelet starts
/// once nokd has written its arguments, which it does only when the machine
/// joins a cluster (ADR-021); it finds the CRI socket on its own.
#[cfg(target_os = "linux")]
const SERVICES: &[supervisor::Spec] = &[
    supervisor::Spec {
        name: "nokd",
        path: "/usr/bin/nokd",
        vault: true,
        args: None,
    },
    supervisor::Spec {
        name: "kubelet",
        path: "/usr/bin/kubelet",
        vault: false,
        // nokd's `kubelet::ARGS`.
        args: Some("/run/nok/kubelet/args"),
    },
];

/// Descriptors nok-init may hold: the vault's ([`vault::MAX_TOTAL_FDS`])
/// with room to spare. Services inherit the limit.
#[cfg(target_os = "linux")]
const OPEN_FILES: u64 = 16_384;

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
    // Before kubelet and the CNI plugins, which nokd's containers install.
    host::prepare(log);
    if let Err(e) = mounts::mount_securityfs() {
        log.error(&format!("cannot mount host securityfs: {e}"));
    }
    raise_open_files(log);
    let mut vault = vault::Vault::default();
    let mut channel: Option<channel::Channel> = None;
    loop {
        while let Some(reaped) = process::reap_one() {
            let service = supervisor
                .running()
                .iter()
                .any(|(_, pid)| *pid == reaped.pid);
            if !service {
                vault.record(exit_record(&reaped));
            }
            if channel.as_ref().is_some_and(|c| c.owner() == reaped.pid) {
                close_channel(&mut channel, &mut waiter, &vault, log);
            }
            supervisor.on_exit(reaped.pid, reaped.exit, Instant::now(), log);
        }
        supervisor.start_due(Instant::now(), log, |spec| {
            start(spec, &mut channel, &mut waiter)
        });
        let served = channel
            .as_mut()
            .map(|open| (open.serve(&mut vault, log), open));
        match served {
            Some((channel::Status::Open { write }, open)) => {
                if let Err(e) = waiter.watch(open.fd(), write) {
                    log.error(&format!("vault: cannot watch the socket: {e}"));
                }
            }
            Some((channel::Status::Closed, _)) => {
                close_channel(&mut channel, &mut waiter, &vault, log);
            }
            None => {}
        }

        let (request, waited) = waiter.wait(supervisor.next_start(Instant::now()));
        if let Err(e) = waited {
            // Logged once: this repeats on every iteration.
            if !wait_failed {
                log.error(&format!("event loop failed, polling instead: {e}"));
                wait_failed = true;
            }
        }
        if let Some(action) = request {
            // Containers stop with everything else; the vault goes first.
            drop(channel.take());
            drop(std::mem::take(&mut vault));
            shut_down(action, &supervisor, &mut waiter, log);
        }
    }
}

/// Closes the vault socket and says what the vault holds. When nokd dies, its
/// end of the socket closes and it becomes a zombie at about the same time;
/// whichever nok-init sees first closes the socket, so both paths come here
/// and the message comes once.
#[cfg(target_os = "linux")]
fn close_channel(
    channel: &mut Option<channel::Channel>,
    waiter: &mut events::Waiter,
    vault: &vault::Vault,
    log: &mut log::Logger,
) {
    if channel.take().is_none() {
        return;
    }
    waiter.unwatch();
    log.info(&format!(
        "vault: holding {} keys ({} descriptors) and {} exit records",
        vault.keys(),
        vault.fds(),
        vault.exit_count()
    ));
}

/// Starts a service; one that uses the vault gets a new socket pair.
/// `None` while its file of arguments is not there yet.
#[cfg(target_os = "linux")]
fn start(
    spec: &supervisor::Spec,
    channel: &mut Option<channel::Channel>,
    waiter: &mut events::Waiter,
) -> std::io::Result<Option<u32>> {
    use std::io::{Error, ErrorKind};
    use std::os::fd::AsFd;
    let args = match spec.args {
        None => Vec::new(),
        Some(path) => match std::fs::read(path) {
            Ok(data) => args::parse(&data)
                .map_err(|e| Error::new(ErrorKind::InvalidData, format!("{path}: {e}")))?,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Error::new(e.kind(), format!("{path}: {e}"))),
        },
    };
    if !spec.vault {
        return process::spawn(spec, &args, None).map(Some);
    }
    let (mut ours, theirs) = channel::Channel::pair()?;
    let pid = process::spawn(spec, &args, Some(theirs.as_fd()))?;
    // Only the service holds its end from here on.
    drop(theirs);
    ours.set_owner(pid);
    *channel = Some(ours);
    waiter.unwatch();
    Ok(Some(pid))
}

#[cfg(target_os = "linux")]
fn exit_record(reaped: &process::Reaped) -> nok_common::init_proto::ExitRecord {
    use nok_common::init_proto::{Ended, ExitRecord, ProcessId};
    ExitRecord {
        process: ProcessId {
            pid: reaped.pid,
            // Unknown if /proc did not show it: then nokd cannot match it.
            start_time: reaped.start_time.unwrap_or(0),
        },
        ended: match reaped.exit {
            supervisor::Exit::Code(code) => Ended::Code(code),
            supervisor::Exit::Signal(signal) => Ended::Signal(signal),
        },
        reaped_ns: boot::now(),
    }
}

/// Raises the open file limit to [`OPEN_FILES`], never lowering it.
#[cfg(target_os = "linux")]
fn raise_open_files(log: &mut log::Logger) {
    use rustix::process::{Resource, getrlimit, setrlimit};
    let old = getrlimit(Resource::Nofile);
    let raise = |limit: Option<u64>| limit.map(|l| l.max(OPEN_FILES));
    let new = rustix::process::Rlimit {
        current: raise(old.current),
        maximum: raise(old.maximum),
    };
    if new != old
        && let Err(e) = setrlimit(Resource::Nofile, new)
    {
        log.error(&format!("cannot raise the open file limit: {e}"));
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
