//! Container configuration: the part of the OCI runtime spec that NokOS runs.
//!
//! Field names follow the OCI `config.json`, so a configuration can be written
//! out and given to runc for comparison. Fields NokOS does not implement are
//! not in these types, so reading a `config.json` that has one fails
//! (`deny_unknown_fields`): an unknown security setting is never ignored.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path};

use serde::{Deserialize, Serialize};

/// OCI runtime spec version these types follow.
pub const OCI_VERSION: &str = "1.2.0";

/// Longest container ID.
pub const MAX_ID: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Config {
    pub oci_version: String,
    pub process: Process,
    pub root: Root,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mounts: Vec<Mount>,
    pub linux: Linux,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Process {
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<String>,
    pub cwd: String,
    #[serde(default)]
    pub user: User,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct User {
    pub uid: u32,
    pub gid: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub additional_gids: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Root {
    /// Absolute path on the host.
    pub path: String,
    #[serde(default)]
    pub readonly: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Mount {
    /// Absolute path inside the container.
    pub destination: String,
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub typ: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Linux {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub namespaces: Vec<Namespace>,
    /// Relative to the cgroup v2 root, such as `/nok/<id>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cgroups_path: Option<String>,
    /// Limits written to the container's cgroup ([`crate::cgroup`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<Resources>,
}

/// OCI `linux.resources`: the fields cgroup v2 can honour on NokOS. Block IO,
/// huge pages and devices come later (WBS 2.9, #68).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Resources {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<Memory>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu: Option<Cpu>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pids: Option<Pids>,
    /// Raw cgroup v2 files and values, written last.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub unified: BTreeMap<String, String>,
}

/// Bytes; -1 means no limit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Memory {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reservation: Option<i64>,
    /// Memory plus swap, as in OCI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swap: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Cpu {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shares: Option<u64>,
    /// Microseconds per period; -1 means no limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota: Option<i64>,
    /// Microseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub period: Option<u64>,
    /// CPU list such as `0-3,6`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<String>,
    /// Memory node list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mems: Option<String>,
}

/// 0 or less means no limit.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Pids {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<i64>,
}

/// A new namespace. Joining an existing one (`path`) comes with Pod
/// sandboxes (Phase 3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Namespace {
    #[serde(rename = "type")]
    pub typ: NamespaceType,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NamespaceType {
    Pid,
    Network,
    Mount,
    Ipc,
    Uts,
    Cgroup,
}

/// Why a configuration or ID is refused.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ConfigError {
    #[error("container ID {0:?}: use 1 to {MAX_ID} of A-Z a-z 0-9 _ . -, not . or ..")]
    Id(String),
    #[error("ociVersion {0:?} is not 1.x")]
    Version(String),
    #[error("process.args is empty")]
    NoArgs,
    #[error("{field} {path:?} must be an absolute path without ..")]
    Path { field: &'static str, path: String },
    #[error("environment entry {0:?} has no =")]
    Env(String),
    #[error("namespace {0:?} is listed twice")]
    DuplicateNamespace(NamespaceType),
    #[error("a mount namespace is required")]
    NoMountNamespace,
    #[error("hostname needs a UTS namespace")]
    HostnameWithoutUts,
    #[error("hostname {0:?} is not 1 to 64 bytes of letters, digits, - and .")]
    Hostname(String),
    #[error("mount {destination}: {reason}")]
    Mount { destination: String, reason: String },
    #[error("linux.cgroupsPath must name a cgroup below the root")]
    CgroupRoot,
    #[error("linux.resources.{field}: {reason}")]
    Resource { field: String, reason: String },
}

/// Checks a container ID: it becomes a directory and a cgroup name.
pub fn check_id(id: &str) -> Result<(), ConfigError> {
    let ok = !id.is_empty()
        && id.len() <= MAX_ID
        && id != "."
        && id != ".."
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
    if ok {
        Ok(())
    } else {
        Err(ConfigError::Id(id.to_owned()))
    }
}

/// An absolute path with only normal components (no `.` or `..`).
fn clean_absolute(path: &str) -> bool {
    let path = Path::new(path);
    path.is_absolute()
        && path
            .components()
            .all(|c| matches!(c, Component::RootDir | Component::Normal(_)))
}

impl Config {
    /// Checks everything that can be checked without the machine.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let major = self.oci_version.split('.').next();
        if major != Some("1") {
            return Err(ConfigError::Version(self.oci_version.clone()));
        }
        if self.process.args.is_empty() {
            return Err(ConfigError::NoArgs);
        }
        for (field, path) in [
            ("process.cwd", &self.process.cwd),
            ("root.path", &self.root.path),
        ] {
            if !clean_absolute(path) {
                return Err(ConfigError::Path {
                    field,
                    path: path.clone(),
                });
            }
        }
        if let Some(path) = &self.linux.cgroups_path {
            if !clean_absolute(path) {
                return Err(ConfigError::Path {
                    field: "linux.cgroupsPath",
                    path: path.clone(),
                });
            }
            if path.trim_matches('/').is_empty() {
                return Err(ConfigError::CgroupRoot);
            }
        }
        crate::cgroup::limit_files(self.linux.resources.as_ref())?;
        if let Some(bad) = self.process.env.iter().find(|e| !e.contains('=')) {
            return Err(ConfigError::Env(bad.clone()));
        }
        let mut seen = BTreeSet::new();
        for ns in &self.linux.namespaces {
            if !seen.insert(ns.typ) {
                return Err(ConfigError::DuplicateNamespace(ns.typ));
            }
        }
        if !self.has(NamespaceType::Mount) {
            return Err(ConfigError::NoMountNamespace);
        }
        if let Some(name) = &self.hostname {
            if !self.has(NamespaceType::Uts) {
                return Err(ConfigError::HostnameWithoutUts);
            }
            let ok = !name.is_empty()
                && name.len() <= 64
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'));
            if !ok {
                return Err(ConfigError::Hostname(name.clone()));
            }
        }
        for mount in &self.mounts {
            mount.check()?;
        }
        Ok(())
    }

    pub fn has(&self, typ: NamespaceType) -> bool {
        self.linux.namespaces.iter().any(|ns| ns.typ == typ)
    }

    /// `PATH` from the process environment, or the usual default.
    pub fn path_var(&self) -> &str {
        self.process
            .env
            .iter()
            .find_map(|e| e.strip_prefix("PATH="))
            .unwrap_or("/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin")
    }
}

/// Mount options turned into flags and filesystem data.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MountOptions {
    pub readonly: bool,
    pub nosuid: bool,
    pub nodev: bool,
    pub noexec: bool,
    pub noatime: bool,
    pub strictatime: bool,
    pub bind: bool,
    /// `rbind`: submounts too.
    pub recursive: bool,
    /// `key=value` and other filesystem options, joined by commas.
    pub data: String,
}

