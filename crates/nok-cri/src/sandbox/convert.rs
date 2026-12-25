//! `RunPodSandbox` requests to sandbox specs and records.
//!
//! Everything here is a pure function of the request, so that it can be
//! fuzzed (WBS 3.13).

use std::collections::BTreeMap;

use nok_runtime::sandbox::{SandboxSpec, sysctl_path};

use super::record::{Mode, Record, SandboxState};
use crate::network::PortMapping;
use crate::v1::{NamespaceMode, NamespaceOption, PodSandboxConfig, SupplementalGroupsPolicy};

/// Longest `cgroup_parent` accepted.
const MAX_CGROUP_PARENT: usize = 4096;

/// Why a sandbox request is refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConvertError {
    #[error("the sandbox config has no metadata")]
    NoMetadata,
    #[error("the sandbox metadata needs a name, a namespace and a UID")]
    IncompleteMetadata,
    #[error("PID namespace mode {0}: shareProcessNamespace is not supported yet")]
    SharedPid(&'static str),
    #[error("namespace mode {0} is not valid for a sandbox's {1} namespace")]
    Mode(&'static str, &'static str),
    #[error("user namespaces are not supported")]
    UserNamespace,
    #[error("unknown supplemental groups policy {0}")]
    GroupsPolicy(i32),
    #[error("AppArmor confinement is not supported for processless sandboxes: {0}")]
    AppArmor(String),
    #[error("invalid cgroup parent {0:?}")]
    CgroupParent(String),
    #[error("invalid sysctl name {0:?}")]
    Sysctl(String),
    #[error(transparent)]
    Spec(#[from] nok_runtime::sandbox::SandboxError),
}

/// The spec for the helper and the record kept for the CRI, without the ID
/// and the creation time.
pub fn convert(
    config: &PodSandboxConfig,
    runtime_handler: &str,
) -> Result<(SandboxSpec, Record), ConvertError> {
    let metadata = config.metadata.as_ref().ok_or(ConvertError::NoMetadata)?;
    if metadata.name.is_empty() || metadata.namespace.is_empty() || metadata.uid.is_empty() {
        return Err(ConvertError::IncompleteMetadata);
    }
    let linux = config.linux.clone().unwrap_or_default();
    // Sandboxes have no workload process. The policy is applied to the
    // container security context, but a sandbox must still reject an unknown value.
    if let Some(security) = &linux.security_context {
        SupplementalGroupsPolicy::try_from(security.supplemental_groups_policy)
            .map_err(|_| ConvertError::GroupsPolicy(security.supplemental_groups_policy))?;
    }
    if let Some(profile) = linux
        .security_context
        .as_ref()
        .and_then(|c| c.apparmor.as_ref())
    {
        use crate::containers::apparmor::Profile;
        let profile =
            Profile::structured(profile).map_err(|e| ConvertError::AppArmor(e.to_string()))?;
        if profile != Profile::Unconfined {
            return Err(ConvertError::AppArmor(
                "only Unconfined is accepted".to_owned(),
            ));
        }
    }
    let options = linux
        .security_context
        .as_ref()
        .and_then(|c| c.namespace_options.clone());
    let (network, ipc, pid) = modes(options.as_ref())?;

    let cgroup_parent = linux.cgroup_parent;
    if !valid_cgroup_parent(&cgroup_parent) {
        return Err(ConvertError::CgroupParent(cgroup_parent));
    }
    let mut sysctls = BTreeMap::new();
    for (name, value) in &linux.sysctls {
        let path = sysctl_path(name).ok_or_else(|| ConvertError::Sysctl(name.clone()))?;
        sysctls.insert(path, value.clone());
    }
    // Kubernetes gives host-network Pods the host's UTS namespace and name.
    let own_uts = network == Mode::Pod;
    let hostname = (own_uts && !config.hostname.is_empty()).then(|| config.hostname.clone());
    let spec = SandboxSpec {
        network: network == Mode::Pod,
        ipc: ipc == Mode::Pod,
        uts: own_uts,
        hostname: hostname.clone(),
        sysctls,
    };
    spec.validate()?;

    let record = Record {
        id: String::new(),
        name: metadata.name.clone(),
        namespace: metadata.namespace.clone(),
        uid: metadata.uid.clone(),
        attempt: metadata.attempt,
        state: SandboxState::Ready,
        created_at: 0,
        network,
        ipc,
        pid,
        hostname,
        log_directory: config.log_directory.clone(),
        cgroup_parent,
        runtime_handler: runtime_handler.to_owned(),
        labels: config.labels.clone().into_iter().collect(),
        annotations: config.annotations.clone().into_iter().collect(),
        // Host-network Pods use the host's ports directly.
        port_mappings: match network {
            Mode::Pod => PortMapping::from_cri(&config.port_mappings),
            _ => Vec::new(),
        },
        ips: Vec::new(),
    };
    Ok((spec, record))
}

/// Network, IPC and PID modes. Without options (crictl's minimal configs) the
/// sandbox owns its network and IPC namespaces and each container gets its own
/// PID namespace, as for an ordinary Pod.
fn modes(options: Option<&NamespaceOption>) -> Result<(Mode, Mode, Mode), ConvertError> {
    let Some(options) = options else {
        return Ok((Mode::Pod, Mode::Pod, Mode::Container));
    };
    if let Some(userns) = &options.userns_options
        && userns.mode() != NamespaceMode::Node
    {
        return Err(ConvertError::UserNamespace);
    }
    let shared = |value: i32, what: &'static str| match NamespaceMode::try_from(value) {
        Ok(NamespaceMode::Pod) => Ok(Mode::Pod),
        Ok(NamespaceMode::Node) => Ok(Mode::Node),
        Ok(other) => Err(ConvertError::Mode(other.as_str_name(), what)),
        Err(_) => Err(ConvertError::Mode("unknown", what)),
    };
    let network = shared(options.network, "network")?;
    let ipc = shared(options.ipc, "IPC")?;
    let pid = match NamespaceMode::try_from(options.pid) {
        Ok(NamespaceMode::Container) => Mode::Container,
        Ok(NamespaceMode::Node) => Mode::Node,
        Ok(NamespaceMode::Pod) => return Err(ConvertError::SharedPid("POD")),
        Ok(other) => return Err(ConvertError::Mode(other.as_str_name(), "PID")),
        Err(_) => return Err(ConvertError::Mode("unknown", "PID")),
    };
    Ok((network, ipc, pid))
}

