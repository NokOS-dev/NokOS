//! [`Info`] as the management API sends it.

use nok_api::v1::{self, ContainerStatus, container};
use nok_runtime::{Exit, Status as RunStatus};

use super::{Info, Network};

/// Bytes of the command shown for one container: a list of many containers
/// must stay far below the clients' message limit.
pub const MAX_COMMAND: usize = 512;

/// The first arguments, as many as fit in [`MAX_COMMAND`] bytes; a cut one
/// ends with `...`.
fn shown(command: &[String]) -> Vec<String> {
    let mut left = MAX_COMMAND;
    let mut shown = Vec::new();
    for arg in command {
        if arg.len() <= left {
            left -= arg.len();
            shown.push(arg.clone());
            continue;
        }
        let mut end = left;
        while !arg.is_char_boundary(end) {
            end -= 1;
        }
        shown.push(format!("{}...", &arg[..end]));
        break;
    }
    shown
}

impl From<Info> for v1::Container {
    fn from(info: Info) -> Self {
        let status = match info.status {
            RunStatus::Created => ContainerStatus::Created,
            RunStatus::Running => ContainerStatus::Running,
            RunStatus::Stopped => ContainerStatus::Exited,
        };
        let exit = info.exit.map(|exit| match exit {
            Exit::Code(code) => container::Exit::ExitCode(code),
            Exit::Signal(signal) => container::Exit::Signal(signal),
            Exit::Unknown => container::Exit::Unknown(true),
        });
        let network = match info.network {
            Network::None => v1::Network::None,
            Network::Host => v1::Network::Host,
        };
        v1::Container {
            command: shown(&info.command),
            id: info.id,
            image: info.image,
            status: status as i32,
            pid: info.pid,
            created: info.created,
            started: info.started.unwrap_or_default(),
            finished: info.finished.unwrap_or_default(),
            exit,
            oom_killed: info.oom_killed,
            network: network as i32,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_commands_are_cut() {
        let short = vec!["sh".to_owned(), "-c".to_owned()];
        assert_eq!(shown(&short), short);
        let long = vec!["a".repeat(500), "가".repeat(10), "never".to_owned()];
        let cut = shown(&long);
        assert_eq!(cut.len(), 2);
        assert_eq!(cut[1], format!("{}...", "가".repeat(4)));
    }

    #[test]
    fn an_exited_container_has_its_exit() {
        let info = Info {
            id: "a".into(),
            image: "busybox".into(),
            status: RunStatus::Stopped,
            pid: 9,
            created: 1,
            started: Some(2),
            finished: Some(3),
            exit: Some(Exit::Signal(9)),
            oom_killed: true,
            command: vec!["sleep".into()],
            network: Network::Host,
        };
        let c = v1::Container::from(info);
        assert_eq!(c.status, ContainerStatus::Exited as i32);
        assert_eq!(c.exit, Some(container::Exit::Signal(9)));
        assert_eq!((c.started, c.finished), (2, 3));
        assert_eq!(c.network, v1::Network::Host as i32);
    }
}
