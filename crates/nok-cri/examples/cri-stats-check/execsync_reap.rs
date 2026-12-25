//! Real CRI ExecSync regressions. Observe the command by pidfd and procfs;
//! the checker must never consume a wait status belonging to nokd or its helper.

use std::fs;
use std::future::{Ready, ready};
use std::io::{self, ErrorKind, Write};
use std::net::Shutdown;
use std::ops::AsyncFnOnce;
use std::os::fd::OwnedFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Component, Path, PathBuf};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use hyper_util::rt::TokioIo;
use nok_common::proc_stat;
use nok_cri::v1::*;
use nok_runtime::CGROUP_ROOT;
use nok_runtime::state::{self, ContainerState as SavedState, Store};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;
use rustix::process::{
    Pid, PidfdFlags, Signal, getpgid, getppid, getsid, pidfd_open, pidfd_send_signal,
};
use tokio::io::AsyncWriteExt;
use tokio::net::UnixListener;
use tokio::task::JoinHandle;
use tonic::client::Grpc;
use tonic::codegen::{Service, http::Uri};
use tonic::transport::{Channel, Endpoint};
use tonic::{Code, Status};

use super::linux::{Result, connect, rpc};

type Client = Grpc<Channel>;
const OBSERVE: Duration = Duration::from_secs(3);
const TICK: Duration = Duration::from_millis(5);
const OUTPUT_LIMIT: usize = 4 * 1024 * 1024;
const EXEC: &str = "/runtime.v1.RuntimeService/ExecSync";
const POD_STATUS: &str = "/runtime.v1.RuntimeService/PodSandboxStatus";
const PRE_REGISTER: &str = "pre-register-helper";
const PRE_REGISTER_SOCKET: &str = "nok-execsync-pre-register.sock";

pub(super) async fn check(
    client: &mut Client,
    sandbox: &PodSandboxConfig,
    image: &ImageSpec,
) -> Result<()> {
    case(client, sandbox, image, "normal", normal).await?;
    case(client, sandbox, image, "timeout", timeout).await?;
    case(client, sandbox, image, "cancel", cancelled).await?;
    case(client, sandbox, image, "helper", helper_exit).await?;
    case(
        client,
        sandbox,
        image,
        PRE_REGISTER,
        pre_register_helper_exit,
    )
    .await
}

async fn case(
    client: &mut Client,
    sandbox: &PodSandboxConfig,
    image: &ImageSpec,
    label: &'static str,
    run: impl AsyncFnOnce(&Fixture, &mut Client) -> Result<()>,
) -> Result<()> {
    let fixture = Fixture::create(client, sandbox, image, label).await?;
    let checked = run(&fixture, client).await;
    let cleaned = fixture.clean(client).await;
    checked?;
    cleaned?;
    println!("cri-stats: ExecSync {label} reaped and pod removed");
    Ok(())
}

async fn normal(fixture: &Fixture, client: &mut Client) -> Result<()> {
    let (execution, mut call) = fixture.start("normal", 0, connect().await?).await?;
    fixture.release("normal")?;
    check_output(call.finish().await??)?;
    execution.gone("normal").await?;

    let missing: ExecSyncResponse = rpc(
        client,
        EXEC,
        request(&fixture.id, vec!["/bin/no-execsync-fixture".into()], 5),
    )
    .await?;
    if missing.exit_code != 127 || !missing.stdout.is_empty() || missing.stderr.is_empty() {
        return Err(format!(
            "missing ExecSync command: code {}, stdout {} bytes, stderr {} bytes",
            missing.exit_code,
            missing.stdout.len(),
            missing.stderr.len()
        )
        .into());
    }
    fixture.init.require_live()?;
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o700)
        .open(fixture.tmp.join("execsync-bad-interpreter"))?
        .write_all(b"#!/bin/missing-execsync-interpreter\n")?;
    let invalid: ExecSyncResponse = rpc(
        client,
        EXEC,
        request(&fixture.id, vec!["/tmp/execsync-bad-interpreter".into()], 5),
    )
    .await?;
    if invalid.exit_code != 126 || !invalid.stdout.is_empty() || invalid.stderr.is_empty() {
        return Err(format!(
            "ExecSync launch error: code {}, stdout {} bytes, stderr {} bytes",
            invalid.exit_code,
            invalid.stdout.len(),
            invalid.stderr.len()
        )
        .into());
    }
    // Allow even the unclipped fixture response through the client decoder
    // so the assertion below checks the runtime's per-stream limit.
    let mut output_client = connect().await?.max_decoding_message_size(12 * 1024 * 1024);
    let output: ExecSyncResponse = rpc(
        &mut output_client,
        EXEC,
        request(&fixture.id, command("output"), 10),
    )
    .await?;
    if output.exit_code != 0
        || output.stdout.len() != OUTPUT_LIMIT
        || output.stderr.len() != OUTPUT_LIMIT
        || output.stdout.iter().any(|byte| *byte != b'o')
        || output.stderr.iter().any(|byte| *byte != b'e')
    {
        return Err(format!(
            "large ExecSync output: code {}, stdout {} bytes, stderr {} bytes",
            output.exit_code,
            output.stdout.len(),
            output.stderr.len()
        )
        .into());
    }
    Ok(())
}

