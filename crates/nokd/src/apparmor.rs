//! Early, additive loading of precompiled policy from the immutable OS image.

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

use nok_cri::containers::BackendError;
use nok_cri::containers::apparmor::Profile;
use nok_image::digest::{Algorithm, Digest};
use nok_runtime::apparmor::{AppArmor, valid_name};
use serde::Deserialize;

const BUNDLE: &str = "/usr/share/nokos/apparmor";
const KERNEL_POLICY: &str = "/sys/kernel/security/apparmor";
const LOADED: &str = "/run/nok/apparmor-generation";
const MAX_MANIFEST: u64 = 16 * 1024;
const MAX_POLICY: u64 = 4 * 1024 * 1024;
const MAX_PROFILES: usize = 64;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u32,
    kernel_release: String,
    policy_abi: u32,
    sha256: Digest,
    default: String,
    profiles: BTreeSet<String>,
}

#[derive(Debug)]
pub enum Policy {
    Disabled,
    Failed(String),
    Ready(Approved),
}

#[derive(Debug)]
pub struct Approved {
    manifest: Manifest,
    generation: String,
}

fn precondition(reason: impl Into<String>) -> BackendError {
    BackendError::Precondition(reason.into())
}

impl Policy {
    /// Runs before opening the CRI socket. On configuration error the daemon
    /// still serves operations that do not launch a protected process.
    pub fn load() -> Self {
        let path = Path::new(BUNDLE);
        match fs::symlink_metadata(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Self::Disabled,
            Err(error) => Self::Failed(format!("{BUNDLE}: {error}")),
            Ok(metadata)
                if !metadata.is_dir() || metadata.uid() != 0 || metadata.mode() & 0o022 != 0 =>
            {
                Self::Failed(format!("{BUNDLE}: expected a trusted directory"))
            }
            Ok(_) => match Approved::load(path) {
                Ok(policy) => Self::Ready(policy),
                Err(error) => Self::Failed(error),
            },
        }
    }

    pub fn select(&self, profile: Profile) -> Result<Option<AppArmor>, BackendError> {
        if profile == Profile::Unconfined {
            return Ok(Some(AppArmor::Unconfined));
        }
        let policy = match self {
            Self::Disabled if profile == Profile::Unspecified => return Ok(None),
            Self::Disabled => return Err(precondition("AppArmor policy is not configured")),
            Self::Failed(reason) => return Err(precondition(format!("AppArmor policy: {reason}"))),
            Self::Ready(policy) => policy,
        };
        let name = match profile {
            Profile::Localhost(name) => name,
            _ => policy.manifest.default.clone(),
        };
        policy.verify(&name, &policy.generation)?;
        Ok(Some(AppArmor::Profile {
            name,
            generation: policy.generation.clone(),
        }))
    }

    pub fn verify(&self, profile: Option<&AppArmor>) -> Result<(), BackendError> {
        match (profile, self) {
            (Some(AppArmor::Unconfined), _) | (None, Self::Disabled) => Ok(()),
            (None, _) => Err(precondition(
                "container predates the configured AppArmor policy",
            )),
            (Some(AppArmor::Profile { name, generation }), Self::Ready(policy)) => {
                policy.verify(name, generation)
            }
            (_, Self::Failed(reason)) => Err(precondition(format!("AppArmor policy: {reason}"))),
            (_, Self::Disabled) => Err(precondition("AppArmor policy is not configured")),
        }
    }
}

