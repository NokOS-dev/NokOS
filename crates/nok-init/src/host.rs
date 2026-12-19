//! Host paths for kubelet and CNI plugins (ADR-020, #97).
//!
//! The root filesystem is read-only, but kubelet and the CNI plugins that a
//! DaemonSet installs write to a few places in `/etc` and `/opt`. Folders on
//! `/var` are bound there after `/var` is ready, whether it is on the disk or in
//! memory. `/var/lib/kubelet` is bound on itself, and then every mount becomes
//! shared, so that volumes with mount propagation work (the same as systemd).

/// Folders made on `/var`, parents first, with their modes.
pub const DIRS: &[(&str, u32)] = &[
    ("/var/lib/nok-host", 0o755),
    ("/var/lib/nok-host/etc-cni-net.d", 0o755),
    ("/var/lib/nok-host/opt-cni-bin", 0o755),
    ("/var/lib/nok-host/etc-kubernetes", 0o755),
    ("/var/lib/kubelet", 0o750),
    ("/var/log/pods", 0o755),
];

/// Bind mounts: a folder made in [`DIRS`] and where it goes. The mount points
/// in `/etc` and `/opt` are in the root filesystem.
pub const BINDS: &[(&str, &str)] = &[
    ("/var/lib/nok-host/etc-cni-net.d", "/etc/cni/net.d"),
    ("/var/lib/nok-host/opt-cni-bin", "/opt/cni/bin"),
    ("/var/lib/nok-host/etc-kubernetes", "/etc/kubernetes"),
    ("/var/lib/kubelet", "/var/lib/kubelet"),
];

#[cfg(target_os = "linux")]
pub use linux::prepare;

#[cfg(target_os = "linux")]
mod linux {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use rustix::mount::{MountPropagationFlags, mount_bind, mount_change};

    use super::{BINDS, DIRS};
    use crate::log::Logger;

    /// Makes the folders, binds them and makes every mount shared. Failures
    /// are logged and the rest goes on: the machine still boots without them.
    pub fn prepare(log: &mut Logger) {
        for (dir, mode) in DIRS {
            let made = fs::create_dir_all(dir)
                .and_then(|()| fs::set_permissions(dir, fs::Permissions::from_mode(*mode)));
            if let Err(e) = made {
                log.error(&format!("node host: cannot make {dir}: {e}"));
            }
        }
        let mut failed = 0usize;
        for (source, target) in BINDS {
            // Already there on the read-only root; made in an initramfs.
            let _ = fs::create_dir_all(target);
            if let Err(e) = mount_bind(*source, *target) {
                log.error(&format!("node host: cannot bind {source} on {target}: {e}"));
                failed = failed.saturating_add(1);
            }
        }
        // After the binds: binding a shared mount on itself would add a copy.
        let shared = match mount_change(
            "/",
            MountPropagationFlags::SHARED | MountPropagationFlags::REC,
        ) {
            Ok(()) => "mounts shared",
            Err(e) => {
                log.error(&format!("node host: cannot make mounts shared: {e}"));
                "mounts not shared"
            }
        };
        log.info(&format!(
            "node host: {} mounts ok, {failed} failed, {shared}",
            BINDS.len().saturating_sub(failed)
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sources_are_made_on_var_before_binding() {
        for (source, _) in BINDS {
            assert!(source.starts_with("/var/"), "{source}");
            assert!(DIRS.iter().any(|(d, _)| d == source), "{source} not made");
        }
    }

    #[test]
    fn parents_are_made_first() {
        for (i, (dir, _)) in DIRS.iter().enumerate() {
            for (j, (parent, _)) in DIRS.iter().enumerate() {
                if dir.starts_with(&format!("{parent}/")) {
                    assert!(j < i, "{parent} before {dir}");
                }
            }
        }
    }

    #[test]
    fn covers_the_paths_of_the_plan() {
        let targets: Vec<_> = BINDS.iter().map(|(_, t)| *t).collect();
        for t in [
            "/etc/cni/net.d",
            "/opt/cni/bin",
            "/etc/kubernetes",
            "/var/lib/kubelet",
        ] {
            assert!(targets.contains(&t), "missing {t}");
        }
        assert!(DIRS.iter().any(|(d, _)| *d == "/var/log/pods"));
    }
}
