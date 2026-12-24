//! The machine configuration file (docs/plan.md §5.9) and its checks.
//!
//! [`parse`] takes untrusted bytes, never panics and is the entry point for
//! fuzzing. Unknown fields are refused.

use std::fmt;

use nok_net::config::{Cidr, Ipv4Config};
use nok_net::sntp::Server;
use nok_net::{Mode, NodeNetwork};
use serde::Deserialize;
use serde_saphyr::{Budget, Options};

use crate::cluster::{self, Cluster, RawCluster};
use crate::nri::{Nri, RawNri};
use crate::registries::{self, RawRegistries, Registries};

/// Configuration files are a few hundred bytes.
pub const MAX_SIZE: usize = 64 * 1024;
/// Enough for this schema; deeper files are refused.
const MAX_DEPTH: usize = 8;
const MAX_NODES: usize = 1_000;
const MAX_ALIASES: usize = 16;
/// Error messages are cut to this length.
const MAX_MESSAGE: usize = 200;
/// The kernel limit for host names.
const MAX_HOSTNAME: usize = 64;
const MAX_LABEL: usize = 63;
/// The kernel limit for interface names.
const MAX_INTERFACE: usize = 15;
const MAX_TIME_SERVERS: usize = 3;
pub const VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    #[error("the file is larger than {MAX_SIZE} bytes")]
    TooLarge,
    /// Only the position and a short message: the file may hold secrets, so its
    /// text is never repeated.
    #[error("not a valid configuration (line {line}, column {column}): {message}")]
    Syntax {
        line: u64,
        column: u64,
        message: String,
    },
    #[error("version {0} is not supported, only {VERSION}")]
    Version(u32),
    #[error("{field}: {problem}")]
    Value {
        field: &'static str,
        problem: String,
    },
}

/// A checked machine configuration. Missing parts keep their defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineConfig {
    pub hostname: Option<Hostname>,
    pub network: Option<NodeNetwork>,
    pub time_servers: Option<Vec<Server>>,
    pub registries: Option<Registries>,
    /// Joining a cluster (ADR-021); without it kubelet does not run.
    pub cluster: Option<Cluster>,
    pub nri: Option<Nri>,
}

/// A host name of one or more labels: lower case letters, digits and hyphens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hostname(String);

