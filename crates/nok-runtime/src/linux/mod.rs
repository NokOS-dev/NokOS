//! Creating, starting, stopping and deleting containers (ADR-004).
//!
//! The caller (nokd) is multi-threaded, so it never forks into Rust code. It
//! writes the configuration to the container's directory and runs the helper
//! (`nokd runtime-init <dir> <cgroup>`) with `std::process::Command`. The
//! helper, a fresh single-threaded process, joins the cgroup, unshares the
//! namespaces and forks the container's init ([`init`]). The init prepares the
//! mounts and waits on `exec.fifo`; the helper exits once it is ready, so the
//! init becomes a child of the caller, which must be a child subreaper
//! (ADR-007).
//!
//! Before the helper runs, the caller turns on the cgroup controllers down to
//! the container's parent and writes the limits ([`crate::cgroup`]), so the
//! container's first instruction already runs under them.
//!
//! Until WBS 2.10 the container keeps root's capabilities and has no seccomp
//! filter.

mod apparmor;
pub mod exec;
mod helper;
mod init;
mod input;
mod logs;
mod loopback;
mod pod_init;
mod recovery;
mod sandbox;
mod supervise;

use std::fs;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio as StdStdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use nok_common::proc_stat;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{FileType, Mode, OFlags};
use rustix::process::{Pid, PidfdFlags, Signal, WaitId, WaitIdOptions};

pub use helper::helper_main;
pub use recovery::{Recovered, Recovery};
pub use sandbox::{SANDBOX_DIR, Sandboxes};
pub use supervise::{key_container, vault_key};

use crate::cgroup::{self, Stats};
use crate::config::{Config, ConfigError, Resources, check_id};
use crate::state::{self, ContainerState, Exit, Status, Store, StoreError};
use crate::vault::VaultError;

/// Where nokd keeps container directories.
pub const STATE_DIR: &str = "/run/nok/containers";
/// The cgroup v2 hierarchy.
pub const CGROUP_ROOT: &str = "/sys/fs/cgroup";

const CONFIG: &str = "config.json";
const FIFO: &str = "exec.fifo";
const ERROR: &str = "error";
const PID: &str = "pid";

/// How long [`Runtime::delete`] waits for a cgroup to empty after killing it.
const CGROUP_EMPTY_WAIT: Duration = Duration::from_secs(2);
/// Time after releasing the FIFO in which init may still be approaching exec.
const APPARMOR_START_WINDOW: Duration = Duration::from_millis(250);

/// The program that runs as the helper, before the container directory and
/// cgroup arguments.
#[derive(Debug, Clone)]
pub struct Helper {
    pub program: PathBuf,
    pub args: Vec<String>,
}

impl Helper {
    /// nokd itself, with its hidden `runtime-init` command.
    pub fn nokd() -> Self {
        Self {
            program: PathBuf::from("/proc/self/exe"),
            args: vec!["runtime-init".to_owned()],
        }
    }
}

