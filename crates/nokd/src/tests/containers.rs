//! Debug container RPCs over real TLS, with a fake node (WBS 2.13): who may
//! do what, and what reaches the node.

use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use nok_api::v1::{
    ContainerLogsRequest, ContainerStatus, ListContainersRequest, Network as ApiNetwork,
    PullImageRequest, RemoveContainerRequest, RunContainerRequest, StopContainerRequest,
};
use nok_image::reference::Reference;
use nok_runtime::{Exit, Status as RunStatus};
use tonic::Code;

use super::{FakePower, Node};
use crate::containers::{ContainerError, Containers, Info, Network, Pulled, RunSpec};

/// Records what it was asked; knows one container, `known`.
#[derive(Debug, Default)]
pub struct FakeContainers {
    pub calls: Mutex<Vec<String>>,
    pub log: Mutex<Option<PathBuf>>,
    pub running: Mutex<bool>,
}

impl FakeContainers {
    fn called(&self, call: String) {
        self.calls.lock().unwrap().push(call);
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

#[tonic::async_trait]
impl Containers for FakeContainers {
    async fn pull(&self, image: Reference) -> Result<Pulled, ContainerError> {
        self.called(format!("pull {image}"));
        Ok(Pulled {
            image: image.to_string(),
            digest: "sha256:00".into(),
        })
    }

    async fn run(&self, spec: RunSpec) -> Result<u32, ContainerError> {
        self.called(format!("run {} {}", spec.id, spec.image));
        if spec.id == "known" {
            return Err(ContainerError::Exists(spec.id));
        }
        Ok(42)
    }

    async fn list(&self) -> Vec<Info> {
        vec![Info {
            id: "known".into(),
            image: "docker.io/library/busybox:latest".into(),
            status: RunStatus::Stopped,
            pid: 42,
            created: 1,
            started: Some(2),
            finished: Some(3),
            exit: Some(Exit::Code(7)),
            oom_killed: false,
            command: vec!["sh".into()],
            network: Network::None,
        }]
    }

    async fn stop(&self, id: &str, timeout: Duration) -> Result<(), ContainerError> {
        self.called(format!("stop {id} {}", timeout.as_secs()));
        match id {
            "known" => Ok(()),
            _ => Err(ContainerError::NotFound(id.to_owned())),
        }
    }

    async fn remove(&self, id: &str) -> Result<(), ContainerError> {
        self.called(format!("remove {id}"));
        match id {
            "known" => Err(ContainerError::Running(id.to_owned())),
            _ => Err(ContainerError::NotFound(id.to_owned())),
        }
    }

    /// `known` has the log in [`FakeContainers::log`]; it runs while
    /// `running` is set.
    async fn log(&self, id: &str) -> Result<(PathBuf, bool), ContainerError> {
        match (id, self.log.lock().unwrap().clone()) {
            ("known", Some(path)) => Ok((path, *self.running.lock().unwrap())),
            _ => Err(ContainerError::NotFound(id.to_owned())),
        }
    }
}

fn run_request(id: &str) -> RunContainerRequest {
    RunContainerRequest {
        id: id.into(),
        image: "busybox".into(),
        ..RunContainerRequest::default()
    }
}

fn stop_request(id: &str, timeout_seconds: u32) -> StopContainerRequest {
    StopContainerRequest {
        id: id.into(),
        timeout_seconds,
    }
}

#[tokio::test]
async fn readers_list_but_change_nothing() {
    let node = Node::start("ctr-reader", FakePower::default()).await;
    let reader = node.client_cert("reader");
    let operator = node.client_cert("operator");
    for name in [reader, operator] {
        let mut client = node.connect(Some(&name)).await.unwrap();
        let list = client
            .list_containers(ListContainersRequest {})
            .await
            .unwrap()
            .into_inner();
        assert_eq!(list.containers.len(), 1);
        assert_eq!(list.containers[0].status, ContainerStatus::Exited as i32);

        let pull = PullImageRequest {
            image: "busybox".into(),
        };
        let denied = [
            client.pull_image(pull).await.map(|_| ()),
            client.run_container(run_request("new")).await.map(|_| ()),
            client
                .stop_container(stop_request("known", 0))
                .await
                .map(|_| ()),
            client
                .remove_container(RemoveContainerRequest { id: "known".into() })
                .await
                .map(|_| ()),
        ];
        for result in denied {
            assert_eq!(result.unwrap_err().code(), Code::PermissionDenied);
        }
    }
    assert!(node.containers.calls().is_empty());
    node.stop().await;
}

#[tokio::test]
async fn admins_run_stop_and_remove() {
    let node = Node::start("ctr-admin", FakePower::default()).await;
    let admin = node.client_cert("admin");
    let mut client = node.connect(Some(&admin)).await.unwrap();

    let mut stream = client
        .pull_image(PullImageRequest {
            image: "busybox:1".into(),
        })
        .await
        .unwrap()
        .into_inner();
    let pulled = stream.message().await.unwrap().unwrap();
    assert_eq!(pulled.image, "docker.io/library/busybox:1");
    assert!(stream.message().await.unwrap().is_none());

    let mut request = run_request("new");
    request.network = ApiNetwork::Host as i32;
    let run = client.run_container(request).await.unwrap().into_inner();
    assert_eq!(run.pid, 42);
    let error = client
        .run_container(run_request("known"))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::AlreadyExists);

    client
        .stop_container(stop_request("known", 0))
        .await
        .unwrap();
    client
        .stop_container(stop_request("known", 3))
        .await
        .unwrap();
    let error = client
        .stop_container(stop_request("gone", 0))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::NotFound);
    let remove = |id: &str| RemoveContainerRequest { id: id.into() };
    let error = client.remove_container(remove("known")).await.unwrap_err();
    assert_eq!(error.code(), Code::FailedPrecondition);
    let error = client.remove_container(remove("gone")).await.unwrap_err();
    assert_eq!(error.code(), Code::NotFound);

