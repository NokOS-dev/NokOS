//! CreateContainer's pure conversion, including DNS and log paths. The
//! sandbox and prepared image are fixtures, as the RPC looks them up first.
//! Other input variants exercise image passwd/group bytes through conversion.

#![no_main]

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

use libfuzzer_sys::fuzz_target;
use nok_cri::containers::convert::{Context, Prepared, convert, log_path};
use nok_cri::containers::mounts::{Files, resolv_conf};
use nok_cri::sandbox::{convert as sandbox, record::Mode};
use nok_cri::v1::{self, CreateContainerRequest, NamespaceMode};
use nok_image::config::RunConfig;
use nok_runtime::config::NamespaceType;
use prost::Message;

fuzz_target!(|data: &[u8]| {
    let (pick, bytes) = nok_fuzz::choice(data);
    let mut prepared = Prepared {
        rootfs: "/run/nok/container/rootfs".into(),
        image: RunConfig {
            user: Some("app".into()),
            entrypoint: Some(vec!["/bin/app".into()]),
            cmd: Some(vec!["serve".into()]),
            env: vec!["PATH=/bin".into()],
            ..Default::default()
        },
        passwd: b"app:x:1000:1000::/:/bin/sh\n".to_vec(),
        group: b"app:x:1000:\nwww:x:33:app\n".to_vec(),
        ..Default::default()
    };
    let request = match pick % 3 {
        1 => {
            prepared.passwd = bytes.to_vec();
            CreateContainerRequest {
                config: Some(v1::ContainerConfig::default()),
                ..Default::default()
            }
        }
        2 => {
            prepared.group = bytes.to_vec();
            CreateContainerRequest {
                config: Some(v1::ContainerConfig::default()),
                ..Default::default()
            }
        }
        _ => {
            let Ok(request) = CreateContainerRequest::decode(bytes) else {
                return;
            };
            request
        }
    };
    let Some(config) = request.config.as_ref() else {
        return;
    };

    let dns = request
        .sandbox_config
        .as_ref()
        .and_then(|p| p.dns_config.as_ref());
    let Ok(resolv) = resolv_conf(dns) else {
        return;
    };
    let resolv_conf = resolv.map(|_| PathBuf::from("/run/nok/container/resolv.conf"));
    // Exercise both ordinary and host-namespace sandboxes.
    for host in [false, true] {
        let pod = v1::PodSandboxConfig {
            metadata: Some(v1::PodSandboxMetadata {
                name: "web".into(),
                namespace: "default".into(),
                uid: "u1".into(),
                ..Default::default()
            }),
            hostname: "web".into(),
            log_directory: "/var/log/pods/default_web_u1".into(),
            linux: Some(v1::LinuxPodSandboxConfig {
                cgroup_parent: "/kubepods/burstable/podu1".into(),
                security_context: Some(v1::LinuxSandboxSecurityContext {
                    namespace_options: Some(v1::NamespaceOption {
                        network: (if host {
                            NamespaceMode::Node
                        } else {
                            NamespaceMode::Pod
                        }) as i32,
                        ipc: (if host {
                            NamespaceMode::Node
                        } else {
                            NamespaceMode::Pod
                        }) as i32,
                        pid: (if host {
                            NamespaceMode::Node
                        } else {
                            NamespaceMode::Container
                        }) as i32,
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let (_, record) = sandbox::convert(&pod, "").expect("valid sandbox fixture");
        let files = Files {
            resolv_conf: resolv_conf.clone(),
            hostname: record
                .hostname
                .as_ref()
                .map(|_| "/run/nok/container/hostname".into()),
        };
        if let Ok(Some(path)) = log_path(&record.log_directory, &config.log_path) {
            let directory = Path::new(&record.log_directory);
            assert!(path.starts_with(directory) && path != directory);
            assert!(!path.components().any(|c| c == Component::ParentDir));
        }
        let context = Context {
            id: "c1",
            config,
            sandbox: &record,
            sandbox_dir: Path::new("/run/nok/sandboxes/s1"),
            files: &files,
        };
        let Ok(converted) = convert(context, &prepared) else {
            continue;
        };
        let c = converted.config;
        assert!((1..=64).contains(&converted.stop_signal));
        assert_eq!(c.process.user.uid, converted.user.uid);
        assert_eq!(c.process.user.gid, converted.user.gid);
        let groups: BTreeSet<_> = converted.user.groups.iter().collect();
        assert_eq!(groups.len(), converted.user.groups.len());
        assert!(groups.contains(&converted.user.gid));
        assert_eq!(c.process.user.additional_gids, converted.user.groups);
        assert_eq!(
            c.linux.cgroups_path.as_deref(),
            Some("/kubepods/burstable/podu1/c1")
        );
        assert!(c.creates(NamespaceType::Mount) && c.creates(NamespaceType::Cgroup));
        assert_eq!(c.creates(NamespaceType::Pid), record.pid == Mode::Container);
        for (typ, name) in [
            (NamespaceType::Network, "net"),
            (NamespaceType::Ipc, "ipc"),
            (NamespaceType::Uts, "uts"),
        ] {
            let ns = c.linux.namespaces.iter().find(|n| n.typ == typ);
            if host {
                assert!(ns.is_none());
            } else {
                let path = format!("/run/nok/sandboxes/s1/ns/{name}");
                assert_eq!(ns.and_then(|n| n.path.as_deref()), Some(path.as_str()));
            }
        }
        for m in &c.mounts {
            let destination = Path::new(&m.destination);
            assert!(destination.is_absolute() && destination != Path::new("/"));
            assert!(!destination.components().any(|c| c == Component::ParentDir));
        }
        assert!(c.process.env.iter().any(|e| e.starts_with("PATH=")));
        let caps = c
            .process
            .capabilities
            .as_ref()
            .expect("CRI gives capabilities");
        assert_eq!(caps.bounding, caps.effective);
        assert_eq!(caps.bounding, caps.permitted);
        assert!(c.linux.seccomp.is_none() || c.process.no_new_privileges);
    }
});
