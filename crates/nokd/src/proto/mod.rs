//! Throwaway prototype for ADR-004 (WBS 2.1). Never merged into main.
//!
//! Runs the same scenario with one OCI runtime candidate ([`runtime`]) and logs
//! `proto:` lines that the VM test prints:
//!
//! 1. one container that reports what it sees (namespaces, capabilities,
//!    seccomp, masked paths, cgroup);
//! 2. exit code of a container while nokd runs;
//! 3. a memory limit that kills the container;
//! 4. 30 create→start latencies;
//! 5. 200 containers while four other threads allocate (fork safety in a
//!    multi-threaded process);
//! 6. a long container, then SIGKILL of nokd. The next nokd checks that the
//!    container is still there, now a child of PID 1.

mod runtime;

use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rustix::process::{Pid, WaitOptions};
use rustix::thread::CapabilitySet;

pub use runtime::NAME;

/// Working directory of the prototype; tmpfs, so it survives a nokd restart
/// but not a reboot.
pub const ROOT: &str = "/run/nok/proto";
/// Root file system shared by all containers, read-only inside them.
pub const ROOTFS: &str = "/run/nok/proto/rootfs";
/// Parent cgroup of the containers.
pub const CGROUP: &str = "/sys/fs/cgroup/nok-proto";
/// The payload inside the container: a copy of this binary.
pub const PAYLOAD: &str = "/nokd";
const STATE: &str = "/run/nok/proto/state";

/// Docker's default capabilities.
pub const KEEP: CapabilitySet = CapabilitySet::CHOWN
    .union(CapabilitySet::DAC_OVERRIDE)
    .union(CapabilitySet::FSETID)
    .union(CapabilitySet::FOWNER)
    .union(CapabilitySet::MKNOD)
    .union(CapabilitySet::NET_RAW)
    .union(CapabilitySet::SETGID)
    .union(CapabilitySet::SETUID)
    .union(CapabilitySet::SETFCAP)
    .union(CapabilitySet::SETPCAP)
    .union(CapabilitySet::NET_BIND_SERVICE)
    .union(CapabilitySet::SYS_CHROOT)
    .union(CapabilitySet::KILL)
    .union(CapabilitySet::AUDIT_WRITE);

/// Syscalls the prototype profile refuses with EPERM. `getpriority` is the
/// probe: it works anywhere else.
const DENIED: &[i64] = &[
    libc_nr::GETPRIORITY,
    libc_nr::REBOOT,
    libc_nr::KEXEC_LOAD,
    libc_nr::INIT_MODULE,
    libc_nr::FINIT_MODULE,
    libc_nr::DELETE_MODULE,
    libc_nr::SWAPON,
    libc_nr::SWAPOFF,
];

/// x86_64 syscall numbers (the prototype runs only there).
mod libc_nr {
    pub const GETPRIORITY: i64 = 140;
    pub const REBOOT: i64 = 169;
    pub const SWAPON: i64 = 167;
    pub const SWAPOFF: i64 = 168;
    pub const INIT_MODULE: i64 = 175;
    pub const DELETE_MODULE: i64 = 176;
    pub const KEXEC_LOAD: i64 = 246;
    pub const FINIT_MODULE: i64 = 313;
}

/// What one container gets.
#[derive(Debug)]
pub struct Request {
    pub id: String,
    pub mode: &'static str,
    pub stdout: OwnedFd,
    pub stderr: OwnedFd,
    pub memory_max: i64,
    pub pids_max: i64,
    /// Microseconds per 100 ms period.
    pub cpu_quota: i64,
}

/// The seccomp filter of the prototype, compiled for x86_64.
pub fn seccomp_filter() -> io::Result<seccompiler::BpfProgram> {
    let rules = DENIED.iter().map(|nr| (*nr, Vec::new())).collect();
    let filter = seccompiler::SeccompFilter::new(
        rules,
        seccompiler::SeccompAction::Allow,
        seccompiler::SeccompAction::Errno(1),
        seccompiler::TargetArch::x86_64,
    )
    .map_err(io::Error::other)?;
    filter.try_into().map_err(io::Error::other)
}