/// Standard input, output and error of the container; `None` is /dev/null.
#[derive(Debug, Default)]
pub struct Stdio {
    pub stdin: Option<OwnedFd>,
    pub stdout: Option<OwnedFd>,
    pub stderr: Option<OwnedFd>,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error("container {0} already exists")]
    Exists(String),
    #[error("the calling process must be a child subreaper (ADR-007)")]
    NotSubreaper,
    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: io::Error,
    },
    #[error("container setup failed: {0}")]
    Setup(String),
    #[error("container {0} is still running")]
    Running(String),
    #[error("container {0} was already started")]
    Started(String),
    #[error("container {0} has ended")]
    Ended(String),
    #[error("container state: {0}")]
    State(#[from] StoreError),
    #[error("not started by nok-init: there is no vault")]
    NoVault,
    #[error(transparent)]
    Vault(#[from] VaultError),
}

fn io_error(context: impl Into<String>) -> impl FnOnce(io::Error) -> Error {
    let context = context.into();
    move |source| Error::Io { context, source }
}

fn errno(context: impl Into<String>) -> impl FnOnce(rustix::io::Errno) -> Error {
    let context = context.into();
    move |e| Error::Io {
        context,
        source: e.into(),
    }
}

/// A created container. Dropping it does not stop or delete it.
#[derive(Debug)]
pub struct Container {
    id: String,
    dir: PathBuf,
    /// Path in the hierarchy, such as `/nok/<id>`.
    cgroup_path: String,
    /// `cgroup_path` below the hierarchy's mount.
    cgroup: PathBuf,
    pid: Pid,
    /// With `pid`, tells the process from a later one with its number.
    start_time: u64,
    /// `None` only for a container found after a restart already ended,
    /// whose `exit` is then set.
    pidfd: Option<OwnedFd>,
    started: bool,
    /// Monotonic deadline for the initial AppArmor transition in this daemon.
    apparmor_start_deadline: Option<Instant>,
    exit: Option<Exit>,
    oom_killed: bool,
    /// Unix times in seconds.
    created: u64,
    started_at: Option<u64>,
    finished: Option<u64>,
    /// Found after a restart: not a child of this process.
    adopted: bool,
    vault_keys: Vec<String>,
    /// The log its output goes to (WBS 2.12).
    log_path: Option<String>,
    /// The writing end of its input pipe (WBS 3.11, [`input`]).
    stdin: Option<OwnedFd>,
}

impl Container {
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The container's first process, as seen from the host.
    pub fn pid(&self) -> Pid {
        self.pid
    }

    /// Field 22 of `/proc/<pid>/stat` when it was created.
    pub fn start_time(&self) -> u64 {
        self.start_time
    }

    /// What [`Runtime`] writes to the container's state file.
    pub fn state(&self) -> ContainerState {
        let status = if self.exit.is_some() {
            Status::Stopped
        } else if self.started {
            Status::Running
        } else {
            Status::Created
        };
        ContainerState {
            version: state::VERSION,
            id: self.id.clone(),
            pid: self.pid.as_raw_nonzero().get().unsigned_abs(),
            start_time: self.start_time,
            created: self.created,
            started: self.started_at,
            finished: self.finished,
            cgroup: self.cgroup_path.clone(),
            status,
            exit: self.exit,
            oom_killed: self.oom_killed,
            vault_keys: self.vault_keys.clone(),
            log_path: self.log_path.clone(),
        }
    }

    /// The log file its output goes to, if any.
    pub fn log_path(&self) -> Option<&Path> {
        self.log_path.as_deref().map(Path::new)
    }

    /// `None` if the container had already ended when a restarted process
    /// found it.
    pub fn pidfd(&self) -> Option<BorrowedFd<'_>> {
        self.pidfd.as_ref().map(AsFd::as_fd)
    }

    /// The pidfd of a container that has not ended.
    fn live_pidfd(&self) -> Result<BorrowedFd<'_>, Error> {
        self.pidfd().ok_or_else(|| Error::Ended(self.id.clone()))
    }

    pub fn cgroup(&self) -> &Path {
        &self.cgroup
    }

    /// Set once [`Runtime::wait`] or [`Runtime::stop`] has collected it.
    pub fn exit(&self) -> Option<Exit> {
        self.exit
    }

    /// Whether the OOM killer ended it: it died of SIGKILL and its cgroup's
    /// `memory.events` counts an OOM kill. Known once [`Container::exit`] is.
    pub fn oom_killed(&self) -> bool {
        self.oom_killed
    }
}

/// Creates and controls containers. Methods block; call them from a blocking
/// thread in async code.
#[derive(Debug, Clone)]
pub struct Runtime {
    root: PathBuf,
    cgroups: PathBuf,
    helper: Helper,
    store: Option<Store>,
    vault: Option<supervise::SharedVault>,
}

impl Runtime {
    /// A runtime that keeps no state files.
    pub fn new(root: impl Into<PathBuf>, cgroups: impl Into<PathBuf>, helper: Helper) -> Self {
        Self {
            root: root.into(),
            cgroups: cgroups.into(),
            helper,
            store: None,
            vault: None,
        }
    }

    /// Keeps a state file for each container in `store`, so that a restarted
    /// process finds them again (WBS 2.11).
    pub fn with_store(mut self, store: Store) -> Self {
        self.store = Some(store);
        self
    }

    /// nokd's runtime: [`STATE_DIR`], [`CGROUP_ROOT`], [`Helper::nokd`] and
    /// state files in [`state::DIR`].
    pub fn system() -> Self {
        Self::new(STATE_DIR, CGROUP_ROOT, Helper::nokd()).with_store(Store::new(state::DIR))
    }

