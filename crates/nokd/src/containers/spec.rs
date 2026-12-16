//! The container configuration of a debug container: the image's config,
//! the request, and the security defaults of WBS 2.10 (issue #82 §2).

use nok_image::config::RunConfig;
use nok_runtime::config::{
    Capabilities, Config, Cpu, DEFAULT_READONLY_PATHS, Linux, Memory, Mount, Namespace,
    NamespaceType, OCI_VERSION, Pids, Process, Resources, Root, User, masked_paths,
};
use nok_runtime::seccomp;

use super::{ContainerError, Network, RunSpec};

/// When neither the image nor the request sets one (as containerd).
pub const DEFAULT_PATH: &str = "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
/// `cpu.max` period in microseconds.
const CPU_PERIOD: u64 = 100_000;

/// The command: the image's Entrypoint, then the request's arguments or else
/// the image's Cmd (as `docker run`).
pub fn command(image: &RunConfig, args: &[String]) -> Result<Vec<String>, ContainerError> {
    let mut command = image.entrypoint.clone().unwrap_or_default();
    if args.is_empty() {
        command.extend(image.cmd.clone().unwrap_or_default());
    } else {
        command.extend(args.iter().cloned());
    }
    if command.is_empty() {
        return Err(ContainerError::Invalid(
            "the image has no command: give one".to_owned(),
        ));
    }
    Ok(command)
}

/// The image's entries, each replaced by a request entry with the same key.
pub fn environment(image: &[String], request: &[String]) -> Vec<String> {
    let key = |entry: &str| entry.split_once('=').map_or(entry, |(k, _)| k).to_owned();
    let mut env: Vec<String> = Vec::new();
    for entry in image.iter().chain(request) {
        let k = key(entry);
        env.retain(|e| key(e) != k);
        env.push(entry.clone());
    }
    if !env.iter().any(|e| e.starts_with("PATH=")) {
        env.insert(0, DEFAULT_PATH.to_owned());
    }
    env
}

/// The image's `User` when it is numeric (`uid` or `uid:gid`); names need the
/// image's `/etc/passwd` and are refused for now.
fn image_user(image: &RunConfig) -> Result<(u32, u32), ContainerError> {
    let text = image.user.as_deref().unwrap_or_default();
    match super::request::user(text) {
        Ok(user) => Ok(user.unwrap_or((0, 0))),
        Err(_) => Err(ContainerError::Invalid(format!(
            "the image runs as user {text:?}: give a numeric user"
        ))),
    }
}

fn mount(destination: &str, typ: &str, options: &[&str]) -> Mount {
    Mount {
        destination: destination.to_owned(),
        typ: Some(typ.to_owned()),
        source: Some(typ.to_owned()),
        options: options.iter().map(|o| (*o).to_owned()).collect(),
    }
}

/// containerd's default mounts, less `/dev` (the runtime makes it).
fn mounts() -> Vec<Mount> {
    vec![
        mount("/proc", "proc", &["nosuid", "noexec", "nodev"]),
        mount(
            "/dev/pts",
            "devpts",
            &[
                "nosuid",
                "noexec",
                "newinstance",
                "ptmxmode=0666",
                "mode=0620",
                "gid=5",
            ],
        ),
        mount(
            "/dev/shm",
            "tmpfs",
            &["nosuid", "noexec", "nodev", "mode=1777", "size=65536k"],
        ),
        mount("/dev/mqueue", "mqueue", &["nosuid", "noexec", "nodev"]),
        mount("/sys", "sysfs", &["nosuid", "noexec", "nodev", "ro"]),
        mount(
            "/sys/fs/cgroup",
            "cgroup2",
            &["nosuid", "noexec", "nodev", "relatime", "ro"],
        ),
    ]
}

fn resources(spec: &RunSpec) -> Option<Resources> {
    let resources = Resources {
        memory: spec.memory_bytes.map(|bytes| Memory {
            limit: Some(i64::try_from(bytes).unwrap_or(i64::MAX)),
            ..Memory::default()
        }),
        cpu: spec.cpu_millis.map(|millis| Cpu {
            quota: Some(i64::from(millis) * CPU_PERIOD as i64 / 1000),
            period: Some(CPU_PERIOD),
            ..Cpu::default()
        }),
        pids: spec.pids.map(|n| Pids {
            limit: Some(i64::from(n)),
        }),
        ..Resources::default()
    };
    (resources != Resources::default()).then_some(resources)
}

