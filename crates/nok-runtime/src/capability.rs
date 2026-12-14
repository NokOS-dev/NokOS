//! Linux capability names, as OCI `process.capabilities` writes them.
//!
//! A name's index in [`NAMES`] is the kernel's capability number, so a list of
//! names becomes a bit set (`1 << number`) the same on every machine.

/// `CAP_*` names in kernel order (`include/uapi/linux/capability.h`, up to
/// `CAP_CHECKPOINT_RESTORE` = 40).
pub const NAMES: [&str; 41] = [
    "CAP_CHOWN",
    "CAP_DAC_OVERRIDE",
    "CAP_DAC_READ_SEARCH",
    "CAP_FOWNER",
    "CAP_FSETID",
    "CAP_KILL",
    "CAP_SETGID",
    "CAP_SETUID",
    "CAP_SETPCAP",
    "CAP_LINUX_IMMUTABLE",
    "CAP_NET_BIND_SERVICE",
    "CAP_NET_BROADCAST",
    "CAP_NET_ADMIN",
    "CAP_NET_RAW",
    "CAP_IPC_LOCK",
    "CAP_IPC_OWNER",
    "CAP_SYS_MODULE",
    "CAP_SYS_RAWIO",
    "CAP_SYS_CHROOT",
    "CAP_SYS_PTRACE",
    "CAP_SYS_PACCT",
    "CAP_SYS_ADMIN",
    "CAP_SYS_BOOT",
    "CAP_SYS_NICE",
    "CAP_SYS_RESOURCE",
    "CAP_SYS_TIME",
    "CAP_SYS_TTY_CONFIG",
    "CAP_MKNOD",
    "CAP_LEASE",
    "CAP_AUDIT_WRITE",
    "CAP_AUDIT_CONTROL",
    "CAP_SETFCAP",
    "CAP_MAC_OVERRIDE",
    "CAP_MAC_ADMIN",
    "CAP_SYSLOG",
    "CAP_WAKE_ALARM",
    "CAP_BLOCK_SUSPEND",
    "CAP_AUDIT_READ",
    "CAP_PERFMON",
    "CAP_BPF",
    "CAP_CHECKPOINT_RESTORE",
];

/// What a container gets unless it asks for something else: containerd's
/// default set (`defaultUnixCaps` in `pkg/oci/spec.go`, v2.4.3), the same as
/// Docker's.
pub const DEFAULT: [&str; 14] = [
    "CAP_CHOWN",
    "CAP_DAC_OVERRIDE",
    "CAP_FSETID",
    "CAP_FOWNER",
    "CAP_MKNOD",
    "CAP_NET_RAW",
    "CAP_SETGID",
    "CAP_SETUID",
    "CAP_SETFCAP",
    "CAP_SETPCAP",
    "CAP_NET_BIND_SERVICE",
    "CAP_SYS_CHROOT",
    "CAP_KILL",
    "CAP_AUDIT_WRITE",
];

/// The kernel number of a `CAP_*` name.
pub fn number(name: &str) -> Option<u32> {
    NAMES.iter().position(|n| *n == name).map(|i| i as u32)
}

/// The bit set of `names`; the first unknown name is the error.
pub fn bits<S: AsRef<str>>(names: &[S]) -> Result<u64, String> {
    names.iter().try_fold(0u64, |set, name| {
        let name = name.as_ref();
        number(name)
            .map(|n| set | 1 << n)
            .ok_or_else(|| name.to_owned())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_map_to_kernel_numbers() {
        assert_eq!(number("CAP_CHOWN"), Some(0));
        assert_eq!(number("CAP_SYS_ADMIN"), Some(21));
        assert_eq!(number("CAP_CHECKPOINT_RESTORE"), Some(40));
        assert_eq!(number("CAP_NOPE"), None);
        assert_eq!(number("chown"), None, "names are exact, as in OCI");
    }

    #[test]
    fn the_default_set_has_fourteen_known_names() {
        let set = bits(&DEFAULT).unwrap();
        assert_eq!(set.count_ones(), 14);
        assert_eq!(set, 0xa80425fb, "the set Docker and containerd print");
        assert_eq!(set & 1 << 21, 0, "no CAP_SYS_ADMIN");
    }

    #[test]
    fn unknown_names_are_refused() {
        assert_eq!(
            bits(&["CAP_KILL", "CAP_BOGUS"]),
            Err("CAP_BOGUS".to_owned())
        );
        assert_eq!(bits::<&str>(&[]), Ok(0));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn numbers_match_the_kernel_headers() {
        use rustix::thread::CapabilitySet as C;
        for (name, flag) in [
            ("CAP_CHOWN", C::CHOWN),
            ("CAP_SETPCAP", C::SETPCAP),
            ("CAP_NET_RAW", C::NET_RAW),
            ("CAP_SYS_ADMIN", C::SYS_ADMIN),
            ("CAP_MKNOD", C::MKNOD),
            ("CAP_AUDIT_WRITE", C::AUDIT_WRITE),
            ("CAP_SETFCAP", C::SETFCAP),
            ("CAP_CHECKPOINT_RESTORE", C::CHECKPOINT_RESTORE),
        ] {
            assert_eq!(bits(&[name]), Ok(flag.bits()), "{name}");
        }
    }
}
