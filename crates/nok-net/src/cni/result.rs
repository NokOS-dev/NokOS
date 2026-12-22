//! What CNI plugins print (spec 1.1, "Result types"; 0.3.x and 0.4.0 too).
//!
//! Plugin output is untrusted: everything here is pure, never panics and is
//! fuzzed. The whole result is also kept as JSON, because the next plugin and
//! later DEL and CHECK get it back as `prevResult` with every field.

use std::collections::BTreeSet;
use std::net::IpAddr;

use serde_json::{Map, Value};

/// A successful ADD.
#[derive(Debug, Clone, PartialEq)]
pub struct CniResult {
    pub cni_version: String,
    pub interfaces: Vec<Interface>,
    pub ips: Vec<IpConfig>,
    pub routes: Vec<Route>,
    pub dns: Dns,
    /// As printed.
    pub raw: Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Interface {
    pub name: String,
    pub mac: Option<String>,
    /// The network namespace it is in; `None` on the host.
    pub sandbox: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IpConfig {
    pub address: IpAddr,
    pub prefix: u8,
    pub gateway: Option<IpAddr>,
    /// Index into [`CniResult::interfaces`].
    pub interface: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Route {
    pub dst: IpAddr,
    pub prefix: u8,
    pub gw: Option<IpAddr>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Dns {
    pub nameservers: Vec<String>,
    pub domain: Option<String>,
    pub search: Vec<String>,
    pub options: Vec<String>,
}

/// A failure the plugin reported (spec "Error").
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("CNI error {code}: {msg}{}", if details.is_empty() { String::new() } else { format!(" ({details})") })]
pub struct PluginError {
    pub code: u64,
    pub msg: String,
    pub details: String,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ResultError {
    #[error("not JSON: {0}")]
    Json(String),
    #[error("not a JSON object")]
    NotObject,
    #[error("{0} is wrong")]
    Field(&'static str),
}

impl CniResult {
    /// Addresses of the Pod: those on an interface inside the sandbox, or all
    /// of them if no address names one. IPv4 first, as kubelet lists them.
    pub fn pod_ips(&self) -> Vec<IpAddr> {
        let in_sandbox = |ip: &&IpConfig| {
            ip.interface
                .and_then(|i| self.interfaces.get(i))
                .is_some_and(|i| i.sandbox.is_some())
        };
        let mut ips: Vec<IpAddr> = if self.ips.iter().any(|ip| in_sandbox(&ip)) {
            self.ips
                .iter()
                .filter(in_sandbox)
                .map(|ip| ip.address)
                .collect()
        } else {
            self.ips.iter().map(|ip| ip.address).collect()
        };
        ips.sort_by_key(|ip| ip.is_ipv6());
        let mut seen = BTreeSet::new();
        ips.retain(|ip| seen.insert(*ip));
        ips
    }
}

/// Parses the stdout of a successful ADD.
pub fn parse_result(bytes: &[u8]) -> Result<CniResult, ResultError> {
    let raw: Value = serde_json::from_slice(bytes).map_err(|e| ResultError::Json(e.to_string()))?;
    let top = raw.as_object().ok_or(ResultError::NotObject)?;
    let cni_version = top
        .get("cniVersion")
        .and_then(Value::as_str)
        .ok_or(ResultError::Field("cniVersion"))?
        .to_owned();
    let interfaces = list(top, "interfaces", interface)?;
    let ips = list(top, "ips", |v| ip_config(v, interfaces.len()))?;
    let routes = list(top, "routes", route)?;
    let dns = match top.get("dns") {
        None | Some(Value::Null) => Dns::default(),
        Some(Value::Object(d)) => dns(d)?,
        Some(_) => return Err(ResultError::Field("dns")),
    };
    Ok(CniResult {
        cni_version,
        interfaces,
        ips,
        routes,
        dns,
        raw,
    })
}

/// The error a failing plugin printed, if it printed one.
pub fn parse_error(bytes: &[u8]) -> Option<PluginError> {
    let value: Value = serde_json::from_slice(bytes).ok()?;
    let top = value.as_object()?;
    let text = |key| {
        top.get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    Some(PluginError {
        code: top.get("code")?.as_u64()?,
        msg: text("msg"),
        details: text("details"),
    })
}

fn list<T>(
    top: &Map<String, Value>,
    key: &'static str,
    item: impl Fn(&Value) -> Result<T, ResultError>,
) -> Result<Vec<T>, ResultError> {
    match top.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items.iter().map(item).collect(),
        Some(_) => Err(ResultError::Field(key)),
    }
}

fn interface(value: &Value) -> Result<Interface, ResultError> {
    let map = value.as_object().ok_or(ResultError::Field("interfaces"))?;
    let name = map
        .get("name")
        .and_then(Value::as_str)
        .ok_or(ResultError::Field("interface name"))?;
    let optional = |key| {
        map.get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    Ok(Interface {
        name: name.to_owned(),
        mac: optional("mac"),
        sandbox: optional("sandbox"),
    })
}

fn ip_config(value: &Value, interfaces: usize) -> Result<IpConfig, ResultError> {
    let map = value.as_object().ok_or(ResultError::Field("ips"))?;
    let (address, prefix) = map
        .get("address")
        .and_then(Value::as_str)
        .and_then(cidr)
        .ok_or(ResultError::Field("ip address"))?;
    let gateway = optional_ip(map, "gateway").ok_or(ResultError::Field("ip gateway"))?;
    let interface = match map.get("interface") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let i = v
                .as_u64()
                .and_then(|i| usize::try_from(i).ok())
                .filter(|i| *i < interfaces)
                .ok_or(ResultError::Field("ip interface"))?;
            Some(i)
        }
    };
    Ok(IpConfig {
        address,
        prefix,
        gateway,
        interface,
    })
}

fn route(value: &Value) -> Result<Route, ResultError> {
    let map = value.as_object().ok_or(ResultError::Field("routes"))?;
    let (dst, prefix) = map
        .get("dst")
        .and_then(Value::as_str)
        .and_then(cidr)
        .ok_or(ResultError::Field("route dst"))?;
    let gw = optional_ip(map, "gw").ok_or(ResultError::Field("route gw"))?;
    Ok(Route { dst, prefix, gw })
}

fn dns(map: &Map<String, Value>) -> Result<Dns, ResultError> {
    let strings = |key: &'static str| match map.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| v.as_str().map(str::to_owned).ok_or(ResultError::Field(key)))
            .collect(),
        Some(_) => Err(ResultError::Field(key)),
    };
    Ok(Dns {
        nameservers: strings("nameservers")?,
        domain: map.get("domain").and_then(Value::as_str).map(str::to_owned),
        search: strings("search")?,
        options: strings("options")?,
    })
}

/// `Some(None)` when absent, `None` when present but not an address.
fn optional_ip(map: &Map<String, Value>, key: &str) -> Option<Option<IpAddr>> {
    match map.get(key) {
        None | Some(Value::Null) => Some(None),
        Some(v) => v.as_str()?.parse().ok().map(Some),
    }
}

/// `10.1.0.5/16` or `fd00::5/64`.
fn cidr(text: &str) -> Option<(IpAddr, u8)> {
    let (address, prefix) = text.split_once('/')?;
    let address: IpAddr = address.parse().ok()?;
    let prefix: u8 = prefix.parse().ok()?;
    let max = if address.is_ipv4() { 32 } else { 128 };
    (prefix <= max).then_some((address, prefix))
}