/// Filesystem types a mount may name, besides bind mounts.
const FILESYSTEMS: &[&str] = &["proc", "tmpfs", "sysfs", "devpts", "mqueue", "cgroup2"];

impl Mount {
    fn fail(&self, reason: impl Into<String>) -> ConfigError {
        ConfigError::Mount {
            destination: self.destination.clone(),
            reason: reason.into(),
        }
    }

    fn check(&self) -> Result<(), ConfigError> {
        if !clean_absolute(&self.destination) || self.destination == "/" {
            return Err(self.fail("destination must be an absolute path below /, without .."));
        }
        let options = self.options()?;
        if options.bind {
            match &self.source {
                Some(source) if clean_absolute(source) => {}
                _ => return Err(self.fail("a bind mount needs an absolute source without ..")),
            }
        } else {
            match self.typ.as_deref() {
                Some(t) if FILESYSTEMS.contains(&t) => {}
                Some(t) => return Err(self.fail(format!("filesystem type {t:?} is not supported"))),
                None => return Err(self.fail("type is missing")),
            }
        }
        Ok(())
    }

    /// Parses `options`. Unknown flags are refused; `key=value` entries go to
    /// the filesystem.
    pub fn options(&self) -> Result<MountOptions, ConfigError> {
        let mut o = MountOptions {
            bind: self.typ.as_deref() == Some("bind"),
            ..MountOptions::default()
        };
        let mut data = Vec::new();
        for option in &self.options {
            match option.as_str() {
                "ro" => o.readonly = true,
                "rw" => o.readonly = false,
                "nosuid" => o.nosuid = true,
                "nodev" => o.nodev = true,
                "noexec" => o.noexec = true,
                "noatime" => o.noatime = true,
                "strictatime" => o.strictatime = true,
                "relatime" | "suid" | "dev" | "exec" | "private" | "rprivate" => {}
                "bind" => o.bind = true,
                "rbind" => {
                    o.bind = true;
                    o.recursive = true;
                }
                other if other.contains('=') && !other.contains(',') => data.push(other),
                "newinstance" => data.push(option),
                other => return Err(self.fail(format!("option {other:?} is not supported"))),
            }
        }
        o.data = data.join(",");
        Ok(o)
    }
}

