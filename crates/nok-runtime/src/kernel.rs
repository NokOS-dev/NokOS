//! Checks that the kernel has what containers need (WBS 2.2, #85).
//!
//! The NokOS kernel has no modules, so a feature that is visible is on.
//! [`missing`] looks at what the kernel shows in `/proc` and the cgroup
//! hierarchy, not at its configuration, so it holds for any kernel.

use std::fs;
use std::path::Path;

/// Namespaces a container may get (`/proc/self/ns/<name>`).
const NAMESPACES: &[&str] = &["cgroup", "ipc", "mnt", "net", "pid", "time", "user", "uts"];
/// cgroup v2 controllers at the root of the hierarchy.
const CONTROLLERS: &[&str] = &["cpuset", "cpu", "io", "memory", "hugetlb", "pids"];
/// Controllers the child cgroup given to [`missing`] must have on.
pub const CHILD_CONTROLLERS: &[&str] = &["cpu", "io", "memory", "pids"];
/// Files of that child cgroup, and the feature each shows.
const CGROUP_FILES: &[(&str, &str)] = &[
    ("io.max", "io.max (CONFIG_BLK_DEV_THROTTLING)"),
    ("cpu.max", "cpu.max (CONFIG_CFS_BANDWIDTH)"),
    ("cpu.pressure", "pressure stall information (CONFIG_PSI)"),
    ("memory.oom.group", "memory.oom.group"),
    ("pids.max", "pids.max"),
    ("cgroup.kill", "cgroup.kill"),
];
/// Seccomp actions a filter returns (`ERRNO` for denied calls, the others
/// for later profiles).
const SECCOMP_ACTIONS: &[&str] = &["errno", "kill_process", "user_notif"];
/// Filesystems in `/proc/filesystems`.
const FILESYSTEMS: &[&str] = &[
    "overlay", "tmpfs", "proc", "sysfs", "cgroup2", "devpts", "mqueue",
];
/// What `/proc/sys/fs/pipe-max-size` must allow: output pipes (WBS 2.12).
const PIPE_SIZE: u64 = 1024 * 1024;

/// The features that `proc` (`/proc`), `root` (the cgroup hierarchy's root)
/// and `cgroup` (a child cgroup with [`CHILD_CONTROLLERS`] on) do not
/// show; empty when all are there.
pub fn missing(proc: &Path, root: &Path, cgroup: &Path) -> Vec<String> {
    let mut missing = Vec::new();
    for ns in NAMESPACES {
        if !proc.join("self/ns").join(ns).exists() {
            missing.push(format!("{ns} namespace"));
        }
    }
    let controllers = read(&root.join("cgroup.controllers"));
    for controller in CONTROLLERS {
        if !has_word(&controllers, controller) {
            missing.push(format!("cgroup controller {controller}"));
        }
    }
    for (file, what) in CGROUP_FILES {
        if !cgroup.join(file).exists() {
            missing.push((*what).to_owned());
        }
    }
    if !proc.join("keys").exists() || !proc.join("sys/kernel/keys/maxkeys").exists() {
        missing.push("keyrings (CONFIG_KEYS)".to_owned());
    }
    let actions = read(&proc.join("sys/kernel/seccomp/actions_avail"));
    for action in SECCOMP_ACTIONS {
        if !has_word(&actions, action) {
            missing.push(format!("seccomp action {action}"));
        }
    }
    let filesystems = read(&proc.join("filesystems"));
    for name in FILESYSTEMS {
        let listed = filesystems
            .lines()
            .any(|line| line.split_whitespace().last() == Some(*name));
        if !listed {
            missing.push(format!("filesystem {name}"));
        }
    }
    let pipe = read(&proc.join("sys/fs/pipe-max-size"));
    if pipe
        .trim()
        .parse::<u64>()
        .map_or(true, |size| size < PIPE_SIZE)
    {
        missing.push(format!("pipes of {PIPE_SIZE} bytes"));
    }
    missing
}

/// The file's text; empty if it cannot be read.
fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

fn has_word(text: &str, word: &str) -> bool {
    text.split_whitespace().any(|w| w == word)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    struct Fake(PathBuf);

    impl Fake {
        /// A `/proc` and cgroup tree that shows everything.
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("nok-kernel-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            let fake = Self(dir);
            for ns in NAMESPACES {
                fake.write(&format!("proc/self/ns/{ns}"), "");
            }
            fake.write(
                "cgroup/cgroup.controllers",
                "cpuset cpu io memory hugetlb pids misc\n",
            );
            for (file, _) in CGROUP_FILES {
                fake.write(&format!("cgroup/check/{file}"), "");
            }
            fake.write("proc/keys", "");
            fake.write("proc/sys/kernel/keys/maxkeys", "200\n");
            fake.write(
                "proc/sys/kernel/seccomp/actions_avail",
                "kill_process kill_thread trap errno user_notif trace log allow\n",
            );
            let filesystems = FILESYSTEMS
                .iter()
                .map(|f| format!("nodev\t{f}\n"))
                .collect::<String>();
            fake.write("proc/filesystems", &format!("\text4\n{filesystems}"));
            fake.write("proc/sys/fs/pipe-max-size", "1048576\n");
            fake
        }

        fn write(&self, relative: &str, text: &str) {
            let path = self.0.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }

        fn missing(&self) -> Vec<String> {
            missing(
                &self.0.join("proc"),
                &self.0.join("cgroup"),
                &self.0.join("cgroup/check"),
            )
        }
    }

    impl Drop for Fake {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_complete_kernel_misses_nothing() {
        assert_eq!(Fake::new("complete").missing(), Vec::<String>::new());
    }

    #[test]
    fn each_missing_feature_is_named() {
        let fake = Fake::new("parts");
        fs::remove_file(fake.0.join("proc/self/ns/time")).unwrap();
        fake.write(
            "cgroup/cgroup.controllers",
            "cpuset cpu memory hugetlb pids\n",
        );
        fs::remove_file(fake.0.join("cgroup/check/io.max")).unwrap();
        fs::remove_file(fake.0.join("proc/keys")).unwrap();
        fake.write(
            "proc/sys/kernel/seccomp/actions_avail",
            "kill_process errno\n",
        );
        fake.write("proc/filesystems", "nodev\ttmpfs\n");
        fake.write("proc/sys/fs/pipe-max-size", "65536\n");
        let missing = fake.missing();
        for want in [
            "time namespace",
            "cgroup controller io",
            "io.max (CONFIG_BLK_DEV_THROTTLING)",
            "keyrings (CONFIG_KEYS)",
            "seccomp action user_notif",
            "filesystem overlay",
            "filesystem mqueue",
            "pipes of 1048576 bytes",
        ] {
            assert!(missing.iter().any(|m| m == want), "{want} in {missing:?}");
        }
        assert!(!missing.iter().any(|m| m == "filesystem tmpfs"));
    }

    #[test]
    fn nothing_readable_misses_everything() {
        let dir = Path::new("/nonexistent/nok-kernel");
        let missing = missing(dir, dir, dir);
        let expected = NAMESPACES.len()
            + CONTROLLERS.len()
            + CGROUP_FILES.len()
            + 1
            + SECCOMP_ACTIONS.len()
            + FILESYSTEMS.len()
            + 1;
        assert_eq!(missing.len(), expected, "{missing:?}");
    }
}