/// Entry for `nokd proto-payload <mode>`: what runs inside the container.
pub fn payload(mode: &str) -> ! {
    let code = match mode {
        "ready" => {
            let _ = io::stdout().write_all(b"ready\n");
            0
        }
        "exit7" => 7,
        "inspect" => {
            inspect();
            0
        }
        "oom" => {
            let mut blocks = Vec::new();
            for _ in 0..64 {
                // 4 MiB each, touched so the pages are charged.
                blocks.push(vec![1u8; 4 << 20]);
            }
            println!("oom: still alive with {} blocks", blocks.len());
            0
        }
        "sleep" => {
            std::thread::sleep(Duration::from_secs(15));
            7
        }
        _ => 2,
    };
    std::process::exit(code)
}

fn inspect() {
    let status = fs::read_to_string("/proc/self/status").unwrap_or_default();
    let field = |name: &str| {
        status
            .lines()
            .find_map(|l| l.strip_prefix(name))
            .map(str::trim)
            .unwrap_or("?")
            .to_owned()
    };
    let probe = match rustix::process::getpriority_process(None) {
        Ok(_) => "allowed".to_owned(),
        Err(e) => format!("{e:?}"),
    };
    let kmsg = fs::metadata("/proc/kmsg")
        .map(|m| {
            use std::os::unix::fs::MetadataExt;
            format!("rdev {:#x}", m.rdev())
        })
        .unwrap_or_else(|e| e.to_string());
    let proc_sys = match fs::write("/proc/sys/kernel/hostname", "x") {
        Ok(()) => "writable".to_owned(),
        Err(e) => e.to_string(),
    };
    let root = match fs::write("/written", "x") {
        Ok(()) => "writable".to_owned(),
        Err(e) => e.to_string(),
    };
    let hostname = fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
    let cgroup = fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
    println!(
        "pid={} host={} CapEff={} NoNewPrivs={} Seccomp={} probe={} kmsg={} proc_sys={} root={} cgroup={}",
        std::process::id(),
        hostname.trim(),
        field("CapEff:"),
        field("NoNewPrivs:"),
        field("Seccomp:"),
        probe,
        kmsg,
        proc_sys,
        root,
        cgroup.trim(),
    );
}

/// Runs the scenario, or its second half after nokd was killed.
pub async fn run() {
    let result = tokio::task::spawn_blocking(|| {
        if Path::new(STATE).exists() {
            after_kill()
        } else {
            scenario()
        }
    })
    .await;
    match result {
        Ok(Ok(())) => {}
        Ok(Err(e)) => tracing::error!("proto: failed: {e:#}"),
        Err(e) => tracing::error!("proto: task failed: {e}"),
    }
}