async fn timeout(fixture: &Fixture, _: &mut Client) -> Result<()> {
    let connection = connect().await?;
    let started = Instant::now();
    let (execution, mut call) = fixture.start("timeout", 1, connection).await?;
    match call.finish().await? {
        Err(error)
            if error.code() == Code::DeadlineExceeded
                && started.elapsed() >= Duration::from_secs(1) => {}
        result => {
            return Err(format!("1-second ExecSync: {result:?} at {:?}", started.elapsed()).into());
        }
    }
    println!(
        "cri-stats: ExecSync timeout reply elapsed_us={}",
        started.elapsed().as_micros()
    );
    execution.gone("timeout").await
}

async fn cancelled(fixture: &Fixture, _: &mut Client) -> Result<()> {
    let (connection, socket) = cancellable_channel().await?;
    let (execution, mut call) = fixture.start("cancel", 0, connection).await?;
    let (peer, mut peer_call) = fixture.start("peer", 0, connect().await?).await?;
    execution.require_active()?;
    call.require_pending()?;
    // Close the real HTTP/2 connection after the workload reported its
    // identity. The CRI timeout is disabled, and the peer has its own socket.
    socket.shutdown(Shutdown::Both)?;
    if call.finish().await?.is_ok() {
        return Err("closed ExecSync connection returned a successful reply".into());
    }
    execution.gone("cancel").await?;
    peer.require_active()?;
    fixture.release("peer")?;
    check_output(peer_call.finish().await??)?;
    peer.gone("peer").await?;
    println!("cri-stats: ExecSync cancel left concurrent peer intact");
    Ok(())
}

async fn helper_exit(fixture: &Fixture, _: &mut Client) -> Result<()> {
    let (execution, mut call) = fixture.start("helper", 0, connect().await?).await?;
    execution.require_active()?;
    call.require_pending()?;
    // A running payload witnesses release past registration on the managed
    // path. Kill only its pinned helper, never the group or the command.
    pidfd_send_signal(&execution.helper.fd, Signal::KILL)?;
    let outcome = call.finish().await?;
    match outcome {
        Err(error) if error.code() == Code::Internal => {}
        outcome => return Err(format!("ExecSync with a killed helper: {outcome:?}").into()),
    }
    execution.gone("helper").await
}

