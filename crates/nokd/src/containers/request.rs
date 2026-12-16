//! Checks the requests of clients before anything is done (issue #82 §1).

use std::time::Duration;

use nok_api::v1::{self, RunContainerRequest};
use nok_image::reference::Reference;
use serde::{Deserialize, Serialize};

use super::ContainerError;

/// Arguments and environment entries, each.
pub const MAX_ITEMS: usize = 256;
pub const MAX_ITEM: usize = 4096;
/// Smaller limits kill the container before it starts.
pub const MIN_MEMORY: u64 = 4 << 20;
pub const MAX_CPU_MILLIS: u32 = 1_000_000;
/// The kernel's `pid_max` limit.
pub const MAX_PIDS: u32 = 1 << 22;
pub const DEFAULT_STOP: Duration = Duration::from_secs(10);
pub const MAX_STOP: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Network {
    /// Only the loopback interface (#52 decision 5).
    #[default]
    None,
    /// The node's network.
    Host,
}

/// A checked [`RunContainerRequest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunSpec {
    pub id: String,
    pub image: Reference,
    /// Replaces the image's Cmd when not empty.
    pub args: Vec<String>,
    pub env: Vec<String>,
    /// `None`: the image's user.
    pub user: Option<(u32, u32)>,
    pub memory_bytes: Option<u64>,
    pub cpu_millis: Option<u32>,
    pub pids: Option<u32>,
    pub network: Network,
}

fn invalid(message: impl Into<String>) -> ContainerError {
    ContainerError::Invalid(message.into())
}

pub fn image(text: &str) -> Result<Reference, ContainerError> {
    Reference::parse(text).map_err(|e| invalid(format!("image {text:?}: {e}")))
}

pub fn id(text: &str) -> Result<String, ContainerError> {
    nok_runtime::config::check_id(text).map_err(|e| invalid(e.to_string()))?;
    Ok(text.to_owned())
}

fn items(what: &str, list: &[String]) -> Result<(), ContainerError> {
    if list.len() > MAX_ITEMS {
        return Err(invalid(format!("at most {MAX_ITEMS} {what}")));
    }
    if list
        .iter()
        .any(|item| item.len() > MAX_ITEM || item.contains('\0'))
    {
        return Err(invalid(format!(
            "{what}: each at most {MAX_ITEM} bytes, without NUL"
        )));
    }
    Ok(())
}

/// `uid` or `uid:gid`; the gid defaults to the uid.
pub fn user(text: &str) -> Result<Option<(u32, u32)>, ContainerError> {
    if text.is_empty() {
        return Ok(None);
    }
    let number = |s: &str| {
        let digits = !s.is_empty() && s.len() <= 10 && s.bytes().all(|b| b.is_ascii_digit());
        digits.then(|| s.parse::<u32>().ok()).flatten()
    };
    let (uid, gid) = match text.split_once(':') {
        Some((uid, gid)) => (number(uid), number(gid)),
        None => (number(text), number(text)),
    };
    match (uid, gid) {
        (Some(uid), Some(gid)) => Ok(Some((uid, gid))),
        _ => Err(invalid(format!(
            "user {text:?}: use uid or uid:gid in numbers"
        ))),
    }
}

/// 0 means no limit.
fn limit<T: PartialOrd + Default + Copy + std::fmt::Display>(
    what: &str,
    value: T,
    (min, max): (T, T),
) -> Result<Option<T>, ContainerError> {
    if value == T::default() {
        return Ok(None);
    }
    if value < min || value > max {
        return Err(invalid(format!("{what} must be 0 or {min} to {max}")));
    }
    Ok(Some(value))
}

