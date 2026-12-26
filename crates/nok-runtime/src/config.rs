//! Container configuration: the part of the OCI runtime spec that NokOS runs.
//!
//! Field names follow the OCI `config.json`, so a configuration can be written
//! out and given to runc for comparison. Fields NokOS does not implement are
//! not in these types, so reading a `config.json` that has one fails
//! (`deny_unknown_fields`): an unknown security setting is never ignored.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path};

use serde::{Deserialize, Serialize};

use crate::apparmor::AppArmor;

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
    /// Missing means no capabilities at all; [`Capabilities::default_set`]
    /// is what callers normally give.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<Capabilities>,
    /// `PR_SET_NO_NEW_PRIVS` before exec. Required with `linux.seccomp`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_new_privileges: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub apparmor: Option<AppArmor>,
}

/// `CAP_*` names per set ([`crate::capability`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Capabilities {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bounding: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub effective: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub permitted: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inheritable: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ambient: Vec<String>,
}

impl Capabilities {
    /// containerd's default: [`crate::capability::DEFAULT`] bounding,
    /// effective and permitted; nothing inheritable or ambient.
    pub fn default_set() -> Self {
        let names: Vec<String> = crate::capability::DEFAULT
            .iter()
            .map(|n| (*n).to_owned())
            .collect();
        Capabilities {
            bounding: names.clone(),
            effective: names.clone(),
            permitted: names,
            ..Capabilities::default()
        }
    }

    fn sets(&self) -> [(&'static str, &[String]); 5] {
        [
            ("bounding", &self.bounding),
            ("effective", &self.effective),
            ("permitted", &self.permitted),
            ("inheritable", &self.inheritable),
            ("ambient", &self.ambient),
        ]
    }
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
    /// Installed last, just before exec.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seccomp: Option<Seccomp>,
    /// Hidden inside the container: an empty file or directory over each.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub masked_paths: Vec<String>,
    /// Made read-only inside the container.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub readonly_paths: Vec<String>,
}

/// containerd's `linux.maskedPaths` (`pkg/oci/spec.go`, v2.4.3), without the
/// per-CPU `thermal_throttle` directories ([`masked_paths`] adds them).
pub const DEFAULT_MASKED_PATHS: [&str; 12] = [
    "/proc/acpi",
    "/proc/asound",
    "/proc/interrupts",
    "/proc/kcore",
    "/proc/keys",
    "/proc/latency_stats",
    "/proc/timer_list",
    "/proc/timer_stats",
    "/proc/sched_debug",
    "/sys/firmware",
    "/sys/devices/virtual/powercap",
    "/proc/scsi",
];

/// containerd's `linux.readonlyPaths` (v2.4.3).
pub const DEFAULT_READONLY_PATHS: [&str; 5] = [
    "/proc/bus",
    "/proc/fs",
    "/proc/irq",
    "/proc/sys",
    "/proc/sysrq-trigger",
];

/// [`DEFAULT_MASKED_PATHS`] and, like containerd, each CPU's
/// `thermal_throttle` directory. Paths missing in the container are skipped,
/// so `cpus` may count CPUs that have none.
pub fn masked_paths(cpus: usize) -> Vec<String> {
    DEFAULT_MASKED_PATHS
        .iter()
        .map(|p| (*p).to_owned())
        .chain((0..cpus).map(|n| format!("/sys/devices/system/cpu/cpu{n}/thermal_throttle")))
        .collect()
}

/// OCI `linux.seccomp` without `flags`, `listenerPath` and
/// `listenerMetadata`: no notify agent, no filter flags.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Seccomp {
    pub default_action: SeccompAction,
    /// errno for `SCMP_ACT_ERRNO` without its own; EPERM when missing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_errno_ret: Option<u32>,
    /// `SCMP_ARCH_*`. The filter covers the native one; others are refused
    /// by the kernel build (no 32-bit syscalls) and killed by the filter.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub architectures: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub syscalls: Vec<Syscall>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Syscall {
    pub names: Vec<String>,
    pub action: SeccompAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub errno_ret: Option<u32>,
    /// All must hold.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<SeccompArg>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct SeccompArg {
    /// 0 to 5.
    pub index: u32,
    pub value: u64,
    /// The result for `SCMP_CMP_MASKED_EQ`, whose mask is `value`.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub value_two: u64,
    pub op: SeccompOp,
}