async fn pre_register_helper_exit(fixture: &Fixture, _: &mut Client) -> Result<()> {
    let nokd = getppid()
        .filter(|pid| *pid != Pid::INIT)
        .ok_or("no fixture nokd parent")?
        .as_raw_nonzero()
        .get()
        .unsigned_abs();
    let nokd = Process::pin_current(nokd)?;
    fixture.init.require_live()?;
    let socket = fixture.tmp.join(PRE_REGISTER_SOCKET);
    let listener = UnixListener::bind(&socket)?;
    let mut call = fixture.call(PRE_REGISTER, 0, connect().await?);
    let mut peer = tokio::select! {
        biased;
        result = &mut call.0 => return Err(format!("ExecSync returned before pre-registration barrier: {result:?}").into()),
        accepted = tokio::time::timeout(OBSERVE, listener.accept()) => accepted??.0,
    };
    drop(listener);
    fs::remove_file(socket)?;

    // SO_PEERCRED identifies the forked child in our (host) PID namespace.
    let peer_pid = peer.peer_cred()?.pid().ok_or("missing barrier peer PID")?;
    let command = Process::pin_current(u32::try_from(peer_pid)?)?;
    let helper = Process::pin_current(command.parent()?.ok_or("missing barrier child parent")?)?;
    let members = fixture.members()?;
    let child_pid = Pid::from_raw(peer_pid).ok_or("invalid barrier peer PID")?;
    let helper_pid =
        Pid::from_raw(i32::try_from(helper.pid)?).ok_or("invalid barrier helper PID")?;
    if !members.contains(&command.pid)
        || !members.contains(&helper.pid)
        || pid_namespace(command.pid)? != fixture.pidns
        || getpgid(Some(child_pid))? != child_pid
        || getsid(Some(child_pid))? != helper_pid
        || helper.parent()? != Some(nokd.pid)
        || helper.pid == fixture.init.pid
        || command.pid == fixture.init.pid
    {
        return Err("unexpected ExecSync pre-registration peer, group or parentage".into());
    }
    let execution = Execution { command, helper };
    nokd.require_live()?;
    execution.require_active()?;
    call.require_pending()?;
    println!(
        "cri-stats: ExecSync {PRE_REGISTER} barrier reached id={} child={}:{} helper={}:{} pidns={}",
        fixture.id,
        execution.command.pid,
        execution.command.ticks,
        execution.helper.pid,
        execution.helper.ticks,
        fixture.pidns
    );
    let signalled = Instant::now();
    pidfd_send_signal(&execution.helper.fd, Signal::KILL)?;
    tokio::time::timeout(OBSERVE, async {
        while !execution.helper.ended()? {
            tokio::time::sleep(TICK).await;
        }
        Ok::<(), Box<dyn std::error::Error>>(())
    })
    .await??;
    nokd.require_live()?;
    if execution.command.parent()? != Some(nokd.pid) {
        return Err("pre-registration child was not adopted by the original nokd".into());
    }
    call.require_pending()?;
    // Only now can this exact child publish Register. The workload is still gated.
    peer.write_all(b"G").await?;
    println!(
        "cri-stats: ExecSync {PRE_REGISTER} helper exited before Register adoptive_ppid={} elapsed_us={}",
        nokd.pid,
        signalled.elapsed().as_micros()
    );
    match call.finish().await? {
        Err(error)
            if error.code() == Code::Internal
                && error.message().contains("helper killed by signal 9") => {}
        outcome => {
            return Err(format!("ExecSync with helper killed before Register: {outcome:?}").into());
        }
    }
    execution.gone(PRE_REGISTER).await?;
    fixture.init.require_live()?;
    if fixture
        .tmp
        .join("execsync-reap-pre-register-helper.ran")
        .try_exists()?
    {
        return Err("ExecSync workload ran after helper died before Register".into());
    }
    Ok(())
}

/// Held across the existing log fixture's one nokd restart.
pub(super) struct Restart {
    fixture: Fixture,
    execution: Execution,
    call: Call,
    nokd: Process,
}

impl Restart {
    pub(super) async fn prepare(
        client: &mut Client,
        sandbox: &PodSandboxConfig,
        image: &ImageSpec,
    ) -> Result<Self> {
        let parent = getppid()
            .filter(|pid| *pid != Pid::INIT)
            .ok_or("no fixture nokd parent")?;
        let pid = parent.as_raw_nonzero().get().unsigned_abs();
        let nokd = Process::pin(pid, start_ticks(pid)?.ok_or("missing fixture nokd")?)?;
        let connection = connect().await?;
        let fixture = Fixture::create(client, sandbox, image, "restart").await?;
        match fixture.start("restart", 0, connection).await {
            Ok((execution, call)) => Ok(Self {
                fixture,
                execution,
                call,
                nokd,
            }),
            Err(error) => {
                let _ = clean_pod(client, &fixture.pod).await;
                Err(error)
            }
        }
    }