impl Approved {
    fn load(path: &Path) -> Result<Self, String> {
        let manifest_bytes = trusted_file(&path.join("manifest.json"), MAX_MANIFEST)?;
        let manifest: Manifest = serde_json::from_slice(&manifest_bytes)
            .map_err(|e| format!("invalid AppArmor manifest: {e}"))?;
        if manifest.version != 1
            || !(5..=9).contains(&manifest.policy_abi)
            || manifest.sha256.algorithm() != Algorithm::Sha256
            || manifest.profiles.len() > MAX_PROFILES
            || !manifest.profiles.contains(&manifest.default)
            || manifest.profiles.iter().any(|name| !valid_name(name))
        {
            return Err("invalid AppArmor manifest version, ABI, digest or profiles".to_owned());
        }
        let release = fs::read_to_string("/proc/sys/kernel/osrelease")
            .map_err(|e| format!("read kernel release: {e}"))?;
        let abi = fs::read_to_string(format!(
            "{KERNEL_POLICY}/features/policy/versions/v{}",
            manifest.policy_abi
        ))
        .map_err(|e| format!("read AppArmor ABI: {e}"))?;
        if release.trim() != manifest.kernel_release || abi.trim() != "yes" {
            return Err("AppArmor policy ABI or kernel release does not match".to_owned());
        }

        let policy = trusted_file(&path.join("policy.bin"), MAX_POLICY)?;
        if Digest::of(Algorithm::Sha256, &policy) != manifest.sha256 {
            return Err("AppArmor policy digest does not match".to_owned());
        }
        let generation = Digest::of(Algorithm::Sha256, &manifest_bytes)
            .encoded()
            .to_owned();
        let loaded = read_profiles()?;
        match fs::read_to_string(LOADED) {
            Ok(recorded) if recorded == generation => {}
            Ok(_) => return Err("AppArmor bundle changed during this boot".to_owned()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if loaded.lines().any(|line| {
                    let (name, _) = line.rsplit_once(" (").unwrap_or((line, ""));
                    manifest.profiles.contains(name)
                }) {
                    return Err(
                        "AppArmor profile already present without a matching boot record"
                            .to_owned(),
                    );
                }
                let record = Path::new(LOADED);
                fs::create_dir_all("/run/nok")
                    .map_err(|e| format!("create AppArmor boot record directory: {e}"))?;
                load_policy(&policy)?;
                let loaded = read_profiles()?;
                require_enforced(&manifest, &loaded)?;
                nok_common::fs::write_atomic_private(record, generation.as_bytes())
                    .map_err(|e| format!("record AppArmor generation: {e}"))?;
                tracing::info!(%generation, "AppArmor policy bundle loaded");
                return Ok(Self {
                    manifest,
                    generation,
                });
            }
            Err(error) => return Err(format!("read AppArmor boot record: {error}")),
        }
        require_enforced(&manifest, &loaded)?;
        tracing::info!(%generation, "AppArmor policy bundle recovered");
        Ok(Self {
            manifest,
            generation,
        })
    }

    fn verify(&self, name: &str, generation: &str) -> Result<(), BackendError> {
        if generation != self.generation || !self.manifest.profiles.contains(name) {
            return Err(precondition(format!(
                "AppArmor profile {name:?} is outside the approved bundle"
            )));
        }
        if !enforced(&read_profiles().map_err(precondition)?, name) {
            return Err(precondition(format!(
                "AppArmor profile {name:?} is not loaded in enforce mode"
            )));
        }
        Ok(())
    }
}

fn trusted_file(path: &Path, limit: u64) -> Result<Vec<u8>, String> {
    let error = |e: io::Error| format!("{}: {e}", path.display());
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(
            rustix::fs::OFlags::NOFOLLOW.bits() as i32 | rustix::fs::OFlags::NONBLOCK.bits() as i32,
        )
        .open(path)
        .map_err(error)?;
    let meta = file.metadata().map_err(error)?;
    if !meta.is_file() || meta.uid() != 0 || meta.mode() & 0o022 != 0 {
        return Err(format!(
            "{}: expected a trusted regular file",
            path.display()
        ));
    }
    let mut bytes = Vec::new();
    file.take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(error)?;
    if bytes.is_empty() || bytes.len() as u64 > limit {
        return Err(format!("{}: unexpected file size", path.display()));
    }
    Ok(bytes)
}

fn read_profiles() -> Result<String, String> {
    fs::read_to_string(format!("{KERNEL_POLICY}/profiles"))
        .map_err(|e| format!("read AppArmor profiles: {e}"))
}

fn enforced(profiles: &str, name: &str) -> bool {
    profiles
        .lines()
        .any(|line| line.rsplit_once(" (") == Some((name, "enforce)")))
}

fn require_enforced(manifest: &Manifest, loaded: &str) -> Result<(), String> {
    for name in &manifest.profiles {
        if !enforced(loaded, name) {
            return Err(format!(
                "AppArmor profile {name:?} is not loaded in enforce mode"
            ));
        }
    }
    Ok(())
}

fn load_policy(bytes: &[u8]) -> Result<(), String> {
    let count = File::options()
        .write(true)
        .open(format!("{KERNEL_POLICY}/.load"))
        .and_then(|mut file| file.write(bytes))
        .map_err(|e| format!("load precompiled AppArmor policy: {e}"))?;
    if count != bytes.len() {
        return Err("partial AppArmor policy write".to_owned());
    }
    Ok(())
}
