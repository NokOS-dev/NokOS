//! The runtime service: version, status, runtime configuration, pod
//! sandboxes and containers.
//!
//! Every other RPC answers `Unimplemented` until its WBS item adds it.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tonic::{Request, Response, Status};

use crate::containers::Containers;

#[path = "runtime_metrics.rs"]
mod metrics_service;
#[path = "runtime_nri.rs"]
mod nri_lifecycle;
use crate::sandbox::{Pods, record::Record};
use crate::stats::{cpu_usage, memory_usage};
use crate::streaming::tokens::{
    AttachRequest as AttachStream, ExecRequest as ExecStream, Request as StreamRequest,
};
use crate::streaming::{Streaming, exec};
use crate::v1::runtime_service_server::RuntimeService;
use crate::v1::{
    AttachRequest, AttachResponse, ExecRequest, ExecResponse, ExecSyncRequest, ExecSyncResponse,
    PortForwardRequest, PortForwardResponse,
};
use crate::v1::{
    CgroupDriver, ContainerStatsFilter, ContainerStatsRequest, ContainerStatsResponse,
    ContainerStatusRequest, ContainerStatusResponse, CreateContainerRequest,
    CreateContainerResponse, LinuxPodSandboxStats, LinuxRuntimeConfiguration,
    ListContainerStatsRequest, ListContainerStatsResponse, ListContainersRequest,
    ListContainersResponse, ListMetricDescriptorsRequest, ListMetricDescriptorsResponse,
    ListPodSandboxMetricsRequest, ListPodSandboxMetricsResponse, ListPodSandboxRequest,
    ListPodSandboxResponse, ListPodSandboxStatsRequest, ListPodSandboxStatsResponse,
    PodSandboxAttributes, PodSandboxFilter, PodSandboxStats, PodSandboxStatsRequest,
    PodSandboxStatsResponse, PodSandboxStatusRequest, PodSandboxStatusResponse, ProcessUsage,
    RemoveContainerRequest, RemoveContainerResponse, RemovePodSandboxRequest,
    RemovePodSandboxResponse, ReopenContainerLogRequest, ReopenContainerLogResponse,
    RunPodSandboxRequest, RunPodSandboxResponse, RuntimeCondition, RuntimeConfigRequest,
    RuntimeConfigResponse, RuntimeFeatures, RuntimeHandler, RuntimeHandlerFeatures, RuntimeStatus,
    StartContainerRequest, StartContainerResponse, StatusRequest, StatusResponse,
    StopContainerRequest, StopContainerResponse, StopPodSandboxRequest, StopPodSandboxResponse,
    UInt64Value, UpdateContainerResourcesRequest, UpdateContainerResourcesResponse,
    UpdateRuntimeConfigRequest, UpdateRuntimeConfigResponse, VersionRequest, VersionResponse,
};

/// Version of the kubelet runtime API that kubelet itself sends; every CRI
/// runtime answers this.
const KUBE_API_VERSION: &str = "0.1.0";
/// Name in `crictl version` and the node's `containerRuntimeVersion`.
pub const RUNTIME_NAME: &str = "nok";
/// The only CRI API version.
const RUNTIME_API_VERSION: &str = "v1";

/// Condition types kubelet looks for.
const RUNTIME_READY: &str = "RuntimeReady";
const NETWORK_READY: &str = "NetworkReady";
/// The reason kubelet and containerd use while no CNI network is set up.
const NETWORK_NOT_READY: &str = "NetworkPluginNotReady";

/// The CRI runtime service of nokd.
#[derive(Debug)]
pub struct Runtime {
    pods: Arc<Pods>,
    containers: Arc<Containers>,
    streaming: Option<Arc<Streaming>>,
    nri: Option<Arc<nri_lifecycle::Lifecycle>>,
    metrics_slot: Arc<tokio::sync::Semaphore>,
    /// Whether `Status` was asked for: kubelet does so every few seconds, and
    /// the first time is logged (WBS 3.9).
    status_asked: AtomicBool,
}

impl Runtime {
    pub fn new(pods: Arc<Pods>, containers: Arc<Containers>) -> Self {
        Self {
            pods,
            containers,
            streaming: None,
            nri: None,
            metrics_slot: Arc::new(tokio::sync::Semaphore::new(1)),
            status_asked: AtomicBool::new(false),
        }
    }