    pub(super) fn kill_nokd(&self) -> Result<Pid> {
        self.execution.require_active()?;
        self.call.require_pending()?;
        self.nokd.require_live()?;
        let parent = getppid().ok_or("no fixture nokd parent")?;
        if parent.as_raw_nonzero().get().unsigned_abs() != self.nokd.pid
            || self.execution.helper.parent()? != Some(self.nokd.pid)
        {
            return Err("ExecSync restart target changed".into());
        }
        pidfd_send_signal(&self.nokd.fd, Signal::KILL)?;
        Ok(parent)
    }

    pub(super) async fn finish(mut self, client: &mut Client) -> Result<()> {
        let checked = self.check_recovery(client).await;
        let cleaned = self.fixture.clean(client).await;
        checked?;
        cleaned?;
        println!("cri-stats: ExecSync restart reaped and pod removed");
        Ok(())
    }

    async fn check_recovery(&mut self, client: &mut Client) -> Result<()> {
        if self.call.finish().await?.is_ok() {
            return Err("ExecSync RPC survived loss of its nokd connection".into());
        }
        self.execution.gone("restart").await?;
        self.fixture.init.require_live()?;
        let recovered = Store::new(state::DIR)
            .read(&self.fixture.id)?
            .ok_or("missing recovered ExecSync fixture state")?;
        if (recovered.pid, recovered.start_time) != (self.fixture.init.pid, self.fixture.init.ticks)
        {
            return Err("ExecSync container identity changed on nokd restart".into());
        }
        let reply: ContainerStatusResponse = rpc(
            client,
            "/runtime.v1.RuntimeService/ContainerStatus",
            ContainerStatusRequest {
                container_id: self.fixture.id.clone(),
                verbose: false,
            },
        )
        .await?;
        if reply.status.map(|status| status.state()) != Some(ContainerState::ContainerRunning) {
            return Err("ExecSync container did not stay running across nokd restart".into());
        }
        Ok(())
    }
}

struct Fixture {
    pod: String,
    id: String,
    init: Process,
    tmp: PathBuf,
    cgroup: PathBuf,
    pidns: u64,
}

impl Fixture {
    async fn create(
        client: &mut Client,
        sandbox: &PodSandboxConfig,
        image: &ImageSpec,
        label: &str,
    ) -> Result<Self> {
        let name = format!("execsync-reap-{label}");
        let mut sandbox = sandbox.clone();
        sandbox.metadata = Some(PodSandboxMetadata {
            namespace: "default".into(),
            uid: name.clone(),
            name: name.clone(),
            ..Default::default()
        });
        sandbox.log_directory = format!("/var/log/pods/default_{name}_{name}");
        let pod: RunPodSandboxResponse = rpc(
            client,
            "/runtime.v1.RuntimeService/RunPodSandbox",
            RunPodSandboxRequest {
                config: Some(sandbox.clone()),
                ..Default::default()
            },
        )
        .await?;
        let pod = pod.pod_sandbox_id;
        let created = Self::create_container(client, &pod, sandbox, image.clone(), name).await;
        if created.is_err() {
            let _ = clean_pod(client, &pod).await;
        }
        created
    }

