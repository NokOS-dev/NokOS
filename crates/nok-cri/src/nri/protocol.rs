//! The supported NRI v0.12.2 RPCs. Only identity and lifecycle state go out.

use std::time::Duration;

use prost::Message;
use ttrpc::asynchronous::Client;
use ttrpc::{Code, Request};

use super::api;
use crate::{containers, sandbox, v1};

pub(super) const RUNTIME: &str = "nri.pkg.api.v1alpha1.Runtime";
const PLUGIN: &str = "nri.pkg.api.v1alpha1.Plugin";
pub(super) const VERSION: &str = "v0.12.2";
pub(super) const REGISTER: Duration = Duration::from_secs(5);
pub(super) const HOOK: Duration = Duration::from_secs(2);
pub(super) const SYNC: Duration = Duration::from_secs(5);
// Leave space for the ttrpc Request envelope inside its 4 MiB payload.
pub(super) const MAX_MESSAGE: usize = (4 << 20) - 1024;

#[derive(Debug, thiserror::Error)]
pub(super) enum CallError {
    #[error("plugin rejected the hook")]
    Rejected,
    #[error("plugin requested an unsupported change")]
    Mutation,
    #[error("NRI message exceeds its size limit")]
    TooLarge,
    #[error("invalid NRI response")]
    Invalid,
    #[error("NRI callback expired")]
    Timeout,
    #[error("NRI plugin disconnected")]
    Disconnected,
}

pub(super) async fn call(
    client: &Client,
    method: &'static str,
    message: &impl Message,
    limit: Duration,
) -> Result<Vec<u8>, CallError> {
    if message.encoded_len() > MAX_MESSAGE {
        return Err(CallError::TooLarge);
    }
    let request = Request {
        service: PLUGIN.to_owned(),
        method: method.to_owned(),
        payload: message.encode_to_vec(),
        timeout_nano: i64::try_from(limit.as_nanos()).unwrap_or(i64::MAX),
        ..Default::default()
    };
    let response = tokio::time::timeout(limit, client.request(request))
        .await
        .map_err(|_| CallError::Timeout)?
        .map_err(|error| match error {
            ttrpc::Error::RpcStatus(status) if status.code() == Code::DEADLINE_EXCEEDED => {
                CallError::Timeout
            }
            ttrpc::Error::RpcStatus(status) if status.code() != Code::UNAVAILABLE => {
                CallError::Rejected
            }
            _ => CallError::Disconnected,
        })?;
    Ok(response.payload)
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Hook {
    RunPod = 1,
    StopPod = 2,
    RemovePod = 3,
    Create = 4,
    Start = 6,
    Stop = 10,
    Remove = 11,
}

impl Hook {
    pub(super) fn bit(self) -> i32 {
        1 << (self as u8 - 1)
    }

    pub(super) fn check_mask(mask: i32) -> bool {
        let supported = [
            Self::RunPod,
            Self::StopPod,
            Self::RemovePod,
            Self::Create,
            Self::Start,
            Self::Stop,
            Self::Remove,
        ]
        .into_iter()
        .fold(0, |mask, hook| mask | hook.bit());
        mask & !supported == 0
    }

    fn method(self) -> &'static str {
        match self {
            Self::RunPod => "RunPodSandbox",
            Self::StopPod => "StopPodSandbox",
            Self::RemovePod => "RemovePodSandbox",
            Self::Create => "CreateContainer",
            Self::Start => "StartContainer",
            Self::Stop => "StopContainer",
            Self::Remove => "RemoveContainer",
        }
    }
}

// The seven typed requests share these field numbers in the pinned API.
// Create and Stop can return modifications. An empty protobuf message is
// their only allowed response, including for fields unknown to this runtime.
#[derive(Debug, Clone)]
pub(crate) struct Event {
    pub(super) hook: Hook,
    request: api::CreateContainerRequest,
}

impl Event {
    pub(crate) fn pod(hook: Hook, pod: &sandbox::record::Record) -> Self {
        Self {
            hook,
            request: api::CreateContainerRequest {
                pod: Some(pod_record(pod)),
                container: None,
            },
        }
    }

    pub(crate) fn container(
        hook: Hook,
        pod: &sandbox::record::Record,
        container: &containers::record::Record,
        state: api::ContainerState,
    ) -> Self {
        let mut event = Self::pod(hook, pod);
        event.request.container = Some(api::Container {
            id: container.id.clone(),
            pod_sandbox_id: container.sandbox_id.clone(),
            name: container.name.clone(),
            state: state as i32,
            ..Default::default()
        });
        event
    }

    pub(super) fn size(&self) -> usize {
        self.request.encoded_len()
    }

    pub(super) async fn send(&self, client: &Client, limit: Duration) -> Result<(), CallError> {
        let response = call(client, self.hook.method(), &self.request, limit).await?;
        if response.is_empty() {
            Ok(())
        } else {
            Err(CallError::Mutation)
        }
    }
}

fn pod_record(record: &sandbox::record::Record) -> api::PodSandbox {
    api::PodSandbox {
        id: record.id.clone(),
        name: record.name.clone(),
        uid: record.uid.clone(),
        namespace: record.namespace.clone(),
        ..Default::default()
    }
}

pub(super) fn snapshot(
    pods: &sandbox::Pods,
    containers: &containers::Containers,
) -> api::SynchronizeRequest {
    api::SynchronizeRequest {
        pods: pods
            .list(None)
            .into_iter()
            .map(|pod| {
                let meta = pod.metadata.unwrap_or_default();
                api::PodSandbox {
                    id: pod.id,
                    name: meta.name,
                    uid: meta.uid,
                    namespace: meta.namespace,
                    ..Default::default()
                }
            })
            .collect(),
        containers: containers
            .list(None)
            .into_iter()
            .map(|container| {
                let state = match v1::ContainerState::try_from(container.state) {
                    Ok(v1::ContainerState::ContainerCreated) => {
                        api::ContainerState::ContainerCreated
                    }
                    Ok(v1::ContainerState::ContainerRunning) => {
                        api::ContainerState::ContainerRunning
                    }
                    Ok(v1::ContainerState::ContainerExited) => {
                        api::ContainerState::ContainerStopped
                    }
                    _ => api::ContainerState::ContainerUnknown,
                };
                api::Container {
                    id: container.id,
                    pod_sandbox_id: container.pod_sandbox_id,
                    name: container.metadata.unwrap_or_default().name,
                    state: state as i32,
                    ..Default::default()
                }
            })
            .collect(),
        more: false,
    }
}
