//! The RuntimeDefault profile: containerd v2.4.3 `DefaultProfile`
//! (`contrib/seccomp/seccomp_default.go`, Apache-2.0), ported rule by rule.
//!
//! Differences: the kernel is always 6.18, so the "kernel 4.8 or later" rule is
//! always in; only x86_64 and aarch64 are built.

use super::Arch;
use crate::config::{Capabilities, Seccomp, SeccompAction, SeccompArg, SeccompOp, Syscall};

/// `CLONE_NEWNS | NEWUTS | NEWIPC | NEWUSER | NEWPID | NEWNET | NEWCGROUP`.
const CLONE_NAMESPACES: u64 = 0x7e02_0000;
const ENOSYS: u32 = 38;

/// Socket domains `socket(2)` may create. containerd allows AF_UNIX (1) to
/// AF_CAIF (37) as one `< 38` rule, then these one by one, leaving out
/// AF_ALG (38: kernel crypto API) and AF_VSOCK (40: host and VM traffic).
const SOCKET_DOMAINS_AFTER_CAIF: [u64; 6] = [
    39, // AF_NFC
    41, // AF_KCM
    42, // AF_QIPCRTR
    43, // AF_SMC
    44, // AF_XDP
    45, // AF_MCTP
];

/// `personality(2)` values allowed: Linux, `UNAME26`, `ADDR_NO_RANDOMIZE`,
/// both, and the query `0xffffffff`.
const PERSONALITIES: [u64; 5] = [0x0, 0x0008, 0x20000, 0x20008, 0xffff_ffff];

/// Calls a bounding capability adds, as containerd lists them.
const BY_CAPABILITY: &[(&str, &[&str])] = &[
    ("CAP_DAC_READ_SEARCH", &["open_by_handle_at"]),
    (
        "CAP_SYS_ADMIN",
        &[
            "bpf",
            "clone",
            "clone3",
            "fanotify_init",
            "fsconfig",
            "fsmount",
            "fsopen",
            "fspick",
            "lookup_dcookie",
            "mount",
            "mount_setattr",
            "move_mount",
            "open_tree",
            "perf_event_open",
            "quotactl",
            "quotactl_fd",
            "setdomainname",
            "sethostname",
            "setns",
            "syslog",
            "umount",
            "umount2",
            "unshare",
        ],
    ),
    ("CAP_SYS_BOOT", &["reboot"]),
    ("CAP_SYS_CHROOT", &["chroot"]),
    (
        "CAP_SYS_MODULE",
        &["delete_module", "init_module", "finit_module"],
    ),
    ("CAP_SYS_PACCT", &["acct"]),
    (
        "CAP_SYS_PTRACE",
        &[
            "kcmp",
            "pidfd_getfd",
            "process_madvise",
            "process_vm_readv",
            "process_vm_writev",
            "ptrace",
        ],
    ),
    ("CAP_SYS_RAWIO", &["iopl", "ioperm"]),
    (
        "CAP_SYS_TIME",
        &["settimeofday", "stime", "clock_settime", "clock_settime64"],
    ),
    ("CAP_SYS_TTY_CONFIG", &["vhangup"]),
    (
        "CAP_SYS_NICE",
        &[
            "get_mempolicy",
            "mbind",
            "set_mempolicy",
            "set_mempolicy_home_node",
        ],
    ),
    ("CAP_SYSLOG", &["syslog"]),
    ("CAP_BPF", &["bpf"]),
    ("CAP_PERFMON", &["perf_event_open"]),
];

fn allow(names: &[&str], args: Vec<SeccompArg>) -> Syscall {
    Syscall {
        names: names.iter().map(|n| (*n).to_owned()).collect(),
        action: SeccompAction::Allow,
        errno_ret: None,
        args,
    }
}

fn arg0(op: SeccompOp, value: u64, value_two: u64) -> Vec<SeccompArg> {
    vec![SeccompArg {
        index: 0,
        value,
        value_two,
        op,
    }]
}

