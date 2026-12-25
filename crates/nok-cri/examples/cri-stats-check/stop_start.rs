//! Send Stop to an owned PID 1 while its TERM receiver is still gated.

use std::fs;
use std::time::{Duration, Instant};

use nok_cri::v1::*;
use nok_runtime::state::{self, Store};
use tonic::client::Grpc;
use tonic::transport::Channel;

use super::linux::{POLL, Result, rpc};

pub(super) async fn check(
    client: &mut Grpc<Channel>,
    pod: &str,
    sandbox: &PodSandboxConfig,
    image: ImageSpec,
) -> Result<()> {
    let created: CreateContainerResponse = rpc(
        client,
        "/runtime.v1.RuntimeService/CreateContainer",
        CreateContainerRequest {
            pod_sandbox_id: pod.into(),
            config: Some(ContainerConfig {
                metadata: Some(ContainerMetadata {
                    name: "stop-start".into(),
                    attempt: 0,
                }),
                image: Some(image),
                command: vec!["/bin/check".into(), "payload".into(), "stop-start".into()],
                ..Default::default()
            }),
            sandbox_config: Some(sandbox.clone()),
        },
    )
    .await?;
    let id = created.container_id;
    let process = Store::new(state::DIR)
        .read(&id)?
        .ok_or("missing fixture state")?;
    let root = format!("/proc/{}/root/tmp", process.pid);

    let _: StartContainerResponse = rpc(
        client,
        "/runtime.v1.RuntimeService/StartContainer",
        StartContainerRequest {
            container_id: id.clone(),
        },
    )
    .await?;
    let started = Instant::now();
    // Poll the Stop RPC first. Keep TERM unarmed for part of the recent-start
    // window, then open the payload's private gate while Stop is in progress.
    let release = async {
        tokio::time::sleep(Duration::from_millis(20)).await;
        if nok_common::proc_stat::read_start_time(process.pid) != Some(process.start_time) {
            return Err("fixture PID changed before its TERM receiver was released".into());
        }
        fs::write(format!("{root}/stop-start-arm"), b"")?;
        Ok::<_, Box<dyn std::error::Error>>(started.elapsed())
    };
    let stop = async {
        let _: StopContainerResponse = rpc(
            client,
            "/runtime.v1.RuntimeService/StopContainer",
            StopContainerRequest {
                container_id: id.clone(),
                timeout: 1,
            },
        )
        .await?;
        Ok::<_, tonic::Status>(started.elapsed())
    };
    let (stopped, armed) = tokio::join!(biased; stop, release);
    let stopped = stopped?;
    let armed = armed?;
    let status = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let response: ContainerStatusResponse = rpc(
                client,
                "/runtime.v1.RuntimeService/ContainerStatus",
                ContainerStatusRequest {
                    container_id: id.clone(),
                    ..Default::default()
                },
            )
            .await?;
            let status = response.status.ok_or("missing fixture status")?;
            if status.state() == ContainerState::ContainerExited {
                return Ok::<_, Box<dyn std::error::Error>>(status);
            }
            tokio::time::sleep(POLL).await;
        }
    })
    .await??;
    if status.exit_code != 42 {
        return Err(format!(
            "stop-start: TERM receiver did not exit normally: gate={armed:?} reply={stopped:?} {status:?}"
        )
        .into());
    }
    let _: RemoveContainerResponse = rpc(
        client,
        "/runtime.v1.RuntimeService/RemoveContainer",
        RemoveContainerRequest {
            container_id: id.clone(),
        },
    )
    .await?;
    println!(
        "cri-stats: StopContainer after start ok id={id} host_pid={} gate_us={} reply_us={} observed_exit={}",
        process.pid,
        armed.as_micros(),
        stopped.as_micros(),
        status.exit_code
    );
    Ok(())
}