/// Empty, or an absolute cgroup path with plain parts, such as
/// `/kubepods/burstable/pod<uid>` (cgroupfs driver).
pub(super) fn valid_cgroup_parent(path: &str) -> bool {
    if path.is_empty() {
        return true;
    }
    path.len() <= MAX_CGROUP_PARENT
        && path.starts_with('/')
        && path[1..].split('/').all(|part| {
            !part.is_empty()
                && part != "."
                && part != ".."
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':'))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v1::{
        LinuxPodSandboxConfig, LinuxSandboxSecurityContext, PodSandboxMetadata, UserNamespace,
    };

    fn config(options: Option<NamespaceOption>) -> PodSandboxConfig {
        PodSandboxConfig {
            metadata: Some(PodSandboxMetadata {
                name: "web".into(),
                uid: "u1".into(),
                namespace: "default".into(),
                attempt: 1,
            }),
            hostname: "web".into(),
            log_directory: "/var/log/pods/default_web_u1".into(),
            linux: Some(LinuxPodSandboxConfig {
                cgroup_parent: "/kubepods/besteffort/podu1".into(),
                security_context: Some(LinuxSandboxSecurityContext {
                    namespace_options: options,
                    ..Default::default()
                }),
                sysctls: [("net.core.somaxconn".to_owned(), "1024".to_owned())].into(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn options(network: NamespaceMode, ipc: NamespaceMode, pid: NamespaceMode) -> NamespaceOption {
        NamespaceOption {
            network: network as i32,
            ipc: ipc as i32,
            pid: pid as i32,
            ..Default::default()
        }
    }

    #[test]
    fn processless_sandbox_validates_groups_policy() {
        let mut pod = config(None);
        let security = |pod: &mut PodSandboxConfig, value| {
            pod.linux
                .as_mut()
                .unwrap()
                .security_context
                .as_mut()
                .unwrap()
                .supplemental_groups_policy = value;
        };
        let (default_spec, default_record) = convert(&pod, "").unwrap();
        security(&mut pod, SupplementalGroupsPolicy::Strict as i32);
        let (strict_spec, strict_record) = convert(&pod, "").unwrap();
        assert_eq!(strict_spec, default_spec);
        assert_eq!(strict_record, default_record);

        security(&mut pod, 42);
        assert!(matches!(
            convert(&pod, ""),
            Err(ConvertError::GroupsPolicy(42))
        ));
    }

    #[test]
    fn an_ordinary_pod_owns_its_namespaces() {
        let o = options(
            NamespaceMode::Pod,
            NamespaceMode::Pod,
            NamespaceMode::Container,
        );
        let (spec, record) = convert(&config(Some(o)), "").expect("convert");
        assert!(spec.network && spec.ipc && spec.uts);
        assert_eq!(spec.hostname.as_deref(), Some("web"));
        assert_eq!(
            spec.sysctls.get("net/core/somaxconn").map(String::as_str),
            Some("1024")
        );
        assert_eq!(record.pid, Mode::Container);
        assert_eq!(record.cgroup_parent, "/kubepods/besteffort/podu1");
    }

    #[test]
    fn host_network_uses_the_host_uts_namespace() {
        let o = options(
            NamespaceMode::Node,
            NamespaceMode::Node,
            NamespaceMode::Node,
        );
        let mut config = config(Some(o));
        if let Some(linux) = config.linux.as_mut() {
            linux.sysctls.clear();
        }
        let (spec, record) = convert(&config, "").expect("convert");
        assert!(!spec.network && !spec.ipc && !spec.uts);
        assert_eq!(spec.hostname, None);
        assert_eq!(record.network, Mode::Node);
    }

    #[test]
    fn host_network_refuses_net_sysctls() {
        let o = options(
            NamespaceMode::Node,
            NamespaceMode::Pod,
            NamespaceMode::Container,
        );
        assert!(matches!(
            convert(&config(Some(o)), ""),
            Err(ConvertError::Spec(_))
        ));
    }

    #[test]
    fn missing_options_mean_an_ordinary_pod() {
        let (spec, record) = convert(&config(None), "").expect("convert");
        assert!(spec.network && spec.ipc);
        assert_eq!(record.pid, Mode::Container);
    }

    #[test]
    fn unsupported_requests_are_refused() {
        let shared = options(NamespaceMode::Pod, NamespaceMode::Pod, NamespaceMode::Pod);
        assert_eq!(
            convert(&config(Some(shared)), ""),
            Err(ConvertError::SharedPid("POD"))
        );
        let mut userns = options(
            NamespaceMode::Pod,
            NamespaceMode::Pod,
            NamespaceMode::Container,
        );
        userns.userns_options = Some(UserNamespace::default());
        assert_eq!(
            convert(&config(Some(userns)), ""),
            Err(ConvertError::UserNamespace)
        );
        let target = options(
            NamespaceMode::Target,
            NamespaceMode::Pod,
            NamespaceMode::Container,
        );
        assert!(matches!(
            convert(&config(Some(target)), ""),
            Err(ConvertError::Mode(..))
        ));
    }

    #[test]
    fn bad_fields_are_refused() {
        let mut no_name = config(None);
        if let Some(m) = no_name.metadata.as_mut() {
            m.name.clear();
        }
        assert_eq!(convert(&no_name, ""), Err(ConvertError::IncompleteMetadata));
        for parent in ["kubepods", "/kubepods/../x", "/a//b", "/a b"] {
            let mut bad = config(None);
            if let Some(linux) = bad.linux.as_mut() {
                linux.cgroup_parent = parent.into();
            }
            assert!(
                matches!(convert(&bad, ""), Err(ConvertError::CgroupParent(_))),
                "{parent}"
            );
        }
        let mut sysctl = config(None);
        if let Some(linux) = sysctl.linux.as_mut() {
            linux.sysctls = [("net/../kernel".to_owned(), "1".to_owned())].into();
        }
        assert!(matches!(convert(&sysctl, ""), Err(ConvertError::Sysctl(_))));
    }
    #[test]
    fn cgroup_parent_length_and_unknown_namespace_mode() {
        let mut pod = config(None);
        for (len, valid) in [(4096, true), (4097, false)] {
            pod.linux.as_mut().unwrap().cgroup_parent = format!("/{}", "a".repeat(len - 1));
            assert_eq!(convert(&pod, "").is_ok(), valid);
        }

        let mut unknown = options(
            NamespaceMode::Pod,
            NamespaceMode::Pod,
            NamespaceMode::Container,
        );
        unknown.network = i32::MAX;
        assert!(matches!(
            convert(&config(Some(unknown)), ""),
            Err(ConvertError::Mode("unknown", "network"))
        ));
    }
}