fn scenario() -> anyhow::Result<()> {
    use anyhow::Context;
    tracing::info!("proto: runtime {NAME}");
    rustix::process::set_child_subreaper(Some(rustix::process::getpid())).context("subreaper")?;
    prepare().context("prepare")?;

    // 1. What the container sees.
    match guarded("inspect", || run_to_end("inspect", "inspect")) {
        Ok(out) => tracing::info!("proto: inspect exit={} {}", out.status, out.stdout.trim()),
        Err(e) => tracing::info!("proto: inspect: {e:#}"),
    }

    // 2. Exit code.
    match guarded("exit7", || run_to_end("exit7", "exit7")) {
        Ok(out) => tracing::info!("proto: exit code {}", out.status),
        Err(e) => tracing::info!("proto: exit7: {e:#}"),
    }

    // 3. Memory limit.
    match guarded("oom", || run_to_end("oom", "oom")) {
        Ok(out) => tracing::info!(
            "proto: oom {} oom_kill={} out={:?}",
            out.status,
            out.oom_kills,
            out.stdout.trim()
        ),
        Err(e) => tracing::info!("proto: oom: {e:#}"),
    }

    // 4. Latency: create, start, first byte of output.
    let mut create = Vec::new();
    let mut total = Vec::new();
    for i in 0..30 {
        match guarded("latency", move || timed(&format!("lat{i}"))) {
            Ok(t) => {
                create.push(t.0);
                total.push(t.1);
            }
            Err(e) => {
                tracing::info!("proto: lat{i}: {e:#}");
                if total.is_empty() && i >= 2 {
                    break;
                }
            }
        }
    }
    tracing::info!(
        "proto: latency create p50={:.1}ms p99={:.1}ms; create→start→first byte p50={:.1}ms p99={:.1}ms (n={})",
        pct(&mut create, 50),
        pct(&mut create, 99),
        pct(&mut total, 50),
        pct(&mut total, 99),
        total.len()
    );

    // 5. Fork safety: 200 containers while four threads allocate.
    stress()?;

    // 6. A long container, then SIGKILL of nokd.
    let (read, write) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC)?;
    let (eread, ewrite) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC)?;
    let request = request("long", "sleep", write, ewrite);
    let (created, pid) = guarded("long", move || {
        let mut created = runtime::create(request)?;
        let pid = runtime::start(&mut created)?;
        Ok((created, pid))
    })?;
    let ppid = parent(pid);
    let procs = fs::read_to_string(format!("{CGROUP}/long/cgroup.procs")).unwrap_or_default();
    tracing::info!(
        "proto: long container pid {pid}, parent {ppid:?} (nokd is {}), processes in its cgroup: {}",
        rustix::process::getpid().as_raw_nonzero(),
        procs.split_whitespace().count()
    );
    fs::write(STATE, pid.to_string())?;
    // Keep the pipes open until the end, like the real nokd would.
    std::mem::forget((read, eread, created));
    tracing::info!("proto: killing nokd");
    rustix::process::kill_process(rustix::process::getpid(), rustix::process::Signal::KILL)?;
    std::thread::sleep(Duration::from_secs(10));
    Ok(())
}

fn after_kill() -> anyhow::Result<()> {
    let pid: i32 = fs::read_to_string(STATE)?.trim().parse()?;
    fs::write(STATE, "checked")?;
    let pid = Pid::from_raw(pid).ok_or_else(|| anyhow::anyhow!("pid 0"))?;
    let alive = Path::new(&format!("/proc/{pid}")).exists();
    tracing::info!(
        "proto: after restart: container {pid} alive={alive}, parent {:?}",
        parent(pid)
    );
    let pidfd = rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty());
    let started = Instant::now();
    if let Ok(fd) = &pidfd {
        let mut fds = [rustix::event::PollFd::new(fd, rustix::event::PollFlags::IN)];
        let timeout = rustix::event::Timespec {
            tv_sec: 30,
            tv_nsec: 0,
        };
        let _ = rustix::event::poll(&mut fds, Some(&timeout));
    }
    let code = match &pidfd {
        Ok(fd) => match rustix::process::waitid(
            rustix::process::WaitId::PidFd(fd.as_fd()),
            rustix::process::WaitIdOptions::EXITED | rustix::process::WaitIdOptions::NOHANG,
        ) {
            Ok(status) => format!("{status:?}"),
            Err(e) => format!("not for nokd: {e:?}"),
        },
        Err(e) => format!("no pidfd: {e:?}"),
    };
    tracing::info!(
        "proto: container ended after {:.1}s; exit code {code}",
        started.elapsed().as_secs_f64()
    );
    tracing::info!("proto: done");
    Ok(())
}

/// The shared root file system and the parent cgroup.
fn prepare() -> io::Result<()> {
    let _ = fs::remove_dir_all(ROOT);
    fs::create_dir_all(ROOTFS)?;
    for dir in ["proc", "dev", "sys", "tmp"] {
        fs::create_dir_all(Path::new(ROOTFS).join(dir))?;
    }
    fs::copy("/proc/self/exe", format!("{ROOTFS}{PAYLOAD}"))?;
    fs::write(
        "/sys/fs/cgroup/cgroup.subtree_control",
        "+memory +pids +cpu",
    )?;
    fs::create_dir_all(CGROUP)?;
    fs::write(
        format!("{CGROUP}/cgroup.subtree_control"),
        "+memory +pids +cpu",
    )?;
    Ok(())
}

