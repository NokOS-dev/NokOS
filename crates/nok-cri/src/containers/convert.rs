//! A CRI container configuration to a nok-runtime configuration, with the
//! image's config and the sandbox it joins. A pure function of its inputs:
//! the request comes from kubelet and the image from a registry, so WBS
//! 3.13 fuzzes it.

use std::path::{Path, PathBuf};

use nok_image::config::RunConfig;
use nok_runtime::config::{
    Capabilities, Config, Cpu, Linux, Memory, Namespace, NamespaceType, OCI_VERSION, Process,
    Resources, Root, User,
};
use nok_runtime::sandbox::{NS_DIR, NsKind};
use nok_runtime::{capability, seccomp};

pub use super::error::{ConvertError, clean_absolute};
use super::mounts::{self, Files};
use super::user::{self, Resolved, UserError, Wanted};
use crate::sandbox::record::{Mode, Record};
use crate::v1::SupplementalGroupsPolicy;
use crate::v1::security_profile::ProfileType;
use crate::v1::{
    ContainerConfig, KeyValue, LinuxContainerResources, LinuxContainerSecurityContext,
    NamespaceMode, UpdateContainerResourcesRequest,
};

/// When neither the image nor the request sets one (as containerd).
pub const DEFAULT_PATH: &str = "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// What the backend made ready for the container: its root filesystem and
/// what the image says.
#[derive(Debug, Clone, Default)]
pub struct Prepared {
    pub rootfs: PathBuf,
    /// The image ID (config digest).
    pub image_id: String,
    pub image: RunConfig,
    /// The image's `/etc/passwd` and `/etc/group`; empty if missing.
    pub passwd: Vec<u8>,
    pub group: Vec<u8>,
}

/// Everything a container's configuration comes from.
#[derive(Debug, Clone, Copy)]
pub struct Context<'a> {
    pub id: &'a str,
    pub config: &'a ContainerConfig,
    pub sandbox: &'a Record,
    /// The sandbox's directory (its pinned namespaces are in `ns/`).
    pub sandbox_dir: &'a Path,
    pub files: &'a Files,
}

/// The runtime configuration and what the record keeps of it.
#[derive(Debug, Clone)]
pub struct Converted {
    pub apparmor: super::apparmor::Profile,
    pub config: Config,
    pub user: Resolved,
    /// The signal that stops the container.
    pub stop_signal: i32,
}

/// The command as kubelet and Docker run it: `command` replaces the image's
/// Entrypoint and drops its Cmd; `args` replaces the Cmd.
pub fn command(image: &RunConfig, command: &[String], args: &[String]) -> Vec<String> {
    let mut run = if command.is_empty() {
        image.entrypoint.clone().unwrap_or_default()
    } else {
        command.to_vec()
    };
    if !args.is_empty() {
        run.extend(args.iter().cloned());
    } else if command.is_empty() {
        run.extend(image.cmd.clone().unwrap_or_default());
    }
    run
}

/// The image's variables, each replaced by a request entry with its name,
/// and `PATH` if neither has one.
pub fn environment(image: &[String], request: &[KeyValue]) -> Result<Vec<String>, ConvertError> {
    let name = |entry: &str| entry.split_once('=').map_or(entry, |(k, _)| k).to_owned();
    let mut env: Vec<String> = Vec::new();
    let mut set = |entry: String| {
        let key = name(&entry);
        env.retain(|e| name(e) != key);
        env.push(entry);
    };
    for entry in image {
        set(entry.clone());
    }
    for kv in request {
        let value =
            String::from_utf8(kv.value.clone()).map_err(|_| ConvertError::Env(kv.key.clone()))?;
        if kv.key.is_empty() || kv.key.contains('=') || kv.key.contains('\0') {
            return Err(ConvertError::Env(kv.key.clone()));
        }
        set(format!("{}={value}", kv.key));
    }
    if !env.iter().any(|e| e.starts_with("PATH=")) {
        env.insert(0, DEFAULT_PATH.to_owned());
    }
    Ok(env)
}

