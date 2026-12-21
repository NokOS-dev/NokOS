//! The CRI statistics check of `cargo xtask test vm` (WBS 3.12).
//! Runs inside the guest against the real nokd and its container cgroups.

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("cri-stats-check runs only on Linux");
}

#[cfg(target_os = "linux")]
fn main() {
    linux::main();
}

#[cfg(target_os = "linux")]
mod linux {
    use std::path::Path;
    use std::time::Duration;

    use nok_cri::v1::*;
    use nok_runtime::cgroup::read_stats;
    use prost::Message;
    use tonic::client::Grpc;
    use tonic::codegen::http::uri::PathAndQuery;
    use tonic::transport::{Channel, Endpoint};
    use tonic::{Request, Status};
    use tonic_prost::ProstCodec;

    const MEMORY_LIMIT: u64 = 64 * 1024 * 1024;
    const POLL: Duration = Duration::from_millis(100);
    type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

    #[tokio::main(flavor = "current_thread")]
    pub async fn main() {
        match tokio::time::timeout(Duration::from_secs(90), run()).await {
            Ok(Ok(())) => println!("cri-stats: all passed"),
            Ok(Err(error)) => {
                eprintln!("cri-stats: FAILED: {error}");
                std::process::exit(1);
            }
            Err(_) => {
                eprintln!("cri-stats: FAILED: timed out");
                std::process::exit(1);
            }
        }
    }