    async fn create_container(
        client: &mut Client,
        pod: &str,
        sandbox: PodSandboxConfig,
        image: ImageSpec,
        name: String,
    ) -> Result<Self> {
        let config = ContainerConfig {
            metadata: Some(ContainerMetadata {
                name,
                ..Default::default()
            }),
            image: Some(image),
            command: vec!["/bin/check".into(), "payload".into(), "sleep".into()],
            linux: Some(LinuxContainerConfig {
                security_context: Some(LinuxContainerSecurityContext {
                    seccomp: Some(SecurityProfile {
                        profile_type: security_profile::ProfileType::RuntimeDefault.into(),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let created: CreateContainerResponse = rpc(
            client,
            "/runtime.v1.RuntimeService/CreateContainer",
            CreateContainerRequest {
                pod_sandbox_id: pod.into(),
                config: Some(config),
                sandbox_config: Some(sandbox),
            },
        )
        .await?;
        let id = created.container_id;
        let _: StartContainerResponse = rpc(
            client,
            "/runtime.v1.RuntimeService/StartContainer",
            StartContainerRequest {
                container_id: id.clone(),
            },
        )
        .await?;
        let SavedState {
            pid,
            start_time,
            cgroup,
            ..
        } = Store::new(state::DIR)
            .read(&id)?
            .ok_or("missing ExecSync fixture state")?;
        let init = Process::pin(pid, start_time)?;
        let pidns = pid_namespace(pid)?;
        let relative = Path::new(&cgroup).strip_prefix("/")?;
        if relative.as_os_str().is_empty()
            || !relative
                .components()
                .all(|component| matches!(component, Component::Normal(_)))
        {
            return Err("invalid ExecSync fixture cgroup".into());
        }
        Ok(Self {
            pod: pod.into(),
            id,
            init,
            tmp: PathBuf::from(format!("/proc/{pid}/root/tmp")),
            cgroup: Path::new(CGROUP_ROOT).join(relative).join("cgroup.procs"),
            pidns,
        })
    }

    async fn start(&self, label: &str, timeout: i64, client: Client) -> Result<(Execution, Call)> {
        let nokd = getppid()
            .filter(|pid| *pid != Pid::INIT)
            .ok_or("no fixture nokd parent")?;
        let mut task = self.call(label, timeout, client);
        let execution = tokio::select! {
            biased;
            result = &mut task.0 => return Err(format!("{label}: ExecSync returned before observation: {result:?}").into()),
            observed = tokio::time::timeout(OBSERVE, self.observe(label, nokd)) => observed??,
        };
        Ok((execution, task))
    }

    fn call(&self, label: &str, timeout: i64, mut client: Client) -> Call {
        let request = request(&self.id, command(label), timeout);
        Call(tokio::spawn(async move {
            rpc(&mut client, EXEC, request).await
        }))
    }

    fn members(&self) -> Result<Vec<u32>> {
        Ok(fs::read_to_string(&self.cgroup)?
            .split_ascii_whitespace()
            .map(str::parse)
            .collect::<std::result::Result<_, _>>()?)
    }

    async fn observe(&self, label: &str, nokd: Pid) -> Result<Execution> {
        let marker = self.tmp.join(format!("execsync-reap-{label}.ready"));
        loop {
            self.init.require_live()?;
            if let Some(ready) = optional_text(&marker)? {
                let (inner, ticks) = ready
                    .trim()
                    .split_once(' ')
                    .ok_or("invalid payload marker")?;
                let inner: u32 = inner.parse()?;
                let ticks: u64 = ticks.parse()?;
                if inner <= 1 {
                    return Err("ExecSync payload is not a child in the container namespace".into());
                }
                let members = self.members()?;
                for &pid in &members {
                    if start_ticks(pid)? != Some(ticks) {
                        continue;
                    }
                    let Some(status) = proc_status(pid)? else {
                        continue;
                    };
                    if status_field(&status, "NSpid")
                        .and_then(|field| field.split_ascii_whitespace().last())
                        .and_then(|field| field.parse().ok())
                        != Some(inner)
                        || pid_namespace(pid)? != self.pidns
                    {
                        continue;
                    }
                    let command = Process::pin(pid, ticks)?;
                    let parent = proc_parent(&status).ok_or("missing ExecSync helper PID")?;
                    if !members.contains(&parent) {
                        return Err("ExecSync helper is outside the fixture cgroup".into());
                    }
                    let helper = Process::pin(
                        parent,
                        start_ticks(parent)?.ok_or("missing ExecSync helper")?,
                    )?;
                    if helper.parent()? != Some(nokd.as_raw_nonzero().get().unsigned_abs())
                        || command.parent()? != Some(parent)
                    {
                        return Err("ExecSync parentage changed before observation".into());
                    }
                    println!(
                        "cri-stats: ExecSync {label} observed id={} pid={pid} inner={inner} start_ticks={ticks} ppid={parent} helper_start_ticks={} pidns={} state={}",
                        self.id,
                        helper.ticks,
                        self.pidns,
                        status_field(&status, "State").unwrap_or("?")
                    );
                    return Ok(Execution { command, helper });
                }
            }
            tokio::time::sleep(TICK).await;
        }
    }

    async fn clean(&self, client: &mut Client) -> Result<()> {
        clean_pod(client, &self.pod).await?;
        if !self.init.gone()?
            || self.cgroup.try_exists()?
            || Store::new(state::DIR).read(&self.id)?.is_some()
        {
            return Err(format!(
                "ExecSync Pod removal left init, cgroup or state for {}",
                self.id
            )
            .into());
        }
        Ok(())
    }

    fn release(&self, label: &str) -> Result<()> {
        self.init.require_live()?;
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(self.tmp.join(format!("execsync-reap-{label}.release")))?;
        Ok(())
    }
}

async fn clean_pod(client: &mut Client, id: &str) -> Result<()> {
    let stopped = rpc::<_, StopPodSandboxResponse>(
        client,
        "/runtime.v1.RuntimeService/StopPodSandbox",
        StopPodSandboxRequest {
            pod_sandbox_id: id.into(),
        },
    )
    .await;
    let status = rpc::<_, PodSandboxStatusResponse>(
        client,
        POD_STATUS,
        PodSandboxStatusRequest {
            pod_sandbox_id: id.into(),
            verbose: false,
        },
    )
    .await;
    let removed = rpc::<_, RemovePodSandboxResponse>(
        client,
        "/runtime.v1.RuntimeService/RemovePodSandbox",
        RemovePodSandboxRequest {
            pod_sandbox_id: id.into(),
        },
    )
    .await;
    stopped?;
    if status?.status.map(|status| status.state()) != Some(PodSandboxState::SandboxNotready) {
        return Err("stopped ExecSync Pod was not NotReady".into());
    }
    removed?;
    let gone = rpc::<_, PodSandboxStatusResponse>(
        client,
        POD_STATUS,
        PodSandboxStatusRequest {
            pod_sandbox_id: id.into(),
            verbose: false,
        },
    )
    .await;
    if !matches!(gone, Err(error) if error.code() == Code::NotFound) {
        return Err("removed ExecSync Pod is still listed by status".into());
    }
    Ok(())
}

struct Process {
    pid: u32,
    ticks: u64,
    fd: OwnedFd,
}

impl Process {
    fn pin_current(pid: u32) -> Result<Self> {
        Self::pin(pid, start_ticks(pid)?.ok_or("missing ExecSync process")?)
    }

    fn pin(pid: u32, ticks: u64) -> Result<Self> {
        let raw = Pid::from_raw(i32::try_from(pid)?).ok_or("invalid ExecSync PID")?;
        let process = Self {
            pid,
            ticks,
            fd: pidfd_open(raw, PidfdFlags::empty())?,
        };
        process.require_live()?;
        Ok(process)
    }

    fn ended(&self) -> Result<bool> {
        let zero = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let mut fds = [PollFd::new(&self.fd, PollFlags::IN)];
        match poll(&mut fds, Some(&zero)) {
            Ok(_) => Ok(fds[0].revents().intersects(PollFlags::IN | PollFlags::HUP)),
            Err(Errno::INTR) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    fn require_live(&self) -> Result<()> {
        if start_ticks(self.pid)? != Some(self.ticks) || self.ended()? {
            return Err(format!(
                "ExecSync fixture process {}:{} ended or changed",
                self.pid, self.ticks
            )
            .into());
        }
        Ok(())
    }

    fn parent(&self) -> Result<Option<u32>> {
        self.require_live()?;
        Ok(proc_status(self.pid)?.as_deref().and_then(proc_parent))
    }

    fn gone(&self) -> Result<bool> {
        // A readable pidfd alone also matches zombies. Wait for the original
        // start ticks to disappear from procfs without calling wait ourselves.
        Ok(self.ended()? && start_ticks(self.pid)? != Some(self.ticks))
    }

    fn describe(&self) -> String {
        let status = proc_status(self.pid).ok().flatten();
        let state = status
            .as_deref()
            .and_then(|line| status_field(line, "State"));
        let parent = status.as_deref().and_then(proc_parent);
        format!(
            "pid={} start_ticks={} state={state:?} ppid={parent:?}",
            self.pid, self.ticks
        )
    }
}

struct Execution {
    command: Process,
    helper: Process,
}

impl Execution {
    fn require_active(&self) -> Result<()> {
        self.helper.require_live()?;
        if self.command.parent()? != Some(self.helper.pid) {
            return Err("ExecSync command is no longer a direct child of its helper".into());
        }
        Ok(())
    }

    async fn gone(&self, label: &str) -> Result<()> {
        let deadline = tokio::time::Instant::now() + OBSERVE;
        loop {
            if self.command.gone()? && self.helper.gone()? {
                println!(
                    "cri-stats: ExecSync {label} command and helper absent command={}:{} helper={}:{}",
                    self.command.pid, self.command.ticks, self.helper.pid, self.helper.ticks
                );
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(format!(
                    "{label}: ExecSync process remained: command {}, helper {}",
                    self.command.describe(),
                    self.helper.describe()
                )
                .into());
            }
            tokio::time::sleep(TICK).await;
        }
    }
}

struct Call(JoinHandle<std::result::Result<ExecSyncResponse, Status>>);

impl Call {
    fn require_pending(&self) -> Result<()> {
        if self.0.is_finished() {
            return Err("ExecSync call already completed before fault injection".into());
        }
        Ok(())
    }

    async fn finish(&mut self) -> Result<std::result::Result<ExecSyncResponse, Status>> {
        Ok(tokio::time::timeout(OBSERVE, &mut self.0).await??)
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct SingleSocket(Option<tokio::net::UnixStream>);

impl Service<Uri> for SingleSocket {
    type Response = TokioIo<tokio::net::UnixStream>;
    type Error = io::Error;
    type Future = Ready<io::Result<Self::Response>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, _: Uri) -> Self::Future {
        ready(
            self.0.take().map(TokioIo::new).ok_or_else(|| {
                io::Error::new(ErrorKind::NotConnected, "fixture connection closed")
            }),
        )
    }
}

async fn cancellable_channel() -> Result<(Client, UnixStream)> {
    let socket = UnixStream::connect(nok_cri::SOCKET)?;
    socket.set_nonblocking(true)?;
    let peer = tokio::net::UnixStream::from_std(socket.try_clone()?)?;
    let channel = Endpoint::from_static("http://localhost")
        .connect_with_connector(SingleSocket(Some(peer)))
        .await?;
    Ok((Grpc::new(channel), socket))
}

fn command(label: &str) -> Vec<String> {
    ["/bin/check", "payload", "execsync-reap", label]
        .map(str::to_owned)
        .to_vec()
}

fn request(id: &str, cmd: Vec<String>, timeout: i64) -> ExecSyncRequest {
    ExecSyncRequest {
        container_id: id.into(),
        cmd,
        timeout,
    }
}

fn check_output(reply: ExecSyncResponse) -> Result<()> {
    if reply.exit_code == 7
        && reply.stdout == b"execsync stdout\n"
        && reply.stderr == b"execsync stderr\n"
    {
        Ok(())
    } else {
        Err(format!("unexpected ExecSync output: {reply:?}").into())
    }
}

fn optional_text(path: impl AsRef<Path>) -> io::Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn start_ticks(pid: u32) -> io::Result<Option<u64>> {
    optional_text(format!("/proc/{pid}/stat"))?
        .map(|line| {
            proc_stat::start_time(line.as_bytes()).ok_or_else(|| {
                io::Error::new(ErrorKind::InvalidData, "missing process start ticks")
            })
        })
        .transpose()
}

fn pid_namespace(pid: u32) -> io::Result<u64> {
    Ok(fs::metadata(format!("/proc/{pid}/ns/pid"))?.ino())
}

fn proc_status(pid: u32) -> io::Result<Option<String>> {
    optional_text(format!("/proc/{pid}/status"))
}

fn status_field<'a>(status: &'a str, field: &str) -> Option<&'a str> {
    status.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        (key == field).then(|| value.trim())
    })
}

fn proc_parent(status: &str) -> Option<u32> {
    status_field(status, "PPid")?.parse().ok()
}
