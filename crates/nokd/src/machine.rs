//! The machine configuration: where nokd takes its settings from.
//!
//! The configuration drive wins over the command line options of nokd, which
//! stay for tests and machines without a drive. The drive may also hold the
//! certificates of the management API (#48).

use nok_config::{Hostname, MachineConfig};
use nok_net::NodeNetwork;
use nok_net::sntp::Server;

use crate::network::{DEFAULT_NTP_SERVER, NetworkArgs};
use crate::pki;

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

/// The root file system is read-only; its `/etc/hosts` links here.
pub const HOSTS: &str = "/run/nok/hosts";

/// The hosts file: the loopback names, and the host name on 127.0.1.1 as
/// Debian does (the node address may only come later, from DHCP). kubelet
/// copies it into host-network Pods.
pub fn hosts_file(hostname: Option<&Hostname>) -> String {
    let mut text = "127.0.0.1\tlocalhost\n::1\tlocalhost ip6-localhost ip6-loopback\n".to_owned();
    if let Some(name) = hostname {
        text.push_str(&format!("127.0.1.1\t{}\n", name.as_str()));
    }
    text
}

/// The certificates for the management API. Those of the configuration drive,
/// kept in [`pki::DIR`], win over the options of nokd; the second value says
/// whether the options were overridden.
pub fn pki_paths(from_drive: bool, given: pki::Paths) -> (pki::Paths, bool) {
    if !from_drive {
        return (given, false);
    }
    let system = pki::Paths::system();
    let overridden = given != system;
    (system, overridden)
}

#[cfg(target_os = "linux")]
pub use linux::{apply_hostname, prepare, write_hosts};

#[cfg(target_os = "linux")]
mod linux {
    use std::io::Read;
    use std::path::Path;

    use nok_config::pki::PkiFiles;
    use nok_config::{Hostname, MachineConfig, drive, schema};

    use super::{describe, pki_paths};
    use crate::pki;

    /// The last configuration that was used; read when a new one is wrong.
    const LAST_GOOD: &str = "/var/lib/nok/config.yaml";
    /// Written by nok-init when `/var` is a tmpfs (crates/nok-init/src/state.rs).
    const VAR_IN_MEMORY: &str = "/run/nok/var-in-memory";

    /// Reads the configuration drive once, keeps its certificates, and returns
    /// the configuration and the certificates for the management API.
    pub fn prepare(given: pki::Paths) -> (Option<MachineConfig>, pki::Paths) {
        let (config, found) = load();
        let from_drive = found.is_some_and(|(device, files)| install_pki(&device, &files));
        let (paths, overridden) = pki_paths(from_drive, given);
        if overridden {
            tracing::warn!(
                "--ca, --cert and --key ignored: the configuration drive has certificates"
            );
        }
        (config, paths)
    }

    /// Whether the certificates of the drive are in [`pki::DIR`] now. Wrong ones
    /// change nothing.
    fn install_pki(device: &str, files: &PkiFiles) -> bool {
        let source = format!("/dev/{device}");
        match pki::install(Path::new(pki::DIR), files) {
            Ok(installed) => {
                match installed {
                    pki::Installed::Written => {
                        tracing::info!(source, "management API certificates installed");
                    }
                    pki::Installed::Unchanged => {
                        tracing::info!(source, "management API certificates unchanged");
                    }
                }
                if Path::new(VAR_IN_MEMORY).exists() {
                    tracing::warn!(
                        "/var is in memory: the management API certificates are not kept \
                         after a reboot"
                    );
                }
                true
            }
            Err(e) => {
                tracing::error!(source, "management API certificates not used: {e}");
                false
            }
        }
    }

    /// The configuration from the drive, and its certificates if it has good
    /// ones. A wrong configuration is never used, not even in part: the last
    /// good one is used instead, or else the defaults.
    fn load() -> (Option<MachineConfig>, Option<(String, PkiFiles)>) {
        let label = std::fs::read_to_string("/proc/cmdline")
            .map_err(|e| e.to_string())
            .and_then(|cmdline| drive::label_from_cmdline(&cmdline));
        let found = label.and_then(|label| {
            let found = drive::read(&label).map_err(|e| e.to_string())?;
            Ok((label, found))
        });
        let config = config(&found);
        let mut certificates = None;
        if let Ok((_, Some(drive))) = &found {
            match &drive.pki {
                Ok(files) => {
                    certificates = files.clone().map(|files| (drive.device.clone(), files));
                }
                Err(e) => tracing::error!(
                    source = format!("/dev/{}", drive.device),
                    "management API certificates not used: {e}"
                ),
            }
        }
        (config, certificates)
    }

    fn config(found: &Result<(String, Option<drive::Drive>), String>) -> Option<MachineConfig> {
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
            Err(e) => e.clone(),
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

    /// Writes [`super::HOSTS`]. Without it host-network Pods do not start:
    /// kubelet copies the node's `/etc/hosts` into them.
    pub fn write_hosts(hostname: Option<&Hostname>) {
        let path = Path::new(super::HOSTS);
        let written = path
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .map_err(|e| e.to_string())
            .and_then(|()| {
                let text = super::hosts_file(hostname);
                nok_common::fs::write_atomic(path, text.as_bytes()).map_err(|e| e.to_string())
            });
        if let Err(e) = written {
            tracing::error!("cannot write {}: {e}", super::HOSTS);
        }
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
    fn certificates_of_the_drive_win_over_the_options() {
        let given = pki::Paths::in_dir(std::path::Path::new("/etc/test"));
        assert_eq!(pki_paths(false, given.clone()), (given.clone(), false));
        assert_eq!(pki_paths(true, given), (pki::Paths::system(), true));
        assert_eq!(
            pki_paths(true, pki::Paths::system()),
            (pki::Paths::system(), false)
        );
    }

    #[test]
    fn hosts_file_has_loopback_and_the_host_name() {
        let config = config("version: 1\nhostname: nok-w1\n");
        assert_eq!(
            hosts_file(config.hostname.as_ref()),
            "127.0.0.1\tlocalhost\n::1\tlocalhost ip6-localhost ip6-loopback\n\
             127.0.1.1\tnok-w1\n"
        );
        assert_eq!(
            hosts_file(None),
            "127.0.0.1\tlocalhost\n::1\tlocalhost ip6-localhost ip6-loopback\n"
        );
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
