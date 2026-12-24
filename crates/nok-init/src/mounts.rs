//! Early mounts (docs/plan.md §5.2).

use std::ffi::CStr;
use std::fs;

use rustix::io::Errno;
use rustix::mount::{
    MountFlags, MountPropagationFlags, UnmountFlags, mount, mount_change, unmount,
};

/// One filesystem mounted at boot.
#[derive(Debug)]
pub struct Mount {
    pub fstype: &'static str,
    pub target: &'static str,
    flags: MountFlags,
    data: Option<&'static CStr>,
}

const NOSUID: MountFlags = MountFlags::NOSUID;
const NOSUID_NODEV: MountFlags = MountFlags::NOSUID.union(MountFlags::NODEV);
const NOSUID_NOEXEC: MountFlags = MountFlags::NOSUID.union(MountFlags::NOEXEC);
const STRICT: MountFlags = NOSUID_NODEV.union(MountFlags::NOEXEC);

const fn entry(
    fstype: &'static str,
    target: &'static str,
    flags: MountFlags,
    data: Option<&'static CStr>,
) -> Mount {
    Mount {
        fstype,
        target,
        flags,
        data,
    }
}

/// Mounted in order: a parent must come before its children.
pub const MOUNTS: &[Mount] = &[
    entry("proc", "/proc", STRICT, None),
    entry("sysfs", "/sys", STRICT, None),
    entry("devtmpfs", "/dev", NOSUID, Some(c"mode=0755")),
    entry(
        "devpts",
        "/dev/pts",
        NOSUID_NOEXEC,
        Some(c"mode=0620,gid=5,ptmxmode=0666"),
    ),
    entry("tmpfs", "/dev/shm", NOSUID_NODEV, Some(c"mode=1777")),
    entry("tmpfs", "/run", NOSUID_NODEV, Some(c"mode=0755")),
    entry("tmpfs", "/tmp", NOSUID_NODEV, Some(c"mode=1777")),
    entry(
        "cgroup2",
        "/sys/fs/cgroup",
        STRICT,
        Some(c"nsdelegate,memory_recursiveprot"),
    ),
    entry("bpf", "/sys/fs/bpf", STRICT, Some(c"mode=0700")),
];

/// Mounts everything in [`MOUNTS`], continuing past failures.
///
/// Returns the failures so the caller can log them once logging is up.
pub fn mount_all() -> Vec<(&'static Mount, Errno)> {
    MOUNTS
        .iter()
        .filter_map(|m| mount_one(m).err().map(|e| (m, e)))
        .collect()
}

fn mount_one(m: &Mount) -> Result<(), Errno> {
    // On a read-only root the directory must already exist; if it does not,
    // mount() reports ENOENT, so the result here can be ignored.
    let _ = fs::create_dir(m.target);
    match mount(m.fstype, m.target, m.fstype, m.flags, m.data) {
        // Already mounted, e.g. devtmpfs mounted by the kernel.
        Err(Errno::BUSY) => Ok(()),
        result => result,
    }
}

/// Policy control must stay in the host mount namespace. Call after
/// marking the node's other mounts recursively shared.
pub fn mount_securityfs() -> Result<(), Errno> {
    let path = "/sys/kernel/security";
    mount("securityfs", path, "securityfs", STRICT, None)?;
    if let Err(error) = mount_change(path, MountPropagationFlags::UNBINDABLE) {
        let _ = unmount(path, UnmountFlags::DETACH);
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parents_are_mounted_before_children() {
        for (i, child) in MOUNTS.iter().enumerate() {
            for (j, parent) in MOUNTS.iter().enumerate() {
                if child.target.starts_with(&format!("{}/", parent.target)) {
                    assert!(j < i, "{} before {}", child.target, parent.target);
                }
            }
        }
    }

    #[test]
    fn covers_the_mounts_in_the_plan() {
        let targets: Vec<_> = MOUNTS.iter().map(|m| m.target).collect();
        for t in [
            "/proc",
            "/sys",
            "/dev",
            "/dev/pts",
            "/dev/shm",
            "/run",
            "/tmp",
            "/sys/fs/cgroup",
            "/sys/fs/bpf",
        ] {
            assert!(targets.contains(&t), "missing {t}");
        }
        assert!(MOUNTS.iter().all(|m| m.flags.contains(MountFlags::NOSUID)));
    }
}