/// The capability sets: the default 14, or all for a privileged container,
/// then `ALL` and the named ones added and dropped as containerd does.
pub fn capabilities(
    privileged: bool,
    add: &[String],
    drop: &[String],
) -> Result<Capabilities, ConvertError> {
    let all: Vec<String> = capability::NAMES.iter().map(|n| (*n).to_owned()).collect();
    let mut caps: Vec<String> = if privileged {
        all.clone()
    } else {
        capability::DEFAULT
            .iter()
            .map(|n| (*n).to_owned())
            .collect()
    };
    let normalize = |name: &String| -> Result<Option<String>, ConvertError> {
        let upper = name.trim().to_ascii_uppercase();
        if upper == "ALL" {
            return Ok(None);
        }
        let full = if upper.starts_with("CAP_") {
            upper
        } else {
            format!("CAP_{upper}")
        };
        if capability::number(&full).is_none() {
            return Err(ConvertError::Capability(name.clone()));
        }
        Ok(Some(full))
    };
    let adds = add.iter().map(normalize).collect::<Result<Vec<_>, _>>()?;
    let drops = drop.iter().map(normalize).collect::<Result<Vec<_>, _>>()?;
    if adds.iter().any(Option::is_none) {
        caps = all.clone();
    }
    if drops.iter().any(Option::is_none) {
        caps.clear();
    }
    for cap in adds.into_iter().flatten() {
        if !caps.contains(&cap) {
            caps.push(cap);
        }
    }
    let drops: Vec<String> = drops.into_iter().flatten().collect();
    caps.retain(|c| !drops.contains(c));
    // In the kernel's order, so that equal sets compare equal.
    caps.sort_by_key(|c| capability::number(c));
    Ok(Capabilities {
        bounding: caps.clone(),
        effective: caps.clone(),
        permitted: caps,
        ..Capabilities::default()
    })
}

/// Signal numbers by name; the same on x86_64 and aarch64.
const SIGNALS: &[(&str, i32)] = &[
    ("HUP", 1),
    ("INT", 2),
    ("QUIT", 3),
    ("ILL", 4),
    ("TRAP", 5),
    ("ABRT", 6),
    ("IOT", 6),
    ("BUS", 7),
    ("FPE", 8),
    ("KILL", 9),
    ("USR1", 10),
    ("SEGV", 11),
    ("USR2", 12),
    ("PIPE", 13),
    ("ALRM", 14),
    ("TERM", 15),
    ("STKFLT", 16),
    ("CHLD", 17),
    ("CLD", 17),
    ("CONT", 18),
    ("STOP", 19),
    ("TSTP", 20),
    ("TTIN", 21),
    ("TTOU", 22),
    ("URG", 23),
    ("XCPU", 24),
    ("XFSZ", 25),
    ("VTALRM", 26),
    ("PROF", 27),
    ("WINCH", 28),
    ("IO", 29),
    ("POLL", 29),
    ("PWR", 30),
    ("SYS", 31),
];
/// SIGTERM, when nothing names a stop signal.
pub const SIGTERM: i32 = 15;

/// A signal by name (`SIGTERM`, `TERM`, `sigterm`) or number.
pub fn signal(name: &str) -> Result<i32, ConvertError> {
    let upper = name.trim().to_ascii_uppercase();
    if let Ok(n) = upper.parse::<i32>() {
        if (1..=64).contains(&n) {
            return Ok(n);
        }
        return Err(ConvertError::Signal(name.to_owned()));
    }
    let short = upper.strip_prefix("SIG").unwrap_or(&upper);
    if let Some(rt) = short.strip_prefix("RTMIN") {
        let offset = match rt {
            "" => 0,
            plus => plus
                .strip_prefix('+')
                .and_then(|n| n.parse().ok())
                .unwrap_or(-1),
        };
        if (0..=30).contains(&offset) {
            return Ok(34 + offset);
        }
    }
    SIGNALS
        .iter()
        .find(|(n, _)| *n == short)
        .map(|(_, number)| *number)
        .ok_or_else(|| ConvertError::Signal(name.to_owned()))
}

/// The stop signal: the request's, else the image's, else SIGTERM.
fn stop_signal(config: &ContainerConfig, image: &RunConfig) -> Result<i32, ConvertError> {
    if config.stop_signal != 0 {
        let name = crate::v1::Signal::try_from(config.stop_signal)
            .map(|s| s.as_str_name())
            .map_err(|_| ConvertError::Signal(config.stop_signal.to_string()))?;
        return signal(name);
    }
    match image.stop_signal.as_deref() {
        Some(name) if !name.is_empty() => signal(name),
        _ => Ok(SIGTERM),
    }
}

/// The container's namespaces: new mount, cgroup and (unless the sandbox
/// uses the host's) PID; the sandbox's network, IPC and UTS, joined.
fn namespaces(
    sandbox: &Record,
    sandbox_dir: &Path,
    context: Option<&LinuxContainerSecurityContext>,
) -> Result<Vec<Namespace>, ConvertError> {
    let pid_mode = context
        .and_then(|c| c.namespace_options.as_ref())
        .map(|o| o.pid());
    if pid_mode == Some(NamespaceMode::Target) {
        return Err(ConvertError::Unsupported(
            "PID namespace mode TARGET".to_owned(),
        ));
    }
    let ns = |kind: NsKind| {
        sandbox_dir
            .join(NS_DIR)
            .join(kind.name())
            .to_string_lossy()
            .into_owned()
    };
    let mut namespaces = vec![
        Namespace::new(NamespaceType::Mount),
        Namespace::new(NamespaceType::Cgroup),
    ];
    match sandbox.pid {
        Mode::Node => {}
        Mode::Container => namespaces.push(Namespace::new(NamespaceType::Pid)),
        Mode::Pod => {
            return Err(ConvertError::Unsupported(
                "a PID namespace shared in the Pod".to_owned(),
            ));
        }
    }
    if sandbox.network == Mode::Pod {
        namespaces.push(Namespace::join(NamespaceType::Network, ns(NsKind::Net)));
        namespaces.push(Namespace::join(NamespaceType::Uts, ns(NsKind::Uts)));
    }
    if sandbox.ipc == Mode::Pod {
        namespaces.push(Namespace::join(NamespaceType::Ipc, ns(NsKind::Ipc)));
    }
    Ok(namespaces)
}