pub fn run(request: RunContainerRequest) -> Result<RunSpec, ContainerError> {
    let id = id(&request.id)?;
    let image = image(&request.image)?;
    items("arguments", &request.args)?;
    items("environment entries", &request.env)?;
    if let Some(bad) = request
        .env
        .iter()
        .find(|e| e.split_once('=').is_none_or(|(key, _)| key.is_empty()))
    {
        return Err(invalid(format!("environment entry {bad:?}: use KEY=VALUE")));
    }
    let network = match v1::Network::try_from(request.network) {
        Ok(v1::Network::None) => Network::None,
        Ok(v1::Network::Host) => Network::Host,
        Err(_) => return Err(invalid("unknown network")),
    };
    Ok(RunSpec {
        id,
        image,
        args: request.args,
        env: request.env,
        user: user(&request.user)?,
        memory_bytes: limit(
            "memory_bytes",
            request.memory_bytes,
            (MIN_MEMORY, i64::MAX as u64),
        )?,
        cpu_millis: limit("cpu_millis", request.cpu_millis, (1, MAX_CPU_MILLIS))?,
        pids: limit("pids", request.pids, (1, MAX_PIDS))?,
        network,
    })
}

/// 0 means [`DEFAULT_STOP`].
pub fn stop_timeout(seconds: u32) -> Result<Duration, ContainerError> {
    let timeout = match seconds {
        0 => DEFAULT_STOP,
        n => Duration::from_secs(u64::from(n)),
    };
    if timeout > MAX_STOP {
        return Err(invalid(format!(
            "timeout_seconds must be at most {}",
            MAX_STOP.as_secs()
        )));
    }
    Ok(timeout)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn good() -> RunContainerRequest {
        RunContainerRequest {
            id: "debug-1".into(),
            image: "busybox".into(),
            args: vec!["sh".into(), "-c".into(), "echo hi".into()],
            env: vec!["A=1".into(), "B=".into()],
            user: "1000:100".into(),
            memory_bytes: 64 << 20,
            cpu_millis: 500,
            pids: 0,
            network: v1::Network::Host as i32,
        }
    }

    #[test]
    fn a_good_request_is_taken_as_it_is() {
        let spec = run(good()).unwrap();
        assert_eq!(spec.id, "debug-1");
        assert_eq!(spec.image.to_string(), "docker.io/library/busybox:latest");
        assert_eq!(spec.user, Some((1000, 100)));
        assert_eq!(spec.memory_bytes, Some(64 << 20));
        assert_eq!(spec.cpu_millis, Some(500));
        assert_eq!(spec.pids, None);
        assert_eq!(spec.network, Network::Host);
    }

    #[test]
    fn bad_requests_are_refused() {
        let cases: [fn(&mut RunContainerRequest); 13] = [
            |r| r.id = String::new(),
            |r| r.id = "../x".into(),
            |r| r.id = "a".repeat(65),
            |r| r.image = "Not An Image".into(),
            |r| r.env = vec!["NOEQUALS".into()],
            |r| r.env = vec!["=x".into()],
            |r| r.args = vec!["a\0b".into()],
            |r| r.args = vec!["x".repeat(MAX_ITEM + 1)],
            |r| r.args = vec![String::new(); MAX_ITEMS + 1],
            |r| r.user = "root".into(),
            |r| r.memory_bytes = 1024,
            |r| r.cpu_millis = MAX_CPU_MILLIS + 1,
            |r| r.network = 7,
        ];
        for (i, change) in cases.iter().enumerate() {
            let mut request = good();
            change(&mut request);
            let error = run(request).unwrap_err();
            assert!(matches!(error, ContainerError::Invalid(_)), "{i}: {error}");
        }
    }

    #[test]
    fn users_are_numbers() {
        assert_eq!(user("").unwrap(), None);
        assert_eq!(user("0").unwrap(), Some((0, 0)));
        assert_eq!(user("65534").unwrap(), Some((65534, 65534)));
        assert_eq!(user("1:2").unwrap(), Some((1, 2)));
        for bad in [
            "-1",
            "1:",
            ":1",
            "1:2:3",
            "4294967296",
            "+1",
            " 1",
            "nobody",
        ] {
            assert!(user(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn stop_timeouts_have_a_default_and_a_maximum() {
        assert_eq!(stop_timeout(0).unwrap(), DEFAULT_STOP);
        assert_eq!(stop_timeout(300).unwrap(), MAX_STOP);
        assert!(stop_timeout(301).is_err());
    }
}
