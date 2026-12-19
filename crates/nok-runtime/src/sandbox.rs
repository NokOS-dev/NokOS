//! Pod sandboxes without a pause process (ADR-006, #94 decision 3).
//!
//! A sandbox is the network, IPC and UTS namespaces its containers share. The
//! helper creates them, sets the host name, the namespaced sysctls and the
//! loopback device, and pins each namespace by bind-mounting its nsfs file
//! under the sandbox directory. Nothing keeps running.
//!
//! [`SandboxSpec`] is what the helper is asked to do. It comes from CRI
//! requests, so [`SandboxSpec::validate`] checks every field.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Longest host name the kernel takes (`__NEW_UTS_LEN`).
const MAX_HOSTNAME: usize = 64;
/// Longest sysctl name or value accepted.
const MAX_SYSCTL: usize = 4096;
/// Most sysctls in one sandbox.
const MAX_SYSCTLS: usize = 64;

/// The directory in a sandbox's directory that holds its pinned namespaces,
/// one file per [`NsKind::name`].
pub const NS_DIR: &str = "ns";

/// A namespace a sandbox may own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NsKind {
    Net,
    Ipc,
    Uts,
}

impl NsKind {
    pub const ALL: [NsKind; 3] = [NsKind::Net, NsKind::Ipc, NsKind::Uts];

    /// The name under `/proc/<pid>/ns/` and the sandbox's `ns/` directory.
    pub fn name(self) -> &'static str {
        match self {
            NsKind::Net => "net",
            NsKind::Ipc => "ipc",
            NsKind::Uts => "uts",
        }
    }
}

/// What the helper creates for one sandbox.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxSpec {
    /// A new network namespace; `false` uses the host's (hostNetwork).
    pub network: bool,
    /// A new IPC namespace; `false` uses the host's (hostIPC).
    pub ipc: bool,
    /// A new UTS namespace. Kubernetes gives host-network Pods the host's.
    pub uts: bool,
    /// Set in the new UTS namespace.
    pub hostname: Option<String>,
    /// Namespaced sysctls by path under `/proc/sys`, such as
    /// `net/ipv4/ip_unprivileged_port_start`.
    pub sysctls: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SandboxError {
    #[error("invalid host name {0:?}")]
    Hostname(String),
    #[error("a host name needs a UTS namespace of the sandbox's own")]
    HostnameWithoutUts,
    #[error("invalid sysctl name {0:?}")]
    SysctlName(String),
    #[error("invalid value for sysctl {0}")]
    SysctlValue(String),
    #[error("sysctl {0} is not namespaced, or its namespace is the host's")]
    SysctlNamespace(String),
    #[error("more than {MAX_SYSCTLS} sysctls")]
    TooManySysctls,
}

impl SandboxSpec {
    /// The namespaces the sandbox owns, in a fixed order.
    pub fn namespaces(&self) -> Vec<NsKind> {
        NsKind::ALL
            .into_iter()
            .filter(|kind| match kind {
                NsKind::Net => self.network,
                NsKind::Ipc => self.ipc,
                NsKind::Uts => self.uts,
            })
            .collect()
    }

    pub fn validate(&self) -> Result<(), SandboxError> {
        if let Some(name) = &self.hostname {
            if !self.uts {
                return Err(SandboxError::HostnameWithoutUts);
            }
            if !valid_hostname(name) {
                return Err(SandboxError::Hostname(name.clone()));
            }
        }
        if self.sysctls.len() > MAX_SYSCTLS {
            return Err(SandboxError::TooManySysctls);
        }
        for (path, value) in &self.sysctls {
            if sysctl_path(path).as_deref() != Some(path.as_str()) {
                return Err(SandboxError::SysctlName(path.clone()));
            }
            if value.len() > MAX_SYSCTL || value.contains(['\n', '\0']) {
                return Err(SandboxError::SysctlValue(path.clone()));
            }
            let owned = match sysctl_namespace(path) {
                Some(NsKind::Net) => self.network,
                Some(NsKind::Ipc) => self.ipc,
                Some(NsKind::Uts) | None => false,
            };
            if !owned {
                return Err(SandboxError::SysctlNamespace(path.clone()));
            }
        }
        Ok(())
    }
}

/// Letters, digits, `-` and `.`, as the kernel and Kubernetes take them.
fn valid_hostname(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_HOSTNAME
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
}