    /// Writes the container's state file, if this runtime keeps them.
    fn persist(&self, container: &Container) -> Result<(), Error> {
        match &self.store {
            Some(store) => Ok(store.write(&container.state())?),
            None => Ok(()),
        }
    }

    /// Prepares the container up to the point of running its process, which
    /// waits for [`Runtime::start`].
    pub fn create(&self, id: &str, config: &Config, stdio: Stdio) -> Result<Container, Error> {
        check_id(id)?;
        config.validate()?;
        if rustix::process::child_subreaper()
            .map_err(errno("PR_GET_CHILD_SUBREAPER"))?
            .is_none()
        {
            return Err(Error::NotSubreaper);
        }
        fs::create_dir_all(&self.root)
            .map_err(io_error(format!("create {}", self.root.display())))?;
        let dir = self.root.join(id);
        match fs::create_dir(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                return Err(Error::Exists(id.to_owned()));
            }
            Err(e) => return Err(io_error(format!("create {}", dir.display()))(e)),
        }
        let default_cgroup = format!("/nok/{id}");
        let cgroup_path = config
            .linux
            .cgroups_path
            .as_deref()
            .unwrap_or(&default_cgroup);
        let cgroup = self.cgroups.join(cgroup_path.trim_start_matches('/'));
        let limits = cgroup::limit_files(config.linux.resources.as_ref())?;
        let paths = (dir.as_path(), cgroup_path, cgroup.as_path());
        let result = self.create_in(id, config, stdio, paths, &limits);
        if result.is_err() {
            remove_cgroup(&cgroup);
            let _ = fs::remove_dir_all(&dir);
            if let Some(store) = &self.store {
                let _ = store.remove(id);
            }
        }
        result
    }

    /// `paths`: the container's directory, its cgroup path in the hierarchy
    /// and that cgroup's directory.
    fn create_in(
        &self,
        id: &str,
        config: &Config,
        stdio: Stdio,
        (dir, cgroup_path, cgroup): (&Path, &str, &Path),
        limits: &[(String, String)],
    ) -> Result<Container, Error> {
        let json = serde_json::to_vec(config)
            .map_err(|e| Error::Setup(format!("cannot write the configuration: {e}")))?;
        nok_common::fs::write_atomic(&dir.join(CONFIG), &json)
            .map_err(|e| Error::Setup(e.to_string()))?;
        rustix::fs::mknodat(
            rustix::fs::CWD,
            dir.join(FIFO),
            FileType::Fifo,
            Mode::from_raw_mode(0o600),
            0,
        )
        .map_err(errno("create exec.fifo"))?;
        cgroup::prepare_parents(&self.cgroups, cgroup)
            .map_err(io_error("prepare the cgroup's parents"))?;
        match fs::create_dir(cgroup) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                return Err(Error::Setup(format!(
                    "cgroup {} already exists",
                    cgroup.display()
                )));
            }
            Err(e) => return Err(io_error(format!("create cgroup {}", cgroup.display()))(e)),
        }
        cgroup::apply(cgroup, limits)
            .map_err(io_error(format!("set limits on {}", cgroup.display())))?;

        let to_stdio = |fd: Option<OwnedFd>| fd.map_or_else(StdStdio::null, StdStdio::from);
        let status = Command::new(&self.helper.program)
            .args(&self.helper.args)
            .arg(dir)
            .arg(cgroup)
            .env_clear()
            .stdin(to_stdio(stdio.stdin))
            .stdout(to_stdio(stdio.stdout))
            .stderr(to_stdio(stdio.stderr))
            .status()
            .map_err(io_error("run the container helper"))?;
        if !status.success() {
            let reason = fs::read_to_string(dir.join(ERROR)).unwrap_or_default();
            let reason = match reason.trim() {
                "" => format!("helper ended with {status}"),
                text => text.to_owned(),
            };
            return Err(Error::Setup(reason));
        }

        let pid = fs::read_to_string(dir.join(PID))
            .ok()
            .and_then(|s| s.trim().parse::<i32>().ok())
            .and_then(Pid::from_raw)
            .ok_or_else(|| Error::Setup("the helper left no pid".to_owned()))?;
        let pidfd = rustix::process::pidfd_open(pid, PidfdFlags::empty())
            .map_err(errno(format!("pidfd_open {pid}")))?;
        let start_time = proc_stat::read_start_time(pid.as_raw_nonzero().get().unsigned_abs());
        let container = Container {
            id: id.to_owned(),
            dir: dir.to_owned(),
            cgroup_path: cgroup_path.to_owned(),
            cgroup: cgroup.to_owned(),
            pid,
            start_time: start_time.unwrap_or_default(),
            pidfd: Some(pidfd),
            started: false,
            apparmor_start_deadline: None,
            exit: None,
            oom_killed: false,
            created: unix_now(),
            started_at: None,
            finished: None,
            adopted: false,
            vault_keys: Vec::new(),
            log_path: None,
            stdin: None,
        };
        let persisted = match start_time {
            Some(_) => self.persist(&container),
            None => Err(Error::Setup(format!("cannot read the start time of {pid}"))),
        };
        if let Err(e) = persisted {
            // A child of this process: kill and reap it, or it stays a zombie.
            if let Some(pidfd) = container.pidfd() {
                let _ = rustix::process::pidfd_send_signal(pidfd, Signal::KILL);
                let _ = rustix::process::waitid(WaitId::PidFd(pidfd), WaitIdOptions::EXITED);
            }
            return Err(e);
        }
        Ok(container)
    }

    /// Writes new limits to a container's cgroup (CRI
    /// `UpdateContainerResources` in Phase 3). Limits left out of `resources`
    /// keep their current values.
    pub fn update(&self, container: &Container, resources: &Resources) -> Result<(), Error> {
        if self.status(container) == Status::Stopped {
            return Err(Error::Ended(container.id.clone()));
        }
        cgroup::update(&container.cgroup, resources).map_err(io_error(format!(
            "set limits on {}",
            container.cgroup.display()
        )))
    }

    /// Reads the statistics of the container's cgroup.
    pub fn stats(&self, container: &Container) -> Result<Stats, Error> {
        cgroup::read_stats(&container.cgroup).map_err(io_error(format!(
            "read statistics of {}",
            container.cgroup.display()
        )))
    }

    /// Lets the container's process run.
    pub fn start(&self, container: &mut Container) -> Result<(), Error> {
        if container.started {
            return Err(Error::Started(container.id.clone()));
        }
        // Succeeds only while the init holds the reading end.
        let fifo = rustix::fs::open(
            container.dir.join(FIFO),
            OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|e| match e {
            rustix::io::Errno::NXIO => Error::Ended(container.id.clone()),
            e => errno("open exec.fifo")(e),
        })?;
        let start = Instant::now();
        rustix::io::write(&fifo, b"s").map_err(errno("write exec.fifo"))?;
        container.started = true;
        container.apparmor_start_deadline = Some(start + APPARMOR_START_WINDOW);
        container.started_at = Some(unix_now());
        self.persist(container)
    }

    pub fn status(&self, container: &Container) -> Status {
        let ended = |fd| readable(fd, Some(Duration::ZERO));
        if container.exit.is_some() || container.pidfd().is_none_or(ended) {
            Status::Stopped
        } else if container.started {
            Status::Running
        } else {
            Status::Created
        }
    }

    /// The helper that runs `args` in a running container ([`exec`]): give
    /// it standard input, output and error (with `tty`, a pty's slave as
    /// all three), spawn it and wait. Its exit code is the command's. It
    /// leads a process group with the command (here, or by its own session
    /// with a tty): SIGKILL to the group, numbered as the helper, ends both.
    pub fn exec_command(
        &self,
        container: &Container,
        args: &[String],
        tty: bool,
    ) -> Result<Command, Error> {
        self.prepare_exec_command(
            container,
            args,
            if tty {
                exec::Mode::Tty
            } else {
                exec::Mode::Pipes
            },
        )
    }

    /// The private helper with a dedicated control socket on stdin. Its
    /// non-TTY workload still receives /dev/null as stdin.
    pub fn exec_sync_command(
        &self,
        container: &Container,
        args: &[String],
    ) -> Result<Command, Error> {
        self.prepare_exec_command(container, args, exec::Mode::Sync)
    }

    fn prepare_exec_command(
        &self,
        container: &Container,
        args: &[String],
        mode: exec::Mode,
    ) -> Result<Command, Error> {
        if args.is_empty() {
            return Err(Error::Setup("exec: no command".to_owned()));
        }
        match self.status(container) {
            Status::Running => {}
            Status::Created => return Err(Error::Setup("not started".to_owned())),
            Status::Stopped => return Err(Error::Ended(container.id.clone())),
        }
        let text = |path: &Path| {
            path.to_str()
                .map(str::to_owned)
                .ok_or_else(|| Error::Setup(format!("{} is not UTF-8", path.display())))
        };
        let mut command = Command::new(&self.helper.program);
        command
            .args(&self.helper.args)
            .arg("exec")
            .args(exec::helper_args(
                &text(&container.dir)?,
                &text(&container.cgroup)?,
                container.pid.as_raw_nonzero().get(),
                container.start_time,
                mode,
                args,
            ))
            .env_clear();
        // With a tty the helper starts a session, which a group leader
        // cannot.
        if mode == exec::Mode::Pipes {
            std::os::unix::process::CommandExt::process_group(&mut command, 0);
        }
        Ok(command)
    }

    /// AppArmor selection persisted with this container's runtime config.
    pub fn apparmor(
        &self,
        container: &Container,
    ) -> Result<Option<crate::apparmor::AppArmor>, Error> {
        Ok(Self::read_config(container)?.process.apparmor)
    }

    /// Check the persisted runtime specification of the exact container being
    /// prepared by an opted-in CRI test VM.
    pub fn exec_sync_test_eligible(&self, container: &Container) -> bool {
        Self::read_config(container).is_ok_and(|config| config.exec_sync_test_eligible())
    }

    fn read_config(container: &Container) -> Result<Config, Error> {
        let bytes = fs::read(container.dir.join(CONFIG)).map_err(io_error("read config.json"))?;
        serde_json::from_slice(&bytes).map_err(|e| Error::Setup(format!("parse config.json: {e}")))
    }

    /// Verify the process's current kernel label without changing it.
    pub fn verify_apparmor(&self, container: &Container, name: &str) -> Result<(), Error> {
        let label = self.apparmor_label(container, name)?;
        apparmor::verify_label(&label, name).map_err(Error::Setup)
    }

    /// Returns the remaining startup wait only for a still-unconfined init.
    /// Exec must repeat policy and label verification before proceeding.
    pub fn exec_apparmor_wait(
        &self,
        container: &Container,
        name: &str,
    ) -> Result<Option<Duration>, Error> {
        let label = self.apparmor_label(container, name)?;
        if label.trim_end() == "unconfined"
            && let Some(deadline) = container.apparmor_start_deadline
            && let Some(remaining) = deadline.checked_duration_since(Instant::now())
            && !remaining.is_zero()
        {
            return Ok(Some(remaining));
        }
        apparmor::verify_label(&label, name).map_err(Error::Setup)?;
        Ok(None)
    }

    fn apparmor_label(&self, container: &Container, name: &str) -> Result<String, Error> {
        let pidfd = container.live_pidfd()?;
        let pid = container.pid.as_raw_nonzero().get().unsigned_abs();
        if proc_stat::read_start_time(pid) != Some(container.start_time) {
            return Err(Error::Ended(container.id.clone()));
        }
        let label = apparmor::current_label(pid, name);
        if readable(pidfd, Some(Duration::ZERO)) {
            return Err(Error::Ended(container.id.clone()));
        }
        label.map_err(Error::Setup)
    }

    pub fn kill(&self, container: &Container, signal: Signal) -> Result<(), Error> {
        if container.exit.is_some() {
            return Err(Error::Ended(container.id.clone()));
        }
        rustix::process::pidfd_send_signal(container.live_pidfd()?, signal).map_err(|e| match e {
            rustix::io::Errno::SRCH => Error::Ended(container.id.clone()),
            e => errno("pidfd_send_signal")(e),
        })
    }

    /// Waits for the container's process to end and collects its status.
    pub fn wait(&self, container: &mut Container) -> Result<Exit, Error> {
        if let Some(exit) = container.exit {
            return Ok(exit);
        }
        if container.adopted {
            return self.wait_adopted(container);
        }
        let status = loop {
            let pidfd = container.live_pidfd()?;
            match rustix::process::waitid(WaitId::PidFd(pidfd), WaitIdOptions::EXITED) {
                Ok(Some(status)) => break status,
                Ok(None) | Err(rustix::io::Errno::INTR) => {}
                Err(e) => return Err(errno(format!("wait for container {}", container.id))(e)),
            }
        };
        let exit = if let Some(code) = status.exit_status() {
            Exit::Code(code)
        } else if let Some(signal) = status.terminating_signal() {
            Exit::Signal(signal)
        } else {
            Exit::Code(-1)
        };
        self.record_exit(container, exit)
    }

    /// Keeps how the container ended and writes its state. If writing fails,
    /// the exit is still kept: [`Runtime::wait`] returns it next time.
    fn record_exit(&self, container: &mut Container, exit: Exit) -> Result<Exit, Error> {
        // Read before `delete` removes the cgroup. With memory.oom.group the
        // kernel counts the kill before the process ends.
        container.oom_killed = exit == Exit::Signal(Signal::KILL.as_raw())
            && cgroup::read_events(&container.cgroup).is_ok_and(|e| e.oom_killed());
        container.exit = Some(exit);
        container.finished = Some(unix_now());
        self.persist(container)?;
        Ok(exit)
    }

    /// SIGTERM, then SIGKILL after `timeout`; collects the status. A process
    /// that is PID 1 of its namespace ignores SIGTERM unless it handles it.
    pub fn stop(&self, container: &mut Container, timeout: Duration) -> Result<Exit, Error> {
        if let Some(exit) = container.exit {
            return Ok(exit);
        }
        match self.kill(container, Signal::TERM) {
            Ok(()) | Err(Error::Ended(_)) => {}
            Err(e) => return Err(e),
        }
        if !readable(container.live_pidfd()?, Some(timeout)) {
            match self.kill(container, Signal::KILL) {
                Ok(()) | Err(Error::Ended(_)) => {}
                Err(e) => return Err(e),
            }
        }
        self.wait(container)
    }

    /// Removes the container's cgroup, directory and state file. Its process
    /// must have ended.
    pub fn delete(&self, mut container: Container) -> Result<(), Error> {
        if container.exit.is_none() {
            if !readable(container.live_pidfd()?, Some(Duration::ZERO)) {
                return Err(Error::Running(container.id.clone()));
            }
            self.wait(&mut container)?;
        }
        remove_cgroup(&container.cgroup);
        if container.cgroup.exists() {
            return Err(Error::Setup(format!(
                "cgroup {} did not empty",
                container.cgroup.display()
            )));
        }
        fs::remove_dir_all(&container.dir)
            .map_err(io_error(format!("remove {}", container.dir.display())))?;
        self.release(&mut container)?;
        // Last: until here a restarted nokd could still find what is left.
        if let Some(store) = &self.store {
            store.remove(&container.id)?;
        }
        Ok(())
    }
}

/// Seconds since 1970; 0 if the clock is before that.
fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Whether `fd` polls readable within `timeout` (`None`: no limit).
fn readable(fd: BorrowedFd<'_>, timeout: Option<Duration>) -> bool {
    let deadline = timeout.map(|t| Instant::now() + t);
    loop {
        let left = deadline.map(|d| d.saturating_duration_since(Instant::now()));
        let spec = left.and_then(|l| Timespec::try_from(l).ok());
        let mut fds = [PollFd::new(&fd, PollFlags::IN)];
        match poll(&mut fds, spec.as_ref()) {
            Ok(n) => return n > 0,
            Err(rustix::io::Errno::INTR) => {
                if left == Some(Duration::ZERO) {
                    return false;
                }
            }
            Err(_) => return false,
        }
    }
}

/// Kills what is left in `cgroup` and removes it; quiet if it is gone.
fn remove_cgroup(cgroup: &Path) {
    if fs::remove_dir(cgroup).is_ok() || !cgroup.exists() {
        return;
    }
    let _ = fs::write(cgroup.join("cgroup.kill"), "1");
    let deadline = Instant::now() + CGROUP_EMPTY_WAIT;
    while Instant::now() < deadline {
        if fs::remove_dir(cgroup).is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}
