use std::collections::HashMap;

use nok_image::config::RunConfig;
use nok_runtime::config::Config;
use nok_runtime::sandbox::SandboxSpec;

use super::*;
use crate::containers::convert::Prepared;
use crate::v1::{
    ContainerMetadata, ContainerStateValue, DnsConfig, ImageSpec, Mount, PodSandboxMetadata,
};

type StatsPause = (Arc<tokio::sync::Notify>, std::sync::mpsc::Receiver<()>);

/// Sandboxes as directories only.
#[derive(Debug)]
struct Sandboxes {
    root: PathBuf,
    pause_stats: Mutex<Option<StatsPause>>,
}

impl crate::sandbox::Backend for Sandboxes {
    fn create(&self, id: &str, _spec: &SandboxSpec) -> Result<(), String> {
        fs::create_dir_all(self.root.join(id)).map_err(|e| e.to_string())
    }

    fn stats(&self, parent: &str) -> Result<nok_runtime::cgroup::Stats, String> {
        use nok_runtime::cgroup::{
            CpuStats, MemoryStats, PidsStats, Pressure, PressureLine, Stats,
        };
        if let Some((entered, resume)) = self.pause_stats.lock().unwrap().take() {
            entered.notify_one();
            resume.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        if parent != "/kubepods/test" {
            return Err("Pod cgroup read failed".into());
        }
        Ok(Stats {
            cpu: CpuStats {
                usage_usec: 500,
                ..Default::default()
            },
            memory: MemoryStats {
                current: 3000,
                inactive_file: 400,
                limit: Some(6000),
                ..Default::default()
            },
            pids: PidsStats {
                current: 7,
                limit: None,
            },
            cpu_pressure: Some(Pressure {
                some: PressureLine {
                    total_usec: 20,
                    avg10: 123,
                    avg60: 0,
                    avg300: 0,
                },
                full: None,
            }),
            memory_pressure: None,
        })
    }

    fn remove(&self, id: &str) -> Result<(), String> {
        let _ = fs::remove_dir_all(self.root.join(id));
        Ok(())
    }
}

/// A runtime in memory: containers end on the first signal unless told
/// to ignore SIGTERM.
#[derive(Debug, Default)]
struct Fake {
    states: Mutex<HashMap<String, State>>,
    configs: Mutex<HashMap<String, Config>>,
    signals: Mutex<Vec<(String, i32)>>,
    ignore_term: bool,
    fail_stats: bool,
    fail_update: bool,
    updates: Mutex<Vec<(String, nok_runtime::config::Resources)>>,
    fail_reopen: bool,
    reopened: Mutex<Vec<String>>,
    vanish_on_stats: Mutex<Option<String>>,
    fail_metrics: bool,
    pause_metrics: Mutex<Option<StatsPause>>,
}

impl Fake {
    fn set(&self, id: &str, f: impl FnOnce(&mut State)) {
        if let Some(state) = self.states.lock().unwrap().get_mut(id) {
            f(state);
        }
    }
}

impl Backend for Fake {
    fn prepare(&self, id: &str, image: &str) -> Result<Prepared, BackendError> {
        if image != "nginx" {
            return Err(BackendError::NoImage(image.to_owned()));
        }
        Ok(Prepared {
            rootfs: PathBuf::from(format!("/var/lib/nok/containers/{id}/rootfs")),
            image_id: "sha256:abc".into(),
            image: RunConfig {
                entrypoint: Some(vec!["/bin/app".into()]),
                ..RunConfig::default()
            },
            passwd: Vec::new(),
            group: Vec::new(),
        })
    }

    fn create(
        &self,
        id: &str,
        config: &Config,
        _log: Option<&Path>,
        _stdin: bool,
    ) -> Result<(), BackendError> {
        self.configs
            .lock()
            .unwrap()
            .insert(id.to_owned(), config.clone());
        self.states.lock().unwrap().insert(
            id.to_owned(),
            State {
                status: nok_runtime::Status::Created,
                created: 1,
                started: None,
                finished: None,
                exit: None,
                oom_killed: false,
                pid: 42,
            },
        );
        Ok(())
    }

    fn start(&self, id: &str) -> Result<(), BackendError> {
        self.set(id, |s| {
            s.status = nok_runtime::Status::Running;
            s.started = Some(2);
        });
        Ok(())
    }

    fn signal(&self, id: &str, signal: i32) -> Result<(), BackendError> {
        self.signals.lock().unwrap().push((id.to_owned(), signal));
        if signal == 15 && self.ignore_term {
            return Ok(());
        }
        self.set(id, |s| {
            s.status = nok_runtime::Status::Stopped;
            s.finished = Some(3);
            s.exit = Some(nok_runtime::Exit::Signal(signal));
        });
        Ok(())
    }

    fn state(&self, id: &str) -> Option<State> {
        self.states.lock().unwrap().get(id).copied()
    }

    fn update(
        &self,
        id: &str,
        resources: &nok_runtime::config::Resources,
    ) -> Result<(), BackendError> {
        let state = self
            .state(id)
            .ok_or_else(|| BackendError::NotFound(id.to_owned()))?;
        if state.status == nok_runtime::Status::Stopped {
            return Err(BackendError::Precondition("container stopped".into()));
        }
        if self.fail_update {
            return Err(BackendError::Failed("update failed".into()));
        }
        self.updates
            .lock()
            .unwrap()
            .push((id.to_owned(), resources.clone()));
        Ok(())
    }

    fn stats(&self, id: &str) -> Result<nok_runtime::cgroup::Stats, BackendError> {
        if self.vanish_on_stats.lock().unwrap().as_deref() == Some(id) {
            self.states.lock().unwrap().remove(id);
        }
        if self.state(id).is_none() {
            return Err(BackendError::NotFound(id.to_owned()));
        }
        if self.fail_stats {
            return Err(BackendError::Failed("cgroup read failed".into()));
        }
        Ok(nok_runtime::cgroup::Stats {
            cpu: nok_runtime::cgroup::CpuStats {
                usage_usec: 123,
                ..Default::default()
            },
            memory: nok_runtime::cgroup::MemoryStats {
                current: 1000,
                inactive_file: 200,
                limit: Some(2000),
                ..Default::default()
            },
            ..Default::default()
        })
    }

