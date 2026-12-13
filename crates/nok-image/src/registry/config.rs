//! Registry settings: mirrors, credentials, plain-HTTP hosts, extra CAs
//! (#69). Filled from the machine configuration in WBS 2.13.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use nok_config::Secret;
use rustls_pki_types::CertificateDer;

use super::http::Timeouts;
use crate::reference::DEFAULT_REGISTRY;

/// Where `docker.io` is served.
pub const DOCKER_HUB_API: &str = "registry-1.docker.io";

/// A user name and password for one host.
#[derive(Debug, Clone)]
pub struct Credentials {
    pub username: String,
    pub password: Secret,
}

#[derive(Debug, Clone, Default)]
pub struct RegistryConfig {
    /// Registry name (as in image names, such as `docker.io`) to mirror
    /// addresses (`https://host[:port]` or `http://host[:port]`), tried in
    /// order before the registry itself.
    pub mirrors: BTreeMap<String, Vec<String>>,
    /// Host (`host[:port]`, as in image names or mirror addresses) to its
    /// credentials.
    pub auth: BTreeMap<String, Credentials>,
    /// Hosts that may be reached over plain HTTP.
    pub insecure: BTreeSet<String>,
    /// Certificates trusted besides the system bundle.
    pub extra_ca: Vec<CertificateDer<'static>>,
    pub timeouts: Timeouts,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scheme {
    Https,
    Http,
}

impl Scheme {
    pub fn name(self) -> &'static str {
        match self {
            Scheme::Https => "https",
            Scheme::Http => "http",
        }
    }
}

/// One place to ask, in the order to ask.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub scheme: Scheme,
    /// `host[:port]`.
    pub host: String,
    /// A mirror: its failures lead on to the next endpoint.
    pub mirror: bool,
}

impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}://{}", self.scheme.name(), self.host)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    #[error("mirror {0:?}: use https://host[:port], or http:// for a host listed as insecure")]
    Mirror(String),
}

impl RegistryConfig {
    /// Mirrors of `registry` in order, then `registry` itself.
    pub fn endpoints(&self, registry: &str) -> Result<Vec<Endpoint>, ConfigError> {
        let mut endpoints = Vec::new();
        for address in self.mirrors.get(registry).into_iter().flatten() {
            let (scheme, host) = match address.split_once("://") {
                Some(("https", host)) => (Scheme::Https, host),
                Some(("http", host)) if self.insecure.contains(host) => (Scheme::Http, host),
                _ => return Err(ConfigError::Mirror(address.clone())),
            };
            let host = host.trim_end_matches('/');
            let valid = !host.is_empty()
                && host.bytes().all(|b| {
                    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']')
                });
            if !valid {
                return Err(ConfigError::Mirror(address.clone()));
            }
            endpoints.push(Endpoint {
                scheme,
                host: host.to_owned(),
                mirror: true,
            });
        }
        let host = if registry == DEFAULT_REGISTRY {
            DOCKER_HUB_API
        } else {
            registry
        };
        let scheme = if self.insecure.contains(registry) {
            Scheme::Http
        } else {
            Scheme::Https
        };
        endpoints.push(Endpoint {
            scheme,
            host: host.to_owned(),
            mirror: false,
        });
        Ok(endpoints)
    }

    /// Credentials for an endpoint: by its host, and for the registry itself
    /// also by the registry name (`docker.io`).
    pub fn credentials(&self, registry: &str, endpoint: &Endpoint) -> Option<&Credentials> {
        self.auth.get(&endpoint.host).or_else(|| {
            if endpoint.mirror {
                None
            } else {
                self.auth.get(registry)
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn creds(user: &str) -> Credentials {
        Credentials {
            username: user.to_owned(),
            password: Secret::new("p".to_owned()),
        }
    }

    #[test]
    fn mirrors_come_first_then_the_registry() {
        let mut config = RegistryConfig::default();
        config.mirrors.insert(
            "docker.io".to_owned(),
            vec![
                "https://m1.example/".to_owned(),
                "http://10.0.2.2:5000".to_owned(),
            ],
        );
        config.insecure.insert("10.0.2.2:5000".to_owned());
        let hosts: Vec<String> = config
            .endpoints("docker.io")
            .unwrap()
            .iter()
            .map(|e| format!("{e} {}", e.mirror))
            .collect();
        assert_eq!(
            hosts,
            [
                "https://m1.example true",
                "http://10.0.2.2:5000 true",
                "https://registry-1.docker.io false"
            ]
        );
        let ghcr = config.endpoints("ghcr.io").unwrap();
        assert_eq!(ghcr.len(), 1);
        assert_eq!(ghcr[0].to_string(), "https://ghcr.io");
    }

    #[test]
    fn plain_http_only_for_insecure_hosts() {
        let mut config = RegistryConfig::default();
        config
            .mirrors
            .insert("ghcr.io".to_owned(), vec!["http://m.example".to_owned()]);
        assert!(config.endpoints("ghcr.io").is_err());
        for bad in ["ftp://m", "https://", "https://a b", "m.example"] {
            config
                .mirrors
                .insert("ghcr.io".to_owned(), vec![bad.to_owned()]);
            assert!(config.endpoints("ghcr.io").is_err(), "{bad}");
        }
        config.insecure.insert("localhost:5000".to_owned());
        assert_eq!(
            config.endpoints("localhost:5000").unwrap()[0].scheme,
            Scheme::Http
        );
    }

    #[test]
    fn credentials_by_host_and_registry_name() {
        let mut config = RegistryConfig::default();
        config.auth.insert("docker.io".to_owned(), creds("hub"));
        config.auth.insert("m1.example".to_owned(), creds("mirror"));
        config.mirrors.insert(
            "docker.io".to_owned(),
            vec![
                "https://m1.example".to_owned(),
                "https://m2.example".to_owned(),
            ],
        );
        let endpoints = config.endpoints("docker.io").unwrap();
        let users: Vec<Option<&str>> = endpoints
            .iter()
            .map(|e| {
                config
                    .credentials("docker.io", e)
                    .map(|c| c.username.as_str())
            })
            .collect();
        assert_eq!(users, [Some("mirror"), None, Some("hub")]);
    }
}