    /// Serves `Exec`, `Attach` and `PortForward` through `streaming`
    /// (WBS 3.11); without it they answer `Unavailable`.
    pub fn with_streaming(mut self, streaming: Arc<Streaming>) -> Self {
        self.streaming = Some(streaming);
        self
    }

    fn streaming(&self) -> Result<&Streaming, Status> {
        self.streaming
            .as_deref()
            .ok_or_else(|| Status::unavailable("the streaming server is not running"))
    }

    /// The full ID of a sandbox; `None` if there is none.
    fn sandbox_id(&self, id: &str) -> Option<String> {
        self.pods.status(id).ok().map(|record| record.id)
    }

    async fn collect_pod_stats(&self, record: Record) -> Result<PodSandboxStats, Status> {
        let mut linux = LinuxPodSandboxStats::default();
        if let Some((stats, timestamp)) = self.pods.stats(&record).await? {
            linux.cpu = Some(cpu_usage(&stats, timestamp));
            linux.memory = Some(memory_usage(&stats, timestamp));
            linux.process = Some(ProcessUsage {
                timestamp,
                process_count: Some(UInt64Value {
                    value: stats.pids.current,
                }),
            });
        }
        linux.containers = self
            .containers
            .list_stats(Some(ContainerStatsFilter {
                pod_sandbox_id: record.id.clone(),
                ..Default::default()
            }))
            .await?;
        let metadata = record.metadata();
        Ok(PodSandboxStats {
            attributes: Some(PodSandboxAttributes {
                id: record.id,
                metadata: Some(metadata),
                labels: record.labels.into_iter().collect(),
                annotations: record.annotations.into_iter().collect(),
            }),
            linux: Some(linux),
            windows: None,
        })
    }
}

#[tonic::async_trait]
impl RuntimeService for Runtime {
    async fn version(
        &self,
        _request: Request<VersionRequest>,
    ) -> Result<Response<VersionResponse>, Status> {
        Ok(Response::new(version()))
    }

    async fn status(
        &self,
        _request: Request<StatusRequest>,
    ) -> Result<Response<StatusResponse>, Status> {
        if !self.status_asked.swap(true, Ordering::Relaxed) {
            tracing::info!("CRI: first runtime status request");
        }
        Ok(Response::new(status(
            self.pods.network_ready().await,
            self.containers.supports_recursive_read_only(),
        )))
    }

    async fn runtime_config(
        &self,
        _request: Request<RuntimeConfigRequest>,
    ) -> Result<Response<RuntimeConfigResponse>, Status> {
        Ok(Response::new(runtime_config()))
    }

    /// kubelet sends the node's Pod CIDR once it has one. The CNI plugin
    /// (flannel's host-local ranges) decides Pod addresses, so the CIDR is
    /// only logged, as containerd does.
    async fn update_runtime_config(
        &self,
        request: Request<UpdateRuntimeConfigRequest>,
    ) -> Result<Response<UpdateRuntimeConfigResponse>, Status> {
        if let Some(cidr) = pod_cidr(&request.into_inner()) {
            tracing::info!(pod_cidr = cidr, "CRI: Pod CIDR from kubelet");
        }
        Ok(Response::new(UpdateRuntimeConfigResponse {}))
    }

    async fn run_pod_sandbox(
        &self,
        request: Request<RunPodSandboxRequest>,
    ) -> Result<Response<RunPodSandboxResponse>, Status> {
        let request = request.into_inner();
        let config = request
            .config
            .ok_or_else(|| Status::invalid_argument("no sandbox config"))?;
        let pod_sandbox_id = match &self.nri {
            Some(nri) => nri.run(config, request.runtime_handler).await?,
            None => self.pods.run(&config, &request.runtime_handler).await?,
        };
        Ok(Response::new(RunPodSandboxResponse { pod_sandbox_id }))
    }

    /// Kills what still runs in the sandbox, then marks it not ready.
    async fn stop_pod_sandbox(
        &self,
        request: Request<StopPodSandboxRequest>,
    ) -> Result<Response<StopPodSandboxResponse>, Status> {
        let id = request.into_inner().pod_sandbox_id;
        if let Some(nri) = &self.nri {
            nri.stop_pod(id, false).await?;
        } else {
            if let Some(full) = self.sandbox_id(&id) {
                self.containers.stop_sandbox(&full).await?;
            }
            self.pods.stop(&id).await?;
        }
        Ok(Response::new(StopPodSandboxResponse {}))
    }

