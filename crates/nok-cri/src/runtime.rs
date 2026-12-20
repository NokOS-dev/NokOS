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
use crate::sandbox::Pods;
use crate::v1::runtime_service_server::RuntimeService;
use crate::v1::{
    CgroupDriver, ContainerStatusRequest, ContainerStatusResponse, CreateContainerRequest,
    CreateContainerResponse, LinuxRuntimeConfiguration, ListContainersRequest,
    ListContainersResponse, ListPodSandboxRequest, ListPodSandboxResponse, PodSandboxStatusRequest,
    PodSandboxStatusResponse, RemoveContainerRequest, RemoveContainerResponse,
    RemovePodSandboxRequest, RemovePodSandboxResponse, RunPodSandboxRequest, RunPodSandboxResponse,
    RuntimeCondition, RuntimeConfigRequest, RuntimeConfigResponse, RuntimeFeatures, RuntimeHandler,
    RuntimeHandlerFeatures, RuntimeStatus, StartContainerRequest, StartContainerResponse,
    StatusRequest, StatusResponse, StopContainerRequest, StopContainerResponse,
    StopPodSandboxRequest, StopPodSandboxResponse, UpdateRuntimeConfigRequest,
    UpdateRuntimeConfigResponse, VersionRequest, VersionResponse,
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
    /// Whether `Status` was asked for: kubelet does so every few seconds, and
    /// the first time is logged (WBS 3.9).
    status_asked: AtomicBool,
}

impl Runtime {
    pub fn new(pods: Arc<Pods>, containers: Arc<Containers>) -> Self {
        Self {
            pods,
            containers,
            status_asked: AtomicBool::new(false),
        }
    }

    /// The full ID of a sandbox; `None` if there is none.
    fn sandbox_id(&self, id: &str) -> Option<String> {
        self.pods.status(id).ok().map(|record| record.id)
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
        // The CNI executor (WBS 3.6) reports the network; until then, none.
        Ok(Response::new(status(false)))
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
        let pod_sandbox_id = self.pods.run(&config, &request.runtime_handler).await?;
        Ok(Response::new(RunPodSandboxResponse { pod_sandbox_id }))
    }

    /// Kills what still runs in the sandbox, then marks it not ready.
    async fn stop_pod_sandbox(
        &self,
        request: Request<StopPodSandboxRequest>,
    ) -> Result<Response<StopPodSandboxResponse>, Status> {
        let id = request.into_inner().pod_sandbox_id;
        if let Some(full) = self.sandbox_id(&id) {
            self.containers.stop_sandbox(&full).await?;
        }
        self.pods.stop(&id)?;
        Ok(Response::new(StopPodSandboxResponse {}))
    }

    /// Removes the sandbox's containers, then the sandbox.
    async fn remove_pod_sandbox(
        &self,
        request: Request<RemovePodSandboxRequest>,
    ) -> Result<Response<RemovePodSandboxResponse>, Status> {
        let id = request.into_inner().pod_sandbox_id;
        if let Some(full) = self.sandbox_id(&id) {
            self.containers.remove_sandbox(&full).await?;
        }
        self.pods.remove(&id).await?;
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
        let container_id = self
            .containers
            .create(
                &request.pod_sandbox_id,
                &config,
                request.sandbox_config.as_ref(),
            )
            .await?;
        Ok(Response::new(CreateContainerResponse { container_id }))
    }

    async fn start_container(
        &self,
        request: Request<StartContainerRequest>,
    ) -> Result<Response<StartContainerResponse>, Status> {
        self.containers
            .start(&request.into_inner().container_id)
            .await?;
        Ok(Response::new(StartContainerResponse {}))
    }

    async fn stop_container(
        &self,
        request: Request<StopContainerRequest>,
    ) -> Result<Response<StopContainerResponse>, Status> {
        let request = request.into_inner();
        let timeout = Duration::from_secs(u64::try_from(request.timeout).unwrap_or(0));
        self.containers.stop(&request.container_id, timeout).await?;
        Ok(Response::new(StopContainerResponse {}))
    }

    async fn remove_container(
        &self,
        request: Request<RemoveContainerRequest>,
    ) -> Result<Response<RemoveContainerResponse>, Status> {
        self.containers
            .remove(&request.into_inner().container_id)
            .await?;
        Ok(Response::new(RemoveContainerResponse {}))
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
fn status(network_ready: bool) -> StatusResponse {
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
        // Only the default handler, without optional features yet.
        runtime_handlers: vec![RuntimeHandler {
            name: String::new(),
            features: Some(RuntimeHandlerFeatures {
                recursive_read_only_mounts: false,
                user_namespaces: false,
            }),
        }],
        features: Some(RuntimeFeatures {
            supplemental_groups_policy: false,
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
    }

    #[test]
    fn status_reports_a_ready_network() {
        let status = status(true);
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
    async fn other_rpcs_are_unimplemented() {
        let error = test_runtime()
            .exec_sync(Request::new(Default::default()))
            .await
            .expect_err("not implemented yet");
        assert_eq!(error.code(), tonic::Code::Unimplemented);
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