fn request(id: &str, mode: &'static str, stdout: OwnedFd, stderr: OwnedFd) -> Request {
    Request {
        id: id.to_owned(),
        mode,
        stdout,
        stderr,
        memory_max: 32 << 20,
        pids_max: 64,
        cpu_quota: 50_000,
    }
}

#[derive(Debug)]
struct Output {
    status: String,
    stdout: String,
    oom_kills: String,
}

/// Creates, starts and waits for one container; removes it after.
fn run_to_end(id: &str, mode: &'static str) -> anyhow::Result<Output> {
    let (read, write) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC)?;
    let (eread, ewrite) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC)?;
    let mut created = runtime::create(request(id, mode, write, ewrite))?;
    tracing::info!("proto: {id} created");
    let pid = runtime::start(&mut created)?;
    tracing::info!("proto: {id} started as {pid}");
    let status = wait(pid);
    tracing::info!("proto: {id} {status}");
    let events = fs::read_to_string(format!("{CGROUP}/{id}/memory.events")).unwrap_or_default();
    let oom_kills = events
        .lines()
        .find_map(|l| l.strip_prefix("oom_kill "))
        .unwrap_or("?")
        .to_owned();
    runtime::remove(created);
    let mut stdout = String::new();
    fs::File::from(read).read_to_string(&mut stdout)?;
    let mut stderr = String::new();
    fs::File::from(eread).read_to_string(&mut stderr)?;
    if !stderr.trim().is_empty() {
        tracing::info!("proto: {id} stderr: {}", stderr.trim());
    }
    cleanup_cgroup(id);
    Ok(Output {
        status,
        stdout,
        oom_kills,
    })
}

/// (create, create→first byte) in milliseconds.
fn timed(id: &str) -> anyhow::Result<(f64, f64)> {
    let (read, write) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC)?;
    let (_eread, ewrite) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC)?;
    let t0 = Instant::now();
    let mut created = runtime::create(request(id, "ready", write, ewrite))?;
    let t1 = t0.elapsed();
    let pid = runtime::start(&mut created)?;
    let mut byte = [0u8; 1];
    rustix::io::read(&read, &mut byte)?;
    let t2 = t0.elapsed();
    let status = wait(pid);
    if status != "exited 0" {
        anyhow::bail!("{id}: {status}");
    }
    runtime::remove(created);
    cleanup_cgroup(id);
    Ok((t1.as_secs_f64() * 1e3, t2.as_secs_f64() * 1e3))
}

fn stress() -> anyhow::Result<()> {
    let stop = Arc::new(AtomicBool::new(false));
    let threads: Vec<_> = (0..4)
        .map(|n| {
            let stop = stop.clone();
            std::thread::spawn(move || {
                let mut keep = Vec::new();
                let mut i = 0usize;
                while !stop.load(Ordering::Relaxed) {
                    i = i.wrapping_add(1);
                    keep.push(vec![n as u8; 1 + (i * 7919) % 65_536]);
                    if keep.len() > 64 {
                        keep.clear();
                    }
                }
            })
        })
        .collect();
    let mut ok = 0;
    let mut failed = Vec::new();
    let mut hung = 0;
    let started = Instant::now();
    for i in 0..200 {
        let id = format!("st{i}");
        let (tx, rx) = std::sync::mpsc::channel();
        let worker_id = id.clone();
        std::thread::spawn(move || {
            let _ = tx.send(timed(&worker_id));
        });
        match rx.recv_timeout(Duration::from_secs(10)) {
            Ok(Ok(_)) => ok += 1,
            Ok(Err(e)) => failed.push(format!("{id}: {e:#}")),
            Err(_) => {
                hung += 1;
                tracing::info!("proto: stress {id} hung; children: {}", children());
            }
        }
        if (hung + failed.len() >= 5 && ok == 0) || hung >= 10 {
            tracing::info!("proto: stress stopped early after {} containers", i + 1);
            break;
        }
    }
    stop.store(true, Ordering::Relaxed);
    for t in threads {
        let _ = t.join();
    }
    tracing::info!(
        "proto: stress 200 containers with 4 allocating threads: ok={ok} failed={} hung={hung} ({:.1}s)",
        failed.len(),
        started.elapsed().as_secs_f64()
    );
    for f in failed.iter().take(3) {
        tracing::info!("proto: stress failure: {f}");
    }
    Ok(())
}

