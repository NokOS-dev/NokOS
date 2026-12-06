//! Node network settings from the command line, until the machine configuration
//! exists (WBS 1.5).

use std::net::Ipv4Addr;

use clap::Args;
use nok_net::config::{Cidr, ConfigError, Ipv4Config};
use nok_net::sntp::Server;
use nok_net::{Mode, NodeNetwork};

#[derive(Debug, Clone, Args)]
pub struct NetworkArgs {
    /// Network card to use [default: the first one]
    #[arg(long)]
    pub net_interface: Option<String>,
    /// Static address with prefix length, such as 10.0.0.5/24 [default: DHCP]
    #[arg(long)]
    pub net_address: Option<Cidr>,
    /// Gateway for the static address.
    #[arg(long, requires = "net_address")]
    pub net_gateway: Option<Ipv4Addr>,
    /// DNS server for the static address; can be given up to three times.
    #[arg(long, requires = "net_address")]
    pub net_dns: Vec<Ipv4Addr>,
    /// Time server, host or host:port; can be given up to three times. Servers
    /// from DHCP are used instead if there are any.
    #[arg(long, default_value = DEFAULT_NTP_SERVER)]
    pub ntp_server: Vec<Server>,
}

/// pool.ntp.org asks makers of systems to apply for their own zone first, so a
/// public anycast service is used until the machine configuration sets one.
pub const DEFAULT_NTP_SERVER: &str = "time.cloudflare.com";
const MAX_NTP_SERVERS: usize = 3;

impl NetworkArgs {
    pub fn time_servers(&self) -> Result<Vec<Server>, String> {
        if self.ntp_server.len() > MAX_NTP_SERVERS {
            return Err(format!("at most {MAX_NTP_SERVERS} time servers"));
        }
        Ok(self.ntp_server.clone())
    }

    pub fn settings(&self) -> Result<NodeNetwork, ConfigError> {
        let mode = match self.net_address {
            None => Mode::Dhcp,
            Some(cidr) => Mode::Static(Ipv4Config::new(
                cidr,
                self.net_gateway,
                self.net_dns.clone(),
            )?),
        };
        Ok(NodeNetwork {
            interface: self.net_interface.clone(),
            mode,
        })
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

    fn settings(args: &[&str]) -> Option<NodeNetwork> {
        let cli = Cli::try_parse_from([&["nokd"], args].concat()).ok()?;
        cli.network.settings().ok()
    }

    #[test]
    fn dhcp_is_the_default() {
        let network = settings(&[]).unwrap();
        assert_eq!((network.interface, network.mode), (None, Mode::Dhcp));
    }

    #[test]
    fn time_servers_have_a_default_and_a_limit() {
        let parse = |args: &[&str]| {
            let cli = Cli::try_parse_from([&["nokd"], args].concat()).ok()?;
            cli.network.time_servers().ok()
        };
        let default = parse(&[]).unwrap();
        assert_eq!(default[0].to_string(), "time.cloudflare.com:123");
        let given = parse(&["--ntp-server=10.0.2.2:12345"]).unwrap();
        assert_eq!(given.len(), 1);
        assert_eq!(given[0].port, 12345);
        let four = [
            "--ntp-server=a",
            "--ntp-server=b",
            "--ntp-server=c",
            "--ntp-server=d",
        ];
        assert!(parse(&four).is_none());
        assert!(parse(&["--ntp-server=bad host"]).is_none());
    }

    #[test]
    fn static_settings_are_checked() {
        let good = [
            "--net-address=10.0.2.77/24",
            "--net-gateway=10.0.2.2",
            "--net-dns=10.0.2.3",
            "--net-dns=8.8.8.8",
        ];
        assert!(matches!(settings(&good).unwrap().mode, Mode::Static(_)));
        for bad in [
            &["--net-address=10.0.2.77"][..],
            &["--net-address=10.0.2.0/24"],
            &["--net-gateway=10.0.2.2"],
            &["--net-dns=8.8.8.8"],
            &["--net-address=10.0.2.77/24", "--net-gateway=10.9.9.9"],
            &["--net-address=10.0.2.77/24", "--net-dns=0.0.0.0"],
        ] {
            assert_eq!(settings(bad), None, "{bad:?}");
        }
    }
}
