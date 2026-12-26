//! A container's mounts: containerd's defaults, the files nokd writes for it
//! (`/etc/resolv.conf`, `/etc/hostname`), its devices and kubelet's mounts.

use std::path::{Path, PathBuf};

use nok_runtime::config::Mount;

use super::error::{ConvertError, clean_absolute};
use crate::v1::{ContainerConfig, DnsConfig, MountPropagation};

/// Most mounts and devices one container may ask for.
pub const MAX_MOUNTS: usize = 256;
/// Most DNS servers, search domains or options written.
const MAX_DNS: usize = 32;

/// Files nokd wrote for the container, bound into it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Files {
    pub resolv_conf: Option<PathBuf>,
    pub hostname: Option<PathBuf>,
}

/// `resolv.conf` from the sandbox's DNS settings; `None` when there are none
/// (the image's own file stays).
pub fn resolv_conf(dns: Option<&DnsConfig>) -> Result<Option<String>, ConvertError> {
    let Some(dns) = dns else { return Ok(None) };
    if dns.servers.is_empty() && dns.searches.is_empty() && dns.options.is_empty() {
        return Ok(None);
    }
    let fields = [&dns.servers, &dns.searches, &dns.options];
    for entry in fields.iter().flat_map(|f| f.iter()) {
        if entry.is_empty() || entry.contains(['\n', '\r', '\0', ' ', '\t']) {
            return Err(ConvertError::Invalid(format!("DNS entry {entry:?}")));
        }
    }
    if fields.iter().any(|f| f.len() > MAX_DNS) {
        return Err(ConvertError::Invalid(format!(
            "more than {MAX_DNS} DNS servers, searches or options"
        )));
    }
    let mut text = String::new();
    for server in &dns.servers {
        text.push_str(&format!("nameserver {server}\n"));
    }
    if !dns.searches.is_empty() {
        text.push_str(&format!("search {}\n", dns.searches.join(" ")));
    }
    if !dns.options.is_empty() {
        text.push_str(&format!("options {}\n", dns.options.join(" ")));
    }
    Ok(Some(text))
}

fn fs_mount(destination: &str, typ: &str, options: &[&str]) -> Mount {
    Mount {
        destination: destination.to_owned(),
        typ: Some(typ.to_owned()),
        source: Some(typ.to_owned()),
        options: options.iter().map(|o| (*o).to_owned()).collect(),
    }
}

fn bind(destination: &str, source: &Path, options: &[&str]) -> Mount {
    Mount {
        destination: destination.to_owned(),
        typ: Some("bind".to_owned()),
        source: Some(source.to_string_lossy().into_owned()),
        options: options.iter().map(|o| (*o).to_owned()).collect(),
    }
}

