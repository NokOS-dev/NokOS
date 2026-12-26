//! Exercise the ordinary CRI methods using the VM's real workloads.

use std::collections::BTreeMap;

use nok_cri::metrics::ContainerLabels;
use nok_cri::v1::{
    ListMetricDescriptorsRequest, ListMetricDescriptorsResponse, ListPodSandboxMetricsRequest,
    ListPodSandboxMetricsResponse, Metric, MetricType,
};
use tonic::client::Grpc;
use tonic::transport::Channel;

use super::linux::{Result, rpc};

pub(super) async fn check(
    client: &mut Grpc<Channel>,
    pod_id: &str,
    identity: ContainerLabels<'_>,
) -> Result<()> {
    let schema = schema(client).await?;
    let catalog: BTreeMap<_, _> = schema
        .descriptors
        .iter()
        .map(|descriptor| (descriptor.name.as_str(), descriptor.label_keys.as_slice()))
        .collect();
    if catalog.len() != 45 || schema.descriptors.len() != catalog.len() {
        return Err("metrics RPC did not return 45 unique descriptors".into());
    }

    let response = scrape(client).await?;
    let pod = response
        .pod_metrics
        .iter()
        .find(|sample| sample.pod_sandbox_id == pod_id)
        .ok_or("metrics RPC omitted the running sandbox")?;
    let container = pod
        .container_metrics
        .iter()
        .find(|sample| sample.container_id == identity.id)
        .ok_or("metrics RPC omitted the running container")?;
    for sample in &container.metrics {
        let keys = catalog
            .get(sample.name.as_str())
            .ok_or("metrics RPC returned a value outside its catalog")?;
        if sample.timestamp != 0
            || sample.value.is_none()
            || keys.len() != sample.label_values.len()
        {
            return Err(format!("invalid live metric {sample:?}").into());
        }
        for (key, expected) in [
            ("container", identity.container),
            ("id", identity.id),
            ("namespace", identity.namespace),
            ("pod", identity.pod),
        ] {
            let actual = keys
                .iter()
                .position(|name| name == key)
                .map(|index| sample.label_values[index].as_str());
            if actual != Some(expected) {
                return Err(format!("unexpected label {key} in {sample:?}").into());
            }
        }
    }
    for (name, kind, minimum) in [
        ("container_processes", MetricType::Gauge, 1),
        ("container_fs_usage_bytes", MetricType::Gauge, 256 * 1024),
        (
            "container_fs_writes_bytes_total",
            MetricType::Counter,
            256 * 1024,
        ),
        ("container_fs_writes_total", MetricType::Counter, 1),
    ] {
        if !container.metrics.iter().any(|sample| {
            sample.name == name
                && sample.metric_type() == kind
                && sample.value.is_some_and(|value| value.value >= minimum)
        }) {
            return Err(format!("metrics RPC missing observed value for {name}").into());
        }
    }
    println!("cri-stats: metrics RPC schema and live container ok");
    Ok(())
}

pub(super) async fn check_stopped(client: &mut Grpc<Channel>, id: &str) -> Result<()> {
    let response = scrape(client).await?;
    if response
        .pod_metrics
        .into_iter()
        .flat_map(|pod| pod.container_metrics)
        .any(|container| container.container_id == id)
    {
        return Err("metrics RPC returned the stopped container".into());
    }
    println!("cri-stats: metrics RPC omits stopped container");
    Ok(())
}

#[derive(Debug, PartialEq)]
pub(super) struct RecoverySample {
    schema: ListMetricDescriptorsResponse,
    starts: BTreeMap<String, Metric>,
}

pub(super) async fn sample_recovery(
    client: &mut Grpc<Channel>,
    pod_id: &str,
) -> Result<RecoverySample> {
    let schema = schema(client).await?;
    let response = scrape(client).await?;
    let pod = response
        .pod_metrics
        .into_iter()
        .find(|pod| pod.pod_sandbox_id == pod_id)
        .ok_or("metrics RPC omitted the recovery sandbox")?;
    let mut starts = BTreeMap::new();
    for container in pod.container_metrics {
        let sample = container
            .metrics
            .into_iter()
            .find(|sample| sample.name == "container_start_time_seconds")
            .ok_or("metrics RPC omitted a recovery container's start time")?;
        if !sample.value.is_some_and(|value| value.value > 0) {
            return Err("metrics RPC returned an invalid container start time".into());
        }
        starts.insert(container.container_id, sample);
    }
    if starts.is_empty() {
        return Err("metrics RPC returned no running containers for recovery".into());
    }
    Ok(RecoverySample { schema, starts })
}

async fn schema(client: &mut Grpc<Channel>) -> Result<ListMetricDescriptorsResponse> {
    Ok(rpc(
        client,
        "/runtime.v1.RuntimeService/ListMetricDescriptors",
        ListMetricDescriptorsRequest {},
    )
    .await?)
}

async fn scrape(client: &mut Grpc<Channel>) -> Result<ListPodSandboxMetricsResponse> {
    Ok(rpc(
        client,
        "/runtime.v1.RuntimeService/ListPodSandboxMetrics",
        ListPodSandboxMetricsRequest {},
    )
    .await?)
}
