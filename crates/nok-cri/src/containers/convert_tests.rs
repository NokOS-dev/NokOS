use std::collections::BTreeMap;

use super::*;
use crate::sandbox::record::SandboxState;
use crate::v1::{
    Capability, HugepageLimit, Int64Value, LinuxContainerConfig, LinuxContainerResources,
    NamespaceOption, SecurityProfile,
};

fn sandbox(network: Mode, pid: Mode) -> Record {
    Record {
        id: "s1".into(),
        name: "web".into(),
        namespace: "default".into(),
        uid: "u1".into(),
        attempt: 0,
        state: SandboxState::Ready,
        created_at: 1,
        network,
        ipc: network,
        pid,
        hostname: Some("web".into()),
        log_directory: "/var/log/pods/default_web_u1".into(),
        cgroup_parent: "/kubepods/besteffort/podu1".into(),
        runtime_handler: String::new(),
        labels: BTreeMap::new(),
        annotations: BTreeMap::new(),
        port_mappings: Vec::new(),
        ips: Vec::new(),
    }
}

fn prepared() -> Prepared {
    Prepared {
        rootfs: PathBuf::from("/var/lib/nok/containers/c1/rootfs"),
        image_id: "sha256:abc".into(),
        image: RunConfig {
            user: Some("app".into()),
            env: vec!["PATH=/bin".into(), "MODE=image".into()],
            entrypoint: Some(vec!["/bin/app".into()]),
            cmd: Some(vec!["serve".into()]),
            working_dir: Some("/srv".into()),
            stop_signal: Some("SIGQUIT".into()),
            ..RunConfig::default()
        },
        passwd: b"root:x:0:0::/:/bin/sh\napp:x:1000:1000::/:/bin/sh\n".to_vec(),
        group: b"root:x:0:\nwww:x:33:app\n".to_vec(),
    }
}

fn security(f: impl FnOnce(&mut LinuxContainerSecurityContext)) -> ContainerConfig {
    let mut context = LinuxContainerSecurityContext::default();
    f(&mut context);
    ContainerConfig {
        linux: Some(LinuxContainerConfig {
            security_context: Some(context),
            ..LinuxContainerConfig::default()
        }),
        ..ContainerConfig::default()
    }
}

fn run(config: &ContainerConfig, sandbox: &Record) -> Result<Converted, ConvertError> {
    let files = Files::default();
    let context = Context {
        id: "c1",
        config,
        sandbox,
        sandbox_dir: Path::new("/run/nok/sandboxes/s1"),
        files: &files,
    };
    convert(context, &prepared())
}

#[test]
fn commands_follow_kubelet_rules() {
    let image = prepared().image;
    let s = |v: &[&str]| v.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();
    assert_eq!(command(&image, &[], &[]), s(&["/bin/app", "serve"]));
    assert_eq!(command(&image, &[], &s(&["-v"])), s(&["/bin/app", "-v"]));
    assert_eq!(command(&image, &s(&["/bin/sh"]), &[]), s(&["/bin/sh"]));
    assert_eq!(
        command(&image, &s(&["/bin/sh"]), &s(&["-c", "true"])),
        s(&["/bin/sh", "-c", "true"])
    );
    assert!(command(&RunConfig::default(), &[], &[]).is_empty());
}

#[test]
fn requested_groups_policy_reaches_the_oci_process_and_reported_user() {
    let sandbox = sandbox(Mode::Pod, Mode::Container);
    for (policy, expected) in [
        (SupplementalGroupsPolicy::Merge, vec![1000, 33, 1234]),
        (SupplementalGroupsPolicy::Strict, vec![1000, 1234]),
    ] {
        let config = security(|context| {
            context.run_as_user = Some(Int64Value { value: 1000 });
            context.supplemental_groups = vec![1234, 1000, 1234];
            context.supplemental_groups_policy = policy as i32;
        });
        let converted = run(&config, &sandbox).unwrap();
        assert_eq!((converted.user.uid, converted.user.gid), (1000, 1000));
        assert_eq!(converted.config.process.user.additional_gids, expected);
        assert_eq!(converted.user.groups, expected);
    }
    let unknown = security(|context| context.supplemental_groups_policy = 42);
    assert!(matches!(
        run(&unknown, &sandbox),
        Err(ConvertError::User(UserError::GroupsPolicy(42)))
    ));
}

