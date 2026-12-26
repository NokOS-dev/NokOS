use std::sync::Arc;
use std::time::{Duration, Instant};

use prost::Message;
use tonic::Status;

use super::Runtime;
use crate::containers::Containers;
use crate::sandbox::Pods;
use crate::v1::PodSandboxMetrics;

const MAX_PODS: usize = 256;
const MAX_CONTAINERS: usize = 512;
const MAX_RESPONSE: usize = 3 * 1024 * 1024;
const COLLECTION_TIMEOUT: Duration = Duration::from_secs(5);

impl Runtime {
    pub(super) async fn collect_runtime_metrics(&self) -> Result<Vec<PodSandboxMetrics>, Status> {
        let slot = self.metrics_slot.clone().try_acquire_owned().map_err(|_| {
            Status::resource_exhausted("a metrics collection is already in progress")
        })?;
        let pods = Arc::clone(&self.pods);
        let containers = Arc::clone(&self.containers);
        let deadline = Instant::now() + COLLECTION_TIMEOUT;

        // The worker owns the permit until its blocking reads complete, even
        // when a disconnected client drops the RPC future.
        tokio::spawn(async move {
            let _slot = slot;
            collect(&pods, &containers, deadline).await
        })
        .await
        .map_err(|error| Status::internal(format!("metrics task: {error}")))?
    }
}

async fn collect(
    pods: &Pods,
    containers: &Containers,
    deadline: Instant,
) -> Result<Vec<PodSandboxMetrics>, Status> {
    let mut response = Vec::new();
    let mut remaining_bytes = MAX_RESPONSE;
    let mut remaining_containers = MAX_CONTAINERS;

    for pod in pods.metrics_targets(MAX_PODS)? {
        check_deadline(deadline)?;
        let metrics = pods.pod_metrics(&pod).await;
        if !pods.metrics_target_current(&pod) {
            continue;
        }
        let metrics = report_error(&pod.id, metrics)?;
        check_deadline(deadline)?;
        let container_metrics = containers
            .metrics_for_pod(
                &pod.id,
                &pod.namespace,
                &pod.name,
                deadline,
                remaining_containers,
                remaining_bytes,
            )
            .await;
        if !pods.metrics_target_current(&pod) {
            continue;
        }
        let container_metrics = report_error(&pod.id, container_metrics)?;
        if metrics.is_empty() && container_metrics.is_empty() {
            continue;
        }
        remaining_containers -= container_metrics.len();
        let sample = PodSandboxMetrics {
            pod_sandbox_id: pod.id,
            metrics,
            container_metrics,
        };
        let length = sample.encoded_len();
        remaining_bytes = remaining_bytes
            .checked_sub(1 + prost::length_delimiter_len(length) + length)
            .ok_or_else(|| Status::resource_exhausted("metrics response exceeds the byte limit"))?;
        response.push(sample);
    }
    check_deadline(deadline)?;
    Ok(response)
}

fn check_deadline(deadline: Instant) -> Result<(), Status> {
    if Instant::now() >= deadline {
        return Err(Status::deadline_exceeded(
            "metrics collection exceeded its time budget",
        ));
    }
    Ok(())
}

fn report_error<T>(sandbox: &str, result: Result<T, Status>) -> Result<T, Status> {
    result.inspect_err(|error| tracing::warn!(sandbox, %error, "CRI metrics collection failed"))
}

#[cfg(test)]
mod tests {
    use crate::runtime::tests::test_runtime;
    use crate::v1::runtime_service_server::RuntimeService;
    use tonic::{Code, Request};

    #[tokio::test]
    async fn descriptors_are_available_even_without_workloads() {
        let runtime = test_runtime();
        let descriptors = runtime
            .list_metric_descriptors(Request::new(Default::default()))
            .await
            .unwrap()
            .into_inner()
            .descriptors;
        assert_eq!(descriptors.len(), 45);
        assert!(
            runtime
                .list_pod_sandbox_metrics(Request::new(Default::default()))
                .await
                .unwrap()
                .into_inner()
                .pod_metrics
                .is_empty()
        );
    }

    #[tokio::test]
    async fn concurrent_scrape_gets_an_explicit_error() {
        let runtime = test_runtime();
        let _active = runtime.metrics_slot.try_acquire().unwrap();
        let status = runtime
            .list_pod_sandbox_metrics(Request::new(Default::default()))
            .await
            .unwrap_err();
        assert_eq!(status.code(), Code::ResourceExhausted);
    }
}
