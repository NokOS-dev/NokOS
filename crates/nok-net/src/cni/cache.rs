//! The result of each ADD, kept for DEL and CHECK (spec 1.1, "Caching").
//!
//! DEL must run with the configuration and the result of the ADD, even if
//! the configuration file has changed since or nokd has restarted. One JSON
//! file per attachment, written atomically.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use super::config::{ConfigError, NetworkList, parse_list};
use super::invoke::Attachment;

const KIND: &str = "nokCniCacheV1";

/// One cached ADD.
#[derive(Debug, Clone, PartialEq)]
pub struct Cached {
    pub list: NetworkList,
    pub attachment: Attachment,
    pub result: Value,
}

#[derive(Debug, thiserror::Error)]
pub enum CacheError {
    #[error("{0:?} is not allowed in a cache file name")]
    Name(String),
    #[error("cache file {0}: {1}")]
    Broken(PathBuf, String),
    #[error("cache file {0}: {1}")]
    Config(PathBuf, ConfigError),
    #[error(transparent)]
    Write(#[from] nok_common::fs::AtomicWriteError),
}

/// `<dir>/<network>-<container>-<interface>.json`.
pub fn path(dir: &Path, network: &str, attachment: &Attachment) -> Result<PathBuf, CacheError> {
    for part in [network, &attachment.container_id, &attachment.ifname] {
        let ok = !part.is_empty()
            && part.len() <= 128
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
            && part != "."
            && part != "..";
        if !ok {
            return Err(CacheError::Name(part.to_owned()));
        }
    }
    Ok(dir.join(format!(
        "{network}-{}-{}.json",
        attachment.container_id, attachment.ifname
    )))
}

/// The file contents for `cached`.
pub fn encode(cached: &Cached) -> Vec<u8> {
    let list = &cached.list;
    let a = &cached.attachment;
    let plugins: Vec<Value> = list
        .plugins
        .iter()
        .map(|p| Value::Object(p.raw.clone()))
        .collect();
    let value = json!({
        "kind": KIND,
        "network": {
            "name": list.name,
            "cniVersion": list.cni_version,
            "disableCheck": list.disable_check,
            "plugins": plugins,
        },
        "containerId": a.container_id,
        "netns": a.netns,
        "ifName": a.ifname,
        "args": a.args,
        "capabilityArgs": a.capability_args,
        "result": cached.result,
    });
    serde_json::to_vec_pretty(&value).unwrap_or_default()
}

/// Reads what [`encode`] wrote; `path` is for the messages.
pub fn decode(path: &Path, bytes: &[u8]) -> Result<Cached, CacheError> {
    let broken = |why: &str| CacheError::Broken(path.to_owned(), why.to_owned());
    let value: Value = serde_json::from_slice(bytes).map_err(|e| broken(&e.to_string()))?;
    let top = value.as_object().ok_or_else(|| broken("not an object"))?;
    if top.get("kind").and_then(Value::as_str) != Some(KIND) {
        return Err(broken("unknown kind"));
    }
    let network = top.get("network").ok_or_else(|| broken("no network"))?;
    let network = serde_json::to_vec(network).map_err(|e| broken(&e.to_string()))?;
    let list = parse_list(&network).map_err(|e| CacheError::Config(path.to_owned(), e))?;
    let text = |key: &str| {
        top.get(key)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| broken(key))
    };
    let args = match top.get("args") {
        Some(Value::Array(pairs)) => pairs
            .iter()
            .map(|pair| match pair.as_array().map(Vec::as_slice) {
                Some([Value::String(k), Value::String(v)]) => Ok((k.clone(), v.clone())),
                _ => Err(broken("args")),
            })
            .collect::<Result<_, _>>()?,
        _ => return Err(broken("args")),
    };
    let capability_args = match top.get("capabilityArgs") {
        Some(Value::Object(map)) => map.clone(),
        _ => Map::new(),
    };
    Ok(Cached {
        list,
        attachment: Attachment {
            container_id: text("containerId")?,
            netns: text("netns")?,
            ifname: text("ifName")?,
            args,
            capability_args,
        },
        result: top.get("result").cloned().ok_or_else(|| broken("result"))?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cached() -> Cached {
        let text = r#"{"name":"cbr0","cniVersion":"0.3.1","plugins":[
            {"type":"flannel","delegate":{"isDefaultGateway":true}},
            {"type":"portmap","capabilities":{"portMappings":true}}]}"#;
        let mut caps = Map::new();
        caps.insert("portMappings".into(), json!([{"hostPort": 80}]));
        Cached {
            list: parse_list(text.as_bytes()).unwrap(),
            attachment: Attachment {
                container_id: "0123abcd".into(),
                netns: "/run/nok/sandboxes/0123abcd/ns/net".into(),
                ifname: "eth0".into(),
                args: vec![("K8S_POD_NAME".into(), "web".into())],
                capability_args: caps,
            },
            result: json!({"cniVersion": "0.3.1", "ips": [{"address": "10.244.0.5/24"}]}),
        }
    }

    #[test]
    fn round_trips() {
        let cached = cached();
        let path = Path::new("/c/x.json");
        assert_eq!(decode(path, &encode(&cached)).unwrap(), cached);
    }

    #[test]
    fn file_name_parts_cannot_escape() {
        let mut a = cached().attachment;
        let dir = Path::new("/var/lib/nok/cni/results");
        assert_eq!(
            path(dir, "cbr0", &a).unwrap(),
            dir.join("cbr0-0123abcd-eth0.json")
        );
        for bad in ["", "..", "a/b", "a b"] {
            a.container_id = bad.into();
            assert!(path(dir, "cbr0", &a).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn broken_files_are_errors() {
        let path = Path::new("/c/x.json");
        for text in [
            "",
            "[]",
            r#"{"kind":"other"}"#,
            r#"{"kind":"nokCniCacheV1"}"#,
        ] {
            assert!(decode(path, text.as_bytes()).is_err(), "{text:?}");
        }
        let mut value: Value = serde_json::from_slice(&encode(&cached())).unwrap();
        value["args"] = json!([["only-key"]]);
        assert!(decode(path, &serde_json::to_vec(&value).unwrap()).is_err());
    }
}
