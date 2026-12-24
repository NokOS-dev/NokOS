//! Internal shared PID namespace lifecycle (ADR-026).
//!
//! Start takes a private Unix stream on stdin. The launcher sends READY,
//! waits for COMMIT, and only then releases PID 1. The journal precedes COMMIT
//! so a lost reply can be resolved by querying the generation.

mod state;

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use nix::sched::CloneFlags;
use nix::sys::signal::{SigSet, Signal};
use nix::sys::signalfd::{SfdFlags, SignalFd};
use rustix::mount::{MountFlags, MountPropagationFlags};
use rustix::process::{Gid, Pid, Uid, WaitOptions};
use rustix::thread::{CapabilitySet, CapabilitySets};

use self::state::{Generation, Journal, Phase, Process};
use super::{CGROUP_ROOT, init};

const TIMEOUT: Duration = Duration::from_secs(5);
const READY: u8 = b'R';
const COMMIT: u8 = b'C';
const COMMITTED: u8 = b'K';

pub(super) use state::{has_state, lock_sandbox};

/// Runs before the launcher or PID 1 opens any runtime files. The public
/// entry point marks inherited FDs CLOEXEC and actually execs this binary.
pub(super) fn helper_main(mode: &str, args: &[String]) -> i32 {
    match run(mode, args) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("runtime-init {mode}: {error}");
            1
        }
    }
}