    /// Removes the sandbox's containers, then the sandbox.
    async fn remove_pod_sandbox(
        &self,
        request: Request<RemovePodSandboxRequest>,
    ) -> Result<Response<RemovePodSandboxResponse>, Status> {
        let id = request.into_inner().pod_sandbox_id;
        if let Some(nri) = &self.nri {
            nri.stop_pod(id, true).await?;
        } else {
            if let Some(full) = self.sandbox_id(&id) {
                self.containers.remove_sandbox(&full).await?;
            }
            self.pods.remove(&id).await?;
        }
        Ok(Response::new(RemovePodSandboxResponse {}))
    }

    async fn pod_sandbox_status(
        &self,
        request: Request<PodSandboxStatusRequest>,
    ) -> Result<Response<PodSandboxStatusResponse>, Status> {
        let request = request.into_inner();
        let record = self.pods.status(&request.pod_sandbox_id)?;
        let mut info = HashMap::new();
        if request.verbose
            && let Ok(json) = serde_json::to_string(&record)
        {
            info.insert("info".to_owned(), json);
        }
        Ok(Response::new(PodSandboxStatusResponse {
            status: Some(record.status()),
            info,
            containers_statuses: self.containers.statuses_of(&record.id),
            timestamp: 0,
        }))
    }

    async fn pod_sandbox_stats(
        &self,
        request: Request<PodSandboxStatsRequest>,
    ) -> Result<Response<PodSandboxStatsResponse>, Status> {
        let record = self.pods.status(&request.into_inner().pod_sandbox_id)?;
        let stats = self.collect_pod_stats(record).await?;
        Ok(Response::new(PodSandboxStatsResponse {
            stats: Some(stats),
        }))
    }

