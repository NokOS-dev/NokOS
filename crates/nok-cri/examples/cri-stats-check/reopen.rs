//! Rotate the real CRI log while the container waits for a marker. Inspect
//! the actual files (including after a nokd restart) before letting it write.

use std::fs;
use std::path::Path;

use nok_cri::v1::*;
use nok_runtime::state::{self, Store};
use rustix::process::getppid;
use tonic::client::Grpc;
use tonic::transport::Channel;

use super::execsync_reap::Restart;
use super::linux::{POLL, Result, connect, rpc};

async fn reopen(
    client: &mut Grpc<Channel>,
    id: &str,
) -> std::result::Result<ReopenContainerLogResponse, tonic::Status> {
    rpc(
        client,
        "/runtime.v1.RuntimeService/ReopenContainerLog",
        ReopenContainerLogRequest {
            container_id: id.into(),
        },
    )
    .await
}

async fn expect_error(client: &mut Grpc<Channel>, id: &str, code: tonic::Code) -> Result<()> {
    let result = reopen(client, id).await;
    if !matches!(&result, Err(e) if e.code() == code) {
        return Err(format!("reopen {id}: expected {code:?}, got {result:?}").into());
    }
    Ok(())
}

/// Both CRI streams must be present, with the exact content, no extra lines.
/// Stream order is unspecified. The timeout of the encompassing VM check
/// also bounds this wait.
async fn contents(path: &Path, labels: &[&str]) -> Result<Vec<u8>> {
    let mut expected = Vec::new();
    for label in labels {
        expected.push(format!("stdout F {label}-out"));
        expected.push(format!("stderr F {label}-err"));
    }
    expected.sort();
    loop {
        let text = fs::read_to_string(path)?;
        if text.ends_with('\n') && text.lines().count() >= expected.len() {
            let mut actual: Vec<_> = text
                .lines()
                .filter_map(|line| line.split_once(' ').map(|(_, rest)| rest))
                .collect();
            actual.sort_unstable();
            if actual != expected {
                return Err(
                    format!("{}: expected {expected:?}, got {actual:?}", path.display()).into(),
                );
            }
            return Ok(text.into_bytes());
        }
        tokio::time::sleep(POLL).await;
    }
}

pub(super) async fn check(
    client: &mut Grpc<Channel>,
    pod: &str,
    sandbox: &PodSandboxConfig,
    image: ImageSpec,
) -> Result<()> {
    let config = ContainerConfig {
        metadata: Some(ContainerMetadata {
            name: "reopen".into(),
            attempt: 0,
        }),
        image: Some(image.clone()),
        command: vec!["/bin/check".into(), "payload".into(), "reopen-log".into()],
        log_path: "reopen/0.log".into(),
        ..Default::default()
    };
    let response: CreateContainerResponse = rpc(
        client,
        "/runtime.v1.RuntimeService/CreateContainer",
        CreateContainerRequest {
            pod_sandbox_id: pod.into(),
            config: Some(config),
            sandbox_config: Some(sandbox.clone()),
        },
    )
    .await?;
    let id = response.container_id;
    let path = Path::new(&sandbox.log_directory).join("reopen/0.log");
    let old = path.with_file_name("0.log.20261222-000001");
    let before_restart = path.with_file_name("0.log.20261222-000002");
    let stopped = path.with_file_name("0.log.20261222-000003");

    expect_error(client, "", tonic::Code::InvalidArgument).await?;
    expect_error(client, "missing", tonic::Code::NotFound).await?;
    expect_error(client, &id, tonic::Code::FailedPrecondition).await?;
    let _: StartContainerResponse = rpc(
        client,
        "/runtime.v1.RuntimeService/StartContainer",
        StartContainerRequest {
            container_id: id.clone(),
        },
    )
    .await?;

    let store = Store::new(state::DIR);
    let initial = store.read(&id)?.ok_or("no container state")?;
    let root = format!("/proc/{}/root/tmp", initial.pid);
    let marker = |n| fs::write(format!("{root}/reopen-{n}"), b"");
    contents(&path, &["before"]).await?;
    fs::rename(&path, &old)?;
    fs::create_dir(&path)?;
    expect_error(client, &id, tonic::Code::Internal).await?;
    marker(1)?;
    let old_contents = contents(&old, &["before", "failed"]).await?;
    fs::remove_dir(&path)?;

    // No output arrives until the marker is set after both replies.
    let mut other = connect().await?;
    let (first, second) = tokio::join!(reopen(client, &id[..8]), reopen(&mut other, &id));
    first?;
    second?;
    if fs::metadata(&path)?.len() != 0 {
        return Err("reopened log is not empty".into());
    }
    marker(2)?;
    let new_contents = contents(&path, &["after"]).await?;
    if fs::read(&old)? != old_contents {
        return Err("old log changed after successful reopen".into());
    }
    println!(
        "cri-stats: ReopenContainerLog old/new logs ok: old {:?}, new {:?}",
        String::from_utf8_lossy(&old_contents),
        String::from_utf8_lossy(&new_contents),
    );

    // This checker is the child of the supervised nokd. Keep the container
    // alive across SIGKILL and let nok-init restore its pipe descriptors.
    let restart = Restart::prepare(client, sandbox, &image).await?;
    let parent = restart.kill_nokd()?;
    while getppid() == Some(parent) {
        tokio::time::sleep(POLL).await;
    }
    *client = connect().await?;
    restart.finish(client).await?;
    let recovered = store.read(&id)?.ok_or("no recovered state")?;
    if (initial.pid, initial.start_time) != (recovered.pid, recovered.start_time) {
        return Err("container process changed on nokd restart".into());
    }
    fs::rename(&path, &before_restart)?;
    reopen(client, &id).await?;
    if fs::metadata(&path)?.len() != 0 {
        return Err("recovered writer did not reopen an empty file".into());
    }
    marker(3)?;
    let recovered_contents = contents(&path, &["recovered"]).await?;
    if fs::read(&old)? != old_contents || fs::read(&before_restart)? != new_contents {
        return Err("rotated logs changed on recovered reopen".into());
    }
    println!(
        "cri-stats: ReopenContainerLog after nokd restart ok: new {:?}",
        String::from_utf8_lossy(&recovered_contents),
    );

    let _: StopContainerResponse = rpc(
        client,
        "/runtime.v1.RuntimeService/StopContainer",
        StopContainerRequest {
            container_id: id.clone(),
            timeout: 0,
        },
    )
    .await?;
    fs::rename(&path, &stopped)?;
    expect_error(client, &id, tonic::Code::FailedPrecondition).await?;
    let _: RemoveContainerResponse = rpc(
        client,
        "/runtime.v1.RuntimeService/RemoveContainer",
        RemoveContainerRequest {
            container_id: id.clone(),
        },
    )
    .await?;
    expect_error(client, &id, tonic::Code::NotFound).await?;
    if path.exists() {
        return Err("failed reopen recreated a stopped or removed log".into());
    }
    Ok(())
}
