//! Debug containers: `pull`, `run`, `ps`, `stop`, `rm` and container logs
//! (WBS 2.13).

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use clap::{Args, ValueEnum};
use nok_api::v1::management_service_client::ManagementServiceClient;
use nok_api::v1::{
    Container, ContainerLogsRequest, ContainerStatus, ListContainersRequest, Network,
    PullImageRequest, RemoveContainerRequest, RunContainerRequest, StopContainerRequest, container,
};
use tonic::transport::Channel;

use crate::client::{Error, answer};

/// Downloading and unpacking a large image can take long.
const PULL_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// How often `stop` looks whether the container has stopped.
const STOP_POLL: Duration = Duration::from_millis(500);
/// Past the node's SIGKILL, for the kill to take effect.
const STOP_GRACE: Duration = Duration::from_secs(10);
/// Names that `nokctl logs` takes for the node's own logs.
pub const SYSTEM_LOGS: [&str; 3] = ["kernel", "nok-init", "nokd"];
const MAX_ID: usize = 64;

type Client = ManagementServiceClient<Channel>;

/// The rule of the node (nok-runtime `check_id`).
pub fn container_id(text: &str) -> Result<String, String> {
    let ok = !text.is_empty()
        && text.len() <= MAX_ID
        && text != "."
        && text != ".."
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
    if ok {
        Ok(text.to_owned())
    } else {
        Err(format!("use 1 to {MAX_ID} of A-Z a-z 0-9 _ . -"))
    }
}

/// A container ID that is not the name of a node log.
fn new_id(text: &str) -> Result<String, String> {
    if SYSTEM_LOGS.contains(&text) {
        return Err(format!("{text} is the name of a node log"));
    }
    container_id(text)
}

/// Bytes, with an optional binary suffix: `512k`, `64m`, `1g`.
fn bytes(text: &str) -> Result<u64, String> {
    let lower = text.to_ascii_lowercase();
    let (number, shift) = match lower.trim_end_matches(['i', 'b']).char_indices().last() {
        Some((at, 'k')) => (&lower[..at], 10),
        Some((at, 'm')) => (&lower[..at], 20),
        Some((at, 'g')) => (&lower[..at], 30),
        _ => (lower.as_str(), 0),
    };
    number
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(1 << shift))
        .ok_or_else(|| "use bytes, or a number with k, m or g".to_owned())
}

/// CPUs such as `0.5` or `2`, in thousandths.
fn cpus(text: &str) -> Result<u32, String> {
    let cpus: f64 = text.parse().map_err(|_| "use a number such as 0.5")?;
    let millis = (cpus * 1000.0).round();
    if !(1.0..=1_000_000.0).contains(&millis) {
        return Err("use 0.001 to 1000 CPUs".to_owned());
    }
    Ok(millis as u32)
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum NetworkArg {
    /// Only the loopback interface.
    None,
    /// The node's network.
    Host,
}

#[derive(Debug, Args)]
pub struct RunArgs {
    /// Container ID [default: debug-<random>]
    #[arg(long, value_parser = new_id)]
    name: Option<String>,
    /// KEY=VALUE, over the image's environment. May be repeated.
    #[arg(long = "env", short = 'e')]
    env: Vec<String>,
    /// uid or uid:gid [default: the image's user]
    #[arg(long, short = 'u')]
    user: Option<String>,
    /// Memory limit, such as 256m.
    #[arg(long, value_parser = bytes)]
    memory: Option<u64>,
    /// CPU limit, such as 0.5.
    #[arg(long, value_parser = cpus)]
    cpus: Option<u32>,
    /// Most processes at once.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    pids: Option<u32>,
    #[arg(long, value_enum, default_value = "none")]
    network: NetworkArg,
    /// A pulled image.
    image: String,
    /// The command, in place of the image's Cmd.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    args: Vec<String>,
}

/// `debug-` and 8 hexadecimal digits from the clock and the process.
fn random_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos() ^ (d.as_secs() as u32));
    format!("debug-{:08x}", nanos ^ std::process::id().rotate_left(16))
}