    async fn list_pod_sandbox_stats(
        &self,
        request: Request<ListPodSandboxStatsRequest>,
    ) -> Result<Response<ListPodSandboxStatsResponse>, Status> {
        let filter = request.into_inner().filter.map(|filter| PodSandboxFilter {
            id: filter.id,
            label_selector: filter.label_selector,
            state: None,
        });
        let mut stats = Vec::new();
        for pod in self.pods.list(filter.as_ref()) {
            let record = match self.pods.status(&pod.id) {
                Ok(record) => record,
                Err(e) if e.code() == tonic::Code::NotFound => continue,
                Err(e) => return Err(e),
            };
            let result = self.collect_pod_stats(record).await;
            // A sandbox may disappear while its cgroup or containers are
            // being read. Only skip a confirmed removal, including when
            // collection failed; errors for existing sandboxes still matter.
            match self.pods.status(&pod.id) {
                Ok(_) => stats.push(result?),
                Err(e) if e.code() == tonic::Code::NotFound => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(Response::new(ListPodSandboxStatsResponse { stats }))
    }

    async fn list_pod_sandbox(
        &self,
        request: Request<ListPodSandboxRequest>,
    ) -> Result<Response<ListPodSandboxResponse>, Status> {
        let items = self.pods.list(request.into_inner().filter.as_ref());
        Ok(Response::new(ListPodSandboxResponse { items }))
    }

    async fn create_container(
        &self,
        request: Request<CreateContainerRequest>,
    ) -> Result<Response<CreateContainerResponse>, Status> {
        let request = request.into_inner();
        let config = request
            .config
            .ok_or_else(|| Status::invalid_argument("no container config"))?;
        let container_id = match &self.nri {
            Some(nri) => {
                nri.create(request.pod_sandbox_id, config, request.sandbox_config)
                    .await?
            }
            None => {
                self.containers
                    .create(
                        &request.pod_sandbox_id,
                        &config,
                        request.sandbox_config.as_ref(),
                    )
                    .await?
            }
        };
        Ok(Response::new(CreateContainerResponse { container_id }))
    }

    async fn start_container(
        &self,
        request: Request<StartContainerRequest>,
    ) -> Result<Response<StartContainerResponse>, Status> {
        let id = request.into_inner().container_id;
        if let Some(nri) = &self.nri {
            nri.start(id).await?;
        } else {
            self.containers.start(&id).await?;
        }
        Ok(Response::new(StartContainerResponse {}))
    }

    async fn stop_container(
        &self,
        request: Request<StopContainerRequest>,
    ) -> Result<Response<StopContainerResponse>, Status> {
        let request = request.into_inner();
        let timeout = Duration::from_secs(u64::try_from(request.timeout).unwrap_or(0));
        if let Some(nri) = &self.nri {
            nri.stop_container(request.container_id, timeout).await?;
        } else {
            let containers = Arc::clone(&self.containers);
            // Finish the stop sequence even when the caller cancels the RPC.
            tokio::spawn(async move { containers.stop(&request.container_id, timeout).await })
                .await
                .map_err(|error| Status::internal(format!("stop container task: {error}")))??;
        }
        Ok(Response::new(StopContainerResponse {}))
    }

    async fn remove_container(
        &self,
        request: Request<RemoveContainerRequest>,
    ) -> Result<Response<RemoveContainerResponse>, Status> {
        let id = request.into_inner().container_id;
        if let Some(nri) = &self.nri {
            nri.remove_container(id).await?;
        } else {
            self.containers.remove(&id).await?;
        }
        Ok(Response::new(RemoveContainerResponse {}))
    }

    async fn update_container_resources(
        &self,
        request: Request<UpdateContainerResourcesRequest>,
    ) -> Result<Response<UpdateContainerResourcesResponse>, Status> {
        self.containers.update(request.into_inner()).await?;
        Ok(Response::new(UpdateContainerResourcesResponse {}))
    }

    async fn reopen_container_log(
        &self,
        request: Request<ReopenContainerLogRequest>,
    ) -> Result<Response<ReopenContainerLogResponse>, Status> {
        self.containers
            .reopen_log(&request.into_inner().container_id)
            .await?;
        Ok(Response::new(ReopenContainerLogResponse {}))
    }

    async fn container_stats(
        &self,
        request: Request<ContainerStatsRequest>,
    ) -> Result<Response<ContainerStatsResponse>, Status> {
        let stats = self
            .containers
            .stats(&request.into_inner().container_id)
            .await?;
        Ok(Response::new(ContainerStatsResponse { stats: Some(stats) }))
    }

    async fn list_metric_descriptors(
        &self,
        _request: Request<ListMetricDescriptorsRequest>,
    ) -> Result<Response<ListMetricDescriptorsResponse>, Status> {
        Ok(Response::new(ListMetricDescriptorsResponse {
            descriptors: crate::metrics::descriptors(),
        }))
    }

    async fn list_pod_sandbox_metrics(
        &self,
        _request: Request<ListPodSandboxMetricsRequest>,
    ) -> Result<Response<ListPodSandboxMetricsResponse>, Status> {
        let pod_metrics = self.collect_runtime_metrics().await?;
        Ok(Response::new(ListPodSandboxMetricsResponse { pod_metrics }))
    }

    async fn list_container_stats(
        &self,
        request: Request<ListContainerStatsRequest>,
    ) -> Result<Response<ListContainerStatsResponse>, Status> {
        let stats = self
            .containers
            .list_stats(request.into_inner().filter)
            .await?;
        Ok(Response::new(ListContainerStatsResponse { stats }))
    }

    async fn list_containers(
        &self,
        request: Request<ListContainersRequest>,
    ) -> Result<Response<ListContainersResponse>, Status> {
        let containers = self.containers.list(request.into_inner().filter.as_ref());
        Ok(Response::new(ListContainersResponse { containers }))
    }

    async fn container_status(
        &self,
        request: Request<ContainerStatusRequest>,
    ) -> Result<Response<ContainerStatusResponse>, Status> {
        let request = request.into_inner();
        let (status, record) = self.containers.status(&request.container_id)?;
        let mut info = HashMap::new();
        if request.verbose
            && let Ok(json) = serde_json::to_string(&record)
        {
            info.insert("info".to_owned(), json);
        }
        Ok(Response::new(ContainerStatusResponse {
            status: Some(status),
            info,
        }))
    }

    async fn exec_sync(
        &self,
        request: Request<ExecSyncRequest>,
    ) -> Result<Response<ExecSyncResponse>, Status> {
        let request = request.into_inner();
        #[cfg(target_os = "linux")]
        let command = self
            .containers
            .exec_sync_command(&request.container_id, request.cmd)
            .await?;
        #[cfg(not(target_os = "linux"))]
        let command = self
            .containers
            .exec_command(&request.container_id, request.cmd, false)
            .await?;
        // Seconds; zero or less is no limit.
        let timeout = u64::try_from(request.timeout)
            .ok()
            .filter(|s| *s > 0)
            .map(Duration::from_secs);
        #[cfg(target_os = "linux")]
        let output = match command {
            crate::containers::ExecSyncCommand::Legacy(command) => {
                exec::run_sync(command, timeout).await
            }
            crate::containers::ExecSyncCommand::Managed(command) => {
                crate::streaming::exec_sync::run(command, timeout).await
            }
        };
        #[cfg(not(target_os = "linux"))]
        let output = exec::run_sync(command, timeout).await;
        let output = output.map_err(|e| match e {
            #[cfg(target_os = "linux")]
            exec::SyncError::Busy => Status::resource_exhausted(e.to_string()),
            exec::SyncError::Timeout(_) => Status::deadline_exceeded(e.to_string()),
            exec::SyncError::Failed(_) => Status::internal(e.to_string()),
        })?;
        Ok(Response::new(ExecSyncResponse {
            stdout: output.stdout,
            stderr: output.stderr,
            exit_code: output.code,
        }))
    }

    async fn exec(&self, request: Request<ExecRequest>) -> Result<Response<ExecResponse>, Status> {
        let request = request.into_inner();
        let streaming = self.streaming()?;
        if request.cmd.is_empty() {
            return Err(Status::invalid_argument("no command"));
        }
        if !(request.stdin || request.stdout || request.stderr) {
            return Err(Status::invalid_argument(
                "one of stdin, stdout and stderr must be set",
            ));
        }
        let record = self.containers.attach_target(&request.container_id)?;
        let url = streaming.url(StreamRequest::Exec(ExecStream {
            container_id: record.id,
            cmd: request.cmd,
            tty: request.tty,
            stdin: request.stdin,
            stdout: request.stdout,
            // A tty carries both outputs.
            stderr: request.stderr && !request.tty,
        }))?;
        Ok(Response::new(ExecResponse { url }))
    }

    async fn attach(
        &self,
        request: Request<AttachRequest>,
    ) -> Result<Response<AttachResponse>, Status> {
        let request = request.into_inner();
        let streaming = self.streaming()?;
        if !(request.stdin || request.stdout || request.stderr) {
            return Err(Status::invalid_argument(
                "one of stdin, stdout and stderr must be set",
            ));
        }
        let record = self.containers.attach_target(&request.container_id)?;
        let url = streaming.url(StreamRequest::Attach(AttachStream {
            container_id: record.id,
            tty: request.tty,
            stdin: request.stdin,
            stdout: request.stdout,
            stderr: request.stderr && !request.tty,
        }))?;
        Ok(Response::new(AttachResponse { url }))
    }

    async fn port_forward(
        &self,
        request: Request<PortForwardRequest>,
    ) -> Result<Response<PortForwardResponse>, Status> {
        let request = request.into_inner();
        let streaming = self.streaming()?;
        let ports = request
            .port
            .iter()
            .map(|p| {
                u16::try_from(*p)
                    .ok()
                    .filter(|p| *p != 0)
                    .ok_or_else(|| Status::invalid_argument(format!("invalid port {p}")))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let (sandbox_id, _) = self.pods.connector(&request.pod_sandbox_id)?;
        let url = streaming.url(StreamRequest::PortForward { sandbox_id, ports })?;
        Ok(Response::new(PortForwardResponse { url }))
    }
}

fn version() -> VersionResponse {
    VersionResponse {
        version: KUBE_API_VERSION.to_owned(),
        runtime_name: RUNTIME_NAME.to_owned(),
        runtime_version: env!("CARGO_PKG_VERSION").to_owned(),
        runtime_api_version: RUNTIME_API_VERSION.to_owned(),
    }
}

/// The runtime is ready whenever it answers. Kubelet keeps the node NotReady
/// while the network is not.
fn status(network_ready: bool, recursive_read_only_mounts: bool) -> StatusResponse {
    let network = if network_ready {
        RuntimeCondition {
            r#type: NETWORK_READY.to_owned(),
            status: true,
            reason: String::new(),
            message: String::new(),
        }
    } else {
        RuntimeCondition {
            r#type: NETWORK_READY.to_owned(),
            status: false,
            reason: NETWORK_NOT_READY.to_owned(),
            message: "no CNI network is set up".to_owned(),
        }
    };
    StatusResponse {
        status: Some(RuntimeStatus {
            conditions: vec![
                RuntimeCondition {
                    r#type: RUNTIME_READY.to_owned(),
                    status: true,
                    reason: String::new(),
                    message: String::new(),
                },
                network,
            ],
        }),
        info: HashMap::new(),
        // Only the default runtime handler.
        runtime_handlers: vec![RuntimeHandler {
            name: String::new(),
            features: Some(RuntimeHandlerFeatures {
                recursive_read_only_mounts,
                user_namespaces: false,
            }),
        }],
        features: Some(RuntimeFeatures {
            supplemental_groups_policy: true,
            user_namespaces_host_network: false,
            mount_options: false,
        }),
    }
}

/// The Pod CIDR in an `UpdateRuntimeConfig` request, if it has one.
fn pod_cidr(request: &UpdateRuntimeConfigRequest) -> Option<&str> {
    let cidr = &request
        .runtime_config
        .as_ref()?
        .network_config
        .as_ref()?
        .pod_cidr;
    (!cidr.is_empty()).then_some(cidr.as_str())
}

/// cgroup v2 through cgroupfs, never systemd (ADR-003). `SYSTEMD` is the zero
/// value of the enum, so the field is always set explicitly.
fn runtime_config() -> RuntimeConfigResponse {
    RuntimeConfigResponse {
        linux: Some(LinuxRuntimeConfiguration {
            cgroup_driver: CgroupDriver::Cgroupfs as i32,
        }),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::sandbox::NoSandboxes;

    /// A runtime with no sandboxes, which cannot create any.
    pub(crate) fn test_runtime() -> Runtime {
        let pods = Arc::new(
            Pods::open("/nonexistent/nok-cri-sandboxes", Arc::new(NoSandboxes))
                .expect("open with a missing root"),
        );
        let containers = Containers::open(
            "/nonexistent/nok-cri-containers",
            Arc::new(crate::containers::NoContainers),
            Arc::clone(&pods),
        )
        .expect("open with a missing root");
        Runtime::new(pods, Arc::new(containers))
    }

    #[tokio::test]
    async fn list_pod_sandbox_starts_empty() {
        let list = test_runtime()
            .list_pod_sandbox(Request::new(ListPodSandboxRequest::default()))
            .await
            .expect("list")
            .into_inner();
        assert!(list.items.is_empty());
    }

    fn condition<'a>(status: &'a StatusResponse, kind: &str) -> &'a RuntimeCondition {
        let conditions = &status.status.as_ref().expect("runtime status").conditions;
        conditions
            .iter()
            .find(|c| c.r#type == kind)
            .expect("condition")
    }

    #[tokio::test]
    async fn version_names_the_runtime_and_api() {
        let version = test_runtime()
            .version(Request::new(VersionRequest::default()))
            .await
            .expect("version")
            .into_inner();
        assert_eq!(version.version, "0.1.0");
        assert_eq!(version.runtime_name, "nok");
        assert_eq!(version.runtime_api_version, "v1");
        assert_eq!(version.runtime_version, env!("CARGO_PKG_VERSION"));
    }

    #[tokio::test]
    async fn status_is_ready_without_a_network() {
        let status = test_runtime()
            .status(Request::new(StatusRequest { verbose: true }))
            .await
            .expect("status")
            .into_inner();
        assert!(condition(&status, "RuntimeReady").status);
        let network = condition(&status, "NetworkReady");
        assert!(!network.status);
        assert_eq!(network.reason, "NetworkPluginNotReady");
        assert_eq!(status.runtime_handlers.len(), 1);
        assert_eq!(status.runtime_handlers[0].name, "");
        assert!(
            !status.runtime_handlers[0]
                .features
                .as_ref()
                .unwrap()
                .recursive_read_only_mounts
        );
    }

    #[test]
    fn status_reports_a_ready_network() {
        let status = status(true, false);
        let network = condition(&status, "NetworkReady");
        assert!(network.status);
        assert!(network.reason.is_empty());
    }

    #[tokio::test]
    async fn runtime_config_says_cgroupfs() {
        let config = test_runtime()
            .runtime_config(Request::new(RuntimeConfigRequest::default()))
            .await
            .expect("runtime config")
            .into_inner();
        let linux = config.linux.expect("linux configuration");
        assert_eq!(linux.cgroup_driver(), CgroupDriver::Cgroupfs);
    }

    #[tokio::test]
    async fn update_runtime_config_accepts_the_pod_cidr() {
        let request = |cidr: &str| UpdateRuntimeConfigRequest {
            runtime_config: Some(crate::v1::RuntimeConfig {
                network_config: Some(crate::v1::NetworkConfig {
                    pod_cidr: cidr.to_owned(),
                }),
            }),
        };
        assert_eq!(pod_cidr(&request("10.244.1.0/24")), Some("10.244.1.0/24"));
        assert_eq!(pod_cidr(&request("")), None);
        assert_eq!(pod_cidr(&UpdateRuntimeConfigRequest::default()), None);
        test_runtime()
            .update_runtime_config(Request::new(request("10.244.1.0/24")))
            .await
            .expect("accepted");
    }

    #[tokio::test]
    async fn list_pod_sandbox_stats_starts_empty() {
        let response = test_runtime()
            .list_pod_sandbox_stats(Request::new(Default::default()))
            .await
            .expect("list")
            .into_inner();
        assert!(response.stats.is_empty());
    }

    #[tokio::test]
    async fn list_container_stats_starts_empty() {
        let list = test_runtime()
            .list_container_stats(Request::new(ListContainerStatsRequest::default()))
            .await
            .expect("list")
            .into_inner();
        assert!(list.stats.is_empty());
    }

    #[tokio::test]
    async fn exec_sync_needs_a_running_container() {
        let request = ExecSyncRequest {
            container_id: "missing".to_owned(),
            cmd: vec!["true".to_owned()],
            timeout: 1,
        };
        let error = test_runtime()
            .exec_sync(Request::new(request))
            .await
            .expect_err("no such container");
        assert_eq!(error.code(), tonic::Code::NotFound);
    }

    #[tokio::test]
    async fn streaming_rpcs_need_the_streaming_server() {
        let request = ExecRequest {
            container_id: "c".to_owned(),
            cmd: vec!["sh".to_owned()],
            stdout: true,
            ..ExecRequest::default()
        };
        let error = test_runtime()
            .exec(Request::new(request))
            .await
            .expect_err("no streaming server");
        assert_eq!(error.code(), tonic::Code::Unavailable);
    }

    #[tokio::test]
    async fn port_forward_checks_ports_and_the_sandbox() {
        let pods = Arc::clone(&test_runtime().pods);
        let containers = Arc::clone(&test_runtime().containers);
        let (streaming, _listener) = Streaming::bind(containers, Arc::clone(&pods))
            .await
            .expect("bind");
        let runtime = test_runtime().with_streaming(streaming);
        let bad_port = PortForwardRequest {
            pod_sandbox_id: "pod".to_owned(),
            port: vec![70000],
        };
        let error = runtime
            .port_forward(Request::new(bad_port))
            .await
            .expect_err("bad port");
        assert_eq!(error.code(), tonic::Code::InvalidArgument);
        let no_sandbox = PortForwardRequest {
            pod_sandbox_id: "pod".to_owned(),
            port: vec![80],
        };
        let error = runtime
            .port_forward(Request::new(no_sandbox))
            .await
            .expect_err("no sandbox");
        assert_eq!(error.code(), tonic::Code::NotFound);
    }

    #[tokio::test]
    async fn containers_need_a_sandbox() {
        let runtime = test_runtime();
        let list = runtime
            .list_containers(Request::new(ListContainersRequest::default()))
            .await
            .expect("list")
            .into_inner();
        assert!(list.containers.is_empty());
        let error = runtime
            .create_container(Request::new(CreateContainerRequest {
                pod_sandbox_id: "missing".into(),
                config: Some(Default::default()),
                sandbox_config: None,
            }))
            .await
            .expect_err("no sandbox");
        assert_eq!(error.code(), tonic::Code::NotFound);
        let error = runtime
            .container_status(Request::new(ContainerStatusRequest {
                container_id: "missing".into(),
                verbose: false,
            }))
            .await
            .expect_err("no container");
        assert_eq!(error.code(), tonic::Code::NotFound);
        // Removing what is not there is fine.
        runtime
            .remove_container(Request::new(RemoveContainerRequest {
                container_id: "missing".into(),
            }))
            .await
            .expect("remove");
    }
}
