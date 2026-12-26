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

const CASES: [(&str, bool, &str, &str); 2] = [
    ("rro-on", true, "rro-probe", "root=EROFS nested=EROFS"),
    ("rro-off", false, "ro-probe", "root=EROFS nested=writable"),
];

pub(super) struct Fixture {
    source: String,
    mounted: bool,
    containers: Vec<String>,
}

pub(super) async fn start(
    client: &mut Grpc<Channel>,
    pod: &str,
    sandbox: &PodSandboxConfig,
    image: &ImageSpec,
) -> Result<Fixture> {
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
    let mut fixture = Fixture {
        source: source.clone(),
        mounted: false,
        containers: Vec::new(),
    };

    let checked: Result<()> = async {
        fs::create_dir(&nested)?;
        mount(
            "tmpfs",
            nested.as_path(),
            "tmpfs",
            MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC,
            c"size=1m,mode=0755",
        )?;
        fixture.mounted = true;
        let request = |name: &str, readonly, recursive_read_only, propagation: MountPropagation| {
            CreateContainerRequest {
                pod_sandbox_id: pod.into(),
                config: Some(ContainerConfig {
                    metadata: Some(ContainerMetadata {
                        name: name.into(),
                        ..Default::default()
                    }),
                    image: Some(image.clone()),
                    command: vec!["/bin/check".into(), "payload".into(), "rro-idle".into()],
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
                    fixture.containers.push(created.container_id);
                    return Err(format!("{name}: CreateContainer unexpectedly succeeded").into());
                }
            }
        }

        // A second, writable bind in the same target tree is incompatible.
        // Reuse the same metadata for the valid request to check rollback.
        let mut overlapping = request(CASES[0].0, true, true, PRIVATE);
        overlapping
            .config
            .as_mut()
            .ok_or("missing fixture container")?
            .mounts
            .push(Mount {
                host_path: nested.to_string_lossy().into_owned(),
                container_path: format!("{TARGET}/nested"),
                propagation: PRIVATE as i32,
                ..Default::default()
            });
        let reply: std::result::Result<CreateContainerResponse, _> = rpc(
            client,
            "/runtime.v1.RuntimeService/CreateContainer",
            overlapping,
        )
        .await;
        match reply {
            Err(error)
                if error
                    .message()
                    .contains("must stay private and recursively read-only") =>
            {
                println!("cri-stats: overlapping writable bind rejected");
            }
            Err(error) => {
                return Err(format!("expected writable overlap rejection, got {error}").into());
            }
            Ok(created) => {
                fixture.containers.push(created.container_id);
                return Err("writable overlap unexpectedly succeeded".into());
            }
        }

        for (name, recursive, _, _) in CASES {
            let create = request(name, true, recursive, PRIVATE);
            let created: CreateContainerResponse =
                rpc(client, "/runtime.v1.RuntimeService/CreateContainer", create).await?;
            let id = created.container_id;
            fixture.containers.push(id.clone());
            let _: StartContainerResponse = rpc(
                client,
                "/runtime.v1.RuntimeService/StartContainer",
                StartContainerRequest { container_id: id },
            )
            .await?;
        }
        fixture.check(client, "before nokd restart").await
    }
    .await;
    if let Err(error) = checked {
        let _ = fixture.remove(client).await;
        return Err(error);
    }
    Ok(fixture)
}

impl Fixture {
    pub(super) async fn check_recovered(&self, client: &mut Grpc<Channel>) -> Result<()> {
        self.check(client, "after nokd restart").await
    }

    async fn check(&self, client: &mut Grpc<Channel>, phase: &str) -> Result<()> {
        let root = Path::new(&self.source);
        let nested = root.join("nested");
        // Write with both binds active. Each payload reads these files to verify
        // that both mount levels see the same source.
        fs::write(root.join("from-host"), b"host root")?;
        fs::write(nested.join("from-host"), b"host tmpfs")?;
        for (id, (name, recursive, mode, expected)) in self.containers.iter().zip(CASES) {
            let reply: ContainerStatusResponse = rpc(
                client,
                "/runtime.v1.RuntimeService/ContainerStatus",
                ContainerStatusRequest {
                    container_id: id.clone(),
                    verbose: false,
                },
            )
            .await?;
            let status = reply
                .status
                .ok_or_else(|| format!("{name} {phase}: missing ContainerStatus"))?;
            let reported = status.mounts.iter().find(|m| m.container_path == TARGET);
            if status.id != *id || status.state() != ContainerState::ContainerRunning {
                return Err(format!(
                    "{name} {phase}: expected the original container {id} to be running"
                )
                .into());
            }
            if !reported.is_some_and(|m| {
                m.host_path == self.source
                    && m.readonly
                    && m.recursive_read_only == recursive
                    && m.propagation == PRIVATE as i32
            }) {
                return Err(format!(
                    "{name} {phase}: unexpected ContainerStatus mount {reported:?}"
                )
                .into());
            }
            println!(
                "cri-stats: {name} {phase} ContainerStatus readonly=true recursive_read_only={recursive} propagation=private"
            );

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
                    "{mode} {phase}: expected {expected}, got exit {} stdout {output:?} stderr {:?}",
                    reply.exit_code,
                    String::from_utf8_lossy(&reply.stderr)
                )
                .into());
            }
            println!("cri-stats: {mode} {phase} {output}");
        }
        let control_file = nested.join("ro-probe");
        if fs::read(&control_file)? != b"ro-probe"
            || nested.join("rro-probe").try_exists()?
            || root.join("ro-probe").try_exists()?
            || root.join("rro-probe").try_exists()?
        {
            return Err(format!("unexpected probe files on the host source {phase}").into());
        }
        // Each phase must create a fresh file through the ordinary RO bind.
        fs::remove_file(control_file)?;
        println!("cri-stats: host source and nested tmpfs still writable {phase}");
        Ok(())
    }

    pub(super) async fn remove(self, client: &mut Grpc<Channel>) -> Result<()> {
        let root = Path::new(&self.source);
        let nested = root.join("nested");
        let mut removed = Ok(());
        for id in self.containers {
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
            if self.mounted {
                unmount(nested.as_path(), UnmountFlags::empty())?;
            }
            fs::remove_dir_all(root)?;
            Ok(())
        })();
        if let Err(error) = &cleaned {
            eprintln!("cri-stats: RRO source cleanup: {error}");
        }
        removed?;
        cleaned
    }
}
