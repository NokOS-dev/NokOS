//! CNI network configuration lists (spec 1.1, "Configuration format").
//!
//! The files in `/etc/cni/net.d` are written by DaemonSets, so they are
//! untrusted: everything here is pure, never panics and is fuzzed.

use serde_json::{Map, Value};

/// Versions this executor speaks, oldest first. flannel still writes 0.3.1.
pub const SUPPORTED: &[&str] = &["0.3.0", "0.3.1", "0.4.0", "1.0.0", "1.1.0"];

/// A network: plugins that run in order on one interface.
#[derive(Debug, Clone, PartialEq)]
pub struct NetworkList {
    pub name: String,
    /// The version chosen for every plugin of the list.
    pub cni_version: String,
    pub disable_check: bool,
    pub plugins: Vec<Plugin>,
}

/// One plugin of a list.
#[derive(Debug, Clone, PartialEq)]
pub struct Plugin {
    /// The `type`: the program to run.
    pub kind: String,
    /// Capabilities the plugin asks for (`"capabilities": {"portMappings": true}`).
    pub capabilities: Vec<String>,
    /// Its configuration as written, given to the plugin with a few fields added.
    pub raw: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    #[error("not JSON: {0}")]
    Json(String),
    #[error("not a JSON object")]
    NotObject,
    #[error("{0} is missing or not a string")]
    Missing(&'static str),
    #[error("network name {0:?} is not allowed")]
    Name(String),
    #[error("plugin type {0:?} is not allowed")]
    Kind(String),
    #[error("no supported CNI version in {0}")]
    Version(String),
    #[error("the list has no plugins")]
    NoPlugins,
    #[error("{0} must be {1}")]
    Type(&'static str, &'static str),
}

impl NetworkList {
    /// Whether CHECK exists in the chosen version (0.4.0 and later).
    pub fn has_check(&self) -> bool {
        version_index(&self.cni_version) >= version_index("0.4.0")
    }

    /// Whether STATUS exists in the chosen version (1.1.0 and later).
    pub fn has_status(&self) -> bool {
        version_index(&self.cni_version) >= version_index("1.1.0")
    }
}

/// Reads a file by its name: `*.conflist` is a list, `*.conf` and `*.json`
/// hold one plugin. `None` for other names, which are not configurations.
pub fn parse_file(name: &str, bytes: &[u8]) -> Option<Result<NetworkList, ConfigError>> {
    if name.ends_with(".conflist") {
        Some(parse_list(bytes))
    } else if name.ends_with(".conf") || name.ends_with(".json") {
        Some(parse_single(bytes))
    } else {
        None
    }
}

/// What [`choose`] found.
#[derive(Debug, Default)]
pub struct Choice<'a> {
    /// The file in use and its network.
    pub chosen: Option<(&'a str, NetworkList)>,
    /// Configurations before it that do not parse, for the log.
    pub skipped: Vec<(&'a str, ConfigError)>,
}

/// The configuration in use: the first file, by name, that parses.
pub fn choose(files: &[(String, Vec<u8>)]) -> Choice<'_> {
    let mut sorted: Vec<_> = files.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    let mut choice = Choice::default();
    for (name, bytes) in sorted {
        match parse_file(name, bytes) {
            Some(Ok(list)) => {
                choice.chosen = Some((name, list));
                break;
            }
            Some(Err(e)) => choice.skipped.push((name.as_str(), e)),
            None => {}
        }
    }
    choice
}

/// A network configuration list.
pub fn parse_list(bytes: &[u8]) -> Result<NetworkList, ConfigError> {
    let top = object(bytes)?;
    let name = network_name(&top)?;
    let cni_version = choose_version(&top)?;
    let disable_check = match top.get("disableCheck") {
        None => false,
        Some(Value::Bool(b)) => *b,
        // libcni also takes the strings "true" and "false".
        Some(Value::String(s)) if s == "true" || s == "false" => s == "true",
        Some(_) => return Err(ConfigError::Type("disableCheck", "a boolean")),
    };
    let plugins = match top.get("plugins") {
        Some(Value::Array(list)) => list,
        _ => return Err(ConfigError::Type("plugins", "an array")),
    };
    if plugins.is_empty() {
        return Err(ConfigError::NoPlugins);
    }
    let plugins = plugins
        .iter()
        .map(|p| match p {
            Value::Object(raw) => plugin(raw.clone()),
            _ => Err(ConfigError::Type("a plugin", "an object")),
        })
        .collect::<Result<_, _>>()?;
    Ok(NetworkList {
        name,
        cni_version,
        disable_check,
        plugins,
    })
}

/// A configuration with one plugin, as a list of one.
pub fn parse_single(bytes: &[u8]) -> Result<NetworkList, ConfigError> {
    let raw = object(bytes)?;
    let name = network_name(&raw)?;
    let cni_version = choose_version(&raw)?;
    Ok(NetworkList {
        name,
        cni_version,
        disable_check: false,
        plugins: vec![plugin(raw)?],
    })
}

fn object(bytes: &[u8]) -> Result<Map<String, Value>, ConfigError> {
    match serde_json::from_slice(bytes) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err(ConfigError::NotObject),
        Err(e) => Err(ConfigError::Json(e.to_string())),
    }
}

fn string<'a>(map: &'a Map<String, Value>, key: &'static str) -> Result<&'a str, ConfigError> {
    map.get(key)
        .and_then(Value::as_str)
        .ok_or(ConfigError::Missing(key))
}

/// The name becomes part of a file name in the result cache.
fn network_name(map: &Map<String, Value>) -> Result<String, ConfigError> {
    let name = string(map, "name")?;
    let ok = name.len() <= 128
        && name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
    if ok {
        Ok(name.to_owned())
    } else {
        Err(ConfigError::Name(name.to_owned()))
    }
}

/// The highest version in `cniVersions` (1.1) that is supported, else
/// `cniVersion`, which must be supported.
fn choose_version(map: &Map<String, Value>) -> Result<String, ConfigError> {
    if let Some(Value::Array(list)) = map.get("cniVersions") {
        let best = list
            .iter()
            .filter_map(Value::as_str)
            .filter(|v| SUPPORTED.contains(v))
            .max_by_key(|v| version_index(v));
        if let Some(best) = best {
            return Ok(best.to_owned());
        }
    }
    let version = string(map, "cniVersion")?;
    if SUPPORTED.contains(&version) {
        Ok(version.to_owned())
    } else {
        Err(ConfigError::Version(version.to_owned()))
    }
}

fn version_index(version: &str) -> usize {
    SUPPORTED
        .iter()
        .position(|v| *v == version)
        .map_or(0, |i| i.saturating_add(1))
}

fn plugin(raw: Map<String, Value>) -> Result<Plugin, ConfigError> {
    let kind = string(&raw, "type")?;
    // Looked up in the plugin folders: a path would escape them.
    let ok = !kind.is_empty()
        && kind != "."
        && kind != ".."
        && !kind.contains('/')
        && !kind.contains('\0');
    if !ok {
        return Err(ConfigError::Kind(kind.to_owned()));
    }
    let capabilities = match raw.get("capabilities") {
        None => Vec::new(),
        Some(Value::Object(caps)) => caps
            .iter()
            .filter(|(_, on)| on.as_bool() == Some(true))
            .map(|(name, _)| name.clone())
            .collect(),
        Some(_) => return Err(ConfigError::Type("capabilities", "an object")),
    };
    Ok(Plugin {
        kind: kind.to_owned(),
        capabilities,
        raw,
    })
}
