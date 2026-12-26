//! Actual guest CRI and kernel AppArmor checks, independent of the G2 suite.

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("cri-apparmor-check runs only on Linux");
}

#[cfg(target_os = "linux")]
#[path = "cri-apparmor-check/tools.rs"]
mod tools;

#[cfg(target_os = "linux")]
fn main() {
    let args: Vec<_> = std::env::args().collect();
    let result = match args.as_slice() {
        [program, args @ ..] if program.ends_with("/sudo") || program == "sudo" => {
            tools::sudo(args)
        }
        [_, option] if option == "prepare" => tools::prepare(false).map(|()| 0),
        [_, option] if option == "prepare-suite" => tools::prepare(true).map(|()| 0),
        [_, option] if option == "check-suite" => tools::check_suite().map(|()| 0),
        [_] => linux::check().map(|()| 0),
        _ => Err("unexpected AppArmor test options".into()),
    };
    match result {
        Ok(code) => std::process::exit(code),
        Err(error) => {
            eprintln!("cri-apparmor: FAILED: {error}");
            std::process::exit(1);
        }
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::VecDeque;
    use std::fs;
    use std::io::{self, Read, Seek, SeekFrom};
    use std::os::fd::OwnedFd;
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::Path;
    use std::time::{Duration, Instant};

    use nok_cri::v1::security_profile::ProfileType;
    use nok_cri::v1::*;
    use prost::Message;
    use rustix::process::{
        Pid, PidfdFlags, Signal, getppid, kill_process, pidfd_open, pidfd_send_signal,
    };
    use tonic::client::Grpc;
    use tonic::codegen::http::uri::PathAndQuery;
    use tonic::transport::{Channel, Endpoint};
    use tonic::{Request, Status};
    use tonic_prost::ProstCodec;

    use super::tools;

    pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
    pub const DENY: &str = "cri-validate-apparmor-test-deny-write";
    pub const AUDIT: &str = "cri-validate-apparmor-test-audit-write";
    const LOGS: &str = "/var/log/pods/nok-apparmor";
    const POLL: Duration = Duration::from_millis(50);

    #[tokio::main(flavor = "current_thread")]
    pub async fn check() -> Result<()> {
        tokio::time::timeout(Duration::from_secs(100), run()).await??;
        println!("cri-apparmor: all passed");
        Ok(())
    }

    async fn rpc<Req: Message + 'static, Resp: Message + Default + 'static>(
        client: &mut Grpc<Channel>,
        path: &'static str,
        request: Req,
    ) -> std::result::Result<Resp, Status> {
        client
            .ready()
            .await
            .map_err(|e| Status::unavailable(format!("{path}: {e}")))?;
        client
            .unary(
                Request::new(request),
                PathAndQuery::from_static(path),
                ProstCodec::default(),
            )
            .await
            .map(tonic::Response::into_inner)
            .map_err(|e| Status::new(e.code(), format!("{path}: {}", e.message())))
    }

    async fn connect() -> Result<Grpc<Channel>> {
        let endpoint = Endpoint::from_shared(format!("unix://{}", nok_cri::SOCKET))?
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_secs(12));
        loop {
            if let Ok(channel) = endpoint.connect().await {
                return Ok(Grpc::new(channel));
            }
            tokio::time::sleep(POLL).await;
        }
    }

    fn profile(typ: ProfileType, name: &str) -> SecurityProfile {
        SecurityProfile {
            profile_type: typ as i32,
            localhost_ref: name.to_owned(),
        }
    }

    struct Pod {
        id: String,
        config: PodSandboxConfig,
        image: ImageSpec,
    }

    impl Pod {
        async fn create(
            &self,
            client: &mut Grpc<Channel>,
            name: &str,
            security: LinuxContainerSecurityContext,
            command: &str,
            mounts: Vec<Mount>,
        ) -> std::result::Result<CreateContainerResponse, Status> {
            let linux = LinuxContainerConfig {
                security_context: Some(security),
                ..Default::default()
            };
            let log_path = format!("{name}.log");
            rpc(
                client,
                "/runtime.v1.RuntimeService/CreateContainer",
                CreateContainerRequest {
                    pod_sandbox_id: self.id.clone(),
                    sandbox_config: Some(self.config.clone()),
                    config: Some(ContainerConfig {
                        metadata: Some(ContainerMetadata {
                            name: name.to_owned(),
                            attempt: 0,
                        }),
                        image: Some(self.image.clone()),
                        command: vec!["/bin/check".into(), "payload".into(), command.into()],
                        linux: Some(linux),
                        log_path,
                        mounts,
                        ..Default::default()
                    }),
                },
            )
            .await
        }
    }

    async fn start(client: &mut Grpc<Channel>, id: &str) -> Result<()> {
        let _: StartContainerResponse = rpc(
            client,
            "/runtime.v1.RuntimeService/StartContainer",
            StartContainerRequest {
                container_id: id.to_owned(),
            },
        )
        .await?;
        Ok(())
    }

    async fn stop(client: &mut Grpc<Channel>, id: &str) -> Result<()> {
        let _: StopContainerResponse = rpc(
            client,
            "/runtime.v1.RuntimeService/StopContainer",
            StopContainerRequest {
                container_id: id.to_owned(),
                timeout: 0,
            },
        )
        .await?;
        Ok(())
    }

    async fn remove(client: &mut Grpc<Channel>, id: &str) -> Result<()> {
        let _: RemoveContainerResponse = rpc(
            client,
            "/runtime.v1.RuntimeService/RemoveContainer",
            RemoveContainerRequest {
                container_id: id.to_owned(),
            },
        )
        .await?;
        Ok(())
    }

    async fn state(client: &mut Grpc<Channel>, id: &str) -> Result<ContainerStatus> {
        let response: ContainerStatusResponse = rpc(
            client,
            "/runtime.v1.RuntimeService/ContainerStatus",
            ContainerStatusRequest {
                container_id: id.to_owned(),
                verbose: false,
            },
        )
        .await?;
        response
            .status
            .ok_or_else(|| "missing container status".into())
    }

    async fn exit_status(client: &mut Grpc<Channel>, id: &str) -> Result<i32> {
        loop {
            let status = state(client, id).await?;
            if status.state() == ContainerState::ContainerExited {
                return Ok(status.exit_code);
            }
            tokio::time::sleep(POLL).await;
        }
    }

    async fn wait_log(name: &str, needle: &str) -> Result<()> {
        let path = format!("{LOGS}/{name}.log");
        loop {
            if let Ok(contents) = fs::read_to_string(&path) {
                if contents.contains(needle) {
                    return Ok(());
                }
                if contents.contains("apparmor-probe") {
                    return Err(format!("{path}: expected {needle:?}, got {contents:?}").into());
                }
            }
            tokio::time::sleep(POLL).await;
        }
    }

    async fn exec(
        client: &mut Grpc<Channel>,
        id: &str,
    ) -> std::result::Result<ExecSyncResponse, Status> {
        rpc(
            client,
            "/runtime.v1.RuntimeService/ExecSync",
            ExecSyncRequest {
                container_id: id.to_owned(),
                cmd: vec![
                    "/bin/check".into(),
                    "payload".into(),
                    "apparmor-probe".into(),
                ],
                timeout: 5,
            },
        )
        .await
    }

    // Pause only this guest fixture's init while it still holds the Start FIFO.
    async fn pause_init(id: &str) -> Result<OwnedFd> {
        let state = nok_runtime::state::decode(&fs::read(format!(
            "{}/{id}.json",
            nok_runtime::state::DIR
        ))?)?;
        let pid = Pid::from_raw(i32::try_from(state.pid)?).ok_or("invalid fixture PID")?;
        let pidfd = pidfd_open(pid, PidfdFlags::empty())?;
        assert_eq!(
            nok_common::proc_stat::read_start_time(state.pid),
            Some(state.start_time)
        );
        pidfd_send_signal(&pidfd, Signal::STOP)?;
        let status = format!("/proc/{pid}/status");
        loop {
            if fs::read_to_string(&status)?
                .lines()
                .any(|line| line.starts_with("State:\tT"))
            {
                return Ok(pidfd);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn verify_wrong_profile(client: &mut Grpc<Channel>, id: &str) -> Result<()> {
        // Make the saved expectation disagree with the running fixture's label.
        // Both profiles are approved and the kernel policy stays loaded.
        let path = Path::new(nok_runtime::STATE_DIR)
            .join(id)
            .join("config.json");
        let original = fs::read(&path)?;
        let mut config: nok_runtime::config::Config = serde_json::from_slice(&original)?;
        let Some(nok_runtime::apparmor::AppArmor::Profile { name, .. }) =
            &mut config.process.apparmor
        else {
            return Err("expected an AppArmor profile in the fixture config".into());
        };
        assert_eq!(name, AUDIT);
        *name = DENY.into();
        nok_common::fs::write_atomic_private(&path, &serde_json::to_vec(&config)?)?;
        let result = exec(client, id).await;
        nok_common::fs::write_atomic_private(&path, &original)?;
        assert!(result.is_err_and(|e| {
            e.code() == tonic::Code::FailedPrecondition
                && e.message()
                    .contains(&format!("expected enforced AppArmor profile {DENY:?}"))
                && e.message()
                    .contains(&format!("kernel returned \"{AUDIT} (enforce)"))
        }));
        Ok(())
    }

    fn audit_log() -> Result<fs::File> {
        let mut file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32)
            .open("/dev/kmsg")?;
        file.seek(SeekFrom::End(0))?;
        Ok(file)
    }

    async fn verify_audit(mut file: fs::File) -> Result<()> {
        let mut buffer = [0; 4096];
        let deadline = Instant::now() + Duration::from_secs(2);
        let profile = format!(" profile=\"{AUDIT}\"");
        let mut recent = VecDeque::new();
        while Instant::now() < deadline {
            match file.read(&mut buffer) {
                Ok(n) => {
                    let entry = String::from_utf8_lossy(&buffer[..n]);
                    let Some((header, message)) = entry.split_once(';') else {
                        continue;
                    };
                    // /dev/kmsg encodes facility and priority in the first field.
                    // Only kernel records have facility LOG_KERN (priority < 8).
                    let kernel = header
                        .split(',')
                        .next()
                        .and_then(|priority| priority.parse::<u8>().ok())
                        .is_some_and(|priority| priority < 8);
                    // The audit printk fallback prefixes common LSM records (AUDIT_AVC).
                    let write = message.split_ascii_whitespace().any(|field| {
                        field
                            .strip_prefix("requested_mask=\"")
                            .and_then(|mask| mask.strip_suffix('"'))
                            .is_some_and(|mask| mask.contains('w'))
                    });
                    if kernel
                        && message.starts_with("audit: type=1400 audit(")
                        && message.contains(" apparmor=\"AUDIT\"")
                        && message.contains(" operation=\"open\"")
                        && message.contains(" class=\"file\"")
                        && message.contains(&profile)
                        && message.contains(" name=\"/tmp/nok-aa-probe\"")
                        && write
                    {
                        println!("cri-apparmor: audit write recorded: {}", entry.trim_end());
                        return Ok(());
                    }
                    if message.contains(" apparmor=\"") {
                        if recent.len() == 12 {
                            recent.pop_front();
                        }
                        recent.push_back(entry.trim_end().to_owned());
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    tokio::time::sleep(POLL).await;
                }
                Err(error) => return Err(format!("read /dev/kmsg: {error}").into()),
            }
        }
        Err(
            format!("audit profile write was not recorded; recent AppArmor entries: {recent:?}")
                .into(),
        )
    }

    async fn fixture(client: &mut Grpc<Channel>) -> Result<Pod> {
        while !Path::new("/run/nok/resolv.conf").is_file() {
            tokio::time::sleep(POLL).await;
        }
        fs::create_dir_all(LOGS)?;
        let image = ImageSpec {
            image: "test.local/nokos/check:1".into(),
            ..Default::default()
        };
        let _: PullImageResponse = rpc(
            client,
            "/runtime.v1.ImageService/PullImage",
            PullImageRequest {
                image: Some(image.clone()),
                ..Default::default()
            },
        )
        .await?;
        let mut security = LinuxSandboxSecurityContext {
            namespace_options: Some(NamespaceOption {
                network: NamespaceMode::Node as i32,
                pid: NamespaceMode::Container as i32,
                ..Default::default()
            }),
            apparmor: Some(profile(ProfileType::RuntimeDefault, "")),
            ..Default::default()
        };
        let mut config = PodSandboxConfig {
            metadata: Some(PodSandboxMetadata {
                name: "apparmor".into(),
                namespace: "default".into(),
                uid: "nok-apparmor".into(),
                attempt: 0,
            }),
            log_directory: LOGS.into(),
            ..Default::default()
        };
        config.linux = Some(LinuxPodSandboxConfig {
            security_context: Some(security.clone()),
            ..Default::default()
        });
        let path = "/runtime.v1.RuntimeService/RunPodSandbox";
        let refused: std::result::Result<RunPodSandboxResponse, _> = rpc(
            client,
            path,
            RunPodSandboxRequest {
                config: Some(config.clone()),
                ..Default::default()
            },
        )
        .await;
        assert!(refused.is_err_and(|e| e.message().contains("processless sandboxes")));
        security.apparmor = Some(profile(ProfileType::Unconfined, ""));
        config.linux = Some(LinuxPodSandboxConfig {
            security_context: Some(security),
            ..Default::default()
        });
        let response: RunPodSandboxResponse = rpc(
            client,
            path,
            RunPodSandboxRequest {
                config: Some(config.clone()),
                ..Default::default()
            },
        )
        .await?;
        Ok(Pod {
            id: response.pod_sandbox_id,
            config,
            image,
        })
    }

    #[allow(deprecated)]
    async fn run() -> Result<()> {
        let mut client = connect().await?;
        // The daemon loads the precompiled bundle before serving CRI. Do
        // not let the test-only parser replace profiles during that boot load.
        tools::check_sudo()?;
        let pod = fixture(&mut client).await?;

        let missing = "non-existent-profile";
        for (name, legacy, structured) in [
            ("legacy-missing", format!("localhost/{missing}"), None),
            (
                "local-missing",
                String::new(),
                Some(profile(ProfileType::Localhost, missing)),
            ),
            (
                "both-missing",
                format!("localhost/{missing}"),
                Some(profile(ProfileType::Localhost, missing)),
            ),
        ] {
            let security = LinuxContainerSecurityContext {
                apparmor_profile: legacy,
                apparmor: structured,
                ..Default::default()
            };
            let result = pod
                .create(&mut client, name, security, "apparmor-probe", vec![])
                .await;
            assert!(
                result.is_err_and(|e| e.code() == tonic::Code::FailedPrecondition
                    && e.message().contains(missing)),
                "{name}"
            );
        }
        let bound_policy = Mount {
            host_path: "/sys/kernel/security".into(),
            container_path: "/exposed".into(),
            ..Default::default()
        };
        let result = pod
            .create(
                &mut client,
                "direct-policy-bind",
                LinuxContainerSecurityContext::default(),
                "apparmor-probe",
                vec![bound_policy],
            )
            .await;
        assert!(
            result.is_err_and(|e| e.message().contains("bind /sys/kernel/security")),
            "direct policy bind"
        );

        let audit = audit_log()?;
        let mut number = 0;
        for (target, expected) in [(DENY, "denied"), (AUDIT, "allowed")] {
            let legacy = format!("localhost/{target}");
            let structured = profile(ProfileType::Localhost, &legacy);
            for (legacy, structured) in [
                (legacy, None),
                (String::new(), Some(structured.clone())),
                (format!("localhost/{missing}"), Some(structured)),
            ] {
                number += 1;
                let name = format!("upstream-{number}");
                let security = LinuxContainerSecurityContext {
                    apparmor_profile: legacy,
                    apparmor: structured,
                    seccomp: Some(profile(ProfileType::RuntimeDefault, "")),
                    no_new_privs: true,
                    ..Default::default()
                };
                let inherited = Mount {
                    host_path: "/sys/kernel".into(),
                    container_path: "/host-kernel".into(),
                    ..Default::default()
                };
                let id = pod
                    .create(
                        &mut client,
                        &name,
                        security,
                        "apparmor-probe",
                        vec![inherited],
                    )
                    .await?
                    .container_id;
                start(&mut client, &id).await?;
                let exit = exit_status(&mut client, &id).await?;
                wait_log(
                    &name,
                    &format!("apparmor-probe: {target} (enforce) {expected} securityfs-hidden"),
                )
                .await?;
                assert_eq!(exit, if target == DENY { 3 } else { 0 }, "{name}");
                remove(&mut client, &id).await?;
            }
        }
        verify_audit(audit).await?;

        for (name, requested, privileged) in [
            (
                "unconfined",
                Some(profile(ProfileType::Unconfined, "")),
                false,
            ),
            (
                "privileged",
                Some(profile(ProfileType::RuntimeDefault, "")),
                true,
            ),
            (
                "explicit-default",
                Some(profile(ProfileType::RuntimeDefault, "")),
                false,
            ),
        ] {
            let security = LinuxContainerSecurityContext {
                apparmor: requested,
                privileged,
                ..Default::default()
            };
            let id = pod
                .create(&mut client, name, security, "apparmor-probe", vec![])
                .await?
                .container_id;
            start(&mut client, &id).await?;
            assert_eq!(exit_status(&mut client, &id).await?, 0);
            let label = if privileged || name == "unconfined" {
                "unconfined".to_owned()
            } else {
                format!("{AUDIT} (enforce)")
            };
            wait_log(name, &format!("apparmor-probe: {label} allowed")).await?;
            remove(&mut client, &id).await?;
        }

        let stalled = pod
            .create(
                &mut client,
                "stalled",
                LinuxContainerSecurityContext::default(),
                "apparmor-wait",
                vec![],
            )
            .await?
            .container_id;
        pause_init(&stalled).await?;
        start(&mut client, &stalled).await?;
        let requested = Instant::now();
        let result =
            tokio::time::timeout(Duration::from_secs(1), exec(&mut client, &stalled)).await?;
        assert!(
            result.as_ref().is_err_and(|e| {
                e.code() == tonic::Code::FailedPrecondition
                    && e.message().contains("kernel returned \"unconfined")
            }),
            "{result:?}"
        );
        assert!(
            requested.elapsed() >= Duration::from_millis(125),
            "ExecSync rejected the paused init without waiting for its transition"
        );
        stop(&mut client, &stalled).await?;
        remove(&mut client, &stalled).await?;

        let id = pod
            .create(
                &mut client,
                "recovery",
                LinuxContainerSecurityContext::default(),
                "apparmor-wait",
                vec![],
            )
            .await?
            .container_id;
        let paused = pause_init(&id).await?;
        start(&mut client, &id).await?;
        let first = {
            let mut early = std::pin::pin!(exec(&mut client, &id));
            if let Ok(result) =
                tokio::time::timeout(Duration::from_millis(40), early.as_mut()).await
            {
                return Err(format!(
                    "ExecSync completed before the AppArmor transition: {result:?}"
                )
                .into());
            }
            pidfd_send_signal(&paused, Signal::CONT)?;
            early.await?
        };
        wait_log(
            "recovery",
            &format!("apparmor-probe: {AUDIT} (enforce) allowed"),
        )
        .await?;
        let label = format!("apparmor-probe: {AUDIT} (enforce) allowed");
        assert_eq!(first.exit_code, 0);
        assert!(String::from_utf8(first.stdout)?.contains(&label));
        verify_wrong_profile(&mut client, &id).await?;
        println!("cri-apparmor: profile requests and kernel enforcement ok");

        let parent = getppid().ok_or("test has no nokd parent")?;
        kill_process(parent, Signal::KILL)?;
        while getppid() == Some(parent) {
            tokio::time::sleep(POLL).await;
        }
        let mut client = connect().await?;
        let recovered = exec(&mut client, &id).await?;
        assert_eq!(recovered.exit_code, 0);
        assert!(String::from_utf8(recovered.stdout)?.contains(&label));

        tools::remove(AUDIT)?;
        let result = exec(&mut client, &id).await;
        assert!(result.is_err_and(|error| {
            error.code() == tonic::Code::FailedPrecondition
                && error.message().contains("not loaded in enforce mode")
        }));
        let result = pod
            .create(
                &mut client,
                "lost",
                LinuxContainerSecurityContext::default(),
                "apparmor-probe",
                vec![],
            )
            .await;
        assert!(result.is_err_and(|error| error.message().contains("not loaded in enforce mode")));
        stop(&mut client, &id).await?;
        remove(&mut client, &id).await?;
        let _: RemovePodSandboxResponse = rpc(
            &mut client,
            "/runtime.v1.RuntimeService/RemovePodSandbox",
            RemovePodSandboxRequest {
                pod_sandbox_id: pod.id,
            },
        )
        .await?;
        println!("cri-apparmor: recovery, exec and policy loss ok");
        Ok(())
    }
}