pub async fn pull(client: &mut Client, image: String) -> Result<String, Error> {
    let mut stream = answer(client.pull_image(PullImageRequest { image }))
        .await
        .map_err(Error::of_change)?
        .into_inner();
    let pulled = match tokio::time::timeout(PULL_TIMEOUT, stream.message()).await {
        Ok(message) => message.map_err(|s| Error::from(s).of_change())?,
        Err(_) => return Err(Error::Timeout(PULL_TIMEOUT).of_change()),
    };
    let pulled = pulled.ok_or_else(|| {
        Error::Connection("the node ended the pull without an answer".into()).of_change()
    })?;
    Ok(format!("{}: pulled {}", pulled.image, pulled.digest))
}

pub async fn run(client: &mut Client, args: RunArgs) -> Result<String, Error> {
    let id = args.name.unwrap_or_else(random_id);
    let network = match args.network {
        NetworkArg::None => Network::None,
        NetworkArg::Host => Network::Host,
    };
    let request = RunContainerRequest {
        id: id.clone(),
        image: args.image,
        args: args.args,
        env: args.env,
        user: args.user.unwrap_or_default(),
        memory_bytes: args.memory.unwrap_or_default(),
        cpu_millis: args.cpus.unwrap_or_default(),
        pids: args.pids.unwrap_or_default(),
        network: network as i32,
    };
    answer(client.run_container(request))
        .await
        .map_err(Error::of_change)?;
    Ok(id)
}

pub async fn list(client: &mut Client) -> Result<Vec<Container>, Error> {
    let list = answer(client.list_containers(ListContainersRequest {})).await?;
    Ok(list.into_inner().containers)
}

/// `running`, `exited (0)`, `exited (signal 9, out of memory)`...
pub fn status(c: &Container) -> String {
    let exit = match &c.exit {
        Some(container::Exit::ExitCode(code)) => code.to_string(),
        Some(container::Exit::Signal(signal)) => format!("signal {signal}"),
        Some(container::Exit::Unknown(_)) | None => "unknown".to_owned(),
    };
    let oom = if c.oom_killed { ", out of memory" } else { "" };
    match ContainerStatus::try_from(c.status) {
        Ok(ContainerStatus::Created) => "created".to_owned(),
        Ok(ContainerStatus::Running) => "running".to_owned(),
        Ok(ContainerStatus::Exited) => format!("exited ({exit}{oom})"),
        _ => "unknown".to_owned(),
    }
}

/// A table with a header; cells are made printable by the caller's
/// `print`.
pub fn table(containers: &[Container]) -> Vec<Vec<String>> {
    let mut rows = vec![vec![
        "CONTAINER".to_owned(),
        "IMAGE".to_owned(),
        "STATUS".to_owned(),
        "PID".to_owned(),
        "COMMAND".to_owned(),
    ]];
    for c in containers {
        rows.push(vec![
            c.id.clone(),
            if c.image.is_empty() {
                "-".to_owned()
            } else {
                c.image.clone()
            },
            status(c),
            c.pid.to_string(),
            c.command.join(" "),
        ]);
    }
    rows
}

/// Columns padded to the widest cell; the last is not padded.
pub fn columns(rows: &[Vec<String>]) -> Vec<String> {
    let count = rows.iter().map(Vec::len).max().unwrap_or(0);
    let widths: Vec<usize> = (0..count)
        .map(|i| {
            rows.iter()
                .filter_map(|r| r.get(i))
                .map(|c| c.chars().count())
                .max()
                .unwrap_or(0)
        })
        .collect();
    rows.iter()
        .map(|row| {
            let last = row.len().saturating_sub(1);
            let cells: Vec<String> = row
                .iter()
                .enumerate()
                .map(|(i, cell)| {
                    if i == last {
                        cell.clone()
                    } else {
                        format!("{cell:<w$}", w = widths[i])
                    }
                })
                .collect();
            cells.join("  ")
        })
        .collect()
}