#[test]
fn a_plain_container_joins_the_sandbox() {
    let mut config = ContainerConfig {
        envs: vec![KeyValue {
            key: "MODE".into(),
            value: b"pod".to_vec(),
        }],
        ..ContainerConfig::default()
    };
    config.linux = Some(LinuxContainerConfig {
        resources: Some(LinuxContainerResources {
            cpu_shares: 512,
            cpu_quota: 50_000,
            cpu_period: 100_000,
            memory_limit_in_bytes: 64 << 20,
            hugepage_limits: vec![HugepageLimit {
                page_size: "2MB".into(),
                limit: 0,
            }],
            ..LinuxContainerResources::default()
        }),
        security_context: None,
    });
    let converted = run(&config, &sandbox(Mode::Pod, Mode::Container)).unwrap();
    let c = &converted.config;
    assert_eq!(c.process.args, ["/bin/app", "serve"]);
    assert_eq!(c.process.env, ["PATH=/bin", "MODE=pod"]);
    assert_eq!(c.process.cwd, "/srv");
    assert_eq!((c.process.user.uid, c.process.user.gid), (1000, 1000));
    assert_eq!(c.process.user.additional_gids, [1000, 33]);
    assert_eq!(c.process.user.additional_gids, converted.user.groups);
    assert_eq!(c.hostname, None);
    assert_eq!(
        c.linux.cgroups_path.as_deref(),
        Some("/kubepods/besteffort/podu1/c1")
    );
    let joined: Vec<(NamespaceType, Option<&str>)> = c
        .linux
        .namespaces
        .iter()
        .map(|ns| (ns.typ, ns.path.as_deref()))
        .collect();
    assert_eq!(
        joined,
        [
            (NamespaceType::Mount, None),
            (NamespaceType::Cgroup, None),
            (NamespaceType::Pid, None),
            (NamespaceType::Network, Some("/run/nok/sandboxes/s1/ns/net")),
            (NamespaceType::Uts, Some("/run/nok/sandboxes/s1/ns/uts")),
            (NamespaceType::Ipc, Some("/run/nok/sandboxes/s1/ns/ipc")),
        ]
    );
    // Unconfined unless asked: kubelet's default without seccompDefault.
    assert!(c.linux.seccomp.is_none());
    assert!(!c.process.no_new_privileges);
    let r = c.linux.resources.as_ref().unwrap();
    assert_eq!(r.cpu.as_ref().unwrap().shares, Some(512));
    assert_eq!(r.memory.as_ref().unwrap().limit, Some(64 << 20));
    assert_eq!(converted.stop_signal, 3);
}

#[test]
fn host_namespaces_are_not_created() {
    let converted = run(
        &ContainerConfig::default(),
        &sandbox(Mode::Node, Mode::Node),
    )
    .unwrap();
    let types: Vec<NamespaceType> = converted
        .config
        .linux
        .namespaces
        .iter()
        .map(|ns| ns.typ)
        .collect();
    assert_eq!(types, [NamespaceType::Mount, NamespaceType::Cgroup]);
    let target = security(|s| {
        s.namespace_options = Some(NamespaceOption {
            pid: NamespaceMode::Target as i32,
            ..NamespaceOption::default()
        });
    });
    assert!(matches!(
        run(&target, &sandbox(Mode::Pod, Mode::Container)),
        Err(ConvertError::Unsupported(_))
    ));
}

