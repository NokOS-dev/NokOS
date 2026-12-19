//! ADD, CHECK, DEL, STATUS and VERSION over a whole network configuration
//! list (spec 1.1, "Execution of Network Configurations").

use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Value, json};

use super::cache::{self, CacheError, Cached};
use super::config::{self, NetworkList};
use super::exec::{Exec, ExecError};
use super::invoke::{self, Attachment, Command};
use super::result::{CniResult, ResultError, parse_result};

/// Written by DaemonSets (ADR-020).
pub const CONF_DIR: &str = "/etc/cni/net.d";
/// Plugins of DaemonSets first, then the ones in the root filesystem.
pub const BIN_DIRS: &[&str] = &["/opt/cni/bin", "/usr/libexec/cni"];
pub const CACHE_DIR: &str = "/var/lib/nok/cni/results";
/// For one plugin call.
pub const TIMEOUT: Duration = Duration::from_secs(60);

/// The CNI executor.
#[derive(Debug, Clone)]
pub struct Cni {
    pub conf_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub exec: Exec,
}

#[derive(Debug, thiserror::Error)]
pub enum CniError {
    #[error("no CNI configuration in {0}")]
    NoConfig(PathBuf),
    #[error(transparent)]
    Exec(#[from] ExecError),
    #[error("plugin {0} printed a wrong result: {1}")]
    Result(String, ResultError),
    #[error(transparent)]
    Cache(#[from] CacheError),
    #[error("no cached result for {0}")]
    NotCached(String),
    #[error("plugin {0} printed a wrong VERSION answer")]
    Version(String),
}

impl Default for Cni {
    fn default() -> Self {
        Self {
            conf_dir: CONF_DIR.into(),
            cache_dir: CACHE_DIR.into(),
            exec: Exec {
                dirs: BIN_DIRS.iter().map(PathBuf::from).collect(),
                timeout: TIMEOUT,
            },
        }
    }
}

impl Cni {
    /// The network in use: the first valid file by name. Broken files
    /// before it are logged.
    pub fn load(&self) -> Result<(String, NetworkList), CniError> {
        let no_config = || CniError::NoConfig(self.conf_dir.clone());
        let entries = fs::read_dir(&self.conf_dir).map_err(|_| no_config())?;
        let files: Vec<(String, Vec<u8>)> = entries
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().into_string().ok()?;
                // A DaemonSet may still be writing; a later call sees it.
                let bytes = fs::read(e.path()).ok()?;
                Some((name, bytes))
            })
            .collect();
        let choice = config::choose(&files);
        for (file, error) in &choice.skipped {
            tracing::warn!("CNI configuration {file} skipped: {error}");
        }
        choice
            .chosen
            .map(|(file, list)| (file.to_owned(), list))
            .ok_or_else(no_config)
    }

    /// Runs every plugin with ADD, in order, and caches the result.
    pub async fn add(&self, attachment: &Attachment) -> Result<CniResult, CniError> {
        let (_, list) = self.load()?;
        let mut prev: Option<CniResult> = None;
        for plugin in &list.plugins {
            let stdin = invoke::stdin(
                &list,
                plugin,
                prev.as_ref().map(|r| &r.raw),
                Some(attachment),
            );
            let out = self
                .call(&plugin.kind, Command::Add, attachment, &stdin)
                .await?;
            prev = Some(parse_result(&out).map_err(|e| CniError::Result(plugin.kind.clone(), e))?);
        }
        // A list has at least one plugin.
        let result = prev.ok_or_else(|| CniError::NoConfig(self.conf_dir.clone()))?;
        let path = cache::path(&self.cache_dir, &list.name, attachment)?;
        let cached = Cached {
            list,
            attachment: attachment.clone(),
            result: result.raw.clone(),
        };
        fs::create_dir_all(&self.cache_dir)
            .map_err(|e| CacheError::Broken(self.cache_dir.clone(), e.to_string()))?;
        nok_common::fs::write_atomic(&path, &cache::encode(&cached)).map_err(CacheError::from)?;
        Ok(result)
    }