/// Finds `name` as the container will: absolute, or along `path_var`.
/// `exists` says whether a path inside the container is an executable file.
pub fn resolve_executable(
    name: &str,
    path_var: &str,
    exists: impl Fn(&str) -> bool,
) -> Option<String> {
    if name.contains('/') {
        return exists(name).then(|| name.to_owned());
    }
    path_var
        .split(':')
        .filter(|dir| dir.starts_with('/'))
        .map(|dir| format!("{}/{name}", dir.trim_end_matches('/')))
        .find(|candidate| exists(candidate))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> Config {
        Config {
            oci_version: OCI_VERSION.to_owned(),
            process: Process {
                args: vec!["/bin/app".to_owned()],
                env: vec!["PATH=/bin".to_owned()],
                cwd: "/".to_owned(),
                user: User::default(),
            },
            root: Root {
                path: "/run/rootfs".to_owned(),
                readonly: true,
            },
            hostname: Some("ctr-1".to_owned()),
            mounts: vec![Mount {
                destination: "/proc".to_owned(),
                typ: Some("proc".to_owned()),
                source: Some("proc".to_owned()),
                options: vec!["nosuid".to_owned(), "nodev".to_owned()],
            }],
            linux: Linux {
                namespaces: [NamespaceType::Mount, NamespaceType::Uts, NamespaceType::Pid]
                    .into_iter()
                    .map(|typ| Namespace { typ })
                    .collect(),
                cgroups_path: Some("/nok/ctr-1".to_owned()),
                resources: Some(Resources {
                    memory: Some(Memory {
                        limit: Some(64 << 20),
                        ..Memory::default()
                    }),
                    cpu: Some(Cpu {
                        shares: Some(512),
                        quota: Some(50_000),
                        ..Cpu::default()
                    }),
                    pids: Some(Pids { limit: Some(100) }),
                    unified: BTreeMap::from([("memory.high".to_owned(), "48M".to_owned())]),
                }),
            },
        }
    }

    #[test]
    fn a_good_configuration_passes_and_round_trips() {
        let c = config();
        assert_eq!(c.validate(), Ok(()));
        let json = serde_json::to_string(&c).unwrap();
        assert!(json.contains("\"ociVersion\":\"1.2.0\""), "{json}");
        assert!(json.contains("\"cgroupsPath\""), "{json}");
        let back: Config = serde_json::from_str(&json).unwrap();
        assert_eq!(back, c);
    }

    #[test]
    fn unknown_fields_are_refused_not_ignored() {
        let mut value = serde_json::to_value(config()).unwrap();
        value["linux"]["seccomp"] = serde_json::json!({"defaultAction": "SCMP_ACT_ALLOW"});
        let err = serde_json::from_value::<Config>(value).unwrap_err();
        assert!(err.to_string().contains("seccomp"), "{err}");

        let mut value = serde_json::to_value(config()).unwrap();
        value["linux"]["namespaces"][0]["path"] = "/proc/1/ns/net".into();
        assert!(serde_json::from_value::<Config>(value).is_err());

        let mut value = serde_json::to_value(config()).unwrap();
        value["linux"]["namespaces"][0]["type"] = "user".into();
        assert!(serde_json::from_value::<Config>(value).is_err());

        for (section, field) in [
            ("memory", "kernel"),
            ("memory", "disableOOMKiller"),
            ("cpu", "realtimeRuntime"),
        ] {
            let mut value = serde_json::to_value(config()).unwrap();
            value["linux"]["resources"][section][field] = 1.into();
            let err = serde_json::from_value::<Config>(value).unwrap_err();
            assert!(err.to_string().contains(field), "{err}");
        }
        let mut value = serde_json::to_value(config()).unwrap();
        value["linux"]["resources"]["blockIO"] = serde_json::json!({"weight": 100});
        assert!(serde_json::from_value::<Config>(value).is_err());
    }

    #[test]
    fn resources_are_checked_with_the_configuration() {
        let mut c = config();
        c.linux.cgroups_path = Some("/".to_owned());
        assert_eq!(c.validate(), Err(ConfigError::CgroupRoot));
        let mut c = config();
        if let Some(r) = c.linux.resources.as_mut() {
            r.unified.insert("cgroup.procs".to_owned(), "1".to_owned());
        }
        assert!(matches!(c.validate(), Err(ConfigError::Resource { .. })));
    }

    #[test]
    fn ids_become_safe_names() {
        for good in ["a", "ctr-1", "x.y_z", &"a".repeat(MAX_ID)] {
            assert_eq!(check_id(good), Ok(()), "{good}");
        }
        for bad in ["", ".", "..", "a/b", "a b", &"a".repeat(MAX_ID + 1), "ü"] {
            assert!(check_id(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn paths_must_be_absolute_and_clean() {
        let mut c = config();
        c.root.path = "rootfs".to_owned();
        assert!(matches!(
            c.validate(),
            Err(ConfigError::Path {
                field: "root.path",
                ..
            })
        ));
        let mut c = config();
        c.process.cwd = "/a/../b".to_owned();
        assert!(matches!(c.validate(), Err(ConfigError::Path { .. })));
        let mut c = config();
        c.linux.cgroups_path = Some("/nok/../x".to_owned());
        assert!(matches!(c.validate(), Err(ConfigError::Path { .. })));
        let mut c = config();
        c.mounts[0].destination = "/proc/../etc".to_owned();
        assert!(matches!(c.validate(), Err(ConfigError::Mount { .. })));
        let mut c = config();
        c.mounts[0].destination = "/".to_owned();
        assert!(matches!(c.validate(), Err(ConfigError::Mount { .. })));
    }

    #[test]
    fn namespaces_and_hostname_rules() {
        let mut c = config();
        c.linux.namespaces.push(Namespace {
            typ: NamespaceType::Pid,
        });
        assert_eq!(
            c.validate(),
            Err(ConfigError::DuplicateNamespace(NamespaceType::Pid))
        );
        let mut c = config();
        c.linux
            .namespaces
            .retain(|ns| ns.typ != NamespaceType::Mount);
        assert_eq!(c.validate(), Err(ConfigError::NoMountNamespace));
        let mut c = config();
        c.linux.namespaces.retain(|ns| ns.typ != NamespaceType::Uts);
        assert_eq!(c.validate(), Err(ConfigError::HostnameWithoutUts));
        let mut c = config();
        c.hostname = Some("bad_name".to_owned());
        assert!(matches!(c.validate(), Err(ConfigError::Hostname(_))));
    }

    #[test]
    fn process_rules() {
        let mut c = config();
        c.process.args.clear();
        assert_eq!(c.validate(), Err(ConfigError::NoArgs));
        let mut c = config();
        c.process.env.push("NOEQUALS".to_owned());
        assert_eq!(c.validate(), Err(ConfigError::Env("NOEQUALS".to_owned())));
        let mut c = config();
        c.oci_version = "2.0.0".to_owned();
        assert!(matches!(c.validate(), Err(ConfigError::Version(_))));
    }

    #[test]
    fn mount_options_become_flags_and_data() {
        let mount = Mount {
            destination: "/tmp".to_owned(),
            typ: Some("tmpfs".to_owned()),
            source: Some("tmpfs".to_owned()),
            options: ["nosuid", "nodev", "ro", "mode=1777", "size=65536k"]
                .map(str::to_owned)
                .to_vec(),
        };
        let o = mount.options().unwrap();
        assert!(o.readonly && o.nosuid && o.nodev && !o.noexec && !o.bind);
        assert_eq!(o.data, "mode=1777,size=65536k");

        let bind = Mount {
            destination: "/data".to_owned(),
            typ: None,
            source: Some("/var/lib/data".to_owned()),
            options: vec!["rbind".to_owned(), "ro".to_owned()],
        };
        let o = bind.options().unwrap();
        assert!(o.bind && o.recursive && o.readonly);
        assert_eq!(bind.check(), Ok(()));
    }

    #[test]
    fn unsupported_mounts_are_refused() {
        let mut m = Mount {
            destination: "/x".to_owned(),
            typ: Some("tmpfs".to_owned()),
            source: None,
            options: vec!["shared".to_owned()],
        };
        assert!(m.check().is_err(), "unknown flag");
        m.options.clear();
        m.typ = Some("ext4".to_owned());
        assert!(m.check().is_err(), "block filesystems are not mounted");
        m.typ = Some("bind".to_owned());
        m.source = Some("relative".to_owned());
        assert!(m.check().is_err(), "relative bind source");
        m.typ = None;
        m.source = None;
        assert!(m.check().is_err(), "no type");
    }

    #[test]
    fn executables_are_found_like_execvp() {
        let files = ["/usr/bin/app", "/bin/sh"];
        let exists = |p: &str| files.contains(&p);
        assert_eq!(
            resolve_executable("app", "/bin:/usr/bin", exists).as_deref(),
            Some("/usr/bin/app")
        );
        assert_eq!(
            resolve_executable("/bin/sh", "", exists).as_deref(),
            Some("/bin/sh")
        );
        assert_eq!(resolve_executable("missing", "/bin:/usr/bin", exists), None);
        assert_eq!(
            resolve_executable("app", "relative:/usr/bin", exists).as_deref(),
            Some("/usr/bin/app")
        );
        assert_eq!(resolve_executable("./app", "/bin", exists), None);
    }

    #[test]
    fn default_path_when_none_is_set() {
        let mut c = config();
        assert_eq!(c.path_var(), "/bin");
        c.process.env.clear();
        assert!(c.path_var().contains("/usr/bin"));
    }
}