    /// The CRI proto generates server stubs only. Use its message types and
    /// name each unary method explicitly, with tonic handling the gRPC wire.
    async fn rpc<Req, Resp>(
        client: &mut Grpc<Channel>,
        path: &'static str,
        request: Req,
    ) -> std::result::Result<Resp, Status>
    where
        Req: Message + 'static,
        Resp: Message + Default + 'static,
    {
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

    async fn run() -> Result<()> {
        let endpoint = Endpoint::from_shared(format!("unix://{}", nok_cri::SOCKET))?
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_secs(30));
        let channel = loop {
            if let Ok(channel) = endpoint.connect().await {
                break channel;
            }
            tokio::time::sleep(POLL).await;
        };
        let mut client = Grpc::new(channel);

        // nokd starts CRI and DHCP independently. It writes resolv.conf
        // after configuring the interface, before the registry is needed.
        while !Path::new("/run/nok/resolv.conf").is_file() {
            tokio::time::sleep(POLL).await;
        }
        let image = ImageSpec {
            image: "test.local/nokos/check:1".into(),
            ..Default::default()
        };
        let _: PullImageResponse = rpc(
            &mut client,
            "/runtime.v1.ImageService/PullImage",
            PullImageRequest {
                image: Some(image.clone()),
                ..Default::default()
            },
        )
        .await?;

        let sandbox = PodSandboxConfig {
            metadata: Some(PodSandboxMetadata {
                name: "cri-stats".into(),
                namespace: "default".into(),
                uid: "cri-stats".into(),
                attempt: 0,
            }),
            log_directory: "/var/log/pods/default_cri-stats_cri-stats".into(),
            linux: Some(LinuxPodSandboxConfig {
                cgroup_parent: "/nok".into(),
                security_context: Some(LinuxSandboxSecurityContext {
                    namespace_options: Some(NamespaceOption {
                        network: NamespaceMode::Node as i32,
                        pid: NamespaceMode::Container as i32,
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let pod: RunPodSandboxResponse = rpc(
            &mut client,
            "/runtime.v1.RuntimeService/RunPodSandbox",
            RunPodSandboxRequest {
                config: Some(sandbox.clone()),
                ..Default::default()
            },
        )
        .await?;
        let checked = check_container(&mut client, &pod.pod_sandbox_id, sandbox, image).await;
        let removed: std::result::Result<RemovePodSandboxResponse, _> = rpc(
            &mut client,
            "/runtime.v1.RuntimeService/RemovePodSandbox",
            RemovePodSandboxRequest {
                pod_sandbox_id: pod.pod_sandbox_id,
            },
        )
        .await;
        checked?;
        removed?;
        Ok(())
    }

    async fn check_container(
        client: &mut Grpc<Channel>,
        pod: &str,
        sandbox: PodSandboxConfig,
        image: ImageSpec,
    ) -> Result<()> {
        let container = ContainerConfig {
            metadata: Some(ContainerMetadata {
                name: "sleeper".into(),
                attempt: 0,
            }),
            image: Some(image),
            command: vec!["/bin/check".into(), "payload".into(), "sleep".into()],
            labels: [("test".into(), "cri-stats".into())].into(),
            log_path: "sleeper.log".into(),
            linux: Some(LinuxContainerConfig {
                resources: Some(LinuxContainerResources {
                    memory_limit_in_bytes: MEMORY_LIMIT as i64,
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
                config: Some(container),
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

        // Wait for the process to be charged CPU and memory. Compare the
        // cumulative CPU in each RPC to kernel samples bracketing the call.
        let cgroup = Path::new("/sys/fs/cgroup/nok").join(&id);
        let before = loop {
            let sample = read_stats(&cgroup)?;
            if sample.memory.limit != Some(MEMORY_LIMIT) {
                return Err(format!("memory limit differs: {:?}", sample.memory.limit).into());
            }
            if sample.cpu.usage_usec > 0 && sample.memory.current > 0 {
                break sample.cpu.usage_usec;
            }
            tokio::time::sleep(POLL).await;
        };
        let response: ContainerStatsResponse = rpc(
            client,
            "/runtime.v1.RuntimeService/ContainerStats",
            ContainerStatsRequest {
                container_id: id.clone(),
            },
        )
        .await?;
        let stats = response.stats.ok_or("ContainerStats has no stats")?;
        check_sample(&stats, &id, &cgroup, before)?;
        let missing = rpc::<_, ContainerStatsResponse>(
            client,
            "/runtime.v1.RuntimeService/ContainerStats",
            ContainerStatsRequest {
                container_id: format!("{id}0"),
            },
        )
        .await;
        if !matches!(&missing, Err(e) if e.code() == tonic::Code::NotFound) {
            return Err(format!("missing container: {missing:?}").into());
        }
        println!("cri-stats: ContainerStats ok");

        let filter = ContainerStatsFilter {
            id: id.clone(),
            pod_sandbox_id: pod.into(),
            label_selector: [("test".into(), "cri-stats".into())].into(),
        };
        for filter in [None, Some(filter.clone())] {
            let before = read_stats(&cgroup)?.cpu.usage_usec;
            let response: ListContainerStatsResponse = rpc(
                client,
                "/runtime.v1.RuntimeService/ListContainerStats",
                ListContainerStatsRequest { filter },
            )
            .await?;
            let [stats] = response.stats.as_slice() else {
                return Err(format!("expected one container: {response:?}").into());
            };
            check_sample(stats, &id, &cgroup, before)?;
        }
        for unmatched in [
            ContainerStatsFilter {
                id: format!("{id}0"),
                ..filter.clone()
            },
            ContainerStatsFilter {
                pod_sandbox_id: format!("{pod}0"),
                ..filter.clone()
            },
            ContainerStatsFilter {
                label_selector: [("test".into(), "other".into())].into(),
                ..filter
            },
        ] {
            let response: ListContainerStatsResponse = rpc(
                client,
                "/runtime.v1.RuntimeService/ListContainerStats",
                ListContainerStatsRequest {
                    filter: Some(unmatched.clone()),
                },
            )
            .await?;
            if !response.stats.is_empty() {
                return Err(format!("nonmatching filter {unmatched:?}: {response:?}").into());
            }
        }

        let _: StopContainerResponse = rpc(
            client,
            "/runtime.v1.RuntimeService/StopContainer",
            StopContainerRequest {
                container_id: id,
                timeout: 0,
            },
        )
        .await?;
        let stopped: ListContainerStatsResponse = rpc(
            client,
            "/runtime.v1.RuntimeService/ListContainerStats",
            ListContainerStatsRequest::default(),
        )
        .await?;
        if !stopped.stats.is_empty() {
            return Err(format!("stopped container is still listed: {stopped:?}").into());
        }
        println!("cri-stats: ListContainerStats ok");
        Ok(())
    }

    fn check_sample(stats: &ContainerStats, id: &str, cgroup: &Path, before: u64) -> Result<()> {
        let after = read_stats(cgroup)?.cpu.usage_usec;
        let attributes = stats.attributes.as_ref().ok_or("no attributes")?;
        let cpu = stats.cpu.as_ref().ok_or("no CPU stats")?;
        let memory = stats.memory.as_ref().ok_or("no memory stats")?;
        let usage = cpu
            .usage_core_nano_seconds
            .as_ref()
            .ok_or("no CPU usage")?
            .value;
        let bytes = memory.usage_bytes.as_ref().ok_or("no memory usage")?.value;
        let working = memory
            .working_set_bytes
            .as_ref()
            .ok_or("no working set")?
            .value;
        let available = memory
            .available_bytes
            .as_ref()
            .ok_or("no available memory")?
            .value;
        if attributes.id != id
            || attributes.metadata.as_ref().map(|m| m.name.as_str()) != Some("sleeper")
            || attributes.labels.get("test").map(String::as_str) != Some("cri-stats")
            || cpu.timestamp <= 0
            || memory.timestamp != cpu.timestamp
            || !(before * 1_000..=after * 1_000).contains(&usage)
            || bytes == 0
            || working > bytes
            || available != MEMORY_LIMIT.saturating_sub(working)
        {
            return Err(
                format!("unexpected stats (kernel CPU {before}..={after} us): {stats:?}").into(),
            );
        }
        Ok(())
    }
}
