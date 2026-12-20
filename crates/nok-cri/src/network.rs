//! The Pod network as the CRI sees it: a CNI network in nokd (ADR-008,
//! WBS 3.6), none where nothing provides one.

use std::net::IpAddr;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::v1::{self, Protocol};

/// One Pod: its network namespace and the names CNI plugins are given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PodAttachment {
    pub sandbox_id: String,
    /// The pinned network namespace of the sandbox.
    pub netns: PathBuf,
    pub namespace: String,
    pub name: String,
    pub uid: String,
    pub port_mappings: Vec<PortMapping>,
}

/// A host port of a Pod, as the `portMappings` capability of CNI wants it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PortMapping {
    pub host_port: u16,
    pub container_port: u16,
    /// `tcp`, `udp` or `sctp`.
    pub protocol: String,
    #[serde(rename = "hostIP", default, skip_serializing_if = "String::is_empty")]
    pub host_ip: String,
}

impl PortMapping {
    /// The mappings that ask for a host port; the others need nothing from
    /// the network, as in containerd. Ports out of range are left out.
    pub fn from_cri(mappings: &[v1::PortMapping]) -> Vec<Self> {
        mappings
            .iter()
            .filter_map(|m| {
                let host_port = u16::try_from(m.host_port).ok().filter(|p| *p != 0)?;
                let container_port = u16::try_from(m.container_port).ok()?;
                let protocol = match Protocol::try_from(m.protocol).ok()? {
                    Protocol::Tcp => "tcp",
                    Protocol::Udp => "udp",
                    Protocol::Sctp => "sctp",
                };
                Some(Self {
                    host_port,
                    container_port,
                    protocol: protocol.to_owned(),
                    host_ip: m.host_ip.clone(),
                })
            })
            .collect()
    }
}

/// Sets up and tears down Pod networks.
#[tonic::async_trait]
pub trait PodNetwork: Send + Sync + 'static {
    /// Whether Pods can get a network now (CRI `NetworkReady`); the error
    /// says why not.
    async fn ready(&self) -> Result<(), String>;
    /// Gives the Pod its network; returns its addresses.
    async fn set_up(&self, pod: &PodAttachment) -> Result<Vec<IpAddr>, String>;
    /// Takes the network away. Doing it twice, or for a Pod that never got
    /// one, is fine.
    async fn tear_down(&self, pod: &PodAttachment) -> Result<(), String>;
}

/// No Pod network: the network is never ready, and sandboxes get only
/// their loopback (tests, crictl checks without CNI).
#[derive(Debug, Default)]
pub struct NoNetwork;

#[tonic::async_trait]
impl PodNetwork for NoNetwork {
    async fn ready(&self) -> Result<(), String> {
        Err("no CNI network is set up".to_owned())
    }

    async fn set_up(&self, _pod: &PodAttachment) -> Result<Vec<IpAddr>, String> {
        Ok(Vec::new())
    }

    async fn tear_down(&self, _pod: &PodAttachment) -> Result<(), String> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mapping(protocol: Protocol, container_port: i32, host_port: i32) -> v1::PortMapping {
        v1::PortMapping {
            protocol: protocol as i32,
            container_port,
            host_port,
            host_ip: String::new(),
        }
    }

    #[test]
    fn only_host_ports_become_port_mappings() {
        let mappings = PortMapping::from_cri(&[
            mapping(Protocol::Tcp, 80, 8080),
            mapping(Protocol::Udp, 53, 0),
            mapping(Protocol::Sctp, 9, 70000),
            mapping(Protocol::Udp, 5353, 5353),
        ]);
        assert_eq!(mappings.len(), 2);
        assert_eq!(
            serde_json::to_value(&mappings).expect("json"),
            serde_json::json!([
                {"hostPort": 8080, "containerPort": 80, "protocol": "tcp"},
                {"hostPort": 5353, "containerPort": 5353, "protocol": "udp"},
            ])
        );
    }
}
