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