#[test]
fn security_settings() {
    let config = security(|s| {
        s.run_as_user = Some(Int64Value { value: 2000 });
        s.run_as_group = Some(Int64Value { value: 3000 });
        s.readonly_rootfs = true;
        s.no_new_privs = true;
        s.capabilities = Some(Capability {
            add_capabilities: vec!["NET_ADMIN".into()],
            drop_capabilities: vec!["chown".into()],
            ..Capability::default()
        });
        s.seccomp = Some(SecurityProfile {
            profile_type: ProfileType::RuntimeDefault as i32,
            localhost_ref: String::new(),
        });
        s.masked_paths = vec!["/proc/kcore".into()];
        s.readonly_paths = vec!["/proc/sys".into()];
    });
    let c = run(&config, &sandbox(Mode::Pod, Mode::Container))
        .unwrap()
        .config;
    assert_eq!((c.process.user.uid, c.process.user.gid), (2000, 3000));
    assert!(c.root.readonly && c.process.no_new_privileges);
    let caps = c.process.capabilities.as_ref().unwrap();
    assert!(caps.bounding.contains(&"CAP_NET_ADMIN".to_owned()));
    assert!(!caps.bounding.contains(&"CAP_CHOWN".to_owned()));
    assert!(c.linux.seccomp.is_some());
    assert_eq!(c.linux.masked_paths, ["/proc/kcore"]);
    assert_eq!(c.linux.readonly_paths, ["/proc/sys"]);

    let privileged = security(|s| {
        s.privileged = true;
        s.masked_paths = vec!["/proc/kcore".into()];
        s.seccomp = Some(SecurityProfile::default());
    });
    let c = run(&privileged, &sandbox(Mode::Pod, Mode::Container))
        .unwrap()
        .config;
    let caps = c.process.capabilities.as_ref().unwrap();
    assert_eq!(caps.bounding.len(), nok_runtime::capability::NAMES.len());
    assert!(c.linux.seccomp.is_none() && c.linux.masked_paths.is_empty());
    assert_eq!(c.mounts[0].destination, "/dev");
}

#[test]
fn unsupported_settings_are_refused() {
    let cases: [fn(&mut LinuxContainerSecurityContext); 4] = [
        |s| {
            s.seccomp = Some(SecurityProfile {
                profile_type: ProfileType::Localhost as i32,
                localhost_ref: "profiles/x.json".into(),
            })
        },
        |s| {
            s.apparmor = Some(SecurityProfile {
                profile_type: ProfileType::Localhost as i32,
                localhost_ref: "/path/instead/of/name".into(),
            })
        },
        |s| {
            s.capabilities = Some(Capability {
                add_capabilities: vec!["CAP_FLY".into()],
                ..Capability::default()
            })
        },
        |s| s.run_as_username = "nobody-here".into(),
    ];
    for case in cases {
        let config = security(case);
        assert!(run(&config, &sandbox(Mode::Pod, Mode::Container)).is_err());
    }
}

#[test]
fn capabilities_all_and_none() {
    let all = capabilities(false, &["ALL".into()], &[]).unwrap();
    assert_eq!(all.bounding.len(), nok_runtime::capability::NAMES.len());
    let one = capabilities(false, &["NET_BIND_SERVICE".into()], &["ALL".into()]).unwrap();
    assert_eq!(one.bounding, ["CAP_NET_BIND_SERVICE"]);
    let none = capabilities(true, &[], &["all".into()]).unwrap();
    assert!(none.bounding.is_empty());
}

#[test]
fn signals_by_name_and_number() {
    assert_eq!(signal("SIGTERM").unwrap(), 15);
    assert_eq!(signal("quit").unwrap(), 3);
    assert_eq!(signal("9").unwrap(), 9);
    assert_eq!(signal("SIGRTMIN+3").unwrap(), 37);
    for bad in ["", "SIGNOPE", "0", "65", "RTMIN+40"] {
        assert!(signal(bad).is_err(), "{bad}");
    }
}