/// The limits kubelet gives. Hugepages are refused when asked for: the
/// hugetlb controller is not turned on (#68).
fn resources(config: &ContainerConfig) -> Result<Option<Resources>, ConvertError> {
    let Some(r) = config.linux.as_ref().and_then(|l| l.resources.as_ref()) else {
        return Ok(None);
    };
    let resources = linux_resources(r)?;
    Ok((resources != Resources::default()).then_some(resources))
}

/// CRI scalar zero and empty strings mean unspecified. Signed limits use
/// -1 for unlimited, as OCI does.
fn linux_resources(r: &LinuxContainerResources) -> Result<Resources, ConvertError> {
    if r.hugepage_limits.iter().any(|h| h.limit > 0) {
        return Err(ConvertError::Unsupported("hugepage limits".to_owned()));
    }
    for (name, value, minimum) in [
        ("cpu_shares", r.cpu_shares, 0),
        ("cpu_period", r.cpu_period, 0),
        ("cpu_quota", r.cpu_quota, -1),
        ("memory_limit_in_bytes", r.memory_limit_in_bytes, -1),
        (
            "memory_swap_limit_in_bytes",
            r.memory_swap_limit_in_bytes,
            -1,
        ),
    ] {
        if value < minimum {
            return Err(ConvertError::Invalid(format!(
                "{name}: invalid value {value}"
            )));
        }
    }
    let specified = |v: i64| (v != 0).then_some(v);
    let text = |v: &str| (!v.is_empty()).then(|| v.to_owned());
    let cpu = Cpu {
        shares: specified(r.cpu_shares).and_then(|v| u64::try_from(v).ok()),
        quota: specified(r.cpu_quota),
        period: specified(r.cpu_period).and_then(|v| u64::try_from(v).ok()),
        cpus: text(&r.cpuset_cpus),
        mems: text(&r.cpuset_mems),
    };
    let memory = Memory {
        limit: specified(r.memory_limit_in_bytes),
        swap: specified(r.memory_swap_limit_in_bytes),
        ..Memory::default()
    };
    Ok(Resources {
        cpu: (cpu != Cpu::default()).then_some(cpu),
        memory: (memory != Memory::default()).then_some(memory),
        pids: None,
        unified: r
            .unified
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
    })
}

/// An update cannot change process-level settings or unsupported resource
/// options. Zero hugepage limits are already satisfied without hugetlb.
pub fn update_resources(
    request: &UpdateContainerResourcesRequest,
) -> Result<Resources, ConvertError> {
    if request.windows.is_some() {
        return Err(ConvertError::Unsupported("Windows resources".to_owned()));
    }
    if !request.annotations.is_empty() {
        return Err(ConvertError::Unsupported(
            "resource update annotations".to_owned(),
        ));
    }
    let Some(linux) = &request.linux else {
        return Ok(Resources::default());
    };
    if linux.oom_score_adj != 0 {
        return Err(ConvertError::Unsupported(
            "oom_score_adj updates".to_owned(),
        ));
    }
    linux_resources(linux)
}

/// `<log_directory>/<log_path>`; kubelet's part must stay below the
/// directory. `None` when kubelet asks for no log.
pub fn log_path(directory: &str, path: &str) -> Result<Option<PathBuf>, ConvertError> {
    if directory.is_empty() || path.is_empty() {
        return Ok(None);
    }
    let absolute = format!("/{path}");
    let inside = !path.starts_with('/')
        && clean_absolute(&absolute)
        && Path::new(&absolute) != Path::new("/");
    if !clean_absolute(directory) || !inside {
        return Err(ConvertError::Invalid(format!(
            "log path {directory:?} + {path:?} must stay below the log directory"
        )));
    }
    Ok(Some(Path::new(directory).join(path)))
}

/// `<cgroup_parent>/<id>`, as containerd with cgroupfs.
fn cgroups_path(parent: &str, id: &str) -> Option<String> {
    let parent = parent.trim_end_matches('/');
    (!parent.is_empty()).then(|| format!("{parent}/{id}"))
}

