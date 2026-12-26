use std::fs;
use std::sync::Mutex;

use super::*;
use crate::v1::{PodSandboxMetadata, PodSandboxStateValue};

/// Makes the sandbox directory as the real backend does, and remembers specs.
#[derive(Debug)]
struct Fake {
    root: PathBuf,
    specs: Mutex<Vec<SandboxSpec>>,
}

impl Backend for Fake {
    fn create(&self, id: &str, spec: &SandboxSpec) -> Result<(), String> {
        fs::create_dir(self.root.join(id)).map_err(|e| e.to_string())?;
        self.specs.lock().expect("specs").push(spec.clone());
        Ok(())
    }

    fn remove(&self, id: &str) -> Result<(), String> {
        match fs::remove_dir_all(self.root.join(id)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e.to_string()),
            _ => Ok(()),
        }
    }
}

fn setup(name: &str) -> (PathBuf, Arc<Fake>) {
    let root = std::env::temp_dir().join(format!("nok-cri-pods-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("root");
    let fake = Arc::new(Fake {
        root: root.clone(),
        specs: Mutex::new(Vec::new()),
    });
    (root, fake)
}

fn config(name: &str) -> PodSandboxConfig {
    PodSandboxConfig {
        metadata: Some(PodSandboxMetadata {
            name: name.into(),
            uid: format!("uid-{name}"),
            namespace: "default".into(),
            attempt: 0,
        }),
        hostname: name.into(),
        labels: [("app".to_owned(), name.to_owned())].into(),
        ..Default::default()
    }
}

#[test]
fn metrics_use_only_a_dedicated_kubelet_parent() {
    use super::pod_metrics::dedicated_parent;
    use crate::v1::LinuxPodSandboxConfig;

    let mut spec = config("web");
    spec.linux = Some(LinuxPodSandboxConfig {
        cgroup_parent: "/kubepods/burstable/poduid-web".into(),
        ..Default::default()
    });
    let (_, mut pod) = convert(&spec, "").unwrap();
    pod.id = "web".into();
    let mut records = BTreeMap::from([(pod.id.clone(), pod.clone())]);
    assert!(dedicated_parent(&pod, &records));

    let mut neighbor = pod.clone();
    neighbor.id = "other".into();
    records.insert(neighbor.id.clone(), neighbor);
    assert!(!dedicated_parent(&pod, &records));

    let mut shared = pod;
    shared.cgroup_parent = "/kubepods/burstable".into();
    records.insert(shared.id.clone(), shared.clone());
    assert!(!dedicated_parent(&shared, &records));
}

#[tokio::test]
async fn run_status_stop_remove() {
    let (root, fake) = setup("cycle");
    let pods = Pods::open(&root, fake.clone()).expect("open");
    let id = pods.run(&config("web"), "").await.expect("run");
    assert_eq!(id.len(), 64);
    assert_eq!(
        fake.specs.lock().expect("specs")[0].hostname.as_deref(),
        Some("web")
    );
    assert!(root.join(&id).join(record::FILE).exists());

    let status = pods.status(&id[..8]).expect("status by prefix");
    assert_eq!(status.state, SandboxState::Ready);
    assert_eq!(pods.list(None).len(), 1);

    pods.stop(&id).await.expect("stop");
    pods.stop(&id).await.expect("stop again");
    assert_eq!(
        pods.status(&id).expect("status").state,
        SandboxState::NotReady
    );

    pods.remove(&id).await.expect("remove");
    pods.remove(&id).await.expect("remove again");
    pods.stop(&id).await.expect("stop after remove");
    assert_eq!(
        pods.status(&id).expect_err("gone").code(),
        tonic::Code::NotFound
    );
    assert!(!root.join(&id).exists());
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn the_same_pod_attempt_runs_once() {
    let (root, fake) = setup("twice");
    let pods = Pods::open(&root, fake).expect("open");
    pods.run(&config("web"), "").await.expect("run");
    let error = pods.run(&config("web"), "").await.expect_err("twice");
    assert_eq!(error.code(), tonic::Code::AlreadyExists);
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn a_restart_finds_sandboxes_and_drops_orphans() {
    let (root, fake) = setup("restart");
    let pods = Pods::open(&root, fake.clone()).expect("open");
    let id = pods.run(&config("web"), "").await.expect("run");
    pods.stop(&id).await.expect("stop");
    fs::create_dir(root.join("orphan")).expect("orphan");
    drop(pods);

    let pods = Pods::open(&root, fake).expect("reopen");
    let found = pods.status(&id).expect("found again");
    assert_eq!(found.state, SandboxState::NotReady);
    assert!(!root.join("orphan").exists());
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn list_filters() {
    let (root, fake) = setup("filter");
    let pods = Pods::open(&root, fake).expect("open");
    let web = pods.run(&config("web"), "").await.expect("web");
    let db = pods.run(&config("db"), "").await.expect("db");
    pods.stop(&db).await.expect("stop db");

    let by_label = PodSandboxFilter {
        label_selector: [("app".to_owned(), "web".to_owned())].into(),
        ..Default::default()
    };
    let ids = |filter: &PodSandboxFilter| -> Vec<String> {
        pods.list(Some(filter)).into_iter().map(|p| p.id).collect()
    };
    assert_eq!(ids(&by_label), vec![web.clone()]);
    let ready = PodSandboxFilter {
        state: Some(PodSandboxStateValue {
            state: SandboxState::Ready.to_cri(),
        }),
        ..Default::default()
    };
    assert_eq!(ids(&ready), vec![web.clone()]);
    let by_id = PodSandboxFilter {
        id: db[..10].to_owned(),
        ..Default::default()
    };
    assert_eq!(ids(&by_id), vec![db]);
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn failures_leave_nothing() {
    let (root, _) = setup("fail");
    let pods = Pods::open(&root, Arc::new(NoSandboxes)).expect("open");
    let error = pods
        .run(&config("web"), "")
        .await
        .expect_err("cannot create");
    assert_eq!(error.code(), tonic::Code::Internal);
    assert!(pods.list(None).is_empty());

    let mut bad = config("web");
    bad.metadata = None;
    let error = pods.run(&bad, "").await.expect_err("invalid");
    assert_eq!(error.code(), tonic::Code::InvalidArgument);
    let _ = fs::remove_dir_all(&root);
}

/// Remembers what was asked of it; fails when told to.
#[derive(Debug, Default)]
struct FakeNetwork {
    calls: Mutex<Vec<(&'static str, PodAttachment)>>,
    fail_set_up: bool,
    fail_tear_down: Mutex<bool>,
}

impl FakeNetwork {
    fn calls(&self) -> Vec<&'static str> {
        self.calls
            .lock()
            .expect("calls")
            .iter()
            .map(|c| c.0)
            .collect()
    }
}

#[tonic::async_trait]
impl PodNetwork for FakeNetwork {
    async fn ready(&self) -> Result<(), String> {
        Ok(())
    }

    async fn set_up(&self, pod: &PodAttachment) -> Result<Vec<std::net::IpAddr>, String> {
        self.calls
            .lock()
            .expect("calls")
            .push(("set_up", pod.clone()));
        if self.fail_set_up {
            return Err("no address left".into());
        }
        Ok(vec!["10.244.1.5".parse().expect("ip")])
    }

    async fn tear_down(&self, pod: &PodAttachment) -> Result<(), String> {
        self.calls
            .lock()
            .expect("calls")
            .push(("tear_down", pod.clone()));
        if *self.fail_tear_down.lock().expect("flag") {
            return Err("plugin failed".into());
        }
        Ok(())
    }
}

fn host_network(name: &str) -> PodSandboxConfig {
    let mut config = config(name);
    config.linux = Some(crate::v1::LinuxPodSandboxConfig {
        security_context: Some(crate::v1::LinuxSandboxSecurityContext {
            namespace_options: Some(crate::v1::NamespaceOption {
                network: crate::v1::NamespaceMode::Node as i32,
                pid: crate::v1::NamespaceMode::Container as i32,
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    });
    config
}

#[tokio::test]
async fn pod_network_is_set_up_and_torn_down() {
    let (root, fake) = setup("network");
    let network = Arc::new(FakeNetwork::default());
    let pods = Pods::open(&root, fake)
        .expect("open")
        .with_network(network.clone());
    assert!(pods.network_ready().await);
    let mut web = config("web");
    web.port_mappings = vec![crate::v1::PortMapping {
        protocol: crate::v1::Protocol::Tcp as i32,
        container_port: 80,
        host_port: 8080,
        host_ip: String::new(),
    }];
    let id = pods.run(&web, "").await.expect("run");
    let status = pods.status(&id).expect("status").status();
    assert_eq!(status.network.expect("network").ip, "10.244.1.5");
    {
        let calls = network.calls.lock().expect("calls");
        let pod = &calls[0].1;
        assert_eq!(pod.sandbox_id, id);
        assert_eq!(pod.netns, root.join(&id).join("ns").join("net"));
        assert_eq!(
            (pod.namespace.as_str(), pod.name.as_str()),
            ("default", "web")
        );
        assert_eq!(pod.port_mappings[0].host_port, 8080);
    }

    // A failed teardown leaves the sandbox ready, for kubelet to retry.
    *network.fail_tear_down.lock().expect("flag") = true;
    pods.stop(&id).await.expect_err("teardown fails");
    assert_eq!(pods.status(&id).expect("status").state, SandboxState::Ready);
    *network.fail_tear_down.lock().expect("flag") = false;
    pods.remove(&id).await.expect("remove stops first");
    assert_eq!(network.calls(), ["set_up", "tear_down", "tear_down"]);

    // Host-network sandboxes need nothing from the network.
    let id = pods.run(&host_network("node"), "").await.expect("run");
    pods.stop(&id).await.expect("stop");
    assert_eq!(network.calls().len(), 3);
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn a_failed_network_setup_leaves_nothing() {
    let (root, fake) = setup("network-fail");
    let network = Arc::new(FakeNetwork {
        fail_set_up: true,
        ..Default::default()
    });
    let pods = Pods::open(&root, fake)
        .expect("open")
        .with_network(network.clone());
    let error = pods.run(&config("web"), "").await.expect_err("no network");
    assert_eq!(error.code(), tonic::Code::Internal);
    assert_eq!(network.calls(), ["set_up", "tear_down"]);
    assert!(pods.list(None).is_empty());
    assert_eq!(fs::read_dir(&root).expect("root").count(), 0);
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn without_a_network_sandboxes_keep_their_loopback() {
    let (root, fake) = setup("no-network");
    let pods = Pods::open(&root, fake).expect("open");
    assert!(!pods.network_ready().await);
    let id = pods.run(&config("web"), "").await.expect("run");
    let status = pods.status(&id).expect("status").status();
    assert_eq!(status.network.expect("network").ip, "");
    let _ = fs::remove_dir_all(&root);
}