/// Runs `f` in a thread; after 20 s logs every process and gives up on it.
fn guarded<T: Send + 'static>(
    name: &str,
    f: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    match rx.recv_timeout(Duration::from_secs(20)) {
        Ok(result) => result,
        Err(_) => {
            tracing::info!("proto: {name} hung; processes: {}", processes());
            anyhow::bail!("{name} hung")
        }
    }
}

/// Every user process: pid(name,state,ppid,wchan).
fn processes() -> String {
    let mut found = Vec::new();
    if let Ok(dir) = fs::read_dir("/proc") {
        for entry in dir.flatten() {
            let path = entry.path();
            let Ok(status) = fs::read_to_string(path.join("status")) else {
                continue;
            };
            if fs::read(path.join("cmdline")).map_or(true, |c| c.is_empty()) {
                continue;
            }
            let get = |k: &str| {
                status
                    .lines()
                    .find_map(|l| l.strip_prefix(k))
                    .map(str::trim)
                    .unwrap_or("")
                    .to_owned()
            };
            let wchan = fs::read_to_string(path.join("wchan")).unwrap_or_default();
            found.push(format!(
                "{}({},{},{},{})",
                entry.file_name().to_string_lossy(),
                get("Name:"),
                get("State:").split_whitespace().next().unwrap_or(""),
                get("PPid:"),
                wchan
            ));
        }
    }
    found.join(" ")
}

/// Child processes of nokd, with their state.
fn children() -> String {
    let me = rustix::process::getpid().as_raw_nonzero().get().to_string();
    let mut found = Vec::new();
    if let Ok(dir) = fs::read_dir("/proc") {
        for entry in dir.flatten() {
            let path = entry.path().join("status");
            let Ok(status) = fs::read_to_string(&path) else {
                continue;
            };
            let get = |k: &str| {
                status
                    .lines()
                    .find_map(|l| l.strip_prefix(k))
                    .map(str::trim)
                    .unwrap_or("")
                    .to_owned()
            };
            if get("PPid:") == me {
                found.push(format!(
                    "{}({},{})",
                    entry.file_name().to_string_lossy(),
                    get("Name:"),
                    get("State:")
                ));
            }
        }
    }
    found.join(" ")
}

fn parent(pid: Pid) -> Option<i32> {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    status
        .lines()
        .find_map(|l| l.strip_prefix("PPid:"))?
        .trim()
        .parse()
        .ok()
}

fn wait(pid: Pid) -> String {
    match rustix::process::waitpid(Some(pid), WaitOptions::empty()) {
        Ok(Some((_, status))) => {
            if let Some(code) = status.exit_status() {
                format!("exited {code}")
            } else if let Some(signal) = status.terminating_signal() {
                format!("killed by signal {signal}")
            } else {
                format!("{status:?}")
            }
        }
        Ok(None) => "no status".to_owned(),
        Err(e) => format!("wait failed: {e:?}"),
    }
}

pub fn cleanup_cgroup(id: &str) {
    let _ = fs::remove_dir(format!("{CGROUP}/{id}"));
}

fn pct(values: &mut [f64], p: usize) -> f64 {
    values.sort_by(f64::total_cmp);
    let i = ((values.len() * p).div_ceil(100)).saturating_sub(1);
    values.get(i).copied().unwrap_or(f64::NAN)
}
