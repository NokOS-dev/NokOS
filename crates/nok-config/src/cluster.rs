//! `cluster:` of the machine configuration (ADR-021): what kubelet needs to
//! join a cluster. nokd turns it into kubelet's files.

use std::collections::BTreeMap;
use std::net::Ipv4Addr;

use serde::Deserialize;

use crate::schema::{ConfigError, value};
use crate::secret::Secret;

const MAX_SERVER: usize = 270;
const MAX_CA: usize = 16 * 1024;
const MAX_CERTIFICATES: usize = 8;
const MAX_DNS: usize = 3;
const MAX_DOMAIN: usize = 253;
const MAX_LABELS: usize = 32;
const MAX_TAINTS: usize = 16;
/// Kubernetes limits for the name part of a key and for a label value.
const MAX_NAME: usize = 63;
const MAX_PREFIX: usize = 253;
const DEFAULT_DOMAIN: &str = "cluster.local";
const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
const END: &str = "-----END CERTIFICATE-----";

/// Checked join settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cluster {
    /// `https://host[:port]` of the API server.
    pub server: String,
    /// PEM certificates of the cluster CA.
    pub ca: String,
    /// `<id>.<secret>`.
    pub bootstrap_token: Secret,
    pub dns: Vec<Ipv4Addr>,
    pub domain: String,
    pub labels: BTreeMap<String, String>,
    pub taints: Vec<Taint>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Taint {
    pub key: String,
    pub value: Option<String>,
    pub effect: Effect,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    NoSchedule,
    PreferNoSchedule,
    NoExecute,
}