#[test]
fn update_resource_conversion_preserves_unlimited_and_omitted_values() {
    let request = |linux| UpdateContainerResourcesRequest {
        linux: Some(linux),
        ..Default::default()
    };
    assert_eq!(
        update_resources(&request(LinuxContainerResources::default())).unwrap(),
        Resources::default()
    );
    let r = update_resources(&request(LinuxContainerResources {
        cpu_quota: -1,
        memory_limit_in_bytes: -1,
        memory_swap_limit_in_bytes: -1,
        ..Default::default()
    }))
    .unwrap();
    assert_eq!(
        r.cpu.unwrap(),
        Cpu {
            quota: Some(-1),
            ..Default::default()
        }
    );
    assert_eq!(
        r.memory.unwrap(),
        Memory {
            limit: Some(-1),
            swap: Some(-1),
            ..Default::default()
        }
    );
    for linux in [
        LinuxContainerResources {
            cpu_period: -1,
            ..Default::default()
        },
        LinuxContainerResources {
            cpu_shares: -1,
            ..Default::default()
        },
        LinuxContainerResources {
            cpu_quota: -2,
            ..Default::default()
        },
        LinuxContainerResources {
            memory_limit_in_bytes: -2,
            ..Default::default()
        },
        LinuxContainerResources {
            memory_swap_limit_in_bytes: -2,
            ..Default::default()
        },
    ] {
        assert!(matches!(
            update_resources(&request(linux)),
            Err(ConvertError::Invalid(_))
        ));
    }
    for linux in [
        LinuxContainerResources {
            oom_score_adj: 1,
            ..Default::default()
        },
        LinuxContainerResources {
            hugepage_limits: vec![HugepageLimit {
                page_size: "2MB".into(),
                limit: 1,
            }],
            ..Default::default()
        },
    ] {
        assert!(matches!(
            update_resources(&request(linux)),
            Err(ConvertError::Unsupported(_))
        ));
    }
    assert!(
        update_resources(&UpdateContainerResourcesRequest {
            windows: Some(Default::default()),
            ..Default::default()
        })
        .is_err()
    );
    assert!(
        update_resources(&UpdateContainerResourcesRequest {
            annotations: [("unknown".into(), "option".into())].into(),
            ..Default::default()
        })
        .is_err()
    );
}

#[test]
fn log_path_stays_strictly_below_its_directory() {
    let directory = "/var/log/pods/default_web_u1";
    assert_eq!(
        log_path(directory, "app/0.log").unwrap(),
        Some(Path::new(directory).join("app/0.log"))
    );
    assert_eq!(log_path(directory, "").unwrap(), None);
    for path in [".", "./", "../outside", "/absolute"] {
        assert!(log_path(directory, path).is_err(), "{path}");
    }
    assert!(log_path("relative", "app/0.log").is_err());
}

#[test]
fn mount_and_security_paths_cannot_alias_the_root() {
    for path in ["/", "//", "/./"] {
        let config = ContainerConfig {
            mounts: vec![crate::v1::Mount {
                container_path: path.into(),
                host_path: "/data".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(run(&config, &sandbox(Mode::Pod, Mode::Container)).is_err());
        let config = security(|s| s.masked_paths = vec![path.into()]);
        assert!(run(&config, &sandbox(Mode::Pod, Mode::Container)).is_err());
    }
}

#[test]
fn resource_update_keeps_partial_fields_and_maximum_signed_values() {
    let request = UpdateContainerResourcesRequest {
        linux: Some(LinuxContainerResources {
            cpu_shares: i64::MAX,
            memory_swap_limit_in_bytes: i64::MAX,
            cpuset_mems: "0".into(),
            unified: [("memory.high".into(), "max".into())].into(),
            hugepage_limits: vec![HugepageLimit {
                page_size: "2MB".into(),
                limit: 0,
            }],
            ..Default::default()
        }),
        ..Default::default()
    };
    let resources = update_resources(&request).unwrap();
    assert_eq!(
        resources.cpu,
        Some(Cpu {
            shares: Some(i64::MAX as u64),
            mems: Some("0".into()),
            ..Default::default()
        })
    );
    assert_eq!(
        resources.memory,
        Some(Memory {
            swap: Some(i64::MAX),
            ..Default::default()
        })
    );
    assert_eq!(
        resources.unified.get("memory.high").map(String::as_str),
        Some("max")
    );
}
