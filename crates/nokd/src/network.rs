//! Node network settings from the command line, until the machine configuration
//! exists (WBS 1.5).

use std::net::Ipv4Addr;

use clap::Args;
use nok_net::config::{Cidr, ConfigError, Ipv4Config};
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
}

impl NetworkArgs {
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