    assert_eq!(
        node.containers.calls(),
        [
            "pull docker.io/library/busybox:1",
            "run new docker.io/library/busybox:latest",
            "run known docker.io/library/busybox:latest",
            "stop known 10",
            "stop known 3",
            "stop gone 10",
            "remove known",
            "remove gone",
        ]
    );
    node.stop().await;
}

#[tokio::test]
async fn bad_requests_never_reach_the_node() {
    let node = Node::start("ctr-bad", FakePower::default()).await;
    let admin = node.client_cert("admin");
    let mut client = node.connect(Some(&admin)).await.unwrap();
    let image = PullImageRequest {
        image: "Bad Image".into(),
    };
    assert_eq!(
        client.pull_image(image).await.unwrap_err().code(),
        Code::InvalidArgument
    );
    let mut bad_env = run_request("a");
    bad_env.env = vec!["NOVALUE".into()];
    let mut bad_memory = run_request("a");
    bad_memory.memory_bytes = 1;
    for request in [run_request("../a"), bad_env, bad_memory] {
        let error = client.run_container(request).await.unwrap_err();
        assert_eq!(error.code(), Code::InvalidArgument);
    }
    let error = client
        .stop_container(stop_request("a", 301))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::InvalidArgument);
    assert!(node.containers.calls().is_empty());
    node.stop().await;
}

#[tokio::test]
async fn container_logs_are_checked() {
    let node = Node::start("ctr-logs", FakePower::default()).await;
    let reader = node.client_cert("reader");
    let mut client = node.connect(Some(&reader)).await.unwrap();
    let request = |id: &str, tail_lines| ContainerLogsRequest {
        id: id.into(),
        tail_lines,
        follow: false,
    };
    let error = client
        .container_logs(request("a", 10_001))
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::InvalidArgument);
    let error = client
        .container_logs(request("known", 1))
        .await
        .unwrap_err();
    // No log yet.
    assert_eq!(error.code(), Code::NotFound);
    node.stop().await;
}

fn entry(stream: &str, tag: &str, text: &str) -> String {
    format!("2026-12-16T00:00:00.000000000Z {stream} {tag} {text}\n")
}

#[tokio::test]
async fn container_logs_tail_and_follow_until_the_end() {
    let node = Node::start("ctr-follow", FakePower::default()).await;
    let path = node.dir.join("0.log");
    let lines = [
        entry("stdout", "F", "one"),
        entry("stderr", "F", "two"),
        entry("stdout", "P", "thr"),
        entry("stdout", "F", "ee"),
    ];
    std::fs::write(&path, lines.concat()).unwrap();
    *node.containers.log.lock().unwrap() = Some(path.clone());
    let reader = node.client_cert("reader");
    let mut client = node.connect(Some(&reader)).await.unwrap();
    let request = |follow| ContainerLogsRequest {
        id: "known".into(),
        tail_lines: 2,
        follow,
    };

    let mut stream = client
        .container_logs(request(false))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(stream.message().await.unwrap().unwrap().line, "two");
    assert_eq!(stream.message().await.unwrap().unwrap().line, "three");
    assert!(stream.message().await.unwrap().is_none());

    *node.containers.running.lock().unwrap() = true;
    let mut stream = client
        .container_logs(request(true))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(stream.message().await.unwrap().unwrap().line, "two");
    assert_eq!(stream.message().await.unwrap().unwrap().line, "three");
    let more = [entry("stdout", "F", "four"), entry("stdout", "P", "no end")];
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    std::io::Write::write_all(&mut file, more.concat().as_bytes()).unwrap();
    assert_eq!(stream.message().await.unwrap().unwrap().line, "four");
    // The container ends: its last line without an end, then the end.
    *node.containers.running.lock().unwrap() = false;
    assert_eq!(stream.message().await.unwrap().unwrap().line, "no end");
    assert!(stream.message().await.unwrap().is_none());
    node.stop().await;
}