impl Effect {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NoSchedule => "NoSchedule",
            Self::PreferNoSchedule => "PreferNoSchedule",
            Self::NoExecute => "NoExecute",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawCluster {
    server: String,
    ca: String,
    bootstrap_token: Secret,
    #[serde(default)]
    dns: Vec<String>,
    domain: Option<String>,
    #[serde(default)]
    labels: BTreeMap<String, String>,
    #[serde(default)]
    taints: Vec<RawTaint>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTaint {
    key: String,
    value: Option<String>,
    effect: String,
}

pub(crate) fn check(raw: RawCluster) -> Result<Cluster, ConfigError> {
    if !is_server(&raw.server) {
        return Err(value(
            "cluster.server",
            "use https://host[:port] without a path",
        ));
    }
    check_ca(&raw.ca)?;
    if !is_token(raw.bootstrap_token.expose()) {
        // Never the value: it is a secret.
        return Err(value(
            "cluster.bootstrap_token",
            "use <6 of a-z0-9>.<16 of a-z0-9>",
        ));
    }
    if raw.dns.len() > MAX_DNS {
        return Err(value("cluster.dns", format!("at most {MAX_DNS} addresses")));
    }
    let dns = raw
        .dns
        .iter()
        .map(|d| d.parse())
        .collect::<Result<Vec<Ipv4Addr>, _>>()
        .map_err(|_| value("cluster.dns", "not an IPv4 address"))?;
    let domain = raw.domain.unwrap_or_else(|| DEFAULT_DOMAIN.to_owned());
    if !is_dns_subdomain(&domain, MAX_DOMAIN) {
        return Err(value("cluster.domain", "not a DNS name"));
    }
    if raw.labels.len() > MAX_LABELS {
        return Err(value(
            "cluster.labels",
            format!("at most {MAX_LABELS} labels"),
        ));
    }
    for (key, label) in &raw.labels {
        if !is_key(key) {
            return Err(value("cluster.labels", "not a label key"));
        }
        if !kubelet_may_set(key) {
            return Err(value(
                "cluster.labels",
                "kubelet may not set labels in kubernetes.io or k8s.io",
            ));
        }
        if !is_label_value(label) {
            return Err(value("cluster.labels", "not a label value"));
        }
    }
    if raw.taints.len() > MAX_TAINTS {
        return Err(value(
            "cluster.taints",
            format!("at most {MAX_TAINTS} taints"),
        ));
    }
    let taints = raw
        .taints
        .into_iter()
        .map(check_taint)
        .collect::<Result<_, _>>()?;
    Ok(Cluster {
        server: raw.server,
        ca: raw.ca,
        bootstrap_token: raw.bootstrap_token,
        dns,
        domain,
        labels: raw.labels,
        taints,
    })
}

fn check_taint(raw: RawTaint) -> Result<Taint, ConfigError> {
    if !is_key(&raw.key) {
        return Err(value("cluster.taints", "not a taint key"));
    }
    if let Some(v) = &raw.value
        && !is_label_value(v)
    {
        return Err(value("cluster.taints", "not a taint value"));
    }
    let effect = match raw.effect.as_str() {
        "NoSchedule" => Effect::NoSchedule,
        "PreferNoSchedule" => Effect::PreferNoSchedule,
        "NoExecute" => Effect::NoExecute,
        _ => {
            return Err(value(
                "cluster.taints",
                "effect must be NoSchedule, PreferNoSchedule or NoExecute",
            ));
        }
    };
    Ok(Taint {
        key: raw.key,
        value: raw.value,
        effect,
    })
}

/// `https://host[:port]`: a DNS name, an IPv4 address or a bracketed IPv6
/// address, with an optional port and nothing after it but one `/`.
fn is_server(server: &str) -> bool {
    if server.len() > MAX_SERVER {
        return false;
    }
    let Some(rest) = server.strip_prefix("https://") else {
        return false;
    };
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    let (host_ok, port) = if let Some(after) = rest.strip_prefix('[') {
        let Some((inside, tail)) = after.split_once(']') else {
            return false;
        };
        let port = match tail {
            "" => None,
            _ => match tail.strip_prefix(':') {
                Some(port) => Some(port),
                None => return false,
            },
        };
        (inside.parse::<std::net::Ipv6Addr>().is_ok(), port)
    } else {
        let (host, port) = match rest.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (rest, None),
        };
        let ok = host.parse::<Ipv4Addr>().is_ok() || is_dns_subdomain(host, MAX_DOMAIN);
        (ok, port)
    };
    host_ok && port.is_none_or(|p| p.len() <= 5 && p.parse::<u16>().is_ok_and(|n| n > 0))
}

/// One or more PEM certificate blocks and nothing else but white space.
fn check_ca(ca: &str) -> Result<(), ConfigError> {
    let bad = |problem: &str| Err(value("cluster.ca", problem));
    if ca.len() > MAX_CA {
        return bad("larger than 16 KiB");
    }
    let mut count = 0;
    let mut inside = false;
    let mut body = 0;
    for line in ca.lines().map(str::trim) {
        if line.is_empty() {
            continue;
        }
        match (inside, line) {
            (false, BEGIN) => {
                inside = true;
                body = 0;
            }
            (true, END) => {
                if body == 0 {
                    return bad("an empty certificate");
                }
                inside = false;
                count += 1;
            }
            (true, _) if is_base64_line(line) => body += 1,
            _ => return bad("not PEM certificates"),
        }
    }
    if inside || count == 0 {
        return bad("not PEM certificates");
    }
    if count > MAX_CERTIFICATES {
        return bad("more than 8 certificates");
    }
    Ok(())
}

fn is_base64_line(line: &str) -> bool {
    line.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
}

/// A bootstrap token, as kubeadm makes them.
fn is_token(token: &str) -> bool {
    let valid = |part: &str, len: usize| {
        part.len() == len
            && part
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    };
    token
        .split_once('.')
        .is_some_and(|(id, secret)| valid(id, 6) && valid(secret, 16))
}

/// Lower case DNS labels separated by dots.
fn is_dns_subdomain(name: &str, max: usize) -> bool {
    !name.is_empty()
        && name.len() <= max
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= MAX_NAME
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                && !label.starts_with('-')
                && !label.ends_with('-')
        })
}

/// A Kubernetes qualified name: `[prefix/]name`.
fn is_key(key: &str) -> bool {
    let (prefix, name) = match key.split_once('/') {
        Some((prefix, name)) => (Some(prefix), name),
        None => (None, key),
    };
    prefix.is_none_or(|p| is_dns_subdomain(p, MAX_PREFIX)) && is_name(name)
}

