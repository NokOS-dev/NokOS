//! Writes the starting corpus of every fuzz target to `<dir>/<target>/`:
//! test fixtures and small valid inputs, so fuzzing starts deep in the
//! parsers. `cargo xtask fuzz` runs it before fuzzing.

use std::io::Write;
use std::path::Path;
use std::{env, fs, io};

use flate2::write::GzEncoder;
use nok_common::init_proto::{
    Ended, ErrorCode, ExitRecord, ProcessId, Reply, Request, VERSION, encode_reply, encode_request,
};
use nok_cri::v1::{self, NamespaceMode};
use prost::Message;
use ruzstd::encoding::CompressionLevel;

const SHA256: &str = "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

fn reference() -> Vec<Vec<u8>> {
    let mut seeds: Vec<String> = [
        "nginx",
        "nginx:1.27",
        "library/nginx",
        "bitnami/redis:7",
        "index.docker.io/nginx",
        "ghcr.io/org/app:v1",
        "localhost:5000/a/b:t",
        "registry.k8s.io/pause:3.10",
        "my-org/my_app__x.y",
        SHA256,
    ]
    .map(String::from)
    .to_vec();
    seeds.push(format!("nginx@{SHA256}"));
    seeds.push(format!("ghcr.io/a/b:v1@{SHA256}"));
    seeds.into_iter().map(String::into_bytes).collect()
}

/// The manifest fixtures of nok-image's tests.
const MANIFESTS: &[&[u8]] = &[
    include_bytes!("../../crates/nok-image/tests/fixtures/oci-manifest.json"),
    include_bytes!("../../crates/nok-image/tests/fixtures/oci-index.json"),
    include_bytes!("../../crates/nok-image/tests/fixtures/docker-manifest.json"),
    include_bytes!("../../crates/nok-image/tests/fixtures/docker-list.json"),
    include_bytes!("../../crates/nok-image/tests/fixtures/schema1.json"),
];

/// Every fixture with every claimed media type (the first byte, see
/// `fuzz_targets/manifest.rs`).
fn manifest() -> Vec<Vec<u8>> {
    let mut seeds = Vec::new();
    for fixture in MANIFESTS {
        for pick in 0..5u8 {
            seeds.push([&[pick], *fixture].concat());
        }
    }
    seeds
}

fn config() -> Vec<Vec<u8>> {
    let docker = include_bytes!("../../crates/nok-image/tests/fixtures/docker-config.json");
    let oci = format!(
        r#"{{"architecture":"amd64","os":"linux","config":{{"User":"1000:1000","Env":["PATH=/bin"],"Entrypoint":["/bin/sh"],"Cmd":null,"WorkingDir":"/","StopSignal":"SIGTERM","Labels":{{"a":"b"}}}},"rootfs":{{"type":"layers","diff_ids":["{SHA256}"]}}}}"#
    );
    vec![docker.to_vec(), oci.into_bytes()]
}

