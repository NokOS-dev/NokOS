//! The CRI statistics, resources and log check of `cargo xtask test vm` (WBS 3.12).
//! Runs inside the guest against the real nokd.

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("cri-stats-check runs only on Linux");
}

#[cfg(target_os = "linux")]
fn main() {
    linux::main();
}

#[cfg(target_os = "linux")]
#[path = "cri-stats-check/block_io.rs"]
mod block_io;

#[cfg(target_os = "linux")]
#[path = "cri-stats-check/execsync_reap.rs"]
mod execsync_reap;

#[cfg(target_os = "linux")]
#[path = "cri-stats-check/groups.rs"]
mod groups;

#[cfg(target_os = "linux")]
#[path = "cri-stats-check/metrics.rs"]
mod metrics;

#[cfg(target_os = "linux")]
#[path = "cri-stats-check/metrics_rpc.rs"]
mod metrics_rpc;

#[cfg(target_os = "linux")]
#[path = "cri-stats-check/reopen.rs"]
mod reopen;

#[cfg(target_os = "linux")]
#[path = "cri-stats-check/rro.rs"]
mod rro;

#[cfg(target_os = "linux")]
#[path = "cri-stats-check/stop_start.rs"]
mod stop_start;

#[cfg(target_os = "linux")]
mod linux {
    use std::path::Path;
    use std::time::Duration;

    use nok_cri::v1::*;
    use nok_runtime::cgroup::{Stats, read_stats};
    use prost::Message;
    use tonic::client::Grpc;
    use tonic::codegen::http::uri::PathAndQuery;
    use tonic::transport::{Channel, Endpoint};
    use tonic::{Request, Status};
    use tonic_prost::ProstCodec;

    const POD_PARENT: &str = "/cri-stats-pod";
    const MEMORY_LIMIT: u64 = 64 * 1024 * 1024;
    // Allow small transient changes in memory charges and accounting between
    // the two kernel samples, even when the sleeper is otherwise idle.
    const MEMORY_TOLERANCE: u64 = 256 * 1024;
    pub(super) const POLL: Duration = Duration::from_millis(100);
    pub(super) type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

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
    pub(super) async fn rpc<Req, Resp>(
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

    pub(super) async fn connect() -> Result<Grpc<Channel>> {
        let endpoint = Endpoint::from_shared(format!("unix://{}", nok_cri::SOCKET))?
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_secs(30));
        let channel = loop {
            if let Ok(channel) = endpoint.connect().await {
                break channel;
            }
            tokio::time::sleep(POLL).await;
        };
        Ok(Grpc::new(channel))
    }