pub(super) fn wanted_user(config: &ContainerConfig) -> Result<Wanted<'_>, UserError> {
    let Some(security) = config
        .linux
        .as_ref()
        .and_then(|linux| linux.security_context.as_ref())
    else {
        return Ok(Wanted::default());
    };
    let policy = SupplementalGroupsPolicy::try_from(security.supplemental_groups_policy)
        .map_err(|_| UserError::GroupsPolicy(security.supplemental_groups_policy))?;
    Ok(Wanted {
        uid: security.run_as_user.as_ref().map(|value| value.value),
        gid: security.run_as_group.as_ref().map(|value| value.value),
        username: &security.run_as_username,
        supplemental: &security.supplemental_groups,
        policy,
    })
}

/// The runtime configuration of the container in `context` on `prepared`.
pub fn convert(context: Context<'_>, prepared: &Prepared) -> Result<Converted, ConvertError> {
    let config = context.config;
    let security = config
        .linux
        .as_ref()
        .and_then(|l| l.security_context.as_ref());
    let privileged = security.is_some_and(|s| s.privileged);

    let args = command(&prepared.image, &config.command, &config.args);
    if args.is_empty() {
        return Err(ConvertError::NoCommand);
    }
    let cwd = [config.working_dir.as_str()]
        .into_iter()
        .chain(prepared.image.working_dir.as_deref())
        .find(|dir| !dir.is_empty())
        .unwrap_or("/")
        .to_owned();
    if !clean_absolute(&cwd) {
        return Err(ConvertError::Invalid(format!(
            "working directory {cwd:?} must be an absolute path without .."
        )));
    }
    let user = user::resolve(
        &wanted_user(config)?,
        prepared.image.user.as_deref(),
        &prepared.passwd,
        &prepared.group,
    )?;
    let caps = security.and_then(|s| s.capabilities.as_ref());
    if caps.is_some_and(|c| !c.add_ambient_capabilities.is_empty()) {
        return Err(ConvertError::Unsupported("ambient capabilities".to_owned()));
    }
    let capabilities = capabilities(
        privileged,
        caps.map_or(&[], |c| c.add_capabilities.as_slice()),
        caps.map_or(&[], |c| c.drop_capabilities.as_slice()),
    )?;
    // No profile at all, as a missing one in older kubelets, is unconfined.
    let profile = security
        .and_then(|s| s.seccomp.as_ref())
        .map_or(ProfileType::Unconfined, |p| p.profile_type());
    let seccomp = match (privileged, profile) {
        (true, _) | (false, ProfileType::Unconfined) => None,
        (false, ProfileType::RuntimeDefault) => {
            let arch = seccomp::Arch::NATIVE
                .ok_or_else(|| ConvertError::Unsupported("seccomp on this CPU".to_owned()))?;
            Some(seccomp::runtime_default(&capabilities, arch))
        }
        (false, ProfileType::Localhost) => {
            return Err(ConvertError::Unsupported(
                "Localhost seccomp profiles".to_owned(),
            ));
        }
    };
    // seccompiler always sets no_new_privs with a filter (#74).
    let no_new_privileges = seccomp.is_some() || security.is_some_and(|s| s.no_new_privs);
    let (masked_paths, readonly_paths) = match security {
        Some(s) if !privileged => (s.masked_paths.clone(), s.readonly_paths.clone()),
        _ => (Vec::new(), Vec::new()),
    };

    let runtime_config = Config {
        oci_version: OCI_VERSION.to_owned(),
        process: Process {
            args,
            env: environment(&prepared.image.env, &config.envs)?,
            cwd,
            user: User {
                uid: user.uid,
                gid: user.gid,
                additional_gids: user.groups.clone(),
            },
            capabilities: Some(capabilities),
            no_new_privileges,
            apparmor: None,
        },
        root: Root {
            path: prepared.rootfs.to_string_lossy().into_owned(),
            readonly: security.is_some_and(|s| s.readonly_rootfs),
        },
        // The sandbox set it; the container has none of its own.
        hostname: None,
        mounts: mounts::mounts(config, privileged, context.files)?,
        linux: Linux {
            namespaces: namespaces(context.sandbox, context.sandbox_dir, security)?,
            cgroups_path: cgroups_path(&context.sandbox.cgroup_parent, context.id),
            resources: resources(config)?,
            seccomp,
            masked_paths,
            readonly_paths,
        },
    };
    runtime_config
        .validate()
        .map_err(|e| ConvertError::Invalid(e.to_string()))?;
    Ok(Converted {
        apparmor: super::apparmor::Profile::container(security)?,
        config: runtime_config,
        user,
        stop_signal: stop_signal(config, &prepared.image)?,
    })
}

#[cfg(test)]
#[path = "convert_tests.rs"]
mod tests;