/// containerd's default mounts, less `/dev` (the runtime makes it). A
/// privileged container gets the host's `/dev` and writable `/sys`.
fn defaults(privileged: bool) -> Vec<Mount> {
    let ro = if privileged { "rw" } else { "ro" };
    let mut mounts = Vec::new();
    if privileged {
        mounts.push(bind("/dev", Path::new("/dev"), &["rbind", "nosuid"]));
    }
    mounts.extend([
        fs_mount("/proc", "proc", &["nosuid", "noexec", "nodev"]),
        fs_mount(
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
        fs_mount(
            "/dev/shm",
            "tmpfs",
            &["nosuid", "noexec", "nodev", "mode=1777", "size=65536k"],
        ),
        fs_mount("/dev/mqueue", "mqueue", &["nosuid", "noexec", "nodev"]),
        fs_mount("/sys", "sysfs", &["nosuid", "noexec", "nodev", ro]),
        fs_mount(
            "/sys/fs/cgroup",
            "cgroup2",
            &["nosuid", "noexec", "nodev", "relatime", ro],
        ),
    ]);
    mounts
}

fn fail(path: &str, reason: &str) -> ConvertError {
    ConvertError::Mount {
        path: path.to_owned(),
        reason: reason.to_owned(),
    }
}

/// Check the CRI recursive read-only flags before creating host paths.
pub(super) fn validate_recursive_read_only(config: &ContainerConfig) -> Result<(), ConvertError> {
    for mount in &config.mounts {
        if mount.recursive_read_only
            && (!mount.readonly || mount.propagation != MountPropagation::PropagationPrivate as i32)
        {
            return Err(fail(
                &mount.container_path,
                "recursive read-only requires readonly and private propagation",
            ));
        }
    }
    Ok(())
}

/// Every mount of the container, parents before what is mounted on them.
/// kubelet's mounts replace defaults at the same place.
pub fn mounts(
    config: &ContainerConfig,
    privileged: bool,
    files: &Files,
) -> Result<Vec<Mount>, ConvertError> {
    if config.mounts.len() + config.devices.len() > MAX_MOUNTS {
        return Err(ConvertError::Invalid(format!(
            "more than {MAX_MOUNTS} mounts and devices"
        )));
    }
    if !config.cdi_devices.is_empty() {
        return Err(ConvertError::Unsupported("CDI devices".to_owned()));
    }
    validate_recursive_read_only(config)?;
    let mut asked = Vec::new();
    for m in &config.mounts {
        let path = m.container_path.as_str();
        if !clean_absolute(path) || path == "/" {
            return Err(fail(path, "must be an absolute path below / without .."));
        }
        if !clean_absolute(&m.host_path) {
            return Err(fail(path, "the host path must be absolute without .."));
        }
        if m.image.is_some() {
            return Err(ConvertError::Unsupported("image volumes".to_owned()));
        }
        if !m.uid_mappings.is_empty() || !m.gid_mappings.is_empty() {
            return Err(ConvertError::Unsupported("ID-mapped mounts".to_owned()));
        }
        if !m.mount_options.is_empty() {
            return Err(ConvertError::Unsupported("mount options".to_owned()));
        }
        let propagation = match MountPropagation::try_from(m.propagation) {
            Ok(MountPropagation::PropagationPrivate) => "rprivate",
            Ok(MountPropagation::PropagationHostToContainer) => "rslave",
            Ok(MountPropagation::PropagationBidirectional) | Err(_) => {
                return Err(ConvertError::Unsupported(
                    "bidirectional mount propagation".to_owned(),
                ));
            }
        };
        let mut options = vec!["rbind", propagation];
        if m.readonly {
            options.push("ro");
        }
        if m.recursive_read_only {
            options.push("rro");
        }
        asked.push(bind(path, Path::new(&m.host_path), &options));
    }
    for d in &config.devices {
        let path = d.container_path.as_str();
        if !clean_absolute(path) || !clean_absolute(&d.host_path) {
            return Err(fail(path, "device paths must be absolute without .."));
        }
        // No device cgroup: `permissions` cannot be enforced (#108).
        asked.push(bind(path, Path::new(&d.host_path), &["bind"]));
    }
    for (destination, file) in [
        ("/etc/resolv.conf", &files.resolv_conf),
        ("/etc/hostname", &files.hostname),
    ] {
        if let Some(file) = file
            && !asked.iter().any(|m| m.destination == destination)
        {
            asked.push(bind(destination, file, &["bind"]));
        }
    }
    let mut all: Vec<Mount> = defaults(privileged)
        .into_iter()
        .filter(|d| !asked.iter().any(|m| m.destination == d.destination))
        .collect();
    // Shallow first, keeping kubelet's order otherwise.
    asked.sort_by_key(|m| Path::new(&m.destination).components().count());
    all.extend(asked);
    Ok(all)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v1::{Device, Mount as CriMount};

    #[test]
    fn resolv_conf_from_dns_settings() {
        assert_eq!(resolv_conf(None).unwrap(), None);
        assert_eq!(resolv_conf(Some(&DnsConfig::default())).unwrap(), None);
        let dns = DnsConfig {
            servers: vec!["10.96.0.10".into()],
            searches: vec!["default.svc.cluster.local".into(), "cluster.local".into()],
            options: vec!["ndots:5".into()],
        };
        assert_eq!(
            resolv_conf(Some(&dns)).unwrap().unwrap(),
            "nameserver 10.96.0.10\nsearch default.svc.cluster.local cluster.local\noptions ndots:5\n"
        );
        let bad = DnsConfig {
            servers: vec!["1.1.1.1\nnameserver 6.6.6.6".into()],
            ..DnsConfig::default()
        };
        assert!(resolv_conf(Some(&bad)).is_err());
    }

    fn cri_mount(container: &str, host: &str) -> CriMount {
        CriMount {
            container_path: container.into(),
            host_path: host.into(),
            ..CriMount::default()
        }
    }

    #[test]
    fn kubelet_mounts_replace_defaults_and_come_last() {
        let mut config = ContainerConfig::default();
        let mut logs = cri_mount("/var/log/app", "/var/lib/kubelet/pods/u/volumes/logs");
        logs.readonly = true;
        logs.propagation = MountPropagation::PropagationHostToContainer as i32;
        config.mounts = vec![
            logs,
            cri_mount("/dev/shm", "/run/shm-volume"),
            cri_mount("/etc/hosts", "/var/lib/kubelet/pods/u/etc-hosts"),
        ];
        config.devices = vec![Device {
            container_path: "/dev/fuse".into(),
            host_path: "/dev/fuse".into(),
            permissions: "rwm".into(),
        }];
        let files = Files {
            resolv_conf: Some(PathBuf::from("/run/nok/cri/containers/c/resolv.conf")),
            hostname: None,
        };
        let mounts = mounts(&config, false, &files).unwrap();
        let places: Vec<&str> = mounts.iter().map(|m| m.destination.as_str()).collect();
        assert_eq!(
            places,
            [
                "/proc",
                "/dev/pts",
                "/dev/mqueue",
                "/sys",
                "/sys/fs/cgroup",
                "/dev/shm",
                "/etc/hosts",
                "/dev/fuse",
                "/etc/resolv.conf",
                "/var/log/app",
            ]
        );
        let logs = mounts.last().unwrap();
        assert_eq!(logs.options, ["rbind", "rslave", "ro"]);
        for m in &mounts {
            m.options().unwrap();
        }
    }

    #[test]
    fn privileged_gets_host_dev_and_writable_sys() {
        let mounts = mounts(&ContainerConfig::default(), true, &Files::default()).unwrap();
        assert_eq!(mounts[0].destination, "/dev");
        let sys = mounts.iter().find(|m| m.destination == "/sys").unwrap();
        assert!(sys.options.contains(&"rw".to_owned()));
    }

    #[test]
    fn recursive_read_only_requires_read_only_and_private_propagation() {
        let mut mount = cri_mount("/data", "/host");
        mount.readonly = true;
        mount.recursive_read_only = true;
        let config = |mount| ContainerConfig {
            mounts: vec![mount],
            ..Default::default()
        };
        let converted = mounts(&config(mount.clone()), false, &Files::default()).unwrap();
        let data = converted
            .iter()
            .find(|mount| mount.destination == "/data")
            .unwrap();
        assert_eq!(data.options, ["rbind", "rprivate", "ro", "rro"]);

        for (readonly, propagation) in [
            (false, MountPropagation::PropagationPrivate as i32),
            (true, MountPropagation::PropagationHostToContainer as i32),
            (true, MountPropagation::PropagationBidirectional as i32),
            (true, 42),
        ] {
            let mut invalid = mount.clone();
            invalid.readonly = readonly;
            invalid.propagation = propagation;
            assert!(matches!(
                mounts(&config(invalid), false, &Files::default()),
                Err(ConvertError::Mount { .. })
            ));
        }
    }

    #[test]
    fn unsupported_mounts_are_refused() {
        let cases: [fn(&mut CriMount); 4] = [
            |m| m.propagation = MountPropagation::PropagationBidirectional as i32,
            |m| m.container_path = "/a/../b".into(),
            |m| m.host_path = "relative".into(),
            |m| m.image = Some(Default::default()),
        ];
        for case in cases {
            let mut m = cri_mount("/data", "/var/lib/data");
            case(&mut m);
            let config = ContainerConfig {
                mounts: vec![m],
                ..ContainerConfig::default()
            };
            assert!(mounts(&config, false, &Files::default()).is_err());
        }
    }
}