/// Asks the node to stop the container and waits until it has.
pub async fn stop(client: &mut Client, id: String, timeout: u32) -> Result<String, Error> {
    let request = StopContainerRequest {
        id: id.clone(),
        timeout_seconds: timeout,
    };
    answer(client.stop_container(request))
        .await
        .map_err(Error::of_change)?;
    let seconds = if timeout == 0 { 10 } else { timeout };
    let wait = Duration::from_secs(u64::from(seconds)) + STOP_GRACE;
    let deadline = Instant::now() + wait;
    loop {
        let found = list(client).await?.into_iter().find(|c| c.id == id);
        match found {
            Some(c) if c.status == ContainerStatus::Exited as i32 => {
                return Ok(format!("{id}: {}", status(&c)));
            }
            None => return Ok(format!("{id}: gone")),
            Some(_) if Instant::now() >= deadline => return Err(Error::Timeout(wait)),
            Some(_) => tokio::time::sleep(STOP_POLL).await,
        }
    }
}

pub async fn remove(client: &mut Client, id: String) -> Result<String, Error> {
    let request = RemoveContainerRequest { id: id.clone() };
    answer(client.remove_container(request))
        .await
        .map_err(Error::of_change)?;
    Ok(format!("{id}: removed"))
}

/// The container's past lines and, with `follow`, new ones as they come.
pub async fn logs(
    client: &mut Client,
    id: String,
    tail: u32,
    follow: bool,
    mut print: impl FnMut(&str) -> Result<(), Error>,
) -> Result<(), Error> {
    let request = ContainerLogsRequest {
        id,
        tail_lines: tail,
        follow,
    };
    let mut stream = answer(client.container_logs(request)).await?.into_inner();
    loop {
        let message = if follow {
            stream.message().await?
        } else {
            answer(stream.message()).await?
        };
        match message {
            Some(message) => print(&message.line)?,
            None => return Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_follow_the_node_rule_and_avoid_log_names() {
        assert!(new_id("web-1.a_b").is_ok());
        for bad in ["", ".", "..", "a/b", "a b", "nokd", "kernel", "nok-init"] {
            assert!(new_id(bad).is_err(), "{bad}");
        }
        assert!(new_id(&"a".repeat(65)).is_err());
        assert!(container_id(&random_id()).is_ok());
    }

    #[test]
    fn sizes_and_cpus() {
        assert_eq!(bytes("1024").unwrap(), 1024);
        assert_eq!(bytes("64m").unwrap(), 64 << 20);
        assert_eq!(bytes("64Mi").unwrap(), 64 << 20);
        assert_eq!(bytes("1G").unwrap(), 1 << 30);
        assert_eq!(bytes("2KiB").unwrap(), 2048);
        for bad in ["", "m", "-1", "1.5g", "99999999999g", "1t"] {
            assert!(bytes(bad).is_err(), "{bad}");
        }
        assert_eq!(cpus("0.5").unwrap(), 500);
        assert_eq!(cpus("2").unwrap(), 2000);
        for bad in ["0", "-1", "abc", "0.0001", "NaN"] {
            assert!(cpus(bad).is_err(), "{bad}");
        }
    }

    fn container(id: &str, status: ContainerStatus, exit: Option<container::Exit>) -> Container {
        Container {
            id: id.into(),
            image: "docker.io/library/busybox:1".into(),
            status: status as i32,
            pid: 7,
            exit,
            command: vec!["sleep".into(), "60".into()],
            ..Container::default()
        }
    }

    #[test]
    fn the_table_lines_up() {
        let mut oom = container(
            "b",
            ContainerStatus::Exited,
            Some(container::Exit::Signal(9)),
        );
        oom.oom_killed = true;
        let rows = table(&[
            container("a-long-name", ContainerStatus::Running, None),
            oom,
            container(
                "c",
                ContainerStatus::Exited,
                Some(container::Exit::ExitCode(7)),
            ),
        ]);
        let lines = columns(&rows);
        assert_eq!(
            lines,
            [
                "CONTAINER    IMAGE                        STATUS                            PID  COMMAND",
                "a-long-name  docker.io/library/busybox:1  running                           7    sleep 60",
                "b            docker.io/library/busybox:1  exited (signal 9, out of memory)  7    sleep 60",
                "c            docker.io/library/busybox:1  exited (7)                        7    sleep 60",
            ]
        );
    }
}
