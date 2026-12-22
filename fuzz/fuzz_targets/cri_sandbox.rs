//! RunPodSandbox's protobuf request and pure namespace/sysctl/record conversion.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nok_cri::sandbox::{convert::convert, record::Mode};
use nok_cri::v1::RunPodSandboxRequest;
use nok_runtime::sandbox::{NsKind, sysctl_namespace, sysctl_path};
use prost::Message;

fuzz_target!(|data: &[u8]| {
    let Ok(request) = RunPodSandboxRequest::decode(data) else {
        return;
    };
    let Some(config) = request.config.as_ref() else {
        return;
    };
    let Ok((spec, record)) = convert(config, &request.runtime_handler) else {
        return;
    };
    let metadata = config.metadata.as_ref().expect("metadata required");
    assert_eq!(record.name, metadata.name);
    assert_eq!(record.namespace, metadata.namespace);
    assert_eq!(record.uid, metadata.uid);
    assert_eq!(record.attempt, metadata.attempt);
    assert_eq!(spec.network, record.network == Mode::Pod);
    assert_eq!(spec.ipc, record.ipc == Mode::Pod);
    assert_eq!(spec.uts, spec.network);
    assert_eq!(spec.hostname, record.hostname);
    assert_ne!(record.pid, Mode::Pod);
    if !spec.network {
        assert!(record.port_mappings.is_empty());
        assert!(spec.hostname.is_none());
    }
    for mapping in &record.port_mappings {
        assert_ne!(mapping.host_port, 0);
        assert!(matches!(mapping.protocol.as_str(), "tcp" | "udp" | "sctp"));
    }
    for path in spec.sysctls.keys() {
        assert_eq!(sysctl_path(path).as_deref(), Some(path.as_str()));
        assert!(match sysctl_namespace(path) {
            Some(NsKind::Net) => spec.network,
            Some(NsKind::Ipc) => spec.ipc,
            _ => false,
        });
    }
    let parent = &record.cgroup_parent;
    if !parent.is_empty() {
        assert!(parent.starts_with('/') && parent.len() <= 4096);
        assert!(
            parent[1..]
                .split('/')
                .all(|p| !p.is_empty() && p != "." && p != "..")
        );
    }
});