    fn metrics(
        &self,
        labels: ContainerLabels<'_>,
        _deadline: Instant,
    ) -> Result<Option<Vec<crate::v1::Metric>>, Status> {
        if !self
            .state(labels.id)
            .is_some_and(|state| state.status == nok_runtime::Status::Running)
        {
            return Ok(None);
        }
        let pause = self.pause_metrics.lock().unwrap().take();
        if let Some((entered, resume)) = pause {
            entered.notify_one();
            resume.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        if self.fail_metrics {
            return Err(Status::not_found("metrics input not found"));
        }
        Ok(Some(
            crate::metrics::process_samples(
                labels,
                &nok_runtime::process_metrics::ProcessMetrics::default(),
            )
            .into(),
        ))
    }

    fn reopen_log(&self, id: &str) -> Result<(), BackendError> {
        let state = self
            .state(id)
            .ok_or_else(|| BackendError::NotFound(id.to_owned()))?;
        if state.status != nok_runtime::Status::Running {
            return Err(BackendError::Precondition(
                "container is not running".into(),
            ));
        }
        if self.fail_reopen {
            return Err(BackendError::Failed("reopen failed".into()));
        }
        self.reopened.lock().unwrap().push(id.to_owned());
        Ok(())
    }

    fn remove(&self, id: &str) -> Result<(), BackendError> {
        self.states.lock().unwrap().remove(id);
        Ok(())
    }
}

struct Setup {
    dir: PathBuf,
    fake: Arc<Fake>,
    sandboxes: Arc<Sandboxes>,
    pods: Arc<Pods>,
    containers: Arc<Containers>,
    sandbox: String,
}

impl Drop for Setup {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

async fn setup(name: &str, fake: Fake) -> Setup {
    setup_with_parent(name, fake, "").await
}

async fn setup_with_parent(name: &str, fake: Fake, parent: &str) -> Setup {
    let dir = std::env::temp_dir().join(format!("nok-cri-ctr-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let sandboxes = dir.join("sandboxes");
    fs::create_dir_all(&sandboxes).unwrap();
    let backend = Arc::new(Sandboxes {
        root: sandboxes.clone(),
        pause_stats: Mutex::new(None),
    });
    let pods = Arc::new(Pods::open(&sandboxes, backend.clone()).unwrap());
    let sandbox_config = PodSandboxConfig {
        metadata: Some(PodSandboxMetadata {
            name: "web".into(),
            uid: "u1".into(),
            namespace: "default".into(),
            attempt: 0,
        }),
        hostname: "web".into(),
        log_directory: "/var/log/pods/default_web_u1".into(),
        labels: [("app".into(), "web".into())].into(),
        annotations: [("note".into(), "original".into())].into(),
        linux: Some(crate::v1::LinuxPodSandboxConfig {
            cgroup_parent: parent.into(),
            ..Default::default()
        }),
        ..PodSandboxConfig::default()
    };
    let sandbox = pods.run(&sandbox_config, "").await.unwrap();
    let fake = Arc::new(fake);
    let containers =
        Arc::new(Containers::open(dir.join("containers"), fake.clone(), pods.clone()).unwrap());
    Setup {
        dir,
        fake,
        sandboxes: backend,
        pods,
        containers,
        sandbox,
    }
}

fn config(name: &str, image: &str) -> ContainerConfig {
    ContainerConfig {
        metadata: Some(ContainerMetadata {
            name: name.into(),
            attempt: 0,
        }),
        image: Some(ImageSpec {
            image: image.into(),
            ..ImageSpec::default()
        }),
        log_path: format!("{name}/0.log"),
        labels: [("app".to_owned(), "web".to_owned())].into(),
        ..ContainerConfig::default()
    }
}

fn sandbox_config() -> PodSandboxConfig {
    PodSandboxConfig {
        dns_config: Some(DnsConfig {
            servers: vec!["10.96.0.10".into()],
            ..DnsConfig::default()
        }),
        ..PodSandboxConfig::default()
    }
}

#[tokio::test]
async fn create_start_stop_remove() {
    let s = setup("cycle", Fake::default()).await;
    let mut cfg = config("app", "nginx");
    let data = s.dir.join("volume");
    cfg.mounts = vec![Mount {
        container_path: "/data".into(),
        host_path: data.to_string_lossy().into_owned(),
        ..Mount::default()
    }];
    let id = s
        .containers
        .create(&s.sandbox, &cfg, Some(&sandbox_config()))
        .await
        .unwrap();
    assert_eq!(id.len(), 64);
    // The record and the files bound into the container.
    let dir = s.dir.join("containers").join(&id);
    assert!(dir.join("container.json").is_file());
    assert_eq!(
        fs::read_to_string(dir.join("resolv.conf")).unwrap(),
        "nameserver 10.96.0.10\n"
    );
    assert_eq!(fs::read_to_string(dir.join("hostname")).unwrap(), "web\n");
    assert!(data.is_dir(), "a missing mount source is made");
    let runtime_config = s.fake.configs.lock().unwrap()[&id].clone();
    assert!(
        runtime_config
            .mounts
            .iter()
            .any(|m| m.destination == "/etc/resolv.conf")
    );

    let (status, _) = s.containers.status(&id[..8]).unwrap();
    assert_eq!(status.state, ContainerState::ContainerCreated as i32);
    assert_eq!(status.log_path, "/var/log/pods/default_web_u1/app/0.log");
    assert_eq!(status.image_ref, "sha256:abc");
    s.containers.start(&id).await.unwrap();
    assert!(s.containers.start(&id).await.is_err(), "started twice");
    let running = ContainerFilter {
        state: Some(ContainerStateValue {
            state: ContainerState::ContainerRunning as i32,
        }),
        ..ContainerFilter::default()
    };
    assert_eq!(s.containers.list(Some(&running)).len(), 1);

    s.containers
        .stop(&id, Duration::from_secs(5))
        .await
        .unwrap();
    let (status, _) = s.containers.status(&id).unwrap();
    assert_eq!(status.state, ContainerState::ContainerExited as i32);
    assert_eq!(status.exit_code, 128 + 15);
    assert_eq!(status.reason, "Error");
    assert!(s.containers.list(Some(&running)).is_empty());
    // Stopping again is fine.
    s.containers
        .stop(&id, Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(s.fake.signals.lock().unwrap().len(), 1);

    s.containers.remove(&id).await.unwrap();
    assert!(s.containers.list(None).is_empty());
    assert!(!dir.exists());
    s.containers.remove(&id).await.unwrap();
}

#[tokio::test]
async fn reports_the_exit_only_after_the_watcher_records_it() {
    let s = setup("pending-exit", Fake::default()).await;
    let id = s
        .containers
        .create(&s.sandbox, &config("app", "nginx"), None)
        .await
        .unwrap();
    s.containers.start(&id).await.unwrap();

    s.fake
        .set(&id, |state| state.status = nok_runtime::Status::Stopped);
    let (status, _) = s.containers.status(&id).unwrap();
    assert_eq!(status.state(), ContainerState::ContainerRunning);
    assert_eq!(
        s.containers.list(None)[0].state(),
        ContainerState::ContainerRunning
    );

    s.fake.set(&id, |state| {
        state.exit = Some(nok_runtime::Exit::Code(3));
        state.finished = Some(3);
    });
    let (status, _) = s.containers.status(&id).unwrap();
    assert_eq!(status.state(), ContainerState::ContainerExited);
    assert_eq!(status.exit_code, 3);
    assert_eq!(status.reason, "Error");
    assert_eq!(
        s.containers.list(None)[0].state(),
        ContainerState::ContainerExited
    );
}

#[tokio::test]
async fn stop_missing_container_is_idempotent() {
    let s = setup("stop-missing", Fake::default()).await;
    s.containers.stop("missing", Duration::ZERO).await.unwrap();
    let error = s.containers.stop("", Duration::ZERO).await.unwrap_err();
    assert_eq!(error.code(), Code::InvalidArgument);
    assert!(s.fake.signals.lock().unwrap().is_empty());
}

#[tokio::test]
async fn sigkill_after_the_timeout() {
    let fake = Fake {
        ignore_term: true,
        ..Fake::default()
    };
    let s = setup("kill", fake).await;
    let id = s
        .containers
        .create(&s.sandbox, &config("app", "nginx"), None)
        .await
        .unwrap();
    s.containers.start(&id).await.unwrap();
    s.containers
        .stop(&id, Duration::from_millis(250))
        .await
        .unwrap();
    let signals: Vec<i32> = s
        .fake
        .signals
        .lock()
        .unwrap()
        .iter()
        .map(|(_, n)| *n)
        .collect();
    assert_eq!(signals, [15, 9]);
}

#[tokio::test]
async fn stop_rpc_cancellation_does_not_cancel_forced_kill() {
    use crate::runtime::Runtime;
    use crate::v1::{StopContainerRequest, runtime_service_server::RuntimeService};

    let s = setup(
        "cancel-stop",
        Fake {
            ignore_term: true,
            ..Fake::default()
        },
    )
    .await;
    let id = s
        .containers
        .create(&s.sandbox, &config("app", "nginx"), None)
        .await
        .unwrap();
    s.containers.start(&id).await.unwrap();
    let runtime = Runtime::new(s.pods.clone(), s.containers.clone());
    let container_id = id.clone();
    let request = tokio::spawn(async move {
        runtime
            .stop_container(tonic::Request::new(StopContainerRequest {
                container_id,
                timeout: 1,
            }))
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while s.fake.signals.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());

    tokio::time::timeout(Duration::from_secs(5), async {
        while s.containers.running(&id) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(*s.fake.signals.lock().unwrap(), [(id.clone(), 15), (id, 9)]);
}

#[tokio::test]
async fn bad_requests_leave_nothing() {
    let s = setup("bad", Fake::default()).await;
    let missing_image = s
        .containers
        .create(&s.sandbox, &config("app", "redis"), None)
        .await
        .unwrap_err();
    assert_eq!(missing_image.code(), tonic::Code::NotFound);
    let mut escaping = config("app", "nginx");
    escaping.log_path = "../../etc/passwd".into();
    assert_eq!(
        s.containers
            .create(&s.sandbox, &escaping, None)
            .await
            .unwrap_err()
            .code(),
        tonic::Code::InvalidArgument
    );
    assert_eq!(
        s.containers
            .create("nope", &config("app", "nginx"), None)
            .await
            .unwrap_err()
            .code(),
        tonic::Code::NotFound
    );
    assert!(s.containers.list(None).is_empty());
    let left = fs::read_dir(s.dir.join("containers"))
        .map(|d| d.count())
        .unwrap_or(0);
    assert_eq!(left, 0);

    let id = s
        .containers
        .create(&s.sandbox, &config("app", "nginx"), None)
        .await
        .unwrap();
    let twice = s
        .containers
        .create(&s.sandbox, &config("app", "nginx"), None)
        .await
        .unwrap_err();
    assert_eq!(twice.code(), tonic::Code::AlreadyExists);
    // A stopped sandbox takes no new containers; its own are killed.
    s.containers.start(&id).await.unwrap();
    s.containers.stop_sandbox(&s.sandbox).await.unwrap();
    s.pods.stop(&s.sandbox).await.unwrap();
    let late = s
        .containers
        .create(&s.sandbox, &config("late", "nginx"), None)
        .await
        .unwrap_err();
    assert_eq!(late.code(), tonic::Code::FailedPrecondition);
    assert_eq!(s.containers.statuses_of(&s.sandbox).len(), 1);
    s.containers.remove_sandbox(&s.sandbox).await.unwrap();
    assert!(s.containers.list(None).is_empty());
}

#[tokio::test]
async fn a_restart_keeps_known_containers_only() {
    let s = setup("restart", Fake::default()).await;
    let id = s
        .containers
        .create(&s.sandbox, &config("app", "nginx"), None)
        .await
        .unwrap();
    let gone = s
        .containers
        .create(&s.sandbox, &config("gone", "nginx"), None)
        .await
        .unwrap();
    s.fake.states.lock().unwrap().remove(&gone);
    fs::create_dir_all(s.dir.join("containers/orphan")).unwrap();
    let again = Containers::open(s.dir.join("containers"), s.fake.clone(), s.pods.clone()).unwrap();
    let ids: Vec<String> = again.list(None).into_iter().map(|c| c.id).collect();
    assert_eq!(ids, [id]);
    assert!(!s.dir.join("containers").join(&gone).exists());
    assert!(!s.dir.join("containers/orphan").exists());
}

#[tokio::test]
async fn container_stats_rpc_reads_the_backend_and_reports_errors() {
    use crate::v1::ContainerStatsRequest;
    use crate::v1::runtime_service_server::RuntimeService;
    let s = setup("stats", Fake::default()).await;
    let id = s
        .containers
        .create(&s.sandbox, &config("app", "nginx"), None)
        .await
        .unwrap();
    let runtime = crate::runtime::Runtime::new(s.pods.clone(), s.containers.clone());
    let request = |id: &str| {
        tonic::Request::new(ContainerStatsRequest {
            container_id: id.into(),
        })
    };
    let response = runtime
        .container_stats(request(&id[..8]))
        .await
        .unwrap()
        .into_inner()
        .stats
        .unwrap();
    let attributes = response.attributes.unwrap();
    assert_eq!(attributes.id, id);
    assert_eq!(attributes.metadata.unwrap().name, "app");
    assert_eq!(attributes.labels["app"], "web");
    let cpu = response.cpu.unwrap();
    let memory = response.memory.unwrap();
    assert!(cpu.timestamp > 0);
    assert_eq!(memory.timestamp, cpu.timestamp);
    assert_eq!(cpu.usage_core_nano_seconds.unwrap().value, 123_000);
    assert_eq!(memory.usage_bytes.unwrap().value, 1000);
    assert_eq!(memory.working_set_bytes.unwrap().value, 800);
    assert_eq!(memory.available_bytes.unwrap().value, 1200);
    assert!(cpu.usage_nano_cores.is_none() && memory.rss_bytes.is_none());
    assert!(response.io.is_none() && response.writable_layer.is_none() && response.swap.is_none());
    assert_eq!(
        runtime
            .container_stats(request("missing"))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::NotFound
    );
    assert_eq!(
        runtime
            .container_stats(request(""))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::InvalidArgument
    );
    s.fake.states.lock().unwrap().remove(&id);
    assert_eq!(
        runtime
            .container_stats(request(&id))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::NotFound
    );
}

#[tokio::test]
async fn container_stats_propagates_read_failures() {
    let s = setup(
        "stats-error",
        Fake {
            fail_stats: true,
            ..Default::default()
        },
    )
    .await;
    let id = s
        .containers
        .create(&s.sandbox, &config("app", "nginx"), None)
        .await
        .unwrap();
    let error = s.containers.stats(&id).await.unwrap_err();
    assert_eq!(error.code(), tonic::Code::Internal);
}

#[tokio::test]
async fn list_container_stats_filters_running_containers() {
    use crate::v1::ListContainerStatsRequest;
    use crate::v1::runtime_service_server::RuntimeService;

    let s = setup("list-stats", Fake::default()).await;
    let other_sandbox = s
        .pods
        .run(
            &PodSandboxConfig {
                metadata: Some(PodSandboxMetadata {
                    name: "other".into(),
                    uid: "u2".into(),
                    namespace: "default".into(),
                    attempt: 0,
                }),
                hostname: "other".into(),
                log_directory: "/var/log/pods/default_other_u2".into(),
                ..PodSandboxConfig::default()
            },
            "",
        )
        .await
        .unwrap();
    let mut app_config = config("app", "nginx");
    app_config.labels.insert("tier".into(), "frontend".into());
    app_config.annotations.insert("note".into(), "test".into());
    let app = s
        .containers
        .create(&s.sandbox, &app_config, None)
        .await
        .unwrap();
    let sidecar = s
        .containers
        .create(&s.sandbox, &config("sidecar", "nginx"), None)
        .await
        .unwrap();
    let other = s
        .containers
        .create(&other_sandbox, &app_config, None)
        .await
        .unwrap();
    let exited = s
        .containers
        .create(&s.sandbox, &config("exited", "nginx"), None)
        .await
        .unwrap();
    let created = s
        .containers
        .create(&s.sandbox, &config("created", "nginx"), None)
        .await
        .unwrap();
    for id in [&app, &sidecar, &other, &exited] {
        s.containers.start(id).await.unwrap();
    }
    s.containers.stop(&exited, Duration::ZERO).await.unwrap();

    let runtime = crate::runtime::Runtime::new(s.pods.clone(), s.containers.clone());
    let filter = |id: &str, sandbox: &str, labels: &[(&str, &str)]| {
        Some(ContainerStatsFilter {
            id: id.into(),
            pod_sandbox_id: sandbox.into(),
            label_selector: labels
                .iter()
                .map(|&(key, value)| (key.into(), value.into()))
                .collect(),
        })
    };
    let labels = [("app", "web"), ("tier", "frontend")];
    let cases = [
        (None, vec![&app, &sidecar, &other]),
        (filter("", "", &[]), vec![&app, &sidecar, &other]),
        (filter(&app, "", &[]), vec![&app]),
        (filter(&app[..16], "", &[]), vec![&app]),
        (filter("", &s.sandbox, &[]), vec![&app, &sidecar]),
        (filter("", &s.sandbox[..16], &[]), vec![&app, &sidecar]),
        (filter("", "", &labels), vec![&app, &other]),
        (filter(&app, &s.sandbox, &labels), vec![&app]),
        (filter(&app, &other_sandbox, &labels), vec![]),
        (filter(&app, &s.sandbox, &[("app", "wrong")]), vec![]),
        (filter("missing", "", &[]), vec![]),
        (filter("", "missing", &[]), vec![]),
        (filter(&created, "", &[]), vec![]),
        (filter(&exited, "", &[]), vec![]),
    ];
    for (filter, mut expected) in cases {
        let response = runtime
            .list_container_stats(tonic::Request::new(ListContainerStatsRequest {
                filter: filter.clone(),
            }))
            .await
            .unwrap()
            .into_inner();
        let ids: Vec<_> = response
            .stats
            .iter()
            .map(|stats| &stats.attributes.as_ref().unwrap().id)
            .collect();
        expected.sort();
        assert_eq!(ids, expected, "filter: {filter:?}");
        for stats in response.stats {
            let cpu = stats.cpu.unwrap();
            let memory = stats.memory.unwrap();
            assert!(cpu.timestamp > 0);
            assert_eq!(memory.timestamp, cpu.timestamp);
            assert_eq!(cpu.usage_core_nano_seconds.unwrap().value, 123_000);
            assert_eq!(memory.working_set_bytes.unwrap().value, 800);
            assert_eq!(memory.available_bytes.unwrap().value, 1200);
            let attributes = stats.attributes.unwrap();
            if attributes.id == app {
                assert_eq!(attributes.metadata.unwrap().name, "app");
                assert_eq!(attributes.labels["tier"], "frontend");
                assert_eq!(attributes.annotations["note"], "test");
            }
        }
    }
}

#[tokio::test]
async fn list_container_stats_skips_containers_removed_during_collection() {
    let s = setup("list-stats-removed", Fake::default()).await;
    let gone = s
        .containers
        .create(&s.sandbox, &config("gone", "nginx"), None)
        .await
        .unwrap();
    let kept = s
        .containers
        .create(&s.sandbox, &config("kept", "nginx"), None)
        .await
        .unwrap();
    s.containers.start(&gone).await.unwrap();
    s.containers.start(&kept).await.unwrap();
    *s.fake.vanish_on_stats.lock().unwrap() = Some(gone);

    let stats = s.containers.list_stats(None).await.unwrap();
    assert_eq!(stats.len(), 1);
    assert_eq!(stats[0].attributes.as_ref().unwrap().id, kept);
}

#[tokio::test]
async fn list_container_stats_propagates_read_failures_only_for_matches() {
    use crate::v1::ListContainerStatsRequest;
    use crate::v1::runtime_service_server::RuntimeService;

    let s = setup(
        "list-stats-error",
        Fake {
            fail_stats: true,
            ..Default::default()
        },
    )
    .await;
    let id = s
        .containers
        .create(&s.sandbox, &config("app", "nginx"), None)
        .await
        .unwrap();
    s.containers.start(&id).await.unwrap();
    let runtime = crate::runtime::Runtime::new(s.pods.clone(), s.containers.clone());
    let response = runtime
        .list_container_stats(tonic::Request::new(ListContainerStatsRequest {
            filter: Some(ContainerStatsFilter {
                id: "missing".into(),
                ..Default::default()
            }),
        }))
        .await
        .unwrap()
        .into_inner();
    assert!(response.stats.is_empty());
    let error = runtime
        .list_container_stats(tonic::Request::new(ListContainerStatsRequest::default()))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::Internal);
    assert_eq!(error.message(), "cgroup read failed");
}

#[tokio::test]
async fn container_metrics_use_exact_sandbox_and_bound_nested_wire_size() {
    use prost::Message;

    let s = setup("metric-budgets", Fake::default()).await;
    let first = s
        .containers
        .create(&s.sandbox, &config("first", "nginx"), None)
        .await
        .unwrap();
    let second = s
        .containers
        .create(&s.sandbox, &config("second", "nginx"), None)
        .await
        .unwrap();
    let _created = s
        .containers
        .create(&s.sandbox, &config("created", "nginx"), None)
        .await
        .unwrap();
    s.containers.start(&first).await.unwrap();
    s.containers.start(&second).await.unwrap();
    let list = |max, bytes| {
        s.containers.metrics_for_pod(
            &s.sandbox,
            "default",
            "web",
            Instant::now() + Duration::from_secs(5),
            max,
            bytes,
        )
    };
    let observed = list(3, usize::MAX).await.unwrap();
    assert_eq!(observed.len(), 2);
    for (id, name) in [(first, "first"), (second, "second")] {
        let sample = observed
            .iter()
            .find(|sample| sample.container_id == id)
            .unwrap();
        assert_eq!(
            sample.metrics[0].label_values,
            [name, id.as_str(), "default", "web"]
        );
    }
    let nested = crate::v1::PodSandboxMetrics {
        container_metrics: observed.clone(),
        ..Default::default()
    }
    .encoded_len();
    assert_eq!(list(3, nested).await.unwrap(), observed);
    assert_eq!(
        list(3, nested - 1).await.unwrap_err().code(),
        tonic::Code::ResourceExhausted
    );
    assert_eq!(
        list(1, nested).await.unwrap_err().code(),
        tonic::Code::ResourceExhausted
    );
    assert!(
        s.containers
            .metrics_for_pod(
                &s.sandbox[..16],
                "default",
                "web",
                Instant::now() + Duration::from_secs(5),
                0,
                0,
            )
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn container_metrics_keep_provider_errors_only_for_the_same_record() {
    let s = setup(
        "metric-removal",
        Fake {
            fail_metrics: true,
            ..Default::default()
        },
    )
    .await;
    let id = s
        .containers
        .create(&s.sandbox, &config("app", "nginx"), None)
        .await
        .unwrap();
    s.containers.start(&id).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let error = s
        .containers
        .metrics_for_pod(&s.sandbox, "default", "web", deadline, 1, 4096)
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::NotFound);
    assert_eq!(error.message(), "metrics input not found");

    let entered = Arc::new(tokio::sync::Notify::new());
    let (resume, paused) = std::sync::mpsc::channel();
    *s.fake.pause_metrics.lock().unwrap() = Some((entered.clone(), paused));
    let containers = s.containers.clone();
    let sandbox = s.sandbox.clone();
    let metrics = tokio::spawn(async move {
        containers
            .metrics_for_pod(&sandbox, "default", "web", deadline, 1, 4096)
            .await
    });
    tokio::time::timeout(Duration::from_secs(3), entered.notified())
        .await
        .unwrap();
    assert!(s.containers.records().remove(&id).is_some());
    resume.send(()).unwrap();
    assert!(metrics.await.unwrap().unwrap().is_empty());
}

#[tokio::test]
async fn container_metrics_await_the_worker_after_its_deadline() {
    let s = setup("metric-deadline", Fake::default()).await;
    let id = s
        .containers
        .create(&s.sandbox, &config("app", "nginx"), None)
        .await
        .unwrap();
    s.containers.start(&id).await.unwrap();

    let entered = Arc::new(tokio::sync::Notify::new());
    let (resume, paused) = std::sync::mpsc::channel();
    *s.fake.pause_metrics.lock().unwrap() = Some((entered.clone(), paused));
    let containers = s.containers.clone();
    let sandbox = s.sandbox.clone();
    let deadline = Instant::now() + Duration::from_secs(1);
    let metrics = tokio::spawn(async move {
        containers
            .metrics_for_pod(&sandbox, "default", "web", deadline, 1, 4096)
            .await
    });
    tokio::time::timeout(Duration::from_secs(3), entered.notified())
        .await
        .unwrap();
    tokio::time::sleep_until((deadline + Duration::from_millis(25)).into()).await;
    assert!(
        !metrics.is_finished(),
        "the blocking provider still holds the slot"
    );
    resume.send(()).unwrap();
    assert_eq!(
        metrics.await.unwrap().unwrap_err().code(),
        tonic::Code::DeadlineExceeded
    );
}

#[test]
fn stats_conversion_preserves_pressure_and_handles_limits() {
    use nok_runtime::cgroup::{Pressure, PressureLine, Stats};
    let stats = Stats {
        memory: nok_runtime::cgroup::MemoryStats {
            current: 10,
            inactive_file: 20,
            limit: Some(0),
            ..Default::default()
        },
        cpu_pressure: Some(Pressure {
            some: PressureLine {
                avg10: 1234,
                avg60: 50,
                avg300: 1,
                total_usec: 15,
            },
            full: None,
        }),
        ..Default::default()
    };
    let result = container_stats(record::tests::record("id", "pod", "name"), stats, 42);
    let cpu = result.cpu.unwrap();
    let psi = cpu.psi.unwrap();
    let some = psi.some.unwrap();
    assert_eq!(
        (some.avg10, some.avg60, some.avg300, some.total),
        (12.34, 0.5, 0.01, 15000)
    );
    assert!(psi.full.is_none());
    let memory = result.memory.unwrap();
    assert_eq!(memory.working_set_bytes.unwrap().value, 0);
    assert_eq!(memory.available_bytes.unwrap().value, 0);
    assert!(memory.psi.is_none());
    let unlimited = container_stats(
        record::tests::record("id", "pod", "name"),
        Stats::default(),
        42,
    );
    assert!(unlimited.memory.unwrap().available_bytes.is_none());
}

#[tokio::test]
async fn pod_stats_reads_parent_and_only_running_sandbox_containers() {
    use crate::v1::{PodSandboxStatsRequest, runtime_service_server::RuntimeService};
    let s = setup_with_parent("pod-stats", Fake::default(), "/kubepods/test").await;
    let other = s
        .pods
        .run(
            &PodSandboxConfig {
                metadata: Some(PodSandboxMetadata {
                    name: "other".into(),
                    uid: "u2".into(),
                    namespace: "default".into(),
                    attempt: 0,
                }),
                ..Default::default()
            },
            "",
        )
        .await
        .unwrap();
    let mut running = Vec::new();
    for (pod, name, start) in [
        (&s.sandbox, "app", true),
        (&s.sandbox, "sidecar", true),
        (&s.sandbox, "created", false),
        (&s.sandbox, "exited", true),
        (&other, "foreign", true),
    ] {
        let id = s
            .containers
            .create(pod, &config(name, "nginx"), None)
            .await
            .unwrap();
        if start {
            s.containers.start(&id).await.unwrap();
        }
        if name == "exited" {
            s.containers.stop(&id, Duration::ZERO).await.unwrap();
        }
        if pod == &s.sandbox && matches!(name, "app" | "sidecar") {
            running.push(id);
        }
    }
    running.sort();
    let runtime = crate::runtime::Runtime::new(s.pods.clone(), s.containers.clone());
    let response = runtime
        .pod_sandbox_stats(tonic::Request::new(PodSandboxStatsRequest {
            pod_sandbox_id: s.sandbox[..8].into(),
        }))
        .await
        .unwrap()
        .into_inner()
        .stats
        .unwrap();
    let attributes = response.attributes.unwrap();
    assert_eq!(attributes.id, s.sandbox);
    assert_eq!(
        attributes.metadata.unwrap(),
        s.pods.status(&s.sandbox).unwrap().metadata()
    );
    assert_eq!(attributes.labels["app"], "web");
    assert_eq!(attributes.annotations["note"], "original");
    assert!(response.windows.is_none());
    let linux = response.linux.unwrap();
    let cpu = linux.cpu.unwrap();
    let memory = linux.memory.unwrap();
    let process = linux.process.unwrap();
    assert!(cpu.timestamp > 0);
    assert_eq!(cpu.timestamp, memory.timestamp);
    assert_eq!(cpu.timestamp, process.timestamp);
    assert_eq!(cpu.usage_core_nano_seconds.unwrap().value, 500_000);
    assert_eq!(cpu.psi.unwrap().some.unwrap().total, 20_000);
    assert!(cpu.usage_nano_cores.is_none());
    assert_eq!(memory.usage_bytes.unwrap().value, 3000);
    assert_eq!(memory.working_set_bytes.unwrap().value, 2600);
    assert_eq!(memory.available_bytes.unwrap().value, 3400);
    assert!(
        memory.psi.is_none()
            && memory.rss_bytes.is_none()
            && memory.page_faults.is_none()
            && memory.major_page_faults.is_none()
    );
    assert_eq!(process.process_count.unwrap().value, 7);
    assert!(linux.network.is_none() && linux.io.is_none());
    assert_eq!(
        linux
            .containers
            .iter()
            .map(|c| c.attributes.as_ref().unwrap().id.clone())
            .collect::<Vec<_>>(),
        running
    );
    for stats in linux.containers {
        assert_eq!(
            stats.cpu.unwrap().usage_core_nano_seconds.unwrap().value,
            123_000
        );
    }
}

#[tokio::test]
async fn pod_stats_handles_absent_parent_and_collection_errors() {
    use crate::v1::{PodSandboxStatsRequest, runtime_service_server::RuntimeService};
    let request = |id: &str| {
        tonic::Request::new(PodSandboxStatsRequest {
            pod_sandbox_id: id.into(),
        })
    };
    let s = setup("pod-stats-no-parent", Fake::default()).await;
    let id = s
        .containers
        .create(&s.sandbox, &config("app", "nginx"), None)
        .await
        .unwrap();
    s.containers.start(&id).await.unwrap();
    let runtime = crate::runtime::Runtime::new(s.pods.clone(), s.containers.clone());
    let stats = runtime
        .pod_sandbox_stats(request(&s.sandbox))
        .await
        .unwrap()
        .into_inner()
        .stats
        .unwrap()
        .linux
        .unwrap();
    assert!(stats.cpu.is_none() && stats.memory.is_none() && stats.process.is_none());
    assert_eq!(stats.containers.len(), 1);
    for (id, code) in [
        ("", tonic::Code::InvalidArgument),
        ("missing", tonic::Code::NotFound),
    ] {
        assert_eq!(
            runtime
                .pod_sandbox_stats(request(id))
                .await
                .unwrap_err()
                .code(),
            code
        );
    }
    let s = setup_with_parent("pod-stats-read-error", Fake::default(), "/kubepods/missing").await;
    let runtime = crate::runtime::Runtime::new(s.pods.clone(), s.containers.clone());
    let error = runtime
        .pod_sandbox_stats(request(&s.sandbox))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::Internal);
    assert!(error.message().contains("Pod cgroup read failed"));
    let s = setup_with_parent(
        "pod-stats-container-error",
        Fake {
            fail_stats: true,
            ..Default::default()
        },
        "/kubepods/test",
    )
    .await;
    let id = s
        .containers
        .create(&s.sandbox, &config("app", "nginx"), None)
        .await
        .unwrap();
    s.containers.start(&id).await.unwrap();
    let runtime = crate::runtime::Runtime::new(s.pods.clone(), s.containers.clone());
    let error = runtime
        .pod_sandbox_stats(request(&s.sandbox))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::Internal);
    assert_eq!(error.message(), "cgroup read failed");
}

async fn add_stats_pod(pods: &Pods, name: &str, parent: &str) -> String {
    pods.run(
        &PodSandboxConfig {
            metadata: Some(PodSandboxMetadata {
                name: name.into(),
                uid: name.into(),
                namespace: "default".into(),
                attempt: 0,
            }),
            labels: [("app".into(), "web".into()), ("tier".into(), name.into())].into(),
            linux: Some(crate::v1::LinuxPodSandboxConfig {
                cgroup_parent: parent.into(),
                ..Default::default()
            }),
            ..Default::default()
        },
        "",
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn list_pod_stats_filters_all_sandbox_states_and_reuses_collection() {
    use crate::v1::{
        ListPodSandboxStatsRequest, PodSandboxStatsFilter, runtime_service_server::RuntimeService,
    };

    let s = setup_with_parent("list-pod-stats", Fake::default(), "/kubepods/test").await;
    let stopped = add_stats_pod(&s.pods, "stopped", "").await;
    let other = add_stats_pod(&s.pods, "other", "/kubepods/test").await;
    s.pods.stop(&stopped).await.unwrap();
    let running = s
        .containers
        .create(&s.sandbox, &config("app", "nginx"), None)
        .await
        .unwrap();
    s.containers.start(&running).await.unwrap();
    let foreign = s
        .containers
        .create(&other, &config("foreign", "nginx"), None)
        .await
        .unwrap();
    s.containers.start(&foreign).await.unwrap();
    let runtime = crate::runtime::Runtime::new(s.pods.clone(), s.containers.clone());
    let filter = |id: &str, labels: &[(&str, &str)]| {
        Some(PodSandboxStatsFilter {
            id: id.into(),
            label_selector: labels.iter().map(|&(k, v)| (k.into(), v.into())).collect(),
        })
    };
    let cases = [
        (None, vec![&s.sandbox, &stopped, &other]),
        (filter("", &[]), vec![&s.sandbox, &stopped, &other]),
        (filter(&s.sandbox, &[]), vec![&s.sandbox]),
        (filter(&s.sandbox[..16], &[]), vec![&s.sandbox]),
        (
            filter("", &[("app", "web")]),
            vec![&s.sandbox, &stopped, &other],
        ),
        (
            filter("", &[("app", "web"), ("tier", "stopped")]),
            vec![&stopped],
        ),
        (
            filter(&other, &[("app", "web"), ("tier", "other")]),
            vec![&other],
        ),
        (filter(&s.sandbox, &[("tier", "other")]), vec![]),
        (filter("", &[("app", "wrong"), ("tier", "other")]), vec![]),
        (filter("", &[("absent", "")]), vec![]),
        (filter("missing", &[]), vec![]),
    ];
    for (filter, mut expected) in cases {
        let result = runtime
            .list_pod_sandbox_stats(tonic::Request::new(ListPodSandboxStatsRequest {
                filter: filter.clone(),
            }))
            .await
            .unwrap()
            .into_inner();
        expected.sort();
        assert_eq!(
            result
                .stats
                .iter()
                .map(|s| &s.attributes.as_ref().unwrap().id)
                .collect::<Vec<_>>(),
            expected,
            "filter: {filter:?}"
        );
        for stats in result.stats {
            let attributes = stats.attributes.unwrap();
            let record = s.pods.status(&attributes.id).unwrap();
            assert_eq!(attributes.metadata.unwrap(), record.metadata());
            assert_eq!(
                attributes.labels,
                record.labels.into_iter().collect::<HashMap<_, _>>()
            );
            assert_eq!(
                attributes.annotations,
                record.annotations.into_iter().collect::<HashMap<_, _>>()
            );
            assert!(stats.windows.is_none());
            let linux = stats.linux.unwrap();
            assert!(linux.network.is_none() && linux.io.is_none());
            if attributes.id == stopped {
                assert!(linux.cpu.is_none() && linux.memory.is_none() && linux.process.is_none());
                assert!(linux.containers.is_empty());
            } else {
                let cpu = linux.cpu.unwrap();
                let memory = linux.memory.unwrap();
                let process = linux.process.unwrap();
                assert!(cpu.timestamp > 0);
                assert_eq!(cpu.timestamp, memory.timestamp);
                assert_eq!(cpu.timestamp, process.timestamp);
                assert_eq!(cpu.usage_core_nano_seconds.unwrap().value, 500_000);
                assert_eq!(memory.working_set_bytes.unwrap().value, 2600);
                assert_eq!(process.process_count.unwrap().value, 7);
                let [container] = linux.containers.as_slice() else {
                    panic!("expected one running container");
                };
                let expected = if attributes.id == s.sandbox {
                    &running
                } else {
                    &foreign
                };
                assert_eq!(&container.attributes.as_ref().unwrap().id, expected);
                assert_eq!(
                    container
                        .cpu
                        .as_ref()
                        .unwrap()
                        .usage_core_nano_seconds
                        .as_ref()
                        .unwrap()
                        .value,
                    123_000
                );
            }
        }
    }
}

#[tokio::test]
async fn list_pod_stats_propagates_only_matching_read_errors() {
    use crate::v1::{
        ListPodSandboxStatsRequest, PodSandboxStatsFilter, runtime_service_server::RuntimeService,
    };
    for (parent, fail_container, message) in [
        ("/kubepods/missing", false, "Pod cgroup read failed"),
        ("/kubepods/test", true, "cgroup read failed"),
    ] {
        let s = setup_with_parent(
            "list-pod-error",
            Fake {
                fail_stats: fail_container,
                ..Default::default()
            },
            parent,
        )
        .await;
        let healthy = add_stats_pod(&s.pods, "healthy", "").await;
        let id = s
            .containers
            .create(&s.sandbox, &config("app", "nginx"), None)
            .await
            .unwrap();
        s.containers.start(&id).await.unwrap();
        let runtime = crate::runtime::Runtime::new(s.pods.clone(), s.containers.clone());
        let response = runtime
            .list_pod_sandbox_stats(tonic::Request::new(ListPodSandboxStatsRequest {
                filter: Some(PodSandboxStatsFilter {
                    id: healthy.clone(),
                    ..Default::default()
                }),
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(response.stats.len(), 1);
        assert_eq!(response.stats[0].attributes.as_ref().unwrap().id, healthy);
        let error = runtime
            .list_pod_sandbox_stats(tonic::Request::new(ListPodSandboxStatsRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(error.code(), tonic::Code::Internal);
        assert!(error.message().contains(message));
    }
}

#[tokio::test]
async fn list_pod_stats_skips_sandbox_removed_during_collection() {
    use crate::v1::{ListPodSandboxStatsRequest, runtime_service_server::RuntimeService};
    // Both a successful read and a read failure must be discarded once removal
    // is confirmed. The other sandbox remains in the result.
    for parent in ["/kubepods/test", "/kubepods/missing"] {
        let s = setup_with_parent("list-pod-race", Fake::default(), parent).await;
        let kept = add_stats_pod(&s.pods, "kept", "").await;
        let entered = Arc::new(tokio::sync::Notify::new());
        let (resume, paused) = std::sync::mpsc::channel();
        *s.sandboxes.pause_stats.lock().unwrap() = Some((entered.clone(), paused));
        let runtime = crate::runtime::Runtime::new(s.pods.clone(), s.containers.clone());
        let list = tokio::spawn(async move {
            runtime
                .list_pod_sandbox_stats(tonic::Request::new(ListPodSandboxStatsRequest::default()))
                .await
        });
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .unwrap();
        s.pods.remove(&s.sandbox).await.unwrap();
        resume.send(()).unwrap();
        let response = list.await.unwrap().unwrap().into_inner();
        assert_eq!(response.stats.len(), 1);
        assert_eq!(response.stats[0].attributes.as_ref().unwrap().id, kept);
    }
}

#[tokio::test]
async fn update_resources_rpc_checks_id_state_and_backend_errors() {
    use crate::v1::runtime_service_server::RuntimeService;
    use crate::v1::{LinuxContainerResources, UpdateContainerResourcesRequest};
    let s = setup("update", Fake::default()).await;
    let id = s
        .containers
        .create(&s.sandbox, &config("app", "nginx"), None)
        .await
        .unwrap();
    let runtime = crate::runtime::Runtime::new(s.pods.clone(), s.containers.clone());
    let record = s.containers.record(&id).unwrap();
    let request = |id: &str, quota| {
        tonic::Request::new(UpdateContainerResourcesRequest {
            container_id: id.into(),
            linux: Some(LinuxContainerResources {
                cpu_quota: quota,
                ..Default::default()
            }),
            ..Default::default()
        })
    };
    for (target, quota, code) in [
        ("", 2000, tonic::Code::InvalidArgument),
        ("missing", 2000, tonic::Code::NotFound),
        (id.as_str(), -2, tonic::Code::InvalidArgument),
    ] {
        assert_eq!(
            runtime
                .update_container_resources(request(target, quota))
                .await
                .unwrap_err()
                .code(),
            code
        );
    }
    assert!(s.fake.updates.lock().unwrap().is_empty());
    runtime
        .update_container_resources(request(&id[..8], 2000))
        .await
        .unwrap();
    s.containers.start(&id).await.unwrap();
    runtime
        .update_container_resources(request(&id, -1))
        .await
        .unwrap();
    {
        let updates = s.fake.updates.lock().unwrap();
        assert_eq!(updates.len(), 2);
        assert_eq!(updates[0].0, id);
        assert_eq!(updates[0].1.cpu.as_ref().unwrap().quota, Some(2000));
        assert_eq!(updates[1].1.cpu.as_ref().unwrap().quota, Some(-1));
    }
    assert_eq!(s.containers.record(&id).unwrap(), record);
    s.containers.stop(&id, Duration::ZERO).await.unwrap();
    assert_eq!(
        runtime
            .update_container_resources(request(&id, 0))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::FailedPrecondition
    );
    s.containers.remove(&id).await.unwrap();
    assert_eq!(
        runtime
            .update_container_resources(request(&id, 0))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::NotFound
    );

    let s = setup(
        "update-fail",
        Fake {
            fail_update: true,
            ..Default::default()
        },
    )
    .await;
    let id = s
        .containers
        .create(&s.sandbox, &config("app", "nginx"), None)
        .await
        .unwrap();
    let runtime = crate::runtime::Runtime::new(s.pods.clone(), s.containers.clone());
    assert_eq!(
        runtime
            .update_container_resources(request(&id, 2000))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::Internal
    );
}

#[tokio::test]
async fn reopen_log_rpc_resolves_id_and_reports_writer_result() {
    use crate::v1::{ReopenContainerLogRequest, runtime_service_server::RuntimeService};
    let request = |id: &str| {
        tonic::Request::new(ReopenContainerLogRequest {
            container_id: id.into(),
        })
    };

    let s = setup("reopen", Fake::default()).await;
    let id = s
        .containers
        .create(&s.sandbox, &config("app", "nginx"), None)
        .await
        .unwrap();
    let runtime = crate::runtime::Runtime::new(s.pods.clone(), s.containers.clone());
    for (target, code) in [
        ("", tonic::Code::InvalidArgument),
        ("missing", tonic::Code::NotFound),
        (id.as_str(), tonic::Code::FailedPrecondition),
    ] {
        assert_eq!(
            runtime
                .reopen_container_log(request(target))
                .await
                .unwrap_err()
                .code(),
            code
        );
    }
    assert!(s.fake.reopened.lock().unwrap().is_empty());
    s.containers.start(&id).await.unwrap();
    let (first, second) = tokio::join!(
        runtime.reopen_container_log(request(&id[..8])),
        runtime.reopen_container_log(request(&id)),
    );
    first.unwrap();
    second.unwrap();
    assert_eq!(*s.fake.reopened.lock().unwrap(), [id.clone(), id.clone()]);
    s.containers.stop(&id, Duration::ZERO).await.unwrap();
    assert_eq!(
        runtime
            .reopen_container_log(request(&id))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::FailedPrecondition
    );
    s.containers.remove(&id).await.unwrap();
    assert_eq!(
        runtime
            .reopen_container_log(request(&id))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::NotFound
    );

    let s = setup(
        "reopen-fail",
        Fake {
            fail_reopen: true,
            ..Default::default()
        },
    )
    .await;
    let id = s
        .containers
        .create(&s.sandbox, &config("app", "nginx"), None)
        .await
        .unwrap();
    s.containers.start(&id).await.unwrap();
    let runtime = crate::runtime::Runtime::new(s.pods.clone(), s.containers.clone());
    let error = runtime
        .reopen_container_log(request(&id))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::Internal);
    assert!(error.message().contains("reopen failed"));
    assert!(s.fake.reopened.lock().unwrap().is_empty());
}
