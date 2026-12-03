//! Checked IPv4 settings, from the administrator or a DHCP server.

use std::fmt;
use std::net::Ipv4Addr;

/// resolv.conf readers use at most this many servers.
pub const MAX_DNS: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    #[error("{0} is not an address for a single machine")]
    Address(Ipv4Addr),
    #[error("the prefix length must be 1 to 31")]
    Prefix,
    #[error("{0} is the network or broadcast address of its subnet")]
    Reserved(Ipv4Addr),
    #[error("gateway {0} is not another machine in the subnet")]
    Gateway(Ipv4Addr),
    #[error("{0} cannot be a DNS server")]
    Dns(Ipv4Addr),
    #[error("too many DNS servers, at most 3")]
    TooManyDns,
    #[error("not an address with prefix length, such as 10.0.0.5/24")]
    Syntax,
    #[error("not a subnet mask: {0}")]
    Mask(Ipv4Addr),
}

/// An address and the length of its network prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cidr {
    address: Ipv4Addr,
    prefix: u8,
}

impl Cidr {
    pub fn new(address: Ipv4Addr, prefix: u8) -> Result<Self, ConfigError> {
        if !(1..=31).contains(&prefix) {
            return Err(ConfigError::Prefix);
        }
        if !is_machine(address) {
            return Err(ConfigError::Address(address));
        }
        let cidr = Self { address, prefix };
        if cidr.is_reserved(address) {
            return Err(ConfigError::Reserved(address));
        }
        Ok(cidr)
    }

    pub fn from_mask(address: Ipv4Addr, mask: Ipv4Addr) -> Result<Self, ConfigError> {
        let bits = u32::from(mask);
        let prefix = bits.leading_ones();
        if bits.count_ones() != prefix {
            return Err(ConfigError::Mask(mask));
        }
        Self::new(
            address,
            u8::try_from(prefix).map_err(|_| ConfigError::Prefix)?,
        )
    }

    pub fn address(&self) -> Ipv4Addr {
        self.address
    }

    pub fn prefix(&self) -> u8 {
        self.prefix
    }

    fn mask(&self) -> u32 {
        // The prefix is 1 to 31, so the shift is in range.
        u32::MAX << (32 - u32::from(self.prefix))
    }

    fn contains(&self, other: Ipv4Addr) -> bool {
        (u32::from(self.address) ^ u32::from(other)) & self.mask() == 0
    }

    /// The first and the last address of a subnet. A /31 has none.
    fn is_reserved(&self, other: Ipv4Addr) -> bool {
        let host = u32::from(other) & !self.mask();
        self.prefix < 31 && (host == 0 || host == !self.mask())
    }
}

impl fmt::Display for Cidr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.address, self.prefix)
    }
}

impl std::str::FromStr for Cidr {
    type Err = ConfigError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let (address, prefix) = text.split_once('/').ok_or(ConfigError::Syntax)?;
        Self::new(
            address.parse().map_err(|_| ConfigError::Syntax)?,
            prefix.parse().map_err(|_| ConfigError::Syntax)?,
        )
    }
}

/// Settings of one interface. Every value was checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ipv4Config {
    cidr: Cidr,
    gateway: Option<Ipv4Addr>,
    dns: Vec<Ipv4Addr>,
}

impl Ipv4Config {
    pub fn new(
        cidr: Cidr,
        gateway: Option<Ipv4Addr>,
        dns: Vec<Ipv4Addr>,
    ) -> Result<Self, ConfigError> {
        if let Some(gateway) = gateway {
            let valid = is_machine(gateway)
                && cidr.contains(gateway)
                && !cidr.is_reserved(gateway)
                && gateway != cidr.address;
            if !valid {
                return Err(ConfigError::Gateway(gateway));
            }
        }
        if dns.len() > MAX_DNS {
            return Err(ConfigError::TooManyDns);
        }
        // A DNS server may also run on this machine.
        if let Some(bad) = dns.iter().find(|a| !is_machine(**a) && !a.is_loopback()) {
            return Err(ConfigError::Dns(*bad));
        }
        Ok(Self { cidr, gateway, dns })
    }

    pub fn cidr(&self) -> Cidr {
        self.cidr
    }

    pub fn gateway(&self) -> Option<Ipv4Addr> {
        self.gateway
    }

    pub fn dns(&self) -> &[Ipv4Addr] {
        &self.dns
    }
}

/// Whether one machine on a network can have this address.
pub fn is_machine(address: Ipv4Addr) -> bool {
    let first = address.octets()[0];
    // 224 and above: multicast, reserved, broadcast.
    (1..224).contains(&first) && !address.is_loopback()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(text: &str) -> Ipv4Addr {
        text.parse().unwrap()
    }

    #[test]
    fn good_addresses_are_accepted() {
        for text in ["10.0.2.15/24", "192.168.0.1/30", "10.0.0.0/31", "8.8.8.8/1"] {
            assert_eq!(text.parse::<Cidr>().unwrap().to_string(), text);
        }
    }

    #[test]
    fn bad_addresses_are_refused() {
        for text in [
            "",
            "10.0.2.15",
            "10.0.2.15/",
            "10.0.2.15/0",
            "10.0.2.15/32",
            "10.0.2.15/999",
            "10.0.2.0/24",
            "10.0.2.255/24",
            "0.0.0.1/8",
            "127.0.0.1/8",
            "224.0.0.1/24",
            "255.255.255.255/24",
            "::1/64",
        ] {
            assert!(text.parse::<Cidr>().is_err(), "{text}");
        }
    }

    #[test]
    fn masks_must_be_contiguous() {
        let address = ip("10.1.2.3");
        let cidr = Cidr::from_mask(address, ip("255.255.240.0")).unwrap();
        assert_eq!(cidr.prefix(), 20);
        for mask in ["0.0.0.0", "255.0.255.0", "0.255.255.255", "255.255.255.255"] {
            assert!(Cidr::from_mask(address, ip(mask)).is_err(), "{mask}");
        }
    }

    #[test]
    fn gateway_must_be_another_machine_in_the_subnet() {
        let cidr: Cidr = "10.0.2.15/24".parse().unwrap();
        let try_gateway = |g| Ipv4Config::new(cidr, Some(ip(g)), vec![]);
        assert!(try_gateway("10.0.2.2").is_ok());
        for bad in ["10.0.2.15", "10.0.3.1", "10.0.2.0", "10.0.2.255", "0.0.0.0"] {
            assert!(try_gateway(bad).is_err(), "{bad}");
        }
        assert!(Ipv4Config::new(cidr, None, vec![]).is_ok());
    }

    #[test]
    fn dns_servers_are_checked() {
        let cidr: Cidr = "10.0.2.15/24".parse().unwrap();
        let try_dns = |dns| Ipv4Config::new(cidr, None, dns);
        assert!(try_dns(vec![ip("10.0.2.3"), ip("127.0.0.53")]).is_ok());
        for bad in ["0.0.0.0", "239.1.1.1", "255.255.255.255"] {
            assert!(try_dns(vec![ip(bad)]).is_err(), "{bad}");
        }
        assert!(try_dns(vec![ip("8.8.8.8"); 4]).is_err());
    }
}