    async fn run() -> Result<()> {
        let mut client = connect().await?;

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
            labels: [("pod-test".into(), "stats".into())].into(),
            annotations: [("note".into(), "pod stats".into())].into(),
            linux: Some(LinuxPodSandboxConfig {
                cgroup_parent: POD_PARENT.into(),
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
        let checked: Result<()> = async {
            check_container(
                &mut client,
                &pod.pod_sandbox_id,
                sandbox.clone(),
                image.clone(),
            )
            .await?;
            super::stop_start::check(&mut client, &pod.pod_sandbox_id, &sandbox, image.clone())
                .await?;
            super::execsync_reap::check(&mut client, &sandbox, &image).await?;
            let groups =
                super::groups::start(&mut client, &pod.pod_sandbox_id, &sandbox, &image).await?;
            let mounts =
                super::rro::start(&mut client, &pod.pod_sandbox_id, &sandbox, &image).await?;
            let recovered: Result<()> = async {
                let before =
                    super::metrics_rpc::sample_recovery(&mut client, &pod.pod_sandbox_id).await?;
                super::reopen::check(&mut client, &pod.pod_sandbox_id, &sandbox, image).await?;
                mounts.check_recovered(&mut client).await?;
                println!("cri-stats: recursive read-only mounts after nokd restart ok");
                super::groups::check_recovered(&mut client, &groups).await?;
                let after =
                    super::metrics_rpc::sample_recovery(&mut client, &pod.pod_sandbox_id).await?;
                if before != after {
                    return Err(
                        "metrics catalog or container start values changed after restart".into(),
                    );
                }
                println!("cri-stats: metrics RPC preserves attribution after nokd restart");
                Ok(())
            }
            .await;
            let cleaned = mounts.remove(&mut client).await;
            recovered?;
            cleaned?;
            println!("cri-stats: recursive read-only mounts ok");
            Ok(())
        }
        .await;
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

    async fn start_container(
        client: &mut Grpc<Channel>,
        pod: &str,
        sandbox: &PodSandboxConfig,
        image: ImageSpec,
    ) -> Result<String> {
        let container = ContainerConfig {
            metadata: Some(ContainerMetadata {
                name: "sleeper".into(),
                attempt: 0,
            }),
            image: Some(image),
            command: vec!["/bin/check".into(), "payload".into(), "metrics-idle".into()],
            labels: [("test".into(), "cri-stats".into())].into(),
            log_path: "sleeper.log".into(),
            linux: Some(LinuxContainerConfig {
                resources: Some(LinuxContainerResources {
                    memory_limit_in_bytes: MEMORY_LIMIT as i64,
                    memory_swap_limit_in_bytes: MEMORY_LIMIT as i64,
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
                sandbox_config: Some(sandbox.clone()),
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

        Ok(id)
    }

    async fn update(
        client: &mut Grpc<Channel>,
        id: &str,
        linux: LinuxContainerResources,
    ) -> std::result::Result<UpdateContainerResourcesResponse, Status> {
        rpc(
            client,
            "/runtime.v1.RuntimeService/UpdateContainerResources",
            UpdateContainerResourcesRequest {
                container_id: id.into(),
                linux: Some(linux),
                ..Default::default()
            },
        )
        .await
    }

    fn expect_limits(cgroup: &Path, expected: &[(&str, &str)]) -> Result<()> {
        for (name, value) in expected {
            let actual = std::fs::read_to_string(cgroup.join(name))?;
            if actual.trim() != *value {
                return Err(format!("{name}: expected {value}, got {actual:?}").into());
            }
            println!("cri-stats: {name} = {value}");
        }
        Ok(())
    }

    async fn check_update(client: &mut Grpc<Channel>, id: &str, cgroup: &Path) -> Result<()> {
        expect_limits(
            cgroup,
            &[
                ("cpu.max", "max 100000"),
                ("cpu.weight", "100"),
                ("memory.max", "67108864"),
            ],
        )?;
        // Pick an allowed CPU and memory node rather than assuming the VM topology.
        let first = |name: &str| -> Result<String> {
            let text = std::fs::read_to_string(cgroup.join(name))?;
            Ok(text
                .trim()
                .split([',', '-'])
                .next()
                .ok_or("empty cpuset")?
                .to_owned())
        };
        let cpu = first("cpuset.cpus.effective")?;
        let mem = first("cpuset.mems.effective")?;
        update(
            client,
            &id[..8],
            LinuxContainerResources {
                cpu_quota: 50000,
                cpu_period: 200000,
                cpu_shares: 2048,
                memory_limit_in_bytes: 128 * 1024 * 1024,
                memory_swap_limit_in_bytes: 128 * 1024 * 1024,
                cpuset_cpus: cpu.clone(),
                cpuset_mems: mem.clone(),
                ..Default::default()
            },
        )
        .await?;
        expect_limits(
            cgroup,
            &[
                ("cpu.max", "50000 200000"),
                ("cpu.weight", "174"),
                ("memory.max", "134217728"),
                ("cpuset.cpus", &cpu),
                ("cpuset.mems", &mem),
            ],
        )?;
        update(
            client,
            id,
            LinuxContainerResources {
                cpu_period: 100000,
                ..Default::default()
            },
        )
        .await?;
        expect_limits(
            cgroup,
            &[("cpu.max", "50000 100000"), ("memory.max", "134217728")],
        )?;
        // The kernel rejects the last write; the earlier cpu.weight write
        // must have been rolled back.
        let bad = update(
            client,
            id,
            LinuxContainerResources {
                cpu_shares: 1024,
                unified: [("pids.max".into(), "invalid".into())].into(),
                ..Default::default()
            },
        )
        .await;
        if !matches!(&bad, Err(e) if e.code() == tonic::Code::InvalidArgument) {
            return Err(format!("expected invalid update: {bad:?}").into());
        }
        expect_limits(
            cgroup,
            &[
                ("cpu.weight", "174"),
                ("cpu.max", "50000 100000"),
                ("memory.max", "134217728"),
            ],
        )?;
        let unsupported = update(
            client,
            id,
            LinuxContainerResources {
                cpu_shares: 1024,
                oom_score_adj: 100,
                ..Default::default()
            },
        )
        .await;
        if !matches!(&unsupported, Err(e) if e.code() == tonic::Code::Unimplemented) {
            return Err(format!("expected unsupported update: {unsupported:?}").into());
        }
        update(
            client,
            id,
            LinuxContainerResources {
                cpu_quota: -1,
                memory_limit_in_bytes: -1,
                ..Default::default()
            },
        )
        .await?;
        update(client, id, LinuxContainerResources::default()).await?;
        expect_limits(
            cgroup,
            &[
                ("cpu.max", "max 100000"),
                ("cpu.weight", "174"),
                ("memory.max", "max"),
                ("cpuset.cpus", &cpu),
                ("cpuset.mems", &mem),
            ],
        )?;
        println!("cri-stats: UpdateContainerResources ok");
        Ok(())
    }

    async fn check_container(
        client: &mut Grpc<Channel>,
        pod: &str,
        sandbox: PodSandboxConfig,
        image: ImageSpec,
    ) -> Result<()> {
        let id = start_container(client, pod, &sandbox, image.clone()).await?;

        // Wait for the process to be charged CPU and memory. Compare the
        // CPU and memory in each RPC to kernel samples bracketing the call.
        let pod_cgroup = Path::new("/sys/fs/cgroup").join(POD_PARENT.trim_start_matches('/'));
        let cgroup = pod_cgroup.join(&id);
        let before = loop {
            let sample = read_stats(&cgroup)?;
            if sample.memory.limit != Some(MEMORY_LIMIT) {
                return Err(format!("memory limit differs: {:?}", sample.memory.limit).into());
            }
            if sample.cpu.usage_usec > 0 && sample.memory.current > 0 {
                break sample;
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
        super::metrics::check(&cgroup, before, &stats, &sandbox)?;
        super::metrics::check_processes(&cgroup, &stats, &sandbox).await?;
        super::metrics::check_filesystem(client, &stats, &sandbox).await?;
        let identity = super::metrics::labels(&stats, &sandbox)?;
        super::block_io::check(client, identity, &cgroup).await?;
        super::metrics::check_network()?;
        super::metrics_rpc::check(client, pod, identity).await?;

        let filter = ContainerStatsFilter {
            id: id.clone(),
            pod_sandbox_id: pod.into(),
            label_selector: [("test".into(), "cri-stats".into())].into(),
        };
        for filter in [None, Some(filter.clone())] {
            let before = read_stats(&cgroup)?;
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

        check_pod(client, pod, &sandbox, &id, &pod_cgroup, &cgroup).await?;
        check_list_pods(client, pod, &sandbox, &id, image).await?;
        check_update(client, &id, &cgroup).await?;

        let _: StopContainerResponse = rpc(
            client,
            "/runtime.v1.RuntimeService/StopContainer",
            StopContainerRequest {
                container_id: id.clone(),
                timeout: 0,
            },
        )
        .await?;
        super::metrics_rpc::check_stopped(client, &id).await?;
        let stopped_update = update(client, &id, LinuxContainerResources::default()).await;
        if !matches!(&stopped_update, Err(e) if e.code() == tonic::Code::FailedPrecondition) {
            return Err(format!("expected stopped update failure: {stopped_update:?}").into());
        }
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
        let stopped: PodSandboxStatsResponse = rpc(
            client,
            "/runtime.v1.RuntimeService/PodSandboxStats",
            PodSandboxStatsRequest {
                pod_sandbox_id: pod.into(),
            },
        )
        .await?;
        if !stopped
            .stats
            .and_then(|s| s.linux)
            .ok_or("no stopped Pod stats")?
            .containers
            .is_empty()
        {
            return Err("stopped container remains in Pod stats".into());
        }
        for (id, code) in [
            (format!("{pod}0"), tonic::Code::NotFound),
            (String::new(), tonic::Code::InvalidArgument),
        ] {
            let response = rpc::<_, PodSandboxStatsResponse>(
                client,
                "/runtime.v1.RuntimeService/PodSandboxStats",
                PodSandboxStatsRequest { pod_sandbox_id: id },
            )
            .await;
            if !matches!(&response, Err(e) if e.code() == code) {
                return Err(format!("unexpected Pod stats error: {response:?}").into());
            }
        }
        println!("cri-stats: PodSandboxStats ok");
        Ok(())
    }

    async fn check_pod(
        client: &mut Grpc<Channel>,
        pod: &str,
        sandbox: &PodSandboxConfig,
        id: &str,
        pod_cgroup: &Path,
        container_cgroup: &Path,
    ) -> Result<()> {
        let child_before = read_stats(container_cgroup)?;
        let before = read_stats(pod_cgroup)?;
        let response: PodSandboxStatsResponse = rpc(
            client,
            "/runtime.v1.RuntimeService/PodSandboxStats",
            PodSandboxStatsRequest {
                pod_sandbox_id: pod[..8].into(),
            },
        )
        .await?;
        let stats = response.stats.ok_or("no Pod stats")?;
        check_pod_sample(
            &stats,
            pod,
            sandbox,
            id,
            pod_cgroup,
            container_cgroup,
            (&before, &child_before),
        )
    }

    fn check_pod_sample(
        stats: &PodSandboxStats,
        pod: &str,
        sandbox: &PodSandboxConfig,
        id: &str,
        pod_cgroup: &Path,
        container_cgroup: &Path,
        (before, child_before): (&Stats, &Stats),
    ) -> Result<()> {
        let after = read_stats(pod_cgroup)?;
        let attributes = stats.attributes.as_ref().ok_or("no Pod attributes")?;
        let linux = stats.linux.as_ref().ok_or("no Linux Pod stats")?;
        let cpu = linux.cpu.as_ref().ok_or("no Pod CPU")?;
        let memory = linux.memory.as_ref().ok_or("no Pod memory")?;
        let process = linux.process.as_ref().ok_or("no Pod process stats")?;
        let usage = cpu
            .usage_core_nano_seconds
            .as_ref()
            .ok_or("no Pod CPU usage")?
            .value;
        let bytes = memory
            .usage_bytes
            .as_ref()
            .ok_or("no Pod memory usage")?
            .value;
        let working = memory
            .working_set_bytes
            .as_ref()
            .ok_or("no Pod working set")?
            .value;
        if attributes.id != pod
            || attributes.metadata != sandbox.metadata
            || attributes.labels != sandbox.labels
            || attributes.annotations != sandbox.annotations
            || cpu.timestamp <= 0
            || memory.timestamp != cpu.timestamp
            || process.timestamp != cpu.timestamp
            || !(before.cpu.usage_usec * 1_000..=after.cpu.usage_usec * 1_000).contains(&usage)
            || bytes == 0
            || !memory_in_range(bytes, before.memory.current, after.memory.current)
            || working > bytes
            || !memory_in_range(
                working,
                before.memory.working_set(),
                after.memory.working_set(),
            )
            || memory.available_bytes.as_ref().map(|v| v.value)
                != before
                    .memory
                    .limit
                    .map(|limit| limit.saturating_sub(working))
            || process.process_count.as_ref().map(|v| v.value) != Some(before.pids.current)
            || before.pids.current == 0
            || before.pids.current != after.pids.current
            || cpu.usage_nano_cores.is_some()
            || memory.rss_bytes.is_some()
            || memory.page_faults.is_some()
            || memory.major_page_faults.is_some()
            || linux.network.is_some()
            || linux.io.is_some()
            || stats.windows.is_some()
            || !pressure_in_range(cpu.psi.as_ref(), before.cpu_pressure, after.cpu_pressure)
            || !pressure_in_range(
                memory.psi.as_ref(),
                before.memory_pressure,
                after.memory_pressure,
            )
        {
            return Err(format!(
                "unexpected Pod stats: {stats:?}, cgroup before {before:?}, after {after:?}"
            )
            .into());
        }
        let [child] = linux.containers.as_slice() else {
            return Err(format!("expected one running Pod container: {linux:?}").into());
        };
        check_sample(child, id, container_cgroup, *child_before)?;
        Ok(())
    }

    async fn list_pods(
        client: &mut Grpc<Channel>,
        filter: Option<PodSandboxStatsFilter>,
    ) -> Result<Vec<PodSandboxStats>> {
        let response: ListPodSandboxStatsResponse = rpc(
            client,
            "/runtime.v1.RuntimeService/ListPodSandboxStats",
            ListPodSandboxStatsRequest { filter },
        )
        .await?;
        Ok(response.stats)
    }

    async fn check_list_pods(
        client: &mut Grpc<Channel>,
        pod: &str,
        sandbox: &PodSandboxConfig,
        id: &str,
        image: ImageSpec,
    ) -> Result<()> {
        let mut other = sandbox.clone();
        let metadata = other.metadata.as_mut().ok_or("no sandbox metadata")?;
        metadata.name = "cri-stats-other".into();
        metadata.uid = "cri-stats-other".into();
        other.log_directory = "/var/log/pods/default_cri-stats-other_cri-stats-other".into();
        other.labels.insert("tier".into(), "other".into());
        let other_parent = "/cri-stats-other";
        other.linux.as_mut().ok_or("no Linux config")?.cgroup_parent = other_parent.into();
        let response: RunPodSandboxResponse = rpc(
            client,
            "/runtime.v1.RuntimeService/RunPodSandbox",
            RunPodSandboxRequest {
                config: Some(other.clone()),
                ..Default::default()
            },
        )
        .await?;
        let other_pod = response.pod_sandbox_id;
        let other_id = start_container(client, &other_pod, &other, image).await?;
        let root = Path::new("/sys/fs/cgroup");
        let first_parent = root.join(POD_PARENT.trim_start_matches('/'));
        let second_parent = root.join(other_parent.trim_start_matches('/'));
        let first_child = first_parent.join(id);
        let second_child = second_parent.join(&other_id);
        loop {
            let sample = read_stats(&second_child)?;
            if sample.cpu.usage_usec > 0 && sample.memory.current > 0 {
                break;
            }
            tokio::time::sleep(POLL).await;
        }
        let filter = |id: &str, labels: &[(&str, &str)]| {
            Some(PodSandboxStatsFilter {
                id: id.into(),
                label_selector: labels
                    .iter()
                    .map(|&(key, value)| (key.into(), value.into()))
                    .collect(),
            })
        };
        let cases = [
            (None, vec![pod, other_pod.as_str()]),
            (filter("", &[]), vec![pod, other_pod.as_str()]),
            (filter(pod, &[]), vec![pod]),
            (filter(&pod[..16], &[]), vec![pod]),
            (
                filter("", &[("pod-test", "stats")]),
                vec![pod, other_pod.as_str()],
            ),
            (
                filter("", &[("pod-test", "stats"), ("tier", "other")]),
                vec![other_pod.as_str()],
            ),
            (
                filter(&other_pod, &[("pod-test", "stats"), ("tier", "other")]),
                vec![other_pod.as_str()],
            ),
            (filter(pod, &[("tier", "other")]), vec![]),
            (
                filter("", &[("pod-test", "wrong"), ("tier", "other")]),
                vec![],
            ),
            (filter(&format!("{pod}0"), &[]), vec![]),
        ];
        for (filter, mut expected) in cases {
            let first_before = (read_stats(&first_parent)?, read_stats(&first_child)?);
            let second_before = (read_stats(&second_parent)?, read_stats(&second_child)?);
            let stats = list_pods(client, filter.clone()).await?;
            let ids = stats
                .iter()
                .map(|s| {
                    s.attributes
                        .as_ref()
                        .map(|a| a.id.as_str())
                        .ok_or("no Pod attributes")
                })
                .collect::<std::result::Result<Vec<_>, _>>()?;
            expected.sort_unstable();
            if ids != expected {
                return Err(
                    format!("Pod filter {filter:?}: expected {expected:?}, got {ids:?}").into(),
                );
            }
            for (stats, selected) in stats.iter().zip(ids) {
                if selected == pod {
                    check_pod_sample(
                        stats,
                        pod,
                        sandbox,
                        id,
                        &first_parent,
                        &first_child,
                        (&first_before.0, &first_before.1),
                    )?;
                } else {
                    check_pod_sample(
                        stats,
                        &other_pod,
                        &other,
                        &other_id,
                        &second_parent,
                        &second_child,
                        (&second_before.0, &second_before.1),
                    )?;
                }
            }
        }
        let _: StopPodSandboxResponse = rpc(
            client,
            "/runtime.v1.RuntimeService/StopPodSandbox",
            StopPodSandboxRequest {
                pod_sandbox_id: other_pod.clone(),
            },
        )
        .await?;
        let stats = list_pods(client, filter(&other_pod, &[])).await?;
        let [stopped] = stats.as_slice() else {
            return Err(format!("expected one stopped sandbox: {stats:?}").into());
        };
        let linux = stopped.linux.as_ref().ok_or("no stopped Pod stats")?;
        if stopped.attributes.as_ref().map(|a| a.id.as_str()) != Some(other_pod.as_str())
            || !linux.containers.is_empty()
            || linux
                .process
                .as_ref()
                .and_then(|p| p.process_count.as_ref())
                .map(|v| v.value)
                != Some(0)
        {
            return Err(format!("unexpected stopped Pod stats: {stopped:?}").into());
        }
        let _: RemovePodSandboxResponse = rpc(
            client,
            "/runtime.v1.RuntimeService/RemovePodSandbox",
            RemovePodSandboxRequest {
                pod_sandbox_id: other_pod.clone(),
            },
        )
        .await?;
        if !list_pods(client, filter(&other_pod, &[])).await?.is_empty() {
            return Err("removed sandbox remains in Pod stats".into());
        }
        println!("cri-stats: ListPodSandboxStats ok");
        Ok(())
    }

    fn pressure_in_range(
        psi: Option<&PsiStats>,
        before: Option<nok_runtime::cgroup::Pressure>,
        after: Option<nok_runtime::cgroup::Pressure>,
    ) -> bool {
        let in_range = |value: &PsiData,
                        before: nok_runtime::cgroup::PressureLine,
                        after: nok_runtime::cgroup::PressureLine| {
            (before.total_usec * 1_000..=after.total_usec * 1_000).contains(&value.total)
        };
        match (psi, before, after) {
            (None, None, None) => true,
            (Some(psi), Some(before), Some(after)) => {
                psi.some
                    .as_ref()
                    .is_some_and(|some| in_range(some, before.some, after.some))
                    && match (psi.full.as_ref(), before.full, after.full) {
                        (None, None, None) => true,
                        (Some(full), Some(before), Some(after)) => in_range(full, before, after),
                        _ => false,
                    }
            }
            _ => false,
        }
    }

    /// Memory can increase or decrease during the RPC, and the two reads
    /// may miss short-lived changes. Compare against both samples with a
    /// bounded allowance rather than requiring monotonically increasing usage.
    fn memory_in_range(value: u64, before: u64, after: u64) -> bool {
        let min = before.min(after).saturating_sub(MEMORY_TOLERANCE);
        let max = before.max(after).saturating_add(MEMORY_TOLERANCE);
        (min..=max).contains(&value)
    }

    fn check_sample(stats: &ContainerStats, id: &str, cgroup: &Path, before: Stats) -> Result<()> {
        let after = read_stats(cgroup)?;
        let cpu_before = before.cpu.usage_usec;
        let cpu_after = after.cpu.usage_usec;
        let working_before = before.memory.working_set();
        let working_after = after.memory.working_set();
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
            || !(cpu_before * 1_000..=cpu_after * 1_000).contains(&usage)
            || before.memory.limit != Some(MEMORY_LIMIT)
            || after.memory.limit != Some(MEMORY_LIMIT)
            || bytes == 0
            || !memory_in_range(bytes, before.memory.current, after.memory.current)
            || working > bytes
            || !memory_in_range(working, working_before, working_after)
            || available != MEMORY_LIMIT.saturating_sub(working)
        {
            return Err(format!(
                "unexpected stats (kernel CPU {cpu_before}..={cpu_after} us, \
                 memory usage {} -> {}, working set {working_before} -> {working_after} bytes, \
                 tolerance {MEMORY_TOLERANCE} bytes): {stats:?}",
                before.memory.current, after.memory.current,
            )
            .into());
        }
        Ok(())
    }
}
