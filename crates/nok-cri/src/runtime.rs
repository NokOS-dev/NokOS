//! The runtime service: version, status, runtime configuration and pod
//! sandboxes.
//!
//! Every other RPC answers `Unimplemented` until its WBS item adds it.

use std::collections::HashMap;
use std::sync::Arc;

use tonic::{Request, Response, Status};

use crate::sandbox::Pods;
use crate::v1::runtime_service_server::RuntimeService;
use crate::v1::{
    CgroupDriver, LinuxRuntimeConfiguration, ListPodSandboxRequest, ListPodSandboxResponse,
    PodSandboxStatusRequest, PodSandboxStatusResponse, RemovePodSandboxRequest,
    RemovePodSandboxResponse, RunPodSandboxRequest, RunPodSandboxResponse, RuntimeCondition,
    RuntimeConfigRequest, RuntimeConfigResponse, RuntimeFeatures, RuntimeHandler,
    RuntimeHandlerFeatures, RuntimeStatus, StatusRequest, StatusResponse, StopPodSandboxRequest,
    StopPodSandboxResponse, VersionRequest, VersionResponse,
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
}

impl Runtime {
    pub fn new(pods: Arc<Pods>) -> Self {
        Self { pods }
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
        // The CNI executor (WBS 3.6) reports the network; until then, none.
        Ok(Response::new(status(false)))
    }

    async fn runtime_config(
        &self,
        _request: Request<RuntimeConfigRequest>,
    ) -> Result<Response<RuntimeConfigResponse>, Status> {
        Ok(Response::new(runtime_config()))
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

    async fn stop_pod_sandbox(
        &self,
        request: Request<StopPodSandboxRequest>,
    ) -> Result<Response<StopPodSandboxResponse>, Status> {
        self.pods.stop(&request.into_inner().pod_sandbox_id)?;
        Ok(Response::new(StopPodSandboxResponse {}))
    }

    async fn remove_pod_sandbox(
        &self,
        request: Request<RemovePodSandboxRequest>,
    ) -> Result<Response<RemovePodSandboxResponse>, Status> {
        self.pods
            .remove(&request.into_inner().pod_sandbox_id)
            .await?;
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
            containers_statuses: Vec::new(),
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
        let pods = Pods::open("/nonexistent/nok-cri-sandboxes", Arc::new(NoSandboxes))
            .expect("open with a missing root");
        Runtime::new(Arc::new(pods))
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
    async fn other_rpcs_are_unimplemented() {
        let error = test_runtime()
            .list_containers(Request::new(Default::default()))
            .await
            .expect_err("not implemented yet");
        assert_eq!(error.code(), tonic::Code::Unimplemented);
    }
}