/// The configuration of `spec` on `rootfs`. `cpus` counts the node's CPUs
/// for the masked paths.
pub fn config(
    spec: &RunSpec,
    image: &RunConfig,
    rootfs: &str,
    cpus: usize,
) -> Result<Config, ContainerError> {
    let (uid, gid) = match spec.user {
        Some(user) => user,
        None => image_user(image)?,
    };
    let mut namespaces = vec![
        NamespaceType::Pid,
        NamespaceType::Mount,
        NamespaceType::Ipc,
        NamespaceType::Uts,
        NamespaceType::Cgroup,
    ];
    if spec.network == Network::None {
        namespaces.push(NamespaceType::Network);
    }
    let caps = Capabilities::default_set();
    let arch = seccomp::Arch::NATIVE
        .ok_or_else(|| ContainerError::Unavailable("no seccomp filter for this CPU".into()))?;
    let cwd = match image.working_dir.as_deref() {
        Some(dir) if !dir.is_empty() => dir.to_owned(),
        _ => "/".to_owned(),
    };
    let config = Config {
        oci_version: OCI_VERSION.to_owned(),
        process: Process {
            args: command(image, &spec.args)?,
            env: environment(&image.env, &spec.env),
            cwd,
            user: User {
                uid,
                gid,
                additional_gids: Vec::new(),
            },
            capabilities: Some(caps.clone()),
            no_new_privileges: true,
        },
        root: Root {
            path: rootfs.to_owned(),
            readonly: false,
        },
        // IDs may have `_`, host names may not.
        hostname: Some(spec.id.replace('_', "-")),
        mounts: mounts(),
        linux: Linux {
            namespaces: namespaces
                .into_iter()
                .map(|typ| Namespace { typ })
                .collect(),
            cgroups_path: None,
            resources: resources(spec),
            seccomp: Some(seccomp::runtime_default(&caps, arch)),
            masked_paths: masked_paths(cpus),
            readonly_paths: DEFAULT_READONLY_PATHS.map(str::to_owned).to_vec(),
        },
    };
    config
        .validate()
        .map_err(|e| ContainerError::Invalid(e.to_string()))?;
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nok_image::reference::Reference;

    fn strings(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    fn image() -> RunConfig {
        RunConfig {
            entrypoint: Some(strings(&["/bin/tini", "--"])),
            cmd: Some(strings(&["nginx", "-g", "daemon off;"])),
            env: strings(&["PATH=/usr/bin", "LANG=C"]),
            ..RunConfig::default()
        }
    }

    fn spec(id: &str) -> RunSpec {
        RunSpec {
            id: id.to_owned(),
            image: Reference::parse("nginx").unwrap(),
            args: Vec::new(),
            env: strings(&["LANG=ko_KR.UTF-8", "EXTRA=1"]),
            user: None,
            memory_bytes: Some(64 << 20),
            cpu_millis: Some(250),
            pids: None,
            network: Network::None,
        }
    }

    #[test]
    fn arguments_replace_cmd_and_keep_the_entrypoint() {
        let image = image();
        assert_eq!(
            command(&image, &[]).unwrap(),
            strings(&["/bin/tini", "--", "nginx", "-g", "daemon off;"])
        );
        assert_eq!(
            command(&image, &strings(&["sh"])).unwrap(),
            strings(&["/bin/tini", "--", "sh"])
        );
        assert!(command(&RunConfig::default(), &[]).is_err());
    }

    #[test]
    fn request_entries_win_and_path_has_a_default() {
        let env = environment(&image().env, &spec("a").env);
        assert_eq!(
            env,
            strings(&["PATH=/usr/bin", "LANG=ko_KR.UTF-8", "EXTRA=1"])
        );
        assert_eq!(environment(&[], &[]), [DEFAULT_PATH]);
    }

    #[test]
    fn the_configuration_has_the_security_defaults() {
        let config = config(&spec("web_1"), &image(), "/var/lib/nok/c/rootfs", 2).unwrap();
        assert_eq!(config.hostname.as_deref(), Some("web-1"));
        assert_eq!(config.process.cwd, "/");
        assert_eq!((config.process.user.uid, config.process.user.gid), (0, 0));
        assert!(config.process.no_new_privileges);
        assert_eq!(
            config.process.capabilities,
            Some(Capabilities::default_set())
        );
        assert!(config.linux.seccomp.is_some());
        assert!(config.linux.masked_paths.iter().any(|p| p == "/proc/kcore"));
        assert!(config.linux.readonly_paths.iter().any(|p| p == "/proc/sys"));
        assert!(config.has(NamespaceType::Network));
        let resources = config.linux.resources.unwrap();
        assert_eq!(resources.memory.unwrap().limit, Some(64 << 20));
        let cpu = resources.cpu.unwrap();
        assert_eq!((cpu.quota, cpu.period), (Some(25_000), Some(100_000)));
        assert!(!config.root.readonly);
    }

    #[test]
    fn host_network_shares_the_node_network_namespace() {
        let mut spec = spec("a");
        spec.network = Network::Host;
        spec.memory_bytes = None;
        spec.cpu_millis = None;
        let config = config(&spec, &image(), "/r", 1).unwrap();
        assert!(!config.has(NamespaceType::Network));
        assert!(config.has(NamespaceType::Uts));
        assert_eq!(config.linux.resources, None);
    }

    #[test]
    fn users_come_from_the_request_then_the_image() {
        let mut image = image();
        image.user = Some("1000:50".into());
        image.working_dir = Some("/srv".into());
        let c = config(&spec("a"), &image, "/r", 1).unwrap();
        assert_eq!((c.process.user.uid, c.process.user.gid), (1000, 50));
        assert_eq!(c.process.cwd, "/srv");
        let mut asked = spec("a");
        asked.user = Some((7, 8));
        let c = config(&asked, &image, "/r", 1).unwrap();
        assert_eq!((c.process.user.uid, c.process.user.gid), (7, 8));
        image.user = Some("nginx".into());
        assert!(config(&spec("a"), &image, "/r", 1).is_err());
        image.user = None;
        image.working_dir = Some("relative".into());
        assert!(config(&spec("a"), &image, "/r", 1).is_err());
    }
}
