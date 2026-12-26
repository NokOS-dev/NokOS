//! Check the first process, ExecSync and the CRI record on both sides of the
//! log fixture's restart.

use std::fs;
use std::path::Path;
use std::time::Duration;

use nok_common::proc_stat::read_start_time;
use nok_cri::v1::*;
use nok_runtime::state::{self, Store};
use tonic::client::Grpc;
use tonic::transport::Channel;

use super::linux::{POLL, Result, rpc};

const UID: i64 = 1000;
const GID: i64 = 1000;
const REQUESTED_GROUP: i64 = 1234;
const IMAGE_GROUP: i64 = 50000;
const BEFORE: &str = "before restart";
const AFTER: &str = "after restart";
const CASES: [(SupplementalGroupsPolicy, &[i64]); 2] = [
    (
        SupplementalGroupsPolicy::Merge,
        &[GID, REQUESTED_GROUP, IMAGE_GROUP],
    ),
    (SupplementalGroupsPolicy::Strict, &[GID, REQUESTED_GROUP]),
];

pub(super) struct Fixture {
    id: String,
    policy: SupplementalGroupsPolicy,
    groups: &'static [i64],
    pid: u32,
    start_time: u64,
}

pub(super) async fn start(
    client: &mut Grpc<Channel>,
    pod: &str,
    sandbox: &PodSandboxConfig,
    image: &ImageSpec,
) -> Result<Vec<Fixture>> {
    check_feature(client, BEFORE).await?;
    let mut fixtures = Vec::new();
    for (policy, groups) in CASES {
        let name = format!("groups-{}", policy.as_str_name().to_ascii_lowercase());
        let log_path = format!("{name}/0.log");
        let log = Path::new(&sandbox.log_directory).join(&log_path);
        let config = ContainerConfig {
            metadata: Some(ContainerMetadata {
                name,
                ..Default::default()
            }),
            image: Some(image.clone()),
            command: vec!["/bin/check".into(), "payload".into(), "groups-init".into()],
            log_path,
            linux: Some(LinuxContainerConfig {
                security_context: Some(LinuxContainerSecurityContext {
                    // The primary GID is resolved from the fixture's passwd entry.
                    run_as_user: Some(Int64Value { value: UID }),
                    supplemental_groups: vec![REQUESTED_GROUP],
                    supplemental_groups_policy: policy as i32,
                    seccomp: Some(SecurityProfile {
                        profile_type: security_profile::ProfileType::RuntimeDefault as i32,
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let created: CreateContainerResponse = rpc(
            client,
            "/runtime.v1.RuntimeService/CreateContainer",
            CreateContainerRequest {
                pod_sandbox_id: pod.into(),
                config: Some(config),
                sandbox_config: Some(sandbox.clone()),
            },
        )
        .await?;
        let id = created.container_id;
        let _: StartContainerResponse = rpc(
            client,
            "/runtime.v1.RuntimeService/StartContainer",
            StartContainerRequest {
                container_id: id.clone(),
            },
        )
        .await?;
        // Start returns before init applies credentials and execs the workload.
        wait_for_workload(&log).await?;
        let (pid, start_time) = identity(&id)?;
        let fixture = Fixture {
            id,
            policy,
            groups,
            pid,
            start_time,
        };
        fixture.check(client, BEFORE).await?;
        fixtures.push(fixture);
    }
    Ok(fixtures)
}

pub(super) async fn check_recovered(
    client: &mut Grpc<Channel>,
    fixtures: &[Fixture],
) -> Result<()> {
    check_feature(client, AFTER).await?;
    for fixture in fixtures {
        fixture.check(client, AFTER).await?;
    }
    Ok(())
}

async fn check_feature(client: &mut Grpc<Channel>, phase: &str) -> Result<()> {
    let status: StatusResponse = rpc(
        client,
        "/runtime.v1.RuntimeService/Status",
        StatusRequest { verbose: false },
    )
    .await?;
    if !status
        .features
        .is_some_and(|features| features.supplemental_groups_policy)
    {
        return Err(format!("SupplementalGroupsPolicy not advertised {phase}").into());
    }
    println!("cri-stats: SupplementalGroupsPolicy advertised {phase}");
    Ok(())
}

async fn wait_for_workload(log: &Path) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let ready = match fs::read_to_string(log) {
                Ok(contents) => contents.lines().any(|line| {
                    line.split_once(' ')
                        .is_some_and(|(_, text)| text == "stdout F groups ready")
                }),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                Err(error) => return Err(error.into()),
            };
            if ready {
                return Ok(());
            }
            tokio::time::sleep(POLL).await;
        }
    })
    .await
    .map_err(|_| format!("{}: groups workload did not start", log.display()))?
}

fn identity(id: &str) -> Result<(u32, u64)> {
    let process = Store::new(state::DIR)
        .read(id)?
        .ok_or_else(|| format!("missing runtime state for {id}"))?;
    Ok((process.pid, process.start_time))
}

fn numbers(status: &str, field: &str) -> Result<Vec<i64>> {
    let value = status
        .lines()
        .find_map(|line| line.strip_prefix(field))
        .ok_or_else(|| format!("missing {field} in process status"))?;
    Ok(value
        .split_ascii_whitespace()
        .map(str::parse)
        .collect::<std::result::Result<_, _>>()?)
}

impl Fixture {
    fn check_process_groups(&self, status: &str, source: &str) -> Result<()> {
        let uids = numbers(status, "Uid:")?;
        let gids = numbers(status, "Gid:")?;
        let mut groups = numbers(status, "Groups:")?;
        groups.sort_unstable();
        if uids != [UID; 4] || gids != [GID; 4] || groups.as_slice() != self.groups {
            return Err(format!(
                "{source}: expected UID {UID}, GID {GID}, groups {:?}; got UID {uids:?}, GID {gids:?}, groups {groups:?}",
                self.groups
            )
            .into());
        }
        Ok(())
    }

    async fn check(&self, client: &mut Grpc<Channel>, phase: &str) -> Result<()> {
        let policy = self.policy.as_str_name();
        let context = format!("{policy} {phase}");
        let expected = (self.pid, self.start_time);
        let current = identity(&self.id)?;
        if current != expected {
            return Err(format!(
                "{context}: first process changed from {expected:?} to {current:?}"
            )
            .into());
        }
        let first = fs::read_to_string(format!("/proc/{}/status", self.pid))?;
        if read_start_time(self.pid) != Some(self.start_time)
            || numbers(&first, "NSpid:")?.last() != Some(&1)
        {
            return Err(format!(
                "{context}: PID {} is no longer the original container init",
                self.pid
            )
            .into());
        }
        self.check_process_groups(&first, &format!("{context} first process"))?;

        let reply: ExecSyncResponse = rpc(
            client,
            "/runtime.v1.RuntimeService/ExecSync",
            ExecSyncRequest {
                container_id: self.id.clone(),
                cmd: vec!["/bin/check".into(), "payload".into(), "groups".into()],
                timeout: 5,
            },
        )
        .await?;
        if reply.exit_code != 0 || !reply.stderr.is_empty() {
            return Err(format!(
                "{context}: ExecSync exited {} with stderr {:?}",
                reply.exit_code,
                String::from_utf8_lossy(&reply.stderr)
            )
            .into());
        }
        self.check_process_groups(
            std::str::from_utf8(&reply.stdout)?,
            &format!("{context} ExecSync"),
        )?;

        let reply: ContainerStatusResponse = rpc(
            client,
            "/runtime.v1.RuntimeService/ContainerStatus",
            ContainerStatusRequest {
                container_id: self.id.clone(),
                verbose: false,
            },
        )
        .await?;
        let status = reply
            .status
            .ok_or_else(|| format!("{context}: no ContainerStatus"))?;
        if status.id != self.id || status.state() != ContainerState::ContainerRunning {
            return Err(format!("{context}: unexpected ContainerStatus {status:?}").into());
        }
        let mut user = status
            .user
            .and_then(|user| user.linux)
            .ok_or_else(|| format!("{context}: no Linux ContainerStatus.User"))?;
        user.supplemental_groups.sort_unstable();
        if (user.uid, user.gid) != (UID, GID) || user.supplemental_groups.as_slice() != self.groups
        {
            return Err(format!(
                "{context}: expected ContainerStatus.User UID {UID}, GID {GID}, groups {:?}; got {user:?}",
                self.groups
            )
            .into());
        }
        println!(
            "cri-stats: SupplementalGroupsPolicy {policy} {phase} ok pid={} start_ticks={} uid={UID} gid={GID} groups={:?}",
            self.pid, self.start_time, self.groups
        );
        Ok(())
    }
}