fn is_zero(v: &u64) -> bool {
    *v == 0
}

/// `SCMP_ACT_NOTIFY` is not here: there is no notify agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SeccompAction {
    #[serde(rename = "SCMP_ACT_KILL")]
    Kill,
    #[serde(rename = "SCMP_ACT_KILL_PROCESS")]
    KillProcess,
    #[serde(rename = "SCMP_ACT_KILL_THREAD")]
    KillThread,
    #[serde(rename = "SCMP_ACT_TRAP")]
    Trap,
    #[serde(rename = "SCMP_ACT_ERRNO")]
    Errno,
    #[serde(rename = "SCMP_ACT_TRACE")]
    Trace,
    #[serde(rename = "SCMP_ACT_ALLOW")]
    Allow,
    #[serde(rename = "SCMP_ACT_LOG")]
    Log,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SeccompOp {
    #[serde(rename = "SCMP_CMP_NE")]
    NotEqual,
    #[serde(rename = "SCMP_CMP_LT")]
    LessThan,
    #[serde(rename = "SCMP_CMP_LE")]
    LessOrEqual,
    #[serde(rename = "SCMP_CMP_EQ")]
    Equal,
    #[serde(rename = "SCMP_CMP_GE")]
    GreaterOrEqual,
    #[serde(rename = "SCMP_CMP_GT")]
    GreaterThan,
    #[serde(rename = "SCMP_CMP_MASKED_EQ")]
    MaskedEqual,
}

/// `SCMP_ARCH_*` names a profile may list.
pub const SECCOMP_ARCHES: &[&str] = &[
    "SCMP_ARCH_X86",
    "SCMP_ARCH_X86_64",
    "SCMP_ARCH_X32",
    "SCMP_ARCH_ARM",
    "SCMP_ARCH_AARCH64",
    "SCMP_ARCH_RISCV64",
];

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

/// A new namespace, or with `path` an existing one to join: the pinned
/// namespaces of a Pod sandbox (WBS 3.8). Only network, IPC and UTS
/// namespaces can be joined.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Namespace {
    #[serde(rename = "type")]
    pub typ: NamespaceType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

impl Namespace {
    /// A new namespace of this type.
    pub fn new(typ: NamespaceType) -> Self {
        Self { typ, path: None }
    }