/// The profile for a container with `caps` on `arch`. Like containerd, the
/// bounding set decides which privileged calls are allowed.
pub fn runtime_default(caps: &Capabilities, arch: Arch) -> Seccomp {
    let base: Vec<&str> = include_str!("runtime_default.txt")
        .lines()
        .filter(|line| !line.starts_with('#'))
        .flat_map(str::split_whitespace)
        .collect();
    let mut syscalls = vec![allow(&base, Vec::new())];
    syscalls.push(allow(&["socket"], arg0(SeccompOp::LessThan, 38, 0)));
    for domain in SOCKET_DOMAINS_AFTER_CAIF {
        syscalls.push(allow(&["socket"], arg0(SeccompOp::Equal, domain, 0)));
    }
    for persona in PERSONALITIES {
        syscalls.push(allow(&["personality"], arg0(SeccompOp::Equal, persona, 0)));
    }
    // Kernel 4.8 or later: seccomp is checked after ptrace.
    syscalls.push(allow(
        &["process_vm_readv", "process_vm_writev", "ptrace"],
        Vec::new(),
    ));
    let (arches, own): (&[&str], &[&str]) = match arch {
        Arch::X86_64 => (
            &["SCMP_ARCH_X86_64", "SCMP_ARCH_X86", "SCMP_ARCH_X32"],
            &["arch_prctl", "modify_ldt"],
        ),
        Arch::Aarch64 => (
            &["SCMP_ARCH_ARM", "SCMP_ARCH_AARCH64"],
            &[
                "arm_fadvise64_64",
                "arm_sync_file_range",
                "sync_file_range2",
                "breakpoint",
                "cacheflush",
                "set_tls",
            ],
        ),
    };
    syscalls.push(allow(own, Vec::new()));
    for cap in &caps.bounding {
        if let Some((_, names)) = BY_CAPABILITY.iter().find(|(c, _)| c == cap) {
            syscalls.push(allow(names, Vec::new()));
        }
    }
    if !caps.bounding.iter().any(|c| c == "CAP_SYS_ADMIN") {
        // clone without new namespaces; clone3 hides its flags behind a
        // pointer, so ENOSYS sends libc back to clone (moby#42681).
        syscalls.push(allow(
            &["clone"],
            arg0(SeccompOp::MaskedEqual, CLONE_NAMESPACES, 0),
        ));
        syscalls.push(Syscall {
            names: vec!["clone3".to_owned()],
            action: SeccompAction::Errno,
            errno_ret: Some(ENOSYS),
            args: Vec::new(),
        });
    }
    Seccomp {
        default_action: SeccompAction::Errno,
        default_errno_ret: None,
        architectures: arches.iter().map(|a| (*a).to_owned()).collect(),
        syscalls,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn allowed(profile: &Seccomp, name: &str) -> bool {
        profile
            .syscalls
            .iter()
            .any(|s| s.action == SeccompAction::Allow && s.names.iter().any(|n| n == name))
    }

    #[test]
    fn the_default_denies_with_eperm_and_clone3_with_enosys() {
        let p = runtime_default(&Capabilities::default_set(), Arch::X86_64);
        assert_eq!(p.default_action, SeccompAction::Errno);
        assert_eq!(p.default_errno_ret, None, "EPERM");
        let clone3 = p.syscalls.last().unwrap();
        assert_eq!(clone3.names, ["clone3"]);
        assert_eq!(clone3.errno_ret, Some(ENOSYS));
        for blocked in [
            "mount", "unshare", "setns", "keyctl", "bpf", "reboot", "clone3",
        ] {
            assert!(!allowed(&p, blocked), "{blocked}");
        }
        for open in [
            "read",
            "execve",
            "futex_wait",
            "arch_prctl",
            "chroot",
            "ptrace",
        ] {
            assert!(allowed(&p, open), "{open}");
        }
    }

    #[test]
    fn capabilities_open_more_calls() {
        let mut caps = Capabilities::default_set();
        caps.bounding.push("CAP_SYS_ADMIN".to_owned());
        let p = runtime_default(&caps, Arch::Aarch64);
        assert!(allowed(&p, "mount") && allowed(&p, "unshare") && allowed(&p, "clone3"));
        assert!(p.syscalls.iter().all(|s| s.action == SeccompAction::Allow));
        assert!(!allowed(&p, "arch_prctl"), "x86 only");
        assert!(allowed(&p, "set_tls"));
        assert_eq!(p.architectures, ["SCMP_ARCH_ARM", "SCMP_ARCH_AARCH64"]);

        let none = runtime_default(&Capabilities::default(), Arch::X86_64);
        assert!(
            !allowed(&none, "chroot"),
            "CAP_SYS_CHROOT is not in the set"
        );
    }

    #[test]
    fn names_missing_on_an_architecture_are_the_32_bit_ones() {
        let p = runtime_default(&Capabilities::default_set(), Arch::X86_64);
        let base = &p.syscalls[0].names;
        assert_eq!(base.len(), 363);
        for (arch, missing) in [(Arch::X86_64, 60), (Arch::Aarch64, 100)] {
            let gone: Vec<_> = base.iter().filter(|n| arch.syscall(n).is_none()).collect();
            assert_eq!(gone.len(), missing, "{arch:?}: {gone:?}");
        }
    }

    #[test]
    fn the_profile_is_a_valid_configuration() {
        use crate::config::{Config, Linux, OCI_VERSION, Process, Root, User};
        let caps = Capabilities::default_set();
        let config = Config {
            oci_version: OCI_VERSION.to_owned(),
            process: Process {
                args: vec!["/bin/sh".to_owned()],
                env: Vec::new(),
                cwd: "/".to_owned(),
                user: User::default(),
                capabilities: Some(caps.clone()),
                no_new_privileges: true,
                apparmor: None,
            },
            root: Root {
                path: "/run/rootfs".to_owned(),
                readonly: true,
            },
            hostname: None,
            mounts: Vec::new(),
            linux: Linux {
                namespaces: vec![crate::config::Namespace::new(
                    crate::config::NamespaceType::Mount,
                )],
                seccomp: Some(runtime_default(&caps, Arch::X86_64)),
                ..Linux::default()
            },
        };
        assert_eq!(config.validate(), Ok(()));
    }
}