/// First byte: 0 challenge, 1 token response, 2 `Retry-After`.
fn registry_auth() -> Vec<Vec<u8>> {
    let seeds: [(u8, &str); 8] = [
        (
            0,
            r#"Bearer realm="https://auth.docker.io/token",service="registry.docker.io",scope="repository:library/nginx:pull""#,
        ),
        (
            0,
            r#"bearer  Realm = "https://r/t" , SCOPE=repository:a:pull,error="insufficient_scope""#,
        ),
        (0, r#"Bearer realm="https://r/t?a=\"b\"""#),
        (0, r#"Basic realm="registry""#),
        (
            1,
            r#"{"token": "abc", "expires_in": 300, "issued_at": "x"}"#,
        ),
        (1, r#"{"token": "", "access_token": "g", "expires_in": 5}"#),
        (2, "30"),
        (2, " 120 "),
    ];
    seeds
        .iter()
        .map(|(pick, text)| [&[*pick], text.as_bytes()].concat())
        .collect()
}

/// One ustar header block and the data padded to blocks.
fn tar_entry(name: &[u8], flag: u8, link: &[u8], data: &[u8]) -> Vec<u8> {
    let mut block = [0u8; 512];
    block[..name.len()].copy_from_slice(name);
    let mode: &[u8] = if flag == b'5' {
        b"0000755\0"
    } else {
        b"0000644\0"
    };
    block[100..108].copy_from_slice(mode);
    block[108..116].copy_from_slice(b"0000000\0");
    block[116..124].copy_from_slice(b"0000000\0");
    block[124..136].copy_from_slice(format!("{:011o}\0", data.len()).as_bytes());
    block[136..148].copy_from_slice(b"14707606400\0");
    block[148..156].copy_from_slice(b"        ");
    block[156] = flag;
    block[157..157 + link.len()].copy_from_slice(link);
    block[257..263].copy_from_slice(b"ustar\0");
    block[263..265].copy_from_slice(b"00");
    let sum: u32 = block.iter().map(|&b| u32::from(b)).sum();
    block[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    let mut out = block.to_vec();
    out.extend_from_slice(data);
    out.resize(out.len().div_ceil(512) * 512, 0);
    out
}

/// A pax extended header carrying `records`.
fn pax(records: &[(&str, &[u8])]) -> Vec<u8> {
    let mut data = Vec::new();
    for (key, value) in records {
        // The length counts itself; fine for records under 100 bytes.
        let len = key.len() + value.len() + 3;
        let len = len + len.to_string().len();
        data.extend_from_slice(format!("{len} {key}=").as_bytes());
        data.extend_from_slice(value);
        data.push(b'\n');
    }
    tar_entry(b"PaxHeaders/x", b'x', b"", &data)
}

/// Small layers with every kind of entry the unpacker handles.
fn tars() -> Vec<Vec<u8>> {
    let end = [0u8; 1024];
    let every_kind = [
        tar_entry(b"a/", b'5', b"", b""),
        tar_entry(b"a/f", b'0', b"", b"hello\n"),
        tar_entry(b"a/l", b'2', b"f", b""),
        tar_entry(b"a/h", b'1', b"a/f", b""),
        tar_entry(b"p", b'6', b"", b""),
        tar_entry(b"dev/null", b'3', b"", b""),
        tar_entry(b"a/.wh.gone", b'0', b"", b""),
        tar_entry(b"b/.wh..wh..opq", b'0', b"", b""),
        end.to_vec(),
    ]
    .concat();
    let extended = [
        pax(&[("path", b"long/name/x"), ("SCHILY.xattr.user.k", b"v")]),
        tar_entry(b"short", b'0', b"", b"x"),
        tar_entry(b"././@LongLink", b'L', b"", b"gnu/long/name\0"),
        tar_entry(b"short2", b'0', b"", b""),
        end.to_vec(),
    ]
    .concat();
    let hostile = [
        tar_entry(b"../up", b'0', b"", b""),
        tar_entry(b"/abs", b'0', b"", b""),
        tar_entry(b"s", b'2', b"/etc", b""),
        tar_entry(b"s/x", b'0', b"", b"through the link"),
        end.to_vec(),
    ]
    .concat();
    vec![every_kind, extended, hostile]
}

/// The layers plain, gzip and zstd (the first byte, see
/// `fuzz_targets/unpack.rs`).
fn unpack() -> io::Result<Vec<Vec<u8>>> {
    let mut seeds = Vec::new();
    for tar in tars() {
        let mut gzip = GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gzip.write_all(&tar)?;
        let gzip = gzip.finish()?;
        let zstd = ruzstd::encoding::compress_to_vec(&tar[..], CompressionLevel::Fastest);
        seeds.push([&[0], &tar[..]].concat());
        seeds.push([&[1], &gzip[..]].concat());
        seeds.push([&[2], &zstd[..]].concat());
    }
    Ok(seeds)
}

/// One message of every kind, both ways.
fn init_proto() -> Vec<Vec<u8>> {
    let process = |pid| ProcessId {
        pid,
        start_time: u64::from(pid) << 33,
    };
    let record = |pid, ended| ExitRecord {
        process: process(pid),
        ended,
        reaped_ns: 1 << 40,
    };
    let requests = [
        Request::Hello { version: VERSION },
        Request::Put {
            key: b"pod/a".to_vec(),
        },
        Request::Remove {
            key: b"pod/a".to_vec(),
        },
        Request::List,
        Request::Exits,
        Request::AckExits((1..4).map(process).collect()),
    ];
    let replies = [
        Reply::HelloOk {
            version: VERSION,
            keys: 4096,
            exits: 7,
            dropped: 3,
        },
        Reply::Ok,
        Reply::Err(ErrorCode::Full),
        Reply::Err(ErrorCode::Other(999)),
        Reply::Entry { key: b"k".to_vec() },
        Reply::ExitBatch(vec![record(1, Ended::Code(7)), record(2, Ended::Signal(9))]),
        Reply::End,
    ];
    let mut seeds: Vec<_> = requests
        .iter()
        .enumerate()
        .map(|(i, r)| encode_request(i as u32, r))
        .collect();
    seeds.extend(
        replies
            .iter()
            .enumerate()
            .map(|(i, r)| encode_reply(u32::MAX - i as u32, r)),
    );
    seeds
}

/// Shapes of real cgroup v2 files.
fn cgroup_stats() -> Vec<Vec<u8>> {
    [
        "123456789\n",
        "max\n",
        "anon 1048576\nfile 2097152\nkernel 65536\nsock 0\nshmem 0\n",
        "low 0\nhigh 0\nmax 3\noom 1\noom_kill 1\noom_group_kill 0\n",
        "usage_usec 1000\nuser_usec 600\nsystem_usec 400\nnr_periods 0\nnr_throttled 0\nthrottled_usec 0\n",
        "some avg10=0.00 avg60=1.50 avg300=100.00 total=12345\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
        "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
    ]
    .map(|s| s.as_bytes().to_vec())
    .to_vec()
}

/// `config.yaml` as in the tests and the guide.
fn machine_config() -> Vec<Vec<u8>> {
    [
        "version: 1\n",
        "version: 1\nhostname: node-1\nnetwork:\n  interface: eth0\n  ipv4: dhcp\ntime:\n  servers: [time.example.com]\n",
        "version: 1\nhostname: node-1.example\nnetwork:\n  interface: eth0\n  ipv4:\n    address: 10.0.2.88/24\n    gateway: 10.0.2.2\n    dns: [10.0.2.3]\ntime:\n  servers: [10.0.2.2:12345, time.example.com]\n",
        "version: 1\nnetwork:\n  ipv4: { address: 10.0.0.5/24, gateway: 10.0.0.1, dns: [10.0.0.2] }\n",
        "a: &x [1, 2]\nb: *x\nversion: 1\n",
        // Joining a cluster (ADR-021).
        "version: 1\nhostname: worker-1\ncluster:\n  server: https://10.0.2.2:6443\n  ca: |\n    -----BEGIN CERTIFICATE-----\n    MIIBszCCAVmgAwIBAgIUQ0E=\n    -----END CERTIFICATE-----\n  bootstrap_token: abcdef.0123456789abcdef\n  dns: [10.96.0.10]\n  labels: {nokos.dev/pool: a}\n  taints:\n    - {key: dedicated, value: gpu, effect: NoSchedule}\n",
    ]
    .map(|s| s.as_bytes().to_vec())
    .to_vec()
}

/// Log lines as nokd and containerd write them, and container output.
fn cri_log() -> Vec<Vec<u8>> {
    [
        "2026-12-16T01:02:03.123456789Z stdout F hello world\n",
        "2026-12-16T01:02:03.1Z stderr P part\n2026-12-16T01:02:03.2Z stderr F  end\n",
        "2026-12-16T10:02:03.123456789+09:00 stdout F \n",
        "plain output\nwithout a last newline",
        "\r\n\n\t\n",
    ]
    .map(|s| s.as_bytes().to_vec())
    .to_vec()
}

/// CNI configurations as flannel and the plugin documentation write them.
fn cni_config() -> Vec<Vec<u8>> {
    [
        r#"{"name":"cbr0","cniVersion":"0.3.1","plugins":[{"type":"flannel","delegate":{"hairpinMode":true,"isDefaultGateway":true}},{"type":"portmap","capabilities":{"portMappings":true}}]}"#,
        r#"{"name":"nok","cniVersion":"1.0.0","cniVersions":["1.0.0","1.1.0"],"disableCheck":"true","plugins":[{"type":"bridge","bridge":"cni0","ipam":{"type":"host-local","ranges":[[{"subnet":"10.88.0.0/16"}]]}}]}"#,
        r#"{"name":"single","cniVersion":"0.4.0","type":"bridge","bridge":"cni0"}"#,
        r#"{"name":"n","cniVersions":["0.4.0","1.1.0","9.0.0"],"plugins":[{"type":"portmap","capabilities":{"portMappings":true,"bandwidth":false}}]}"#,
    ]
    .map(|s| s.as_bytes().to_vec())
    .to_vec()
}

/// Results of bridge and host-local, and a plugin error.
fn cni_result() -> Vec<Vec<u8>> {
    [
        r#"{"cniVersion":"1.0.0","interfaces":[{"name":"cni0","mac":"aa:bb:cc:00:00:01"},{"name":"eth0","sandbox":"/run/netns/p"}],"ips":[{"address":"10.88.0.5/16","gateway":"10.88.0.1","interface":1}],"routes":[{"dst":"0.0.0.0/0","gw":"10.88.0.1"}],"dns":{"nameservers":["10.96.0.10"]}}"#,
        r#"{"cniVersion":"0.3.1","ips":[{"version":"6","address":"fd00::5/64"}]}"#,
        r#"{"cniVersion":"1.1.0","interfaces":[{"name":"eth0","sandbox":"/p"}],"ips":[{"address":"fd00::1/128","interface":0},{"address":"10.0.0.1/32","interface":0},{"address":"fd00::2/128","interface":0},{"address":"fd00::1/128","interface":0}],"routes":[{"dst":"::/0"},{"dst":"10.0.0.1/32"}]}"#,
        r#"{"cniVersion":"1.0.0","code":7,"msg":"invalid config","details":"x"}"#,
    ]
    .map(|s| s.as_bytes().to_vec())
    .to_vec()
}

fn hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .filter_map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

/// What spdystream sends: SYN_STREAMs whose header blocks Go compressed
/// with the SPDY/3 dictionary, DATA with FIN, a PING and a GOAWAY.
fn spdy_frame() -> Vec<Vec<u8>> {
    // streamtype: error, then streamtype: stdout, one zlib stream.
    let blocks = [
        "78f9e3c6a7c202a62346703a2b294a4dcc851625aca9a08006000000ffff",
        "c22a054ccc29f9a52500000000ffff",
    ];
    let mut connection = Vec::new();
    for (id, block) in [1u32, 3].iter().zip(blocks) {
        let block = hex(block);
        connection.extend([0x80, 3, 0, 1, 0]);
        connection.extend(&((10 + block.len()) as u32).to_be_bytes()[1..]);
        connection.extend(id.to_be_bytes());
        connection.extend([0; 6]);
        connection.extend(block);
    }
    // DATA on stream 1 with FIN, PING 1, GOAWAY.
    connection.extend([0, 0, 0, 1, 1, 0, 0, 2, b'h', b'i']);
    connection.extend([0x80, 3, 0, 6, 0, 0, 0, 4, 0, 0, 0, 1]);
    connection.extend([0x80, 3, 0, 7, 0, 0, 0, 8, 0, 0, 0, 3, 0, 0, 0, 0]);
    vec![connection]
}

/// Prost encodes the actual CreateContainer request. The first byte selects
/// the request (0), passwd bytes (1) or group bytes (2).
fn cri_container() -> Vec<Vec<u8>> {
    let config = v1::ContainerConfig {
        metadata: Some(v1::ContainerMetadata {
            name: "app".into(),
            attempt: 0,
        }),
        image: Some(v1::ImageSpec {
            image: "nginx".into(),
            ..Default::default()
        }),
        command: vec!["/bin/sh".into()],
        args: vec!["-c".into(), "true".into()],
        working_dir: "/srv".into(),
        log_path: "app/0.log".into(),
        envs: vec![v1::KeyValue {
            key: "MODE".into(),
            value: b"pod".to_vec(),
        }],
        mounts: vec![v1::Mount {
            container_path: "/data".into(),
            host_path: "/var/lib/data".into(),
            readonly: true,
            propagation: v1::MountPropagation::PropagationHostToContainer as i32,
            ..Default::default()
        }],
        linux: Some(v1::LinuxContainerConfig {
            resources: Some(v1::LinuxContainerResources {
                cpu_shares: 1024,
                cpu_period: 100_000,
                cpu_quota: 20_000,
                memory_limit_in_bytes: 64 << 20,
                cpuset_cpus: "0-2,4".into(),
                ..Default::default()
            }),
            security_context: Some(v1::LinuxContainerSecurityContext {
                run_as_user: Some(v1::Int64Value { value: 1000 }),
                supplemental_groups: vec![33, 1000, 33],
                capabilities: Some(v1::Capability {
                    add_capabilities: vec!["NET_BIND_SERVICE".into()],
                    drop_capabilities: vec!["ALL".into()],
                    ..Default::default()
                }),
                seccomp: Some(v1::SecurityProfile::default()),
                masked_paths: vec!["/proc/kcore".into()],
                readonly_paths: vec!["/proc/sys".into()],
                ..Default::default()
            }),
        }),
        ..Default::default()
    };
    let mut privileged = config.clone();
    let security = privileged
        .linux
        .as_mut()
        .unwrap()
        .security_context
        .as_mut()
        .unwrap();
    security.privileged = true;
    security.run_as_user = None;
    security.run_as_username = "app".into();
    let mut bad = config.clone();
    bad.log_path = ".".into();
    bad.mounts[0].container_path = "/./".into();
    let mut seeds: Vec<_> = [v1::ContainerConfig::default(), config, privileged, bad]
        .into_iter()
        .map(|config| {
            let request = v1::CreateContainerRequest {
                pod_sandbox_id: "s1".into(),
                config: Some(config),
                sandbox_config: Some(v1::PodSandboxConfig {
                    dns_config: Some(v1::DnsConfig {
                        servers: vec!["10.96.0.10".into()],
                        searches: vec!["default.svc.cluster.local".into()],
                        options: vec!["ndots:5".into()],
                    }),
                    ..Default::default()
                }),
            };
            [&[0], request.encode_to_vec().as_slice()].concat()
        })
        .collect();
    seeds.push(b"\x01bad line\napp:x:1000:1000::/:/bin/sh\r\n".to_vec());
    seeds.push(b"\x02www:x:33:app,root\ncopy:x:33:app\napp:x:1000:app\n".to_vec());
    seeds
}

/// Pod sandbox requests with ordinary and host namespaces, sysctls and ports.
fn cri_sandbox() -> Vec<Vec<u8>> {
    let config = v1::PodSandboxConfig {
        metadata: Some(v1::PodSandboxMetadata {
            name: "web".into(),
            namespace: "default".into(),
            uid: "u1".into(),
            attempt: 1,
        }),
        hostname: "web".into(),
        log_directory: "/var/log/pods/default_web_u1".into(),
        linux: Some(v1::LinuxPodSandboxConfig {
            cgroup_parent: "/kubepods/burstable/podu1".into(),
            sysctls: [
                ("net.ipv4.ip_unprivileged_port_start".into(), "0".into()),
                ("kernel.shm_rmid_forced".into(), "1".into()),
            ]
            .into(),
            security_context: Some(v1::LinuxSandboxSecurityContext {
                namespace_options: Some(v1::NamespaceOption {
                    pid: NamespaceMode::Container as i32,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }),
        port_mappings: vec![
            v1::PortMapping {
                host_port: 8080,
                container_port: 80,
                ..Default::default()
            },
            v1::PortMapping {
                host_port: 65535,
                container_port: 65535,
                protocol: v1::Protocol::Udp as i32,
                ..Default::default()
            },
            v1::PortMapping {
                host_port: 65536,
                container_port: -1,
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let mut host = config.clone();
    let linux = host.linux.as_mut().unwrap();
    linux.sysctls.clear();
    let options = linux
        .security_context
        .as_mut()
        .unwrap()
        .namespace_options
        .as_mut()
        .unwrap();
    options.network = NamespaceMode::Node as i32;
    options.ipc = NamespaceMode::Node as i32;
    options.pid = NamespaceMode::Node as i32;
    let mut bad = config.clone();
    bad.linux.as_mut().unwrap().cgroup_parent = "/kubepods/../escape".into();
    [v1::PodSandboxConfig::default(), config, host, bad]
        .into_iter()
        .map(|config| {
            v1::RunPodSandboxRequest {
                config: Some(config),
                runtime_handler: String::new(),
            }
            .encode_to_vec()
        })
        .collect()
}

/// Partial resource updates, unlimited, and invalid signed limits.
fn cri_resources() -> Vec<Vec<u8>> {
    let cases = [
        v1::LinuxContainerResources::default(),
        v1::LinuxContainerResources {
            cpu_quota: -1,
            memory_limit_in_bytes: -1,
            memory_swap_limit_in_bytes: -1,
            ..Default::default()
        },
        v1::LinuxContainerResources {
            cpu_shares: 1024,
            cpu_period: 100_000,
            cpu_quota: 1000,
            memory_limit_in_bytes: 64 << 20,
            memory_swap_limit_in_bytes: 128 << 20,
            cpuset_cpus: "0-3,6".into(),
            cpuset_mems: "0".into(),
            unified: [("memory.high".into(), "33554432".into())].into(),
            ..Default::default()
        },
        v1::LinuxContainerResources {
            memory_swap_limit_in_bytes: i64::MAX,
            ..Default::default()
        },
        v1::LinuxContainerResources {
            cpu_shares: i64::MAX,
            cpu_quota: i64::MIN,
            ..Default::default()
        },
        v1::LinuxContainerResources {
            hugepage_limits: vec![v1::HugepageLimit {
                page_size: "2MB".into(),
                limit: 1,
            }],
            ..Default::default()
        },
    ];
    cases
        .into_iter()
        .map(|linux| {
            v1::UpdateContainerResourcesRequest {
                container_id: "c1".into(),
                linux: Some(linux),
                ..Default::default()
            }
            .encode_to_vec()
        })
        .collect()
}

fn write(dir: &Path, target: &str, seeds: Vec<Vec<u8>>) -> io::Result<()> {
    let dir = dir.join(target);
    fs::create_dir_all(&dir)?;
    for (i, seed) in seeds.iter().enumerate() {
        fs::write(dir.join(format!("seed-{i:03}")), seed)?;
    }
    Ok(())
}

fn main() -> io::Result<()> {
    let Some(dir) = env::args_os().nth(1) else {
        eprintln!("usage: seeds <dir>");
        std::process::exit(2);
    };
    let dir = Path::new(&dir);
    write(dir, "reference", reference())?;
    write(dir, "manifest", manifest())?;
    write(dir, "config", config())?;
    write(dir, "registry_auth", registry_auth())?;
    write(dir, "tar_header", tars())?;
    write(dir, "unpack", unpack()?)?;
    write(dir, "init_proto", init_proto())?;
    write(dir, "cgroup_stats", cgroup_stats())?;
    write(dir, "machine_config", machine_config())?;
    write(dir, "cri_log", cri_log())?;
    write(dir, "cni_config", cni_config())?;
    write(dir, "cni_result", cni_result())?;
    write(dir, "spdy_frame", spdy_frame())?;
    write(dir, "cri_container", cri_container())?;
    write(dir, "cri_sandbox", cri_sandbox())?;
    write(dir, "cri_resources", cri_resources())?;
    Ok(())
}
