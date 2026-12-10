//! The machine configuration: where nokd takes its settings from.
//!
//! The configuration drive wins over the command line options of nokd, which
//! stay for tests and machines without a drive.

use nok_config::{Hostname, MachineConfig};
use nok_net::NodeNetwork;
use nok_net::sntp::Server;

use crate::network::{DEFAULT_NTP_SERVER, NetworkArgs};

/// The settings in use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub hostname: Option<Hostname>,
    pub network: NodeNetwork,
    pub time_servers: Vec<Server>,
}

/// Combines the configuration with the command line. Returns the settings and
/// the options that the configuration overrode.
pub fn merge(
    config: Option<&MachineConfig>,
    args: &NetworkArgs,
) -> Result<(Settings, Vec<&'static str>), String> {
    let mut ignored = Vec::new();
    let network = match config.and_then(|c| c.network.clone()) {
        Some(network) => {
            if args.net_interface.is_some() || args.net_address.is_some() {
                ignored.push("--net-*");
            }
            network
        }
        None => args
            .settings()
            .map_err(|e| format!("wrong network settings: {e}"))?,
    };
    let time_servers = match config.and_then(|c| c.time_servers.clone()) {
        Some(servers) => {
            let default: Server = DEFAULT_NTP_SERVER.parse()?;
            if args.ntp_server != [default] {
                ignored.push("--ntp-server");
            }
            servers
        }
        None => args.time_servers()?,
    };
    Ok((
        Settings {
            hostname: config.and_then(|c| c.hostname.clone()),
            network,
            time_servers,
        },
        ignored,
    ))
}

/// One line about a configuration, for the log. It must never hold secrets.
pub fn describe(config: &MachineConfig) -> String {
    let network = match &config.network {
        None => "default".to_owned(),
        Some(network) => match &network.mode {
            nok_net::Mode::Dhcp => "dhcp".to_owned(),
            nok_net::Mode::Static(ipv4) => format!("static {}", ipv4.cidr()),
        },
    };
    let hostname = config.hostname.as_ref().map_or("default", Hostname::as_str);
    let servers = config.time_servers.as_ref().map_or(0, Vec::len);
    format!("hostname {hostname}, network {network}, {servers} time servers")
}

#[cfg(target_os = "linux")]
pub use linux::{apply_hostname, load};

#[cfg(target_os = "linux")]
mod linux {
    use std::io::Read;
    use std::path::Path;

    use nok_config::{Hostname, MachineConfig, drive, schema};

    use super::describe;

    /// The last configuration that was used; read when a new one is wrong.
    const LAST_GOOD: &str = "/var/lib/nok/config.yaml";

    /// The configuration from the drive. A wrong one is never used, not even in
    /// part: the last good one is used instead, or else the defaults.
    pub fn load() -> Option<MachineConfig> {
        let label = std::fs::read_to_string("/proc/cmdline")
            .map_err(|e| e.to_string())
            .and_then(|cmdline| drive::label_from_cmdline(&cmdline));
        let found = label.and_then(|label| {
            let found = drive::read(&label).map_err(|e| e.to_string())?;
            Ok((label, found))
        });
        let problem = match found {
            Ok((label, None)) => {
                tracing::info!("no configuration drive labelled {label}: using defaults");
                return None;
            }
            Ok((_, Some(drive))) => match schema::parse(&drive.config) {
                Ok(config) => {
                    tracing::info!(
                        source = format!("/dev/{}", drive.device),
                        "machine configuration loaded: {}",
                        describe(&config)
                    );
                    save(&drive.config);
                    return Some(config);
                }
                Err(e) => e.to_string(),
            },
            Err(e) => e,
        };
        tracing::error!("machine configuration not used: {problem}");
        let last = last_good()?;
        tracing::warn!(
            "using the last good machine configuration: {}",
            describe(&last)
        );
        Some(last)
    }

    fn save(data: &[u8]) {
        let path = Path::new(LAST_GOOD);
        let saved = path
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .map_err(|e| e.to_string())
            .and_then(|()| {
                nok_common::fs::write_atomic_private(path, data).map_err(|e| e.to_string())
            });
        if let Err(e) = saved {
            tracing::warn!("cannot keep the machine configuration: {e}");
        }
    }

    fn last_good() -> Option<MachineConfig> {
        let mut data = Vec::new();
        std::fs::File::open(LAST_GOOD)
            .ok()?
            .take(schema::MAX_SIZE as u64 + 1)
            .read_to_end(&mut data)
            .ok()?;
        schema::parse(&data).ok()
    }

    pub fn apply_hostname(name: &Hostname) {
        match rustix::system::sethostname(name.as_str().as_bytes()) {
            Ok(()) => tracing::info!(hostname = name.as_str(), "host name set"),
            Err(e) => tracing::error!("cannot set the host name: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Debug, Parser)]
    struct Cli {
        #[command(flatten)]
        network: NetworkArgs,
    }

    fn args(list: &[&str]) -> NetworkArgs {
        Cli::try_parse_from([&["nokd"], list].concat())
            .unwrap()
            .network
    }

    fn config(text: &str) -> MachineConfig {
        nok_config::parse(text.as_bytes()).unwrap()
    }

    #[test]
    fn command_line_is_used_without_a_configuration() {
        let (settings, ignored) = merge(None, &args(&["--ntp-server=10.0.2.2:1"])).unwrap();
        assert_eq!(settings.network.mode, nok_net::Mode::Dhcp);
        assert_eq!(settings.time_servers[0].port, 1);
        assert_eq!(settings.hostname, None);
        assert!(ignored.is_empty());
    }

    #[test]
    fn configuration_wins_over_the_command_line() {
        let config = config(
            "version: 1\nhostname: n1\nnetwork: {ipv4: {address: 10.0.2.88/24}}\n\
             time: {servers: [10.0.2.2:5]}\n",
        );
        let given = args(&["--net-address=10.0.2.77/24", "--ntp-server=10.0.2.2:1"]);
        let (settings, ignored) = merge(Some(&config), &given).unwrap();
        assert!(matches!(settings.network.mode, nok_net::Mode::Static(_)));
        assert_eq!(settings.time_servers[0].port, 5);
        assert_eq!(settings.hostname.unwrap().as_str(), "n1");
        assert_eq!(ignored, ["--net-*", "--ntp-server"]);
    }

    #[test]
    fn missing_parts_come_from_the_command_line() {
        let config = config("version: 1\nhostname: n1\n");
        let (settings, ignored) = merge(Some(&config), &args(&[])).unwrap();
        assert_eq!(settings.network.mode, nok_net::Mode::Dhcp);
        assert_eq!(
            settings.time_servers[0].to_string(),
            "time.cloudflare.com:123"
        );
        assert!(ignored.is_empty());
    }

    #[test]
    fn description_names_the_parts() {
        let config = config("version: 1\nnetwork: {ipv4: {address: 10.0.2.88/24}}\n");
        assert_eq!(
            describe(&config),
            "hostname default, network static 10.0.2.88/24, 0 time servers"
        );
    }
}