/// 1 to 63 letters, digits, `-`, `_` and `.`, starting and ending with a
/// letter or digit.
fn is_name(name: &str) -> bool {
    let edge = |b: Option<&u8>| b.is_some_and(u8::is_ascii_alphanumeric);
    !name.is_empty()
        && name.len() <= MAX_NAME
        && edge(name.as_bytes().first())
        && edge(name.as_bytes().last())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn is_label_value(label: &str) -> bool {
    label.is_empty() || is_name(label)
}

/// Labels in `kubernetes.io` and `k8s.io` that kubelet sets with
/// `--node-labels`; it refuses to start with any other in those namespaces.
const KUBELET_LABELS: &[&str] = &[
    "kubernetes.io/hostname",
    "kubernetes.io/instance-type",
    "kubernetes.io/os",
    "kubernetes.io/arch",
    "beta.kubernetes.io/instance-type",
    "beta.kubernetes.io/os",
    "beta.kubernetes.io/arch",
    "failure-domain.beta.kubernetes.io/zone",
    "failure-domain.beta.kubernetes.io/region",
    "topology.kubernetes.io/zone",
    "topology.kubernetes.io/region",
    "node.kubernetes.io/instance-type",
];
/// Namespaces kept for kubelet's own labels.
const KUBELET_NAMESPACES: &[&str] = &["kubelet.kubernetes.io", "node.kubernetes.io"];

fn kubelet_may_set(key: &str) -> bool {
    let Some((prefix, _)) = key.split_once('/') else {
        return true;
    };
    let kubernetes = |ns: &str| prefix == ns || prefix.ends_with(&format!(".{ns}"));
    if !kubernetes("kubernetes.io") && !kubernetes("k8s.io") {
        return true;
    }
    KUBELET_LABELS.contains(&key)
        || KUBELET_NAMESPACES
            .iter()
            .any(|ns| prefix == *ns || prefix.ends_with(&format!(".{ns}")))
}

#[cfg(test)]
mod tests {
    use crate::{ConfigError, parse};

    const CA: &str =
        "-----BEGIN CERTIFICATE-----\nMIIBszCCAVmgAwIBAgIUQ0E=\nAAAA\n-----END CERTIFICATE-----\n";
    const TOKEN: &str = "abcdef.0123456789abcdef";

    /// A configuration whose cluster section is `server`, `ca` and `token`
    /// as given, and `extra` lines.
    fn text(server: &str, ca: &str, token: &str, extra: &str) -> String {
        let ca: String = ca.lines().map(|l| format!("    {l}\n")).collect();
        format!(
            "version: 1\nhostname: worker-1\ncluster:\n  server: {server}\n  ca: |\n{ca}  bootstrap_token: {token}\n{extra}"
        )
    }

    fn cluster(extra: &str) -> Result<super::Cluster, ConfigError> {
        let text = text("https://10.0.2.2:6443", CA, TOKEN, extra);
        parse(text.as_bytes()).map(|c| c.cluster.expect("cluster"))
    }

    fn field_of(text: &str) -> &'static str {
        match parse(text.as_bytes()) {
            Err(ConfigError::Value { field, .. }) => field,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_full_section_is_read() {
        let c = cluster(
            "  dns: [10.96.0.10]\n  domain: k8s.example\n  labels: {nokos.dev/pool: a, tier: ''}\n  taints:\n    - {key: dedicated, value: gpu, effect: NoSchedule}\n    - {key: example.com/drain, effect: NoExecute}\n",
        )
        .unwrap();
        assert_eq!(c.server, "https://10.0.2.2:6443");
        assert!(c.ca.starts_with("-----BEGIN CERTIFICATE-----\n"));
        assert_eq!(c.bootstrap_token.expose(), TOKEN);
        assert_eq!(c.dns, ["10.96.0.10".parse::<std::net::Ipv4Addr>().unwrap()]);
        assert_eq!(c.domain, "k8s.example");
        assert_eq!(c.labels["nokos.dev/pool"], "a");
        assert_eq!(c.taints[0].value.as_deref(), Some("gpu"));
        assert_eq!(c.taints[1].effect, super::Effect::NoExecute);
        assert!(!format!("{c:?}").contains("0123456789abcdef"));
    }

    #[test]
    fn optional_parts_have_defaults() {
        let c = cluster("").unwrap();
        assert!(c.dns.is_empty() && c.labels.is_empty() && c.taints.is_empty());
        assert_eq!(c.domain, "cluster.local");
    }

    #[test]
    fn servers() {
        for good in [
            "https://api.example.com",
            "https://api.example.com:6443/",
            "https://10.0.2.2:6443",
            "https://[fd00::1]:6443",
            "https://[fd00::1]",
        ] {
            assert!(super::is_server(good), "{good}");
        }
        for bad in [
            "http://10.0.2.2:6443",
            "10.0.2.2:6443",
            "https://",
            "https://10.0.2.2:6443/api",
            "https://10.0.2.2:0",
            "https://10.0.2.2:65536",
            "https://10.0.2.2:",
            "https://user@host",
            "https://Host",
            "https://[fd00::1",
            "https://[nothost]:1",
            "https://[fd00::1]x",
        ] {
            assert!(!super::is_server(bad), "{bad}");
        }
    }

    #[test]
    fn bad_values_name_their_field() {
        let field = |server: &str, ca: &str, token: &str, extra: &str| {
            field_of(&text(server, ca, token, extra))
        };
        let ok = "https://10.0.2.2:6443";
        assert_eq!(field("http://x", CA, TOKEN, ""), "cluster.server");
        assert_eq!(field(ok, "not pem", TOKEN, ""), "cluster.ca");
        for ca in [
            "-----BEGIN CERTIFICATE-----\nAAAA\n",
            "-----BEGIN CERTIFICATE-----\n-----END CERTIFICATE-----\n",
            "-----BEGIN CERTIFICATE-----\nAA AA!\n-----END CERTIFICATE-----\n",
            "-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n",
        ] {
            assert_eq!(field(ok, ca, TOKEN, ""), "cluster.ca", "{ca}");
        }
        let nine = CA.repeat(9);
        assert_eq!(field(ok, &nine, TOKEN, ""), "cluster.ca");
        for token in [
            "abcdef",
            "ABCDEF.0123456789abcdef",
            "abcdef.0123456789abcde",
        ] {
            assert_eq!(field(ok, CA, token, ""), "cluster.bootstrap_token");
        }
        let extra = |extra: &str| field(ok, CA, TOKEN, extra);
        assert_eq!(extra("  dns: [10.96.0.300]\n"), "cluster.dns");
        assert_eq!(extra("  dns: [a, b, c, d]\n"), "cluster.dns");
        assert_eq!(extra("  domain: Bad_Domain\n"), "cluster.domain");
        assert_eq!(extra("  labels: {'a b': x}\n"), "cluster.labels");
        assert_eq!(extra("  labels: {a: 'x y'}\n"), "cluster.labels");
        assert_eq!(
            extra("  labels: {node-role.kubernetes.io/worker: ''}\n"),
            "cluster.labels"
        );
        assert_eq!(
            extra("  taints: [{key: a, effect: Sometimes}]\n"),
            "cluster.taints"
        );
        assert_eq!(
            extra("  taints: [{key: -a, effect: NoSchedule}]\n"),
            "cluster.taints"
        );
    }

    #[test]
    fn kubelet_labels() {
        for ok in [
            "tier",
            "nokos.dev/pool",
            "topology.kubernetes.io/zone",
            "node.kubernetes.io/exclude-from-external-load-balancers",
            "x.kubelet.kubernetes.io/y",
        ] {
            assert!(super::kubelet_may_set(ok), "{ok}");
        }
        for refused in [
            "node-role.kubernetes.io/worker",
            "kubernetes.io/role",
            "example.k8s.io/a",
        ] {
            assert!(!super::kubelet_may_set(refused), "{refused}");
        }
    }

    #[test]
    fn a_cluster_needs_a_hostname() {
        let text = text("https://10.0.2.2:6443", CA, TOKEN, "").replace("hostname: worker-1\n", "");
        assert_eq!(field_of(&text), "hostname");
    }

    #[test]
    fn the_token_never_shows_in_errors() {
        let secret = "0123456789abcdef";
        for extra in [
            "  dns: [x]\n",
            "  extra: 1\n",
            "  labels: [\n",
            "  taints: [{key: a, effect: x}]\n",
        ] {
            let text = text("https://10.0.2.2:6443", CA, TOKEN, extra);
            let error = parse(text.as_bytes()).unwrap_err().to_string();
            assert!(!error.contains(secret), "{error}");
        }
        let text = text("https://10.0.2.2:6443", CA, "abcdef.0123456789ABCDEF", "");
        let error = parse(text.as_bytes()).unwrap_err().to_string();
        assert!(!error.contains("0123456789ABCDEF"), "{error}");
    }
}