impl Hostname {
    pub fn new(name: &str) -> Result<Self, String> {
        if name.is_empty() || name.len() > MAX_HOSTNAME {
            return Err(format!("must be 1 to {MAX_HOSTNAME} characters"));
        }
        for label in name.split('.') {
            let valid = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-';
            if label.is_empty()
                || label.len() > MAX_LABEL
                || !label.bytes().all(valid)
                || label.starts_with('-')
                || label.ends_with('-')
            {
                return Err(
                    "use lower case letters, digits and inner hyphens, separated by dots".into(),
                );
            }
        }
        Ok(Self(name.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Hostname {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    version: u32,
    hostname: Option<String>,
    network: Option<RawNetwork>,
    time: Option<RawTime>,
    registries: Option<RawRegistries>,
    cluster: Option<RawCluster>,
    nri: Option<RawNri>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawNetwork {
    interface: Option<String>,
    ipv4: RawIpv4,
}

/// `dhcp`, or the static settings.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawIpv4 {
    Keyword(String),
    Static(RawStatic),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawStatic {
    address: String,
    gateway: Option<String>,
    #[serde(default)]
    dns: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTime {
    servers: Vec<String>,
}

pub fn parse(data: &[u8]) -> Result<MachineConfig, ConfigError> {
    if data.len() > MAX_SIZE {
        return Err(ConfigError::TooLarge);
    }
    let raw: RawConfig =
        serde_saphyr::from_slice_with_options(data, options()).map_err(syntax_error)?;
    check(raw)
}

fn options() -> Options {
    let mut budget = Budget::default();
    budget.max_depth = MAX_DEPTH;
    budget.max_nodes = MAX_NODES;
    budget.max_aliases = MAX_ALIASES;
    budget.max_anchors = MAX_ALIASES;
    budget.max_documents = 1;
    budget.max_total_scalar_bytes = MAX_SIZE;
    let mut options = Options::default();
    options.budget = Some(budget);
    // The text near an error could be a secret.
    options.with_snippet = false;
    options
}

fn syntax_error(error: serde_saphyr::Error) -> ConfigError {
    let (line, column) = error.location().map_or((0, 0), |l| (l.line(), l.column()));
    let mut message: String = error
        .to_string()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_MESSAGE)
        .collect();
    // The position is reported on its own.
    if let Some(at) = message.rfind(" at line ") {
        message.truncate(at);
    }
    if message.contains("untagged enum RawIpv4") {
        message = "ipv4 must be dhcp, or address with optional gateway and dns".into();
    }
    message.truncate(message.trim_end().len());
    ConfigError::Syntax {
        line,
        column,
        message,
    }
}

pub(crate) fn value(field: &'static str, problem: impl ToString) -> ConfigError {
    ConfigError::Value {
        field,
        problem: problem.to_string(),
    }
}

fn check(raw: RawConfig) -> Result<MachineConfig, ConfigError> {
    if raw.version != VERSION {
        return Err(ConfigError::Version(raw.version));
    }
    let hostname = raw
        .hostname
        .map(|name| Hostname::new(&name).map_err(|e| value("hostname", e)))
        .transpose()?;
    let network = raw.network.map(check_network).transpose()?;
    let time_servers = raw.time.map(check_time).transpose()?;
    let registries = raw.registries.map(registries::check).transpose()?;
    let cluster = raw.cluster.map(cluster::check).transpose()?;
    // The node name: the kernel's default `(none)` cannot be one.
    if cluster.is_some() && hostname.is_none() {
        return Err(value("hostname", "required to join a cluster"));
    }
    Ok(MachineConfig {
        hostname,
        network,
        time_servers,
        registries,
        cluster,
        nri: raw.nri.map(RawNri::check).transpose()?,
    })
}

fn check_network(raw: RawNetwork) -> Result<NodeNetwork, ConfigError> {
    if let Some(name) = &raw.interface {
        let valid = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.';
        if name.is_empty() || name.len() > MAX_INTERFACE || !name.bytes().all(valid) {
            return Err(value("network.interface", "not an interface name"));
        }
    }
    let mode = match raw.ipv4 {
        RawIpv4::Keyword(word) if word == "dhcp" => Mode::Dhcp,
        RawIpv4::Keyword(_) => {
            return Err(value("network.ipv4", "must be dhcp or static settings"));
        }
        RawIpv4::Static(settings) => {
            let cidr: Cidr = settings
                .address
                .parse()
                .map_err(|e| value("network.ipv4.address", e))?;
            let gateway = settings
                .gateway
                .map(|g| g.parse())
                .transpose()
                .map_err(|_| value("network.ipv4.gateway", "not an IPv4 address"))?;
            let dns = settings
                .dns
                .iter()
                .map(|d| d.parse())
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| value("network.ipv4.dns", "not an IPv4 address"))?;
            let config =
                Ipv4Config::new(cidr, gateway, dns).map_err(|e| value("network.ipv4", e))?;
            Mode::Static(config)
        }
    };
    Ok(NodeNetwork {
        interface: raw.interface,
        mode,
    })
}

fn check_time(raw: RawTime) -> Result<Vec<Server>, ConfigError> {
    if raw.servers.is_empty() || raw.servers.len() > MAX_TIME_SERVERS {
        return Err(value(
            "time.servers",
            format!("give 1 to {MAX_TIME_SERVERS} servers"),
        ));
    }
    raw.servers
        .iter()
        .map(|s| s.parse().map_err(|e: String| value("time.servers", e)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: &str = "\
version: 1
hostname: node-1.example
network:
  interface: eth0
  ipv4:
    address: 10.0.2.88/24
    gateway: 10.0.2.2
    dns: [10.0.2.3]
time:
  servers: [10.0.2.2:12345, time.example.com]
";

    fn parse_str(text: &str) -> Result<MachineConfig, ConfigError> {
        parse(text.as_bytes())
    }

    fn field_of(text: &str) -> &'static str {
        match parse_str(text) {
            Err(ConfigError::Value { field, .. }) => field,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn full_configuration_is_read() {
        let config = parse_str(FULL).unwrap();
        assert_eq!(config.hostname.unwrap().as_str(), "node-1.example");
        let network = config.network.unwrap();
        assert_eq!(network.interface.as_deref(), Some("eth0"));
        let Mode::Static(ipv4) = network.mode else {
            panic!("not static");
        };
        assert_eq!(ipv4.cidr().to_string(), "10.0.2.88/24");
        assert_eq!(ipv4.dns().len(), 1);
        let servers = config.time_servers.unwrap();
        assert_eq!(servers[0].port, 12345);
        assert_eq!(servers[1].to_string(), "time.example.com:123");
    }

    #[test]
    fn small_configurations_keep_defaults() {
        let config = parse_str("version: 1\n").unwrap();
        assert_eq!(
            config,
            MachineConfig {
                hostname: None,
                network: None,
                time_servers: None,
                registries: None,
                cluster: None,
                nri: None,
            }
        );
        let config = parse_str("version: 1\nnetwork: {ipv4: dhcp}\n").unwrap();
        assert_eq!(config.network.unwrap().mode, Mode::Dhcp);
    }

    #[test]
    fn unknown_fields_and_versions_are_refused() {
        for text in [
            "version: 1\nhostnme: x\n",
            "version: 1\nnetwork: {ipv4: dhcp, mtu: 9000}\n",
            "version: 1\ncluster: {}\n",
            "hostname: x\n",
            "",
            "- 1\n",
        ] {
            assert!(
                matches!(parse_str(text), Err(ConfigError::Syntax { .. })),
                "{text:?}"
            );
        }
        assert_eq!(parse_str("version: 2\n"), Err(ConfigError::Version(2)));
    }

    #[test]
    fn bad_values_name_their_field() {
        assert_eq!(field_of("version: 1\nhostname: Node_1\n"), "hostname");
        assert_eq!(field_of("version: 1\nhostname: -a\n"), "hostname");
        let long = format!("version: 1\nhostname: {}\n", "a".repeat(65));
        assert_eq!(field_of(&long), "hostname");
        assert_eq!(
            field_of("version: 1\nnetwork: {ipv4: static}\n"),
            "network.ipv4"
        );
        assert_eq!(
            field_of("version: 1\nnetwork: {interface: 'a b', ipv4: dhcp}\n"),
            "network.interface"
        );
        assert_eq!(
            field_of("version: 1\nnetwork: {ipv4: {address: 10.0.2.0/24}}\n"),
            "network.ipv4.address"
        );
        assert_eq!(
            field_of("version: 1\nnetwork: {ipv4: {address: 10.0.2.5/24, gateway: 10.9.9.9}}\n"),
            "network.ipv4"
        );
        assert_eq!(
            field_of("version: 1\ntime: {servers: []}\n"),
            "time.servers"
        );
        assert_eq!(
            field_of("version: 1\ntime: {servers: [a, b, c, d]}\n"),
            "time.servers"
        );
        assert_eq!(
            field_of("version: 1\ntime: {servers: ['bad host']}\n"),
            "time.servers"
        );
    }

    #[test]
    fn errors_are_short_and_name_the_place() {
        let error = parse_str("version: 1\nnetwork: {ipv4: {address: 10.0.2.5/24, mtu: 1}}\n");
        let Err(ConfigError::Syntax {
            line,
            column,
            message,
        }) = error
        else {
            panic!("{error:?}");
        };
        assert_eq!((line, column), (2, 17));
        assert!(message.starts_with("ipv4 must be dhcp"), "{message}");
        let error = parse_str("version: 1\nhostnme: x\n")
            .unwrap_err()
            .to_string();
        assert_eq!(error.matches("line 2").count(), 1, "{error}");
    }

    #[test]
    fn errors_do_not_repeat_the_file() {
        let secret = "s3cr3t-t0ken-value";
        for text in [
            format!("version: 1\nbootstrap_token: {secret}\n"),
            format!("version: 1\nhostname: [{secret}\n"),
            format!("version: {secret}\n"),
        ] {
            let error = parse_str(&text).unwrap_err().to_string();
            assert!(!error.contains(secret), "{error}");
        }
    }

    #[test]
    fn size_depth_and_alias_bombs_are_refused() {
        let big = format!("version: 1\nhostname: {}\n", "a".repeat(MAX_SIZE));
        assert_eq!(parse_str(&big), Err(ConfigError::TooLarge));
        let deep = format!(
            "version: 1\nhostname: {}x{}\n",
            "[".repeat(20),
            "]".repeat(20)
        );
        assert!(matches!(parse_str(&deep), Err(ConfigError::Syntax { .. })));
        let mut bomb = String::from("version: 1\na0: &a0 [x, x, x, x, x, x, x, x, x]\n");
        for i in 1..10 {
            let p = i - 1;
            bomb += &format!("a{i}: &a{i} [*a{p}, *a{p}, *a{p}, *a{p}, *a{p}, *a{p}]\n");
        }
        assert!(matches!(parse_str(&bomb), Err(ConfigError::Syntax { .. })));
    }

    /// Repeatable random numbers (xorshift).
    struct Random(u64);

    impl Random {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
    }

    #[test]
    fn random_input_never_panics() {
        let mut random = Random(0x853c_49e6_748f_ea9b);
        for _ in 0..20_000 {
            let len = random.next() as usize % 300;
            let data: Vec<u8> = (0..len).map(|_| random.next() as u8).collect();
            let _ = parse(&data);
        }
        // Small changes to a good file reach deeper.
        let symbols = b"{}[]:,-&*!|>'\"#\n \t0a.";
        for _ in 0..20_000 {
            let mut data = FULL.as_bytes().to_vec();
            for _ in 0..=random.next() % 4 {
                let position = random.next() as usize % data.len();
                data[position] = symbols[random.next() as usize % symbols.len()];
            }
            let _ = parse(&data);
        }
    }
}
