//! Address of a node, as given on the command line.

use std::fmt;
use std::net::Ipv6Addr;
use std::str::FromStr;

pub const DEFAULT_PORT: u16 = 50443;
const MAX_HOST: usize = 253;

/// `host`, `host:port`, `IPv6` or `[IPv6]:port`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    /// Without brackets; the server certificate must be valid for it.
    pub host: String,
    pub port: u16,
}

impl Node {
    /// Always https: there is no plaintext connection.
    pub fn url(&self) -> String {
        format!("https://{self}")
    }
}

impl fmt::Display for Node {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.host.contains(':') {
            write!(f, "[{}]:{}", self.host, self.port)
        } else {
            write!(f, "{}:{}", self.host, self.port)
        }
    }
}

impl FromStr for Node {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if text.parse::<Ipv6Addr>().is_ok() {
            return Ok(Self {
                host: text.to_owned(),
                port: DEFAULT_PORT,
            });
        }
        let (host, port) = match text.strip_prefix('[') {
            Some(rest) => {
                let (host, rest) = rest.split_once(']').ok_or("missing ]")?;
                host.parse::<Ipv6Addr>()
                    .map_err(|_| "not an IPv6 address")?;
                match rest.strip_prefix(':') {
                    Some(port) => (host, Some(port)),
                    None if rest.is_empty() => (host, None),
                    None => return Err("unexpected text after ]".into()),
                }
            }
            None => {
                let (host, port) = match text.split_once(':') {
                    Some((host, port)) => (host, Some(port)),
                    None => (text, None),
                };
                let valid = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'.';
                if host.is_empty() || host.len() > MAX_HOST || !host.bytes().all(valid) {
                    return Err("not a host name or IP address".into());
                }
                (host, port)
            }
        };
        let port = match port {
            None => DEFAULT_PORT,
            Some(port) => match port.parse() {
                Ok(port) if port != 0 => port,
                _ => return Err("the port must be 1 to 65535".into()),
            },
        };
        Ok(Self {
            host: host.to_owned(),
            port,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_and_ports_are_read() {
        for (text, shown) in [
            ("node1", "node1:50443"),
            ("node1.example.com:1234", "node1.example.com:1234"),
            ("10.0.0.5", "10.0.0.5:50443"),
            ("fe80::1", "[fe80::1]:50443"),
            ("[::1]", "[::1]:50443"),
            ("[::1]:99", "[::1]:99"),
        ] {
            let node: Node = text.parse().unwrap();
            assert_eq!(node.to_string(), shown);
            assert_eq!(node.url(), format!("https://{shown}"));
        }
        assert_eq!("[::1]:99".parse::<Node>().unwrap().host, "::1");
    }

    #[test]
    fn anything_else_is_refused() {
        let long = "a".repeat(MAX_HOST + 1);
        for text in [
            "",
            ":1",
            "http://node",
            "user@node",
            "node/path",
            "node name",
            "node\x1b[31m",
            "node:",
            "node:0",
            "node:65536",
            "node:1:2",
            "[::1",
            "[node]:1",
            "[::1]x",
            &long,
        ] {
            assert!(text.parse::<Node>().is_err(), "{text:?}");
        }
    }
}