fn run(mode: &str, args: &[String]) -> io::Result<()> {
    if mode == "pod-init" {
        init::close_others_on_exec().map_err(io::Error::other)?;
        return Err(command("pod-init-launch").args(args).exec());
    }

    // Neither internal entry may proceed if invoked directly with leaked
    // descriptors. read_dir's own fd closes before checking the results.
    let descriptors = fs::read_dir("/proc/self/fd")?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<io::Result<Vec<_>>>()?;
    for path in descriptors {
        if path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.parse::<u32>().ok())
            .is_some_and(|number| number > 2)
        {
            match path.symlink_metadata() {
                Ok(_) => return Err(io::Error::other("unexpected inherited descriptor")),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
    }

    if let ("pod-init-child", [root]) = (mode, args) {
        return reap(Path::new(root));
    }
    let [operation, id, parent] = args else {
        return Err(io::Error::other(
            "expected pod-init start|status|stop|remove <sandbox id> <Pod cgroup>",
        ));
    };
    let generation = Generation::open(id, Path::new(parent))?;
    match operation.as_str() {
        "start" => generation.start(control_socket()?),
        "status" => writeln!(io::stdout(), "{}", generation.status()?),
        "stop" => generation.stop(),
        "remove" => generation.remove(),
        _ => Err(io::Error::other("unknown pod-init operation")),
    }
}

fn command(mode: &str) -> Command {
    let mut command = Command::new("/proc/self/exe");
    command
        .args(["runtime-init", mode])
        .env_clear()
        .current_dir("/");
    command
}

fn control_socket() -> io::Result<UnixStream> {
    let fd = rustix::io::fcntl_dupfd_cloexec(io::stdin().as_fd(), 3)?;
    let null = File::open("/dev/null")?;
    rustix::stdio::dup2_stdin(&null)?;
    let socket = UnixStream::from(fd);
    socket.set_read_timeout(Some(TIMEOUT))?;
    socket.set_write_timeout(Some(TIMEOUT))?;
    Ok(socket)
}

fn expect(stream: &mut UnixStream, byte: u8) -> io::Result<()> {
    let mut received = [0];
    stream.read_exact(&mut received)?;
    if received != [byte] {
        return Err(io::Error::other("unexpected pod-init handoff byte"));
    }
    Ok(())
}

impl Generation {
    fn start(&self, mut caller: UnixStream) -> io::Result<()> {
        let mut record = self.begin()?;
        let result = self.prepare(&mut record, &mut caller);
        if let Err(error) = result {
            // COMMIT may have reached PID 1 even when the caller lost the
            // reply. Once committed, only explicit stop/remove may roll back.
            if record.phase == Phase::Preparing
                && let Err(cleanup) = self.remove()
            {
                return Err(io::Error::other(format!(
                    "{error}; cleanup deferred: {cleanup}"
                )));
            }
            return Err(error);
        }
        Ok(())
    }

    fn prepare(&self, record: &mut Journal, caller: &mut UnixStream) -> io::Result<()> {
        self.create_leaf(record)?;
        self.create_pin_file(record)?;

        let (mut child, mut channel) = self.spawn_init(record)?;
        expect(&mut channel, READY)?;
        let (process, ns) = Process::capture(child.id())?;
        record.process = Some(process);
        self.save(record)?;
        self.bind_pin(record, &ns)?;
        drop(ns);
        self.check_ready(record)?;

        caller.write_all(&[READY])?;
        expect(caller, COMMIT)?;
        self.check_ready(record)?;

        record.phase = Phase::CommitPending;
        self.save(record)?;
        channel.write_all(&[COMMIT])?;
        expect(&mut channel, COMMITTED)?;
        self.check_ready(record)?;
        if let Some(status) = child.try_wait()? {
            return Err(io::Error::other(format!("pod-init ended: {status}")));
        }
        record.phase = Phase::Committed;
        self.save(record)?;
        caller.write_all(&[COMMITTED])
    }

    fn spawn_init(&self, journal: &Journal) -> io::Result<(std::process::Child, UnixStream)> {
        // Restore the launcher before external READY or any rollback. Only
        // the child remains in the dedicated leaf after that point.
        let origin =
            PathBuf::from(CGROUP_ROOT).join(state::membership("self")?.trim_start_matches('/'));
        let mut restore = File::options()
            .write(true)
            .open(origin.join("cgroup.procs"))?;
        let (channel, child_channel) = UnixStream::pair()?;
        channel.set_read_timeout(Some(TIMEOUT))?;
        channel.set_write_timeout(Some(TIMEOUT))?;
        self.check_launch_leaf(journal)?;
        let mut join = File::options()
            .write(true)
            .open(self.leaf.join("cgroup.procs"))?;
        join.write_all(b"0")?;
        drop(join);

        let spawn = (|| {
            nix::sched::unshare(CloneFlags::CLONE_NEWPID)?;
            command("pod-init-child")
                .arg(&self.ns)
                .stdin(Stdio::from(OwnedFd::from(child_channel)))
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
        })();
        restore.write_all(b"0")?;
        Ok((spawn?, channel))
    }
}

fn reap(root: &Path) -> io::Result<()> {
    if rustix::process::getpid() != Pid::INIT {
        return Err(io::Error::other("pod-init must be PID 1"));
    }
    let mut channel = control_socket()?;
    let mut mask = SigSet::empty();
    mask.add(Signal::SIGCHLD);
    mask.thread_block()?;
    let signals = SignalFd::with_flags(&mask, SfdFlags::SFD_CLOEXEC)?;
    isolate(root)?;
    channel.write_all(&[READY])?;
    expect(&mut channel, COMMIT)?;
    // The launcher can disappear after delivering COMMIT. PID 1 must still
    // serve the namespace so the CommitPending journal can drive cleanup.
    let _ = channel.write_all(&[COMMITTED]);
    drop(channel);

    loop {
        match signals.read_signal() {
            Ok(Some(_)) => loop {
                match rustix::process::waitpid(None, WaitOptions::NOHANG) {
                    Ok(Some(_)) | Err(rustix::io::Errno::INTR) => {}
                    Ok(None) | Err(rustix::io::Errno::CHILD) => break,
                    Err(error) => return Err(error.into()),
                }
            },
            Ok(None) | Err(nix::errno::Errno::EINTR) => {}
            Err(error) => return Err(error.into()),
        }
    }
}

fn isolate(root: &Path) -> io::Result<()> {
    nix::sched::unshare(CloneFlags::CLONE_NEWNS | CloneFlags::CLONE_NEWCGROUP)?;
    use MountPropagationFlags as Propagation;
    rustix::mount::mount_change("/", Propagation::PRIVATE | Propagation::REC)?;
    // The mount exists only in this child. No procfs, host root or executable
    // is reachable, and cwd is inside the empty root before READY.
    rustix::mount::mount(
        "tmpfs",
        root,
        "tmpfs",
        MountFlags::RDONLY | MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC,
        Some(c"mode=0555"),
    )?;
    rustix::process::chdir(root)?;
    init::pivot_to_cwd().map_err(io::Error::other)?;

    init::drop_bounding_except(CapabilitySet::empty()).map_err(io::Error::other)?;
    rustix::thread::set_thread_groups(&[])?;
    let gid = Gid::from_raw(65534);
    let uid = Uid::from_raw(65534);
    rustix::thread::set_thread_res_gid(gid, gid, gid)?;
    rustix::thread::set_thread_res_uid(uid, uid, uid)?;
    rustix::thread::set_capabilities(
        None,
        CapabilitySets {
            effective: CapabilitySet::empty(),
            permitted: CapabilitySet::empty(),
            inheritable: CapabilitySet::empty(),
        },
    )?;
    rustix::thread::set_no_new_privs(true)?;
    rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable)?;
    Ok(())
}