/// Turns a sysctl name as Kubernetes gives it (`net.ipv4.ip_forward`, or with
/// `/` separators when a part holds a dot, `net/ipv4/conf/eth0.100/forwarding`)
/// into its path under `/proc/sys`. `None` if it is not a plain name.
pub fn sysctl_path(name: &str) -> Option<String> {
    if name.is_empty() || name.len() > MAX_SYSCTL {
        return None;
    }
    let parts: Vec<&str> = if name.contains('/') {
        name.split('/').collect()
    } else {
        name.split('.').collect()
    };
    let plain = |part: &&str| {
        !part.is_empty()
            && *part != "."
            && *part != ".."
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    };
    parts.iter().all(plain).then(|| parts.join("/"))
}

/// The namespace whose sysctl `path` is, if it is one of the namespaced
/// sysctls Kubernetes allows in Pods.
pub fn sysctl_namespace(path: &str) -> Option<NsKind> {
    const IPC: &[&str] = &[
        "kernel/msgmax",
        "kernel/msgmnb",
        "kernel/msgmni",
        "kernel/sem",
        "kernel/shmall",
        "kernel/shmmax",
        "kernel/shmmni",
        "kernel/shm_rmid_forced",
    ];
    if path.starts_with("net/") {
        Some(NsKind::Net)
    } else if IPC.contains(&path) || path.starts_with("fs/mqueue/") {
        Some(NsKind::Ipc)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> SandboxSpec {
        SandboxSpec {
            network: true,
            ipc: true,
            uts: true,
            hostname: Some("web-0".to_owned()),
            sysctls: BTreeMap::new(),
        }
    }

    #[test]
    fn sysctl_names_become_paths() {
        assert_eq!(
            sysctl_path("net.ipv4.ip_forward").as_deref(),
            Some("net/ipv4/ip_forward")
        );
        assert_eq!(
            sysctl_path("net/ipv4/conf/eth0.100/forwarding").as_deref(),
            Some("net/ipv4/conf/eth0.100/forwarding")
        );
        for bad in [
            "",
            "net..ipv4",
            "net/../kernel",
            "net/./x",
            "/net/x",
            "net x",
            "net\n",
        ] {
            assert_eq!(sysctl_path(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn sysctls_belong_to_namespaces() {
        assert_eq!(sysctl_namespace("net/core/somaxconn"), Some(NsKind::Net));
        assert_eq!(
            sysctl_namespace("kernel/shm_rmid_forced"),
            Some(NsKind::Ipc)
        );
        assert_eq!(sysctl_namespace("fs/mqueue/msg_max"), Some(NsKind::Ipc));
        assert_eq!(sysctl_namespace("kernel/panic"), None);
        assert_eq!(sysctl_namespace("vm/overcommit_memory"), None);
    }

    #[test]
    fn a_full_sandbox_is_valid() {
        let mut spec = spec();
        spec.sysctls
            .insert("net/ipv4/ip_unprivileged_port_start".into(), "0".into());
        spec.sysctls
            .insert("kernel/shm_rmid_forced".into(), "1".into());
        assert_eq!(spec.validate(), Ok(()));
        assert_eq!(
            spec.namespaces(),
            vec![NsKind::Net, NsKind::Ipc, NsKind::Uts]
        );
    }

    #[test]
    fn host_namespaces_refuse_their_sysctls_and_host_name() {
        let mut spec = spec();
        spec.network = false;
        spec.sysctls
            .insert("net/core/somaxconn".into(), "1024".into());
        assert!(matches!(
            spec.validate(),
            Err(SandboxError::SysctlNamespace(_))
        ));

        let mut spec = self::spec();
        spec.uts = false;
        assert_eq!(spec.validate(), Err(SandboxError::HostnameWithoutUts));
    }

    #[test]
    fn bad_fields_are_refused() {
        let mut spec = spec();
        spec.hostname = Some("a".repeat(65));
        assert!(matches!(spec.validate(), Err(SandboxError::Hostname(_))));

        let mut spec = self::spec();
        spec.sysctls
            .insert("net.ipv4.ip_forward".into(), "1".into());
        assert!(matches!(spec.validate(), Err(SandboxError::SysctlName(_))));

        let mut spec = self::spec();
        spec.sysctls.insert("kernel/panic".into(), "1".into());
        assert!(matches!(
            spec.validate(),
            Err(SandboxError::SysctlNamespace(_))
        ));

        let mut spec = self::spec();
        spec.sysctls
            .insert("net/core/somaxconn".into(), "1\n2".into());
        assert!(matches!(spec.validate(), Err(SandboxError::SysctlValue(_))));
    }
}
