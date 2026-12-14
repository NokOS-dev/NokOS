//! seccomp: the RuntimeDefault profile and system call numbers per
//! architecture.
//!
//! The tables come from the kernel NokOS builds (Linux v6.18), not from libc,
//! which lacks calls added since 6.5 (`cachestat`, `futex_wait`, ...). A name
//! a table does not have does not exist on that architecture.

/// An architecture a filter can be built for.
#[cfg(target_os = "linux")]
mod filter;
mod profile;

#[cfg(target_os = "linux")]
pub(crate) use filter::{compile, install};

pub use profile::runtime_default;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arch {
    X86_64,
    Aarch64,
}

impl Arch {
    /// The architecture of this build, if filters can be built for it.
    pub const NATIVE: Option<Arch> = if cfg!(target_arch = "x86_64") {
        Some(Arch::X86_64)
    } else if cfg!(target_arch = "aarch64") {
        Some(Arch::Aarch64)
    } else {
        None
    };

    /// The OCI name (`SCMP_ARCH_*`).
    pub fn oci_name(self) -> &'static str {
        match self {
            Arch::X86_64 => "SCMP_ARCH_X86_64",
            Arch::Aarch64 => "SCMP_ARCH_AARCH64",
        }
    }

    fn table(self) -> &'static str {
        match self {
            Arch::X86_64 => include_str!("x86_64.txt"),
            Arch::Aarch64 => include_str!("aarch64.txt"),
        }
    }

    /// Every system call: name and number.
    pub fn syscalls(self) -> impl Iterator<Item = (&'static str, i64)> {
        self.table()
            .lines()
            .filter(|line| !line.starts_with('#'))
            .flat_map(str::split_whitespace)
            .filter_map(|entry| {
                let (name, number) = entry.split_once(':')?;
                Some((name, number.parse().ok()?))
            })
    }

    /// The number of `name`, or `None` if this architecture has no such call.
    pub fn syscall(self, name: &str) -> Option<i64> {
        self.syscalls().find(|(n, _)| *n == name).map(|(_, nr)| nr)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn tables_are_whole_and_unique() {
        for (arch, count) in [(Arch::X86_64, 383), (Arch::Aarch64, 325)] {
            let entries: Vec<_> = arch.syscalls().collect();
            assert_eq!(entries.len(), count, "{arch:?}: every entry parses");
            let names: BTreeSet<_> = entries.iter().map(|(n, _)| n).collect();
            let numbers: BTreeSet<_> = entries.iter().map(|(_, nr)| nr).collect();
            assert_eq!(names.len(), count, "{arch:?}: names are unique");
            assert_eq!(numbers.len(), count, "{arch:?}: numbers are unique");
            // Since 424 every architecture shares the numbers.
            assert_eq!(arch.syscall("clone3"), Some(435));
            assert_eq!(arch.syscall("file_setattr"), Some(469));
        }
    }

    #[test]
    fn numbers_differ_per_architecture() {
        assert_eq!(Arch::X86_64.syscall("read"), Some(0));
        assert_eq!(Arch::Aarch64.syscall("read"), Some(63));
        assert_eq!(Arch::X86_64.syscall("unshare"), Some(272));
        assert_eq!(Arch::Aarch64.syscall("unshare"), Some(97));
        assert_eq!(Arch::X86_64.syscall("open"), Some(2));
        assert_eq!(Arch::Aarch64.syscall("open"), None, "only openat");
        assert_eq!(Arch::X86_64.syscall("socketcall"), None, "32-bit only");
        assert_eq!(Arch::X86_64.syscall("nope"), None);
    }

    /// The tables against libc's constants for the build's own architecture.
    #[cfg(target_os = "linux")]
    #[test]
    fn native_numbers_match_libc() {
        use nix::libc;
        let Some(arch) = Arch::NATIVE else {
            return;
        };
        for (name, nr) in [
            ("read", libc::SYS_read),
            ("execve", libc::SYS_execve),
            ("clone", libc::SYS_clone),
            ("mount", libc::SYS_mount),
            ("unshare", libc::SYS_unshare),
            ("keyctl", libc::SYS_keyctl),
            ("seccomp", libc::SYS_seccomp),
            ("personality", libc::SYS_personality),
            ("socket", libc::SYS_socket),
            ("openat2", libc::SYS_openat2),
            ("close_range", libc::SYS_close_range),
            ("futex_waitv", libc::SYS_futex_waitv),
            ("set_mempolicy_home_node", libc::SYS_set_mempolicy_home_node),
        ] {
            assert_eq!(arch.syscall(name), Some(nr), "{name}");
        }
    }
}
