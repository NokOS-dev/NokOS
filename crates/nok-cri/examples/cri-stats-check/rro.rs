//! Exercise CRI read-only mounts against a private source in the test guest.

use std::fs;
use std::path::Path;

use nok_cri::v1::*;
use rustix::mount::{MountFlags, UnmountFlags, mount, unmount};
use tonic::Code;
use tonic::client::Grpc;
use tonic::transport::Channel;

use super::linux::{Result, rpc};

const TARGET: &str = "/rro-check";
const PRIVATE: MountPropagation = MountPropagation::PropagationPrivate;

pub(super) async fn check(
    client: &mut Grpc<Channel>,
    pod: &str,
    sandbox: &PodSandboxConfig,
    image: &ImageSpec,
) -> Result<()> {
    let status: StatusResponse = rpc(
        client,
        "/runtime.v1.RuntimeService/Status",
        StatusRequest { verbose: false },
    )
    .await?;
    if !status.runtime_handlers.iter().any(|handler| {
        handler.name.is_empty()
            && handler
                .features
                .as_ref()
                .is_some_and(|features| features.recursive_read_only_mounts)
    }) {
        return Err(
            "default CRI runtime handler does not advertise recursive read-only mounts".into(),
        );
    }

    println!("cri-stats: default runtime handler advertises recursive read-only mounts");

    let source = format!("/tmp/nok-cri-rro-{}", std::process::id());
    let root = Path::new(&source);
    let nested = root.join("nested");
    fs::create_dir(root)?;
    let mut mounted = false;
    let mut containers = Vec::new();

    let checked: Result<()> = async {
        fs::create_dir(&nested)?;
        mount(
            "tmpfs",
            nested.as_path(),
            "tmpfs",
            MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC,
            c"size=1m,mode=0755",
        )?;
        mounted = true;
        let request = |name: &str, readonly, recursive_read_only, propagation: MountPropagation| {
            CreateContainerRequest {
                pod_sandbox_id: pod.into(),
                config: Some(ContainerConfig {
                    metadata: Some(ContainerMetadata {
                        name: name.into(),
                        ..Default::default()
                    }),
                    image: Some(image.clone()),
                    command: vec!["/bin/check".into(), "payload".into(), "sleep".into()],
                    log_path: format!("{name}.log"),
                    mounts: vec![Mount {
                        host_path: source.clone(),
                        container_path: TARGET.into(),
                        readonly,
                        recursive_read_only,
                        propagation: propagation as i32,
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
                sandbox_config: Some(sandbox.clone()),
            }
        };

        for (name, readonly, propagation) in [
            ("rro-without-ro", false, PRIVATE),
            (
                "rro-host-to-container",
                true,
                MountPropagation::PropagationHostToContainer,
            ),
            (
                "rro-bidirectional",
                true,
                MountPropagation::PropagationBidirectional,
            ),
        ] {
            let reply: std::result::Result<CreateContainerResponse, _> = rpc(
                client,
                "/runtime.v1.RuntimeService/CreateContainer",
                request(name, readonly, true, propagation),
            )
            .await;
            match reply {
                Err(error) if error.code() == Code::InvalidArgument => {
                    println!("cri-stats: {name} rejected with InvalidArgument");
                }
                Err(error) => {
                    return Err(format!("{name}: expected InvalidArgument, got {error}").into());
                }
                Ok(created) => {
                    containers.push(created.container_id);
                    return Err(format!("{name}: CreateContainer unexpectedly succeeded").into());
                }
            }
        }

        for (name, recursive) in [("rro-on", true), ("rro-off", false)] {
            let create = request(name, true, recursive, PRIVATE);
            let created: CreateContainerResponse =
                rpc(client, "/runtime.v1.RuntimeService/CreateContainer", create).await?;
            let id = created.container_id;
            containers.push(id.clone());
            let _: StartContainerResponse = rpc(
                client,
                "/runtime.v1.RuntimeService/StartContainer",
                StartContainerRequest {
                    container_id: id.clone(),
                },
            )
            .await?;
            let reply: ContainerStatusResponse = rpc(
                client,
                "/runtime.v1.RuntimeService/ContainerStatus",
                ContainerStatusRequest {
                    container_id: id,
                    verbose: false,
                },
            )
            .await?;
            let status = reply
                .status
                .ok_or_else(|| format!("{name}: missing ContainerStatus"))?;
            let reported = status.mounts.iter().find(|m| m.container_path == TARGET);
            if !reported.is_some_and(|m| {
                m.host_path == source
                    && m.readonly
                    && m.recursive_read_only == recursive
                    && m.propagation == PRIVATE as i32
            }) {
                return Err(
                    format!("{name}: unexpected ContainerStatus mount {reported:?}").into(),
                );
            }
            println!(
                "cri-stats: {name} ContainerStatus readonly=true recursive_read_only={recursive} propagation=private"
            );
        }

        // The source must still be writable on the host with both binds active.
        // The payload reads these files to confirm that both paths see this source.
        fs::write(root.join("from-host"), b"host root")?;
        fs::write(nested.join("from-host"), b"host tmpfs")?;
        let cases = [
            ("rro-probe", "root=EROFS nested=EROFS"),
            ("ro-probe", "root=EROFS nested=writable"),
        ];
        for (id, (mode, expected)) in containers.iter().zip(cases) {
            let reply: ExecSyncResponse = rpc(
                client,
                "/runtime.v1.RuntimeService/ExecSync",
                ExecSyncRequest {
                    container_id: id.clone(),
                    cmd: vec!["/bin/check".into(), "payload".into(), mode.into()],
                    timeout: 5,
                },
            )
            .await?;
            let output = std::str::from_utf8(&reply.stdout)?.trim();
            if reply.exit_code != 0 || !reply.stderr.is_empty() || output != expected {
                return Err(format!(
                    "{mode}: expected {expected}, got exit {} stdout {output:?} stderr {:?}",
                    reply.exit_code,
                    String::from_utf8_lossy(&reply.stderr)
                )
                .into());
            }
            println!("cri-stats: {mode} {output}");
        }
        if fs::read(nested.join("ro-probe"))? != b"ro-probe"
            || nested.join("rro-probe").try_exists()?
            || root.join("ro-probe").try_exists()?
            || root.join("rro-probe").try_exists()?
        {
            return Err("unexpected probe files on the host source".into());
        }
        println!("cri-stats: host source and nested tmpfs still writable");
        Ok(())
    }
    .await;

    let mut removed = Ok(());
    for id in containers {
        let result: std::result::Result<RemoveContainerResponse, _> = rpc(
            client,
            "/runtime.v1.RuntimeService/RemoveContainer",
            RemoveContainerRequest { container_id: id },
        )
        .await;
        if let Err(error) = result {
            eprintln!("cri-stats: RRO container cleanup: {error}");
            removed = Err(error);
        }
    }
    let cleaned = (|| -> Result<()> {
        if mounted {
            unmount(nested.as_path(), UnmountFlags::empty())?;
        }
        fs::remove_dir_all(root)?;
        Ok(())
    })();
    if let Err(error) = &cleaned {
        eprintln!("cri-stats: RRO source cleanup: {error}");
    }
    checked?;
    removed?;
    cleaned?;
    println!("cri-stats: recursive read-only mounts ok");
    Ok(())
}