    /// The existing namespace at `path` (an nsfs file).
    pub fn join(typ: NamespaceType, path: impl Into<String>) -> Self {
        Self {
            typ,
            path: Some(path.into()),
        }
    }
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
    #[error("hostname needs a new UTS namespace")]
    HostnameWithoutUts,
    #[error("namespace {0:?} cannot be joined: only network, ipc and uts")]
    JoinNamespace(NamespaceType),
    #[error("hostname {0:?} is not 1 to 64 bytes of letters, digits, - and .")]
    Hostname(String),
    #[error("mount {destination}: {reason}")]
    Mount { destination: String, reason: String },
    #[error("linux.cgroupsPath must name a cgroup below the root")]
    CgroupRoot,
    #[error("linux.resources.{field}: {reason}")]
    Resource { field: String, reason: String },
    #[error("process.capabilities.{set}: unknown capability {name:?}")]
    Capability { set: &'static str, name: String },
    #[error("linux.seccomp needs process.noNewPrivileges (seccompiler always sets it)")]
    SeccompWithoutNoNewPrivileges,
    #[error("invalid process.apparmor profile name or bundle generation")]
    AppArmor,
    #[error("linux.seccomp: {0}")]
    Seccomp(String),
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
    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn exec_sync_test_eligible(&self) -> bool {
        // CRI omits seccomp for privileged containers. A PID namespace
        // joined by path or omitted altogether is not a dedicated one.
        self.linux.seccomp.is_some()
            && self
                .linux
                .namespaces
                .iter()
                .any(|ns| ns.typ == NamespaceType::Pid && ns.path.is_none())
            && self.process.capabilities.as_ref().is_none_or(|caps| {
                [&caps.effective, &caps.permitted, &caps.bounding]
                    .into_iter()
                    .flatten()
                    .all(|cap| cap != "CAP_SYS_PTRACE")
            })
    }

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
            if let Some(path) = &ns.path {
                if !matches!(
                    ns.typ,
                    NamespaceType::Network | NamespaceType::Ipc | NamespaceType::Uts
                ) {
                    return Err(ConfigError::JoinNamespace(ns.typ));
                }
                if !clean_absolute(path) {
                    return Err(ConfigError::Path {
                        field: "linux.namespaces.path",
                        path: path.clone(),
                    });
                }
            }
        }
        if !self.creates(NamespaceType::Mount) {
            return Err(ConfigError::NoMountNamespace);
        }
        if let Some(name) = &self.hostname {
            if !self.creates(NamespaceType::Uts) {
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
        self.check_security()
    }

    /// Capabilities, masked and read-only paths, seccomp.
    fn check_security(&self) -> Result<(), ConfigError> {
        if let Some(caps) = &self.process.capabilities {
            for (set, names) in caps.sets() {
                crate::capability::bits(names)
                    .map_err(|name| ConfigError::Capability { set, name })?;
            }
        }
        for (field, paths) in [
            ("linux.maskedPaths", &self.linux.masked_paths),
            ("linux.readonlyPaths", &self.linux.readonly_paths),
        ] {
            if let Some(bad) = paths
                .iter()
                .find(|p| !clean_absolute(p) || Path::new(p) == Path::new("/"))
            {
                return Err(ConfigError::Path {
                    field,
                    path: bad.clone(),
                });
            }
        }
        if self.process.apparmor.as_ref().is_some_and(|aa| !aa.valid()) {
            return Err(ConfigError::AppArmor);
        }
        let Some(seccomp) = &self.linux.seccomp else {
            return Ok(());
        };
        // seccompiler's apply_filter sets no_new_privs; a configuration that
        // says otherwise would not be honoured (#74 decision 3).
        if !self.process.no_new_privileges {
            return Err(ConfigError::SeccompWithoutNoNewPrivileges);
        }
        let fail = |reason: String| Err(ConfigError::Seccomp(reason));
        if let Some(arch) = seccomp
            .architectures
            .iter()
            .find(|a| !SECCOMP_ARCHES.contains(&a.as_str()))
        {
            return fail(format!("architecture {arch:?} is not supported"));
        }
        for rule in &seccomp.syscalls {
            if rule.names.is_empty() || rule.names.iter().any(|n| n.is_empty()) {
                return fail("a rule needs syscall names".to_owned());
            }
            if rule.errno_ret.is_some()
                && !matches!(rule.action, SeccompAction::Errno | SeccompAction::Trace)
            {
                return fail(format!("{:?}: errnoRet without ERRNO or TRACE", rule.names));
            }
            let mut seen = BTreeSet::new();
            for arg in &rule.args {
                if arg.index > 5 {
                    return fail(format!("{:?}: argument index {}", rule.names, arg.index));
                }
                // One comparison per argument: seccompiler ANDs them, runc
                // ORs repeats (runc#2735), so the meaning would differ.
                if !seen.insert(arg.index) {
                    return fail(format!(
                        "{:?}: argument {} is compared twice",
                        rule.names, arg.index
                    ));
                }
            }
        }
        Ok(())
    }

    /// Whether the container has its own namespace of this type, new or
    /// joined.
    pub fn has(&self, typ: NamespaceType) -> bool {
        self.linux.namespaces.iter().any(|ns| ns.typ == typ)
    }

    /// The propagation of the container's root: `rslave` when a bind mount
    /// asks for it, so that its source still receives the host's mounts
    /// (runc's `rootfsPropagation`).
    pub fn root_propagation(&self) -> Propagation {
        self.mounts
            .iter()
            .filter_map(|m| m.options().ok()?.propagation)
            .max()
            .unwrap_or(Propagation::Private)
    }

    /// Whether the container gets a new namespace of this type.
    pub fn creates(&self, typ: NamespaceType) -> bool {
        self.linux
            .namespaces
            .iter()
            .any(|ns| ns.typ == typ && ns.path.is_none())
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
    /// Apply read-only to the entire private bind tree.
    pub recursive_read_only: bool,
    pub nosuid: bool,
    pub nodev: bool,
    pub noexec: bool,
    pub noatime: bool,
    pub strictatime: bool,
    pub bind: bool,
    /// `rbind`: submounts too.
    pub recursive: bool,
    /// Bind mounts only: how mounts below propagate (always recursive).
    pub propagation: Option<Propagation>,
    /// `key=value` and other filesystem options, joined by commas.
    pub data: String,
}

/// Mount propagation of a bind mount (CRI `MountPropagation`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Propagation {
    /// `rprivate`: nothing propagates (the default).
    Private,
    /// `rslave`: mounts on the host appear in the container. `rshared`
    /// (both ways) is refused: the root would have to be shared, which
    /// `pivot_root` does not allow without more work (#108).
    Slave,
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
        if !clean_absolute(&self.destination) || Path::new(&self.destination) == Path::new("/") {
            return Err(self.fail("destination must be an absolute path below /, without .."));
        }
        let options = self.options()?;
        if options.bind {
            match &self.source {
                Some(source) if clean_absolute(source) => {}
                _ => return Err(self.fail("a bind mount needs an absolute source without ..")),
            }
        } else {
            if options.propagation == Some(Propagation::Slave) {
                return Err(self.fail("propagation is for bind mounts"));
            }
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
                "rro" => o.recursive_read_only = true,
                "nosuid" => o.nosuid = true,
                "nodev" => o.nodev = true,
                "noexec" => o.noexec = true,
                "noatime" => o.noatime = true,
                "strictatime" => o.strictatime = true,
                "relatime" | "suid" | "dev" | "exec" => {}
                "private" | "rprivate" => o.propagation = Some(Propagation::Private),
                "slave" | "rslave" => o.propagation = Some(Propagation::Slave),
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
        if o.recursive_read_only
            && (!o.readonly
                || !o.recursive
                || o.propagation != Some(Propagation::Private)
                || o.nosuid
                || o.nodev
                || o.noexec
                || o.noatime
                || o.strictatime
                || !o.data.is_empty())
        {
            return Err(self
                .fail("rro requires a private recursive read-only bind without additional flags"));
        }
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
                capabilities: Some(Capabilities::default_set()),
                no_new_privileges: true,
                apparmor: None,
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
                    .map(Namespace::new)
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
                seccomp: Some(Seccomp {
                    default_action: SeccompAction::Errno,
                    default_errno_ret: None,
                    architectures: vec!["SCMP_ARCH_X86_64".to_owned()],
                    syscalls: vec![Syscall {
                        names: vec!["read".to_owned(), "write".to_owned()],
                        action: SeccompAction::Allow,
                        errno_ret: None,
                        args: vec![SeccompArg {
                            index: 0,
                            value: 0xff,
                            value_two: 1,
                            op: SeccompOp::MaskedEqual,
                        }],
                    }],
                }),
                masked_paths: masked_paths(2),
                readonly_paths: DEFAULT_READONLY_PATHS.map(str::to_owned).to_vec(),
            },
        }
    }

    #[test]
    fn managed_exec_sync_test_excludes_unfiltered_shared_pid_and_ptrace() {
        let allowed = config();
        assert!(allowed.exec_sync_test_eligible());

        let mut unfiltered = allowed.clone();
        unfiltered.linux.seccomp = None;
        assert!(!unfiltered.exec_sync_test_eligible());

        let mut joined = allowed.clone();
        let pid_ns = joined
            .linux
            .namespaces
            .iter_mut()
            .find(|ns| ns.typ == NamespaceType::Pid)
            .unwrap();
        pid_ns.path = Some("/run/nok/pod/pid".to_owned());
        assert!(!joined.exec_sync_test_eligible());
        joined
            .linux
            .namespaces
            .retain(|ns| ns.typ != NamespaceType::Pid);
        assert!(!joined.exec_sync_test_eligible());

        for name in ["effective", "permitted", "bounding"] {
            let mut ptrace = allowed.clone();
            ptrace.process.capabilities = Some(
                serde_json::from_value(serde_json::json!({ (name): ["CAP_SYS_PTRACE"] })).unwrap(),
            );
            assert!(!ptrace.exec_sync_test_eligible(), "{name}");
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
        value["linux"]["intelRdt"] = serde_json::json!({"closID": "x"});
        let err = serde_json::from_value::<Config>(value).unwrap_err();
        assert!(err.to_string().contains("intelRdt"), "{err}");

        let mut value = serde_json::to_value(config()).unwrap();
        value["linux"]["namespaces"][0]["inode"] = 1.into();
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
        c.linux.namespaces.push(Namespace::new(NamespaceType::Pid));
        assert_eq!(
            c.validate(),
            Err(ConfigError::DuplicateNamespace(NamespaceType::Pid))
        );
        // Pod sandboxes: network, IPC and UTS are joined by path.
        let mut c = config();
        c.hostname = None;
        c.linux.namespaces.retain(|ns| ns.typ != NamespaceType::Uts);
        c.linux.namespaces.extend([
            Namespace::join(NamespaceType::Network, "/run/nok/sandboxes/s/ns/net"),
            Namespace::join(NamespaceType::Uts, "/run/nok/sandboxes/s/ns/uts"),
        ]);
        assert_eq!(c.validate(), Ok(()));
        assert!(c.has(NamespaceType::Uts) && !c.creates(NamespaceType::Uts));
        c.hostname = Some("web".to_owned());
        assert_eq!(c.validate(), Err(ConfigError::HostnameWithoutUts));
        let mut c = config();
        c.linux.namespaces.retain(|ns| ns.typ != NamespaceType::Pid);
        c.linux
            .namespaces
            .push(Namespace::join(NamespaceType::Pid, "/proc/1/ns/pid"));
        assert_eq!(
            c.validate(),
            Err(ConfigError::JoinNamespace(NamespaceType::Pid))
        );
        let mut c = config();
        c.linux
            .namespaces
            .retain(|ns| ns.typ != NamespaceType::Mount);
        c.linux
            .namespaces
            .push(Namespace::join(NamespaceType::Mount, "/proc/1/ns/mnt"));
        assert_eq!(
            c.validate(),
            Err(ConfigError::JoinNamespace(NamespaceType::Mount))
        );
        let mut c = config();
        c.hostname = None;
        c.linux.namespaces.retain(|ns| ns.typ != NamespaceType::Uts);
        c.linux
            .namespaces
            .push(Namespace::join(NamespaceType::Uts, "relative/uts"));
        assert!(matches!(c.validate(), Err(ConfigError::Path { .. })));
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
    fn recursive_read_only_mounts_require_a_private_read_only_bind() {
        let options = |flags: &[&str]| {
            Mount {
                destination: "/data".to_owned(),
                typ: Some("bind".to_owned()),
                source: Some("/source".to_owned()),
                options: flags.iter().map(|flag| (*flag).to_owned()).collect(),
            }
            .options()
        };
        assert!(
            options(&["rbind", "rprivate", "ro", "rro"])
                .unwrap()
                .recursive_read_only
        );
        assert!(
            !options(&["rbind", "rprivate", "ro"])
                .unwrap()
                .recursive_read_only
        );
        for invalid in [
            &["rbind", "rslave", "ro", "rro"][..],
            &["rbind", "rprivate", "rw", "rro"][..],
            &["bind", "rprivate", "ro", "rro"][..],
            &["rbind", "ro", "rro"][..],
            &["rbind", "rprivate", "ro", "rro", "noexec"][..],
        ] {
            assert!(options(invalid).is_err(), "{invalid:?}");
        }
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
        assert_eq!(o.propagation, None);
        assert_eq!(bind.check(), Ok(()));

        let mut c = config();
        assert_eq!(c.root_propagation(), Propagation::Private);
        for (option, propagation) in [
            ("rprivate", Propagation::Private),
            ("rslave", Propagation::Slave),
        ] {
            let mut shared = bind.clone();
            shared.options.push(option.to_owned());
            assert_eq!(shared.options().unwrap().propagation, Some(propagation));
            assert_eq!(shared.check(), Ok(()));
            c.mounts.push(shared);
            // The root follows the widest propagation, as runc.
            assert_eq!(c.root_propagation(), propagation);
        }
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

    #[test]
    fn security_fields_use_oci_names() {
        let json = serde_json::to_value(config()).unwrap();
        assert_eq!(json["process"]["noNewPrivileges"], true);
        assert_eq!(json["process"]["capabilities"]["bounding"][0], "CAP_CHOWN");
        let seccomp = &json["linux"]["seccomp"];
        assert_eq!(seccomp["defaultAction"], "SCMP_ACT_ERRNO");
        assert_eq!(seccomp["syscalls"][0]["action"], "SCMP_ACT_ALLOW");
        assert_eq!(
            seccomp["syscalls"][0]["args"][0]["op"],
            "SCMP_CMP_MASKED_EQ"
        );
        assert_eq!(seccomp["syscalls"][0]["args"][0]["valueTwo"], 1);
        assert_eq!(json["linux"]["maskedPaths"][0], "/proc/acpi");
        assert_eq!(json["linux"]["readonlyPaths"][3], "/proc/sys");

        let mut c = config();
        c.process.no_new_privileges = false;
        c.process.capabilities = None;
        c.linux.seccomp = None;
        let json = serde_json::to_string(&c).unwrap();
        assert!(!json.contains("noNewPrivileges"), "{json}");
        assert!(!json.contains("capabilities"), "{json}");
    }

    #[test]
    fn unsupported_seccomp_settings_are_refused() {
        for (field, value) in [
            ("flags", serde_json::json!(["SECCOMP_FILTER_FLAG_LOG"])),
            ("listenerPath", "/run/agent.sock".into()),
            ("defaultAction", "SCMP_ACT_NOTIFY".into()),
        ] {
            let mut value_c = serde_json::to_value(config()).unwrap();
            value_c["linux"]["seccomp"][field] = value;
            assert!(
                serde_json::from_value::<Config>(value_c).is_err(),
                "{field}"
            );
        }
        let mut value = serde_json::to_value(config()).unwrap();
        value["linux"]["seccomp"]["syscalls"][0]["args"][0]["op"] = "SCMP_CMP_SOMETIMES".into();
        assert!(serde_json::from_value::<Config>(value).is_err());
    }

    #[test]
    fn default_sets_and_paths() {
        let caps = Capabilities::default_set();
        assert_eq!(caps.bounding.len(), 14);
        assert_eq!(caps.bounding, caps.effective);
        assert_eq!(caps.bounding, caps.permitted);
        assert!(caps.inheritable.is_empty() && caps.ambient.is_empty());
        let masked = masked_paths(2);
        assert_eq!(masked.len(), 14);
        assert!(masked.contains(&"/proc/kcore".to_owned()));
        assert_eq!(masked[13], "/sys/devices/system/cpu/cpu1/thermal_throttle");
    }

    #[test]
    fn security_settings_are_checked() {
        let mut c = config();
        if let Some(caps) = c.process.capabilities.as_mut() {
            caps.ambient.push("CAP_SYS_GOD".to_owned());
        }
        assert_eq!(
            c.validate(),
            Err(ConfigError::Capability {
                set: "ambient",
                name: "CAP_SYS_GOD".to_owned()
            })
        );

        let mut c = config();
        c.process.no_new_privileges = false;
        assert_eq!(
            c.validate(),
            Err(ConfigError::SeccompWithoutNoNewPrivileges)
        );
        c.linux.seccomp = None;
        assert_eq!(
            c.validate(),
            Ok(()),
            "no_new_privs is optional without seccomp"
        );

        for bad in ["proc/kcore", "/proc/../etc", "/"] {
            let mut c = config();
            c.linux.masked_paths.push(bad.to_owned());
            assert!(
                matches!(c.validate(), Err(ConfigError::Path { .. })),
                "{bad}"
            );
            let mut c = config();
            c.linux.readonly_paths.push(bad.to_owned());
            assert!(
                matches!(c.validate(), Err(ConfigError::Path { .. })),
                "{bad}"
            );
        }
    }

    #[test]
    fn seccomp_rules_are_checked() {
        let seccomp_error = |change: &dyn Fn(&mut Seccomp)| {
            let mut c = config();
            if let Some(s) = c.linux.seccomp.as_mut() {
                change(s);
            }
            c.validate()
        };
        let refused = |r: Result<(), ConfigError>| matches!(r, Err(ConfigError::Seccomp(_)));
        assert!(refused(seccomp_error(&|s| s
            .architectures
            .push("SCMP_ARCH_PPC".to_owned()))));
        assert!(refused(seccomp_error(&|s| s.syscalls[0].names.clear())));
        assert!(refused(seccomp_error(
            &|s| s.syscalls[0].errno_ret = Some(1)
        )));
        assert!(refused(seccomp_error(&|s| s.syscalls[0].args[0].index = 6)));
        assert!(refused(seccomp_error(&|s| {
            let arg = s.syscalls[0].args[0];
            s.syscalls[0].args.push(arg);
        })));
        assert_eq!(
            seccomp_error(&|s| {
                s.syscalls[0].action = SeccompAction::Errno;
                s.syscalls[0].errno_ret = Some(38);
            }),
            Ok(())
        );
    }
}
