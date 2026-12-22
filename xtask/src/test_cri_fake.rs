//! Backends for `cargo xtask test cri` that need no root (WBS 3.11): a
//! sandbox is a directory and its ports are the host's, a container is a
//! host process with its output in a CRI log and its input a pipe, and
//! exec runs the command on the host. nok-cri's streaming code and the RPCs
//! run unchanged on top; namespaces are checked in the VM (vm-check).

use std::collections::HashMap;
use std::fs;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use nok_cri::containers::convert::Prepared;
use nok_cri::containers::{Backend, BackendError, State};
use nok_runtime::config::Config;
use nok_runtime::log::{LogFile, Output, Rotation};
use nok_runtime::sandbox::SandboxSpec;
use nok_runtime::{Exit, Status};

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Sandboxes as directories under `root`; their ports are the host's.
#[derive(Debug)]
pub struct HostSandboxes {
    pub root: PathBuf,
}

impl nok_cri::sandbox::Backend for HostSandboxes {
    fn create(&self, id: &str, _spec: &SandboxSpec) -> Result<(), String> {
        fs::create_dir_all(self.root.join(id)).map_err(|e| e.to_string())
    }

    fn remove(&self, id: &str) -> Result<(), String> {
        match fs::remove_dir_all(self.root.join(id)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
            _ => Ok(()),
        }
    }

    fn connect(&self, _id: &str, port: u16) -> Result<std::net::TcpStream, String> {
        std::net::TcpStream::connect(("127.0.0.1", port)).map_err(|e| e.to_string())
    }
}

#[derive(Debug)]
struct Fake {
    config: Config,
    log: Option<PathBuf>,
    wants_stdin: bool,
    stdin: Option<OwnedFd>,
    state: State,
}

/// Containers as host processes.
#[derive(Debug)]
pub struct HostContainers {
    root: PathBuf,
    all: Arc<Mutex<HashMap<String, Fake>>>,
}

impl HostContainers {
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_owned(),
            all: Arc::default(),
        }
    }

    fn all(&self) -> MutexGuard<'_, HashMap<String, Fake>> {
        self.all.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn not_found(id: &str) -> BackendError {
    BackendError::NotFound(id.to_owned())
}

fn failed(e: impl std::fmt::Display) -> BackendError {
    BackendError::Failed(e.to_string())
}

impl Backend for HostContainers {
    fn prepare(&self, id: &str, _image: &str) -> Result<Prepared, BackendError> {
        let rootfs = self.root.join(id);
        fs::create_dir_all(&rootfs).map_err(failed)?;
        Ok(Prepared {
            rootfs,
            image_id: "sha256:host".to_owned(),
            image: Default::default(),
            passwd: Vec::new(),
            group: Vec::new(),
        })
    }

    fn create(
        &self,
        id: &str,
        config: &Config,
        log: Option<&Path>,
        stdin: bool,
    ) -> Result<(), BackendError> {
        let fake = Fake {
            config: config.clone(),
            log: log.map(Path::to_owned),
            wants_stdin: stdin,
            stdin: None,
            state: State {
                status: Status::Created,
                created: now(),
                started: None,
                finished: None,
                exit: None,
                oom_killed: false,
                pid: 0,
            },
        };
        self.all().insert(id.to_owned(), fake);
        Ok(())
    }

    fn start(&self, id: &str) -> Result<(), BackendError> {
        let mut all = self.all();
        let fake = all.get_mut(id).ok_or_else(|| not_found(id))?;
        let args = &fake.config.process.args;
        let (stdio, pipes) = nok_runtime::log::pipes().map_err(failed)?;
        let mut command = Command::new(&args[0]);
        command.args(&args[1..]);
        if let Some(out) = stdio.stdout {
            command.stdout(Stdio::from(out));
        }
        if let Some(err) = stdio.stderr {
            command.stderr(Stdio::from(err));
        }
        if fake.wants_stdin {
            let (reader, writer) = std::io::pipe().map_err(failed)?;
            command.stdin(Stdio::from(reader));
            fake.stdin = Some(OwnedFd::from(writer));
        } else {
            command.stdin(Stdio::null());
        }
        let mut child = command.spawn().map_err(failed)?;
        drop(command);
        if let Some(path) = fake.log.clone() {
            let mut log = LogFile::open(path, Rotation::default()).map_err(failed)?;
            std::thread::spawn(move || Output::new(pipes).copy(&mut log, |_| {}));
        }
        fake.state.status = Status::Running;
        fake.state.started = Some(now());
        fake.state.pid = child.id();
        let all = Arc::clone(&self.all);
        let id = id.to_owned();
        std::thread::spawn(move || {
            let exit = match child.wait() {
                Ok(status) => {
                    use std::os::unix::process::ExitStatusExt;
                    match (status.code(), status.signal()) {
                        (Some(code), _) => Exit::Code(code),
                        (None, Some(signal)) => Exit::Signal(signal),
                        _ => Exit::Unknown,
                    }
                }
                Err(_) => Exit::Unknown,
            };
            let mut all = all.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(fake) = all.get_mut(&id) {
                fake.state.status = Status::Stopped;
                fake.state.finished = Some(now());
                fake.state.exit = Some(exit);
                fake.stdin = None;
            }
        });
        Ok(())
    }

    fn signal(&self, id: &str, signal: i32) -> Result<(), BackendError> {
        let all = self.all();
        let fake = all.get(id).ok_or_else(|| not_found(id))?;
        if fake.state.status == Status::Running {
            // The shell's kill: the builder has no kill(1).
            let _ = Command::new("sh")
                .args(["-c", &format!("kill -{signal} {}", fake.state.pid)])
                .status();
        }
        Ok(())
    }

    fn state(&self, id: &str) -> Option<State> {
        self.all().get(id).map(|f| f.state)
    }

    fn update(
        &self,
        id: &str,
        _resources: &nok_runtime::config::Resources,
    ) -> Result<(), BackendError> {
        if !self.all().contains_key(id) {
            return Err(not_found(id));
        }
        Err(BackendError::NotSupported(
            "host containers have no cgroup".into(),
        ))
    }

    fn stats(&self, id: &str) -> Result<nok_runtime::cgroup::Stats, BackendError> {
        if !self.all().contains_key(id) {
            return Err(not_found(id));
        }
        // Host processes have no dedicated cgroup; return synthetic stats for CRI tests.
        Ok(nok_runtime::cgroup::Stats::default())
    }

    fn reopen_log(&self, id: &str) -> Result<(), BackendError> {
        if !self.all().contains_key(id) {
            return Err(not_found(id));
        }
        Err(BackendError::NotSupported(
            "host test containers cannot reopen logs".into(),
        ))
    }

    fn remove(&self, id: &str) -> Result<(), BackendError> {
        let _ = self.signal(id, 9);
        self.all().remove(id);
        let _ = fs::remove_dir_all(self.root.join(id));
        Ok(())
    }

    fn exec(&self, id: &str, cmd: &[String], _tty: bool) -> Result<Command, BackendError> {
        if !self.all().contains_key(id) {
            return Err(not_found(id));
        }
        let mut command = Command::new(&cmd[0]);
        command.args(&cmd[1..]);
        Ok(command)
    }

    fn stdin(&self, id: &str) -> Option<OwnedFd> {
        self.all().get(id)?.stdin.as_ref()?.try_clone().ok()
    }

    fn close_stdin(&self, id: &str) {
        if let Some(fake) = self.all().get_mut(id) {
            fake.stdin = None;
        }
    }
}
