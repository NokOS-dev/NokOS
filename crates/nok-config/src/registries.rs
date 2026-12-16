//! `registries:` of the machine configuration (#69 decisions 3 and 6): mirrors,
//! hosts reached over plain HTTP, and credentials. nokd turns them into the
//! settings of the registry client (nok-image).

use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;

use crate::schema::{ConfigError, value};
use crate::secret::Secret;

const MAX_REGISTRIES: usize = 16;
const MAX_MIRRORS: usize = 8;
const MAX_INSECURE: usize = 16;
const MAX_AUTH: usize = 16;
/// `host[:port]`: a DNS name or bracketed IPv6 address, and a port.
const MAX_HOST: usize = 261;
const MAX_USERNAME: usize = 255;
const MAX_PASSWORD: usize = 4096;

/// Checked registry settings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Registries {
    /// Registry name (`docker.io`) to mirror addresses, tried in order.
    pub mirrors: BTreeMap<String, Vec<String>>,
    /// Hosts (`host[:port]`) that may be reached over plain HTTP.
    pub insecure: BTreeSet<String>,
    /// Host or registry name to its credentials.
    pub auth: BTreeMap<String, Login>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Login {
    pub username: String,
    pub password: Secret,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawRegistries {
    #[serde(default)]
    mirrors: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    insecure: Vec<String>,
    #[serde(default)]
    auth: BTreeMap<String, RawLogin>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLogin {
    username: String,
    password: Secret,
}

/// Letters, digits, `.`, `-`, `:` and brackets (IPv6), as in image names.
fn is_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= MAX_HOST
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']'))
}

pub(crate) fn check(raw: RawRegistries) -> Result<Registries, ConfigError> {
    if raw.mirrors.len() > MAX_REGISTRIES {
        return Err(value(
            "registries.mirrors",
            format!("at most {MAX_REGISTRIES} registries"),
        ));
    }
    if raw.insecure.len() > MAX_INSECURE {
        return Err(value(
            "registries.insecure",
            format!("at most {MAX_INSECURE} hosts"),
        ));
    }
    if raw.auth.len() > MAX_AUTH {
        return Err(value(
            "registries.auth",
            format!("at most {MAX_AUTH} hosts"),
        ));
    }
    let mut insecure = BTreeSet::new();
    for host in raw.insecure {
        if !is_host(&host) {
            return Err(value("registries.insecure", "not a host[:port]"));
        }
        insecure.insert(host);
    }
    let mut mirrors = BTreeMap::new();
    for (registry, addresses) in raw.mirrors {
        if !is_host(&registry) {
            return Err(value("registries.mirrors", "not a registry name"));
        }
        if addresses.is_empty() || addresses.len() > MAX_MIRRORS {
            return Err(value(
                "registries.mirrors",
                format!("give 1 to {MAX_MIRRORS} mirrors per registry"),
            ));
        }
        for address in &addresses {
            check_mirror(address, &insecure)?;
        }
        mirrors.insert(registry, addresses);
    }
    let mut auth = BTreeMap::new();
    for (host, login) in raw.auth {
        if !is_host(&host) {
            return Err(value("registries.auth", "not a host[:port]"));
        }
        let username_ok = !login.username.is_empty()
            && login.username.len() <= MAX_USERNAME
            && !login.username.contains(':')
            && !login.username.chars().any(char::is_control);
        if !username_ok {
            return Err(value(
                "registries.auth.username",
                format!("1 to {MAX_USERNAME} characters without ':'"),
            ));
        }
        let password = login.password.expose();
        if password.is_empty() || password.len() > MAX_PASSWORD {
            return Err(value(
                "registries.auth.password",
                format!("1 to {MAX_PASSWORD} bytes"),
            ));
        }
        auth.insert(
            host,
            Login {
                username: login.username,
                password: login.password,
            },
        );
    }
    Ok(Registries {
        mirrors,
        insecure,
        auth,
    })
}

/// `https://host[:port]`, or `http://` for a host listed as insecure.
fn check_mirror(address: &str, insecure: &BTreeSet<String>) -> Result<(), ConfigError> {
    let host = match address.split_once("://") {
        Some(("https", host)) => host.trim_end_matches('/'),
        Some(("http", host)) => {
            let host = host.trim_end_matches('/');
            if !insecure.contains(host) {
                return Err(value(
                    "registries.mirrors",
                    "http:// only for a host listed in registries.insecure",
                ));
            }
            host
        }
        _ => return Err(value("registries.mirrors", "use https://host[:port]")),
    };
    if !is_host(host) {
        return Err(value("registries.mirrors", "use https://host[:port]"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::{ConfigError, parse};

    fn registries(body: &str) -> Result<super::Registries, ConfigError> {
        let text = format!("version: 1\nregistries:\n{body}");
        parse(text.as_bytes()).map(|c| c.registries.unwrap_or_default())
    }

    fn field_of(body: &str) -> &'static str {
        match registries(body) {
            Err(ConfigError::Value { field, .. }) => field,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn mirrors_insecure_hosts_and_logins_are_read() {
        let r = registries(
            "  mirrors:\n    docker.io: [\"https://m.example/\", \"http://10.0.2.2:5000\"]\n\
             \x20 insecure: [\"10.0.2.2:5000\"]\n\
             \x20 auth:\n    ghcr.io: {username: bot, password: s3cret}\n",
        )
        .unwrap();
        assert_eq!(r.mirrors["docker.io"].len(), 2);
        assert!(r.insecure.contains("10.0.2.2:5000"));
        let login = &r.auth["ghcr.io"];
        assert_eq!(login.username, "bot");
        assert_eq!(login.password.expose(), "s3cret");
        assert!(!format!("{r:?}").contains("s3cret"));
        // Every part may be left out.
        assert_eq!(registries("  {}\n").unwrap(), super::Registries::default());
    }

    #[test]
    fn bad_values_name_their_field() {
        let mirrors = "registries.mirrors";
        for body in [
            "  mirrors: {docker.io: []}\n",
            "  mirrors: {docker.io: [\"ftp://m\"]}\n",
            "  mirrors: {docker.io: [\"m.example\"]}\n",
            "  mirrors: {docker.io: [\"https://a b\"]}\n",
            "  mirrors: {docker.io: [\"http://m.example\"]}\n",
            "  mirrors: {'a b': [\"https://m\"]}\n",
        ] {
            assert_eq!(field_of(body), mirrors, "{body}");
        }
        assert_eq!(field_of("  insecure: ['a/b']\n"), "registries.insecure");
        assert_eq!(
            field_of("  auth: {h: {username: 'a:b', password: p}}\n"),
            "registries.auth.username"
        );
        assert_eq!(
            field_of("  auth: {h: {username: a, password: ''}}\n"),
            "registries.auth.password"
        );
        let many: Vec<String> = (0..17).map(|i| format!("'h{i}'")).collect();
        let body = format!("  insecure: [{}]\n", many.join(", "));
        assert_eq!(field_of(&body), "registries.insecure");
    }

    #[test]
    fn unknown_fields_and_secrets_in_errors() {
        let error = registries("  mirror: {}\n").unwrap_err();
        assert!(matches!(error, ConfigError::Syntax { .. }), "{error:?}");
        let error = registries("  auth: {h: {username: a, password: hunter2, x: 1}}\n")
            .unwrap_err()
            .to_string();
        assert!(!error.contains("hunter2"), "{error}");
    }
}
