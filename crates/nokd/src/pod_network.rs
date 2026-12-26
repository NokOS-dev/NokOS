//! The CNI executor (WBS 3.6) as the Pod network of the CRI (ADR-008).

use nok_cri::network::PodAttachment;
use nok_net::cni::invoke::Attachment;
use serde_json::Map;

/// The interface name inside Pods, as other runtimes use.
const IFNAME: &str = "eth0";

/// What CNI plugins get for `pod`: the sandbox ID as the container ID, the
/// Kubernetes names in `CNI_ARGS` (flannel and others read them), and the
/// host ports for the `portMappings` capability.
pub fn attachment(pod: &PodAttachment, netns_exists: bool) -> Attachment {
    let mut capability_args = Map::new();
    if !pod.port_mappings.is_empty()
        && let Ok(ports) = serde_json::to_value(&pod.port_mappings)
    {
        capability_args.insert("portMappings".to_owned(), ports);
    }
    let args = [
        ("K8S_POD_NAMESPACE", &pod.namespace),
        ("K8S_POD_NAME", &pod.name),
        ("K8S_POD_INFRA_CONTAINER_ID", &pod.sandbox_id),
        ("K8S_POD_UID", &pod.uid),
    ];
    Attachment {
        container_id: pod.sandbox_id.clone(),
        // The spec lets DEL go without a namespace once it is gone.
        netns: match netns_exists {
            true => pod.netns.to_string_lossy().into_owned(),
            false => String::new(),
        },
        ifname: IFNAME.to_owned(),
        args: args
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v.clone()))
            .collect(),
        capability_args,
    }
}

#[cfg(target_os = "linux")]
pub mod metrics;

#[cfg(target_os = "linux")]
pub use linux::CniNetwork;

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use nok_cri::network::PortMapping;
    use serde_json::json;

    use super::*;

    fn pod(port_mappings: Vec<PortMapping>) -> PodAttachment {
        PodAttachment {
            sandbox_id: "abc123".into(),
            netns: PathBuf::from("/run/nok/sandboxes/abc123/ns/net"),
            namespace: "default".into(),
            name: "web".into(),
            uid: "u1".into(),
            port_mappings,
        }
    }

    #[test]
    fn plugins_get_the_pod_names_and_namespace() {
        let a = attachment(&pod(Vec::new()), true);
        assert_eq!(a.container_id, "abc123");
        assert_eq!(a.netns, "/run/nok/sandboxes/abc123/ns/net");
        assert_eq!(a.ifname, "eth0");
        let args: Vec<(&str, &str)> = a
            .args
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        assert_eq!(
            args,
            [
                ("K8S_POD_NAMESPACE", "default"),
                ("K8S_POD_NAME", "web"),
                ("K8S_POD_INFRA_CONTAINER_ID", "abc123"),
                ("K8S_POD_UID", "u1"),
            ]
        );
        assert!(a.capability_args.is_empty());
        assert_eq!(attachment(&pod(Vec::new()), false).netns, "");
    }

    #[test]
    fn host_ports_become_the_port_mappings_capability() {
        let ports = vec![PortMapping {
            host_port: 8080,
            container_port: 80,
            protocol: "tcp".into(),
            host_ip: String::new(),
        }];
        let a = attachment(&pod(ports), true);
        assert_eq!(
            a.capability_args.get("portMappings"),
            Some(&json!([{"hostPort": 8080, "containerPort": 80, "protocol": "tcp"}]))
        );
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::net::IpAddr;

    use nok_cri::network::{PodAttachment, PodNetwork};
    use nok_net::cni::Cni;

    use super::attachment;

    /// Pod networks from the CNI configuration in `/etc/cni/net.d`.
    #[derive(Debug, Default)]
    pub struct CniNetwork {
        cni: Cni,
    }

    #[tonic::async_trait]
    impl PodNetwork for CniNetwork {
        async fn ready(&self) -> Result<(), String> {
            self.cni.status().await.map_err(|e| e.to_string())
        }

        async fn set_up(&self, pod: &PodAttachment) -> Result<Vec<IpAddr>, String> {
            let result = self
                .cni
                .add(&attachment(pod, true))
                .await
                .map_err(|e| e.to_string())?;
            Ok(result.pod_ips())
        }

        async fn tear_down(&self, pod: &PodAttachment) -> Result<(), String> {
            let attachment = attachment(pod, pod.netns.exists());
            self.cni.del(&attachment).await.map_err(|e| e.to_string())
        }
    }
}