    /// Runs CHECK on the cached ADD, if the version has it and the list
    /// does not turn it off.
    pub async fn check(&self, attachment: &Attachment) -> Result<(), CniError> {
        let (_, current) = self.load()?;
        let cached = self
            .cached(&current.name, attachment)?
            .ok_or_else(|| CniError::NotCached(attachment.container_id.clone()))?;
        let list = &cached.list;
        if !list.has_check() || list.disable_check {
            return Ok(());
        }
        for plugin in &list.plugins {
            let stdin = invoke::stdin(list, plugin, Some(&cached.result), Some(attachment));
            self.call(&plugin.kind, Command::Check, attachment, &stdin)
                .await?;
        }
        Ok(())
    }

    /// Runs every plugin with DEL, in reverse order, with what ADD used if
    /// it was cached. Goes on past failures and returns the first; the cache
    /// file goes only when all succeeded, so that a retry has it.
    pub async fn del(&self, attachment: &Attachment) -> Result<(), CniError> {
        let current = self.load();
        let name = match &current {
            Ok((_, list)) => list.name.clone(),
            Err(_) => String::new(),
        };
        let cached = match name.is_empty() {
            true => self.cached_any(attachment)?,
            false => self.cached(&name, attachment)?,
        };
        let (list, prev) = match (cached, current) {
            (Some(c), _) => (c.list, Some(c.result)),
            (None, Ok((_, list))) => (list, None),
            // Nothing was added and nothing can be removed.
            (None, Err(_)) => return Ok(()),
        };
        let mut first = None;
        for plugin in list.plugins.iter().rev() {
            let stdin = invoke::stdin(&list, plugin, prev.as_ref(), Some(attachment));
            if let Err(e) = self
                .call(&plugin.kind, Command::Del, attachment, &stdin)
                .await
            {
                tracing::warn!("CNI DEL: {e}");
                first.get_or_insert(e);
            }
        }
        if let Some(e) = first {
            return Err(e.into());
        }
        let path = cache::path(&self.cache_dir, &list.name, attachment)?;
        let _ = fs::remove_file(path);
        Ok(())
    }

    /// Whether Pods can get a network now: a configuration exists, and its
    /// plugins answer STATUS if the version has it (CRI `NetworkReady`).
    pub async fn status(&self) -> Result<(), CniError> {
        let (_, list) = self.load()?;
        if !list.has_status() {
            return Ok(());
        }
        for plugin in &list.plugins {
            let stdin = invoke::stdin(&list, plugin, None, None);
            let env = invoke::env(Command::Status, None, &self.exec.cni_path());
            self.exec.run(&plugin.kind, &env, &stdin).await?;
        }
        Ok(())
    }

    /// The versions plugin `kind` speaks.
    pub async fn versions(&self, kind: &str) -> Result<Vec<String>, CniError> {
        let env = invoke::env(Command::Version, None, &self.exec.cni_path());
        let stdin = json!({"cniVersion": config::SUPPORTED.last()}).to_string();
        let out = self.exec.run(kind, &env, stdin.as_bytes()).await?;
        let wrong = || CniError::Version(kind.to_owned());
        let value: Value = serde_json::from_slice(&out).map_err(|_| wrong())?;
        value
            .get("supportedVersions")
            .and_then(Value::as_array)
            .ok_or_else(wrong)?
            .iter()
            .map(|v| v.as_str().map(str::to_owned).ok_or_else(wrong))
            .collect()
    }

    async fn call(
        &self,
        kind: &str,
        command: Command,
        attachment: &Attachment,
        stdin: &[u8],
    ) -> Result<Vec<u8>, ExecError> {
        let env = invoke::env(command, Some(attachment), &self.exec.cni_path());
        self.exec.run(kind, &env, stdin).await
    }

    fn cached(&self, network: &str, attachment: &Attachment) -> Result<Option<Cached>, CniError> {
        let path = cache::path(&self.cache_dir, network, attachment)?;
        match fs::read(&path) {
            Ok(bytes) => Ok(Some(cache::decode(&path, &bytes)?)),
            Err(_) => Ok(None),
        }
    }

    /// The cached ADD of the attachment on any network, for a DEL after the
    /// configuration file is gone.
    fn cached_any(&self, attachment: &Attachment) -> Result<Option<Cached>, CniError> {
        let suffix = format!("-{}-{}.json", attachment.container_id, attachment.ifname);
        let Ok(entries) = fs::read_dir(&self.cache_dir) else {
            return Ok(None);
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(network) = name.to_str().and_then(|n| n.strip_suffix(&suffix)) else {
                continue;
            };
            if let Some(cached) = self.cached(network, attachment)? {
                return Ok(Some(cached));
            }
        }
        Ok(None)
    }
}
