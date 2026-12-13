//! Image config: only the fields needed to run the image (#66).
//!
//! OCI and Docker configs share this shape. Docker writes `null` for empty
//! lists, which reads as empty.

use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer};

use crate::digest::Digest;
use crate::limits::{self, LimitError};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ImageConfig {
    pub architecture: String,
    pub os: String,
    #[serde(default)]
    pub variant: Option<String>,
    #[serde(default, deserialize_with = "nullable")]
    pub config: RunConfig,
    pub rootfs: RootFs,
}

/// How to run the image. Field names as in the specs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct RunConfig {
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default, deserialize_with = "nullable")]
    pub env: Vec<String>,
    #[serde(default)]
    pub entrypoint: Option<Vec<String>>,
    #[serde(default)]
    pub cmd: Option<Vec<String>>,
    #[serde(default)]
    pub working_dir: Option<String>,
    #[serde(default)]
    pub stop_signal: Option<String>,
    #[serde(default, deserialize_with = "nullable")]
    pub labels: BTreeMap<String, String>,
}

/// The layers as they are unpacked, bottom first (WBS 2.6 checks them).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RootFs {
    #[serde(rename = "type")]
    pub typ: String,
    pub diff_ids: Vec<Digest>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    #[error(transparent)]
    Limit(#[from] LimitError),
    #[error("not an image config: {0}")]
    Json(String),
    #[error("rootfs type {0:?} is not supported (layers)")]
    RootFsType(String),
    #[error("{what} has an entry of {len} bytes, more than {max}", max = limits::MAX_ITEM)]
    Item { what: &'static str, len: usize },
}

/// `null` reads as the default (empty).
fn nullable<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// Parses an image config (fuzzing entry point, WBS 2.7).
pub fn parse_config(bytes: &[u8]) -> Result<ImageConfig, ConfigError> {
    limits::check_size("config", bytes, limits::MAX_CONFIG)?;
    limits::check_depth(bytes)?;
    let config: ImageConfig =
        serde_json::from_slice(bytes).map_err(|e| ConfigError::Json(e.to_string()))?;
    if config.rootfs.typ != "layers" {
        return Err(ConfigError::RootFsType(config.rootfs.typ));
    }
    limits::check_count(
        "rootfs.diff_ids",
        config.rootfs.diff_ids.len(),
        limits::MAX_LAYERS,
    )?;
    let run = &config.config;
    let lists: [(&'static str, &[String]); 3] = [
        ("Env", &run.env),
        ("Entrypoint", run.entrypoint.as_deref().unwrap_or_default()),
        ("Cmd", run.cmd.as_deref().unwrap_or_default()),
    ];
    for (what, list) in lists {
        limits::check_count(what, list.len(), limits::MAX_ITEMS)?;
        if let Some(long) = list.iter().find(|s| s.len() > limits::MAX_ITEM) {
            return Err(ConfigError::Item {
                what,
                len: long.len(),
            });
        }
    }
    limits::check_count("Labels", run.labels.len(), limits::MAX_ITEMS)?;
    Ok(config)
}
