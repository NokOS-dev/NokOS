//! Management API over real TLS on localhost. Certificates are made with the
//! openssl command for each test and never stored in the repository.

use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nok_api::v1::management_service_client::ManagementServiceClient;
use nok_api::v1::{
    GetBootTimelineRequest, GetVersionRequest, LogSource, PowerOffRequest, RebootRequest,
    StreamLogsRequest,
};
use nok_common::boot::stage;
use nok_telemetry::LogBuffer;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tonic::Code;
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Endpoint, Identity};

use crate::boot::Recorder;
use crate::pki::{self, Paths};
use crate::power::{Action, Power};
use crate::server;
use crate::service::{Management, StreamSlots};
use crate::test_pki::{client_san, make_ca, make_cert};

mod containers;

const DEADLINE: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Default)]
struct FakePower {
    requests: Arc<Mutex<Vec<Action>>>,
    fails: bool,
}

impl Power for FakePower {
    fn request(&self, action: Action) -> io::Result<()> {
        if self.fails {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        self.requests.lock().unwrap().push(action);
        Ok(())
    }
}

struct Node {
    dir: PathBuf,
    port: u16,
    power: FakePower,
    containers: Arc<containers::FakeContainers>,
    logs: LogBuffer,
    stop: watch::Sender<bool>,
    server: tokio::task::JoinHandle<()>,
}

impl Node {
    async fn start(tag: &str, power: FakePower) -> Self {
        let dir = std::env::temp_dir().join(format!("nokd-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        make_ca(&dir, "ca");
        make_cert(&dir, "ca", "node", "serverAuth", "DNS:localhost");
        let tls = pki::load(&Paths {
            ca: dir.join("ca.crt"),
            cert: dir.join("node.crt"),
            key: dir.join("node.key"),
        })
        .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (stop, stopping) = watch::channel(false);
        let logs = LogBuffer::default();
        let boot = dir.join("boot");
        fs::create_dir_all(&boot).unwrap();
        fs::write(boot.join("init"), "init.start 400000000\n").unwrap();
        let boot = Recorder::new(Some(boot), dir.join("fpdt"), "boot-1".into(), || {
            900_000_000
        });
        boot.record(stage::NOKD_START, "test");
        let fake = Arc::new(containers::FakeContainers::default());
        let service = Management {
            power: power.clone(),
            logs: logs.clone(),
            kmsg: dir.join("no-kmsg"),
            stopping: stopping.clone(),
            streams: StreamSlots::default(),
            boot: Arc::new(boot),
            containers: fake.clone(),
        };
        let server = tokio::spawn(async move {
            server::serve(listener, tls, service, stopping)
                .await
                .unwrap();
        });
        Self {
            dir,
            port,
            power,
            containers: fake,
            logs,
            stop,
            server,
        }
    }

    /// Makes a client certificate; returns its name.
    fn client_cert(&self, role: &str) -> String {
        make_cert(&self.dir, "ca", role, "clientAuth", &client_san(role));
        role.to_owned()
    }

    async fn connect(
        &self,
        identity: Option<&str>,
    ) -> Result<ManagementServiceClient<Channel>, tonic::transport::Error> {
        let pem = |name: String| fs::read(self.dir.join(name)).unwrap();
        let mut tls = ClientTlsConfig::new()
            .domain_name("localhost")
            .ca_certificate(Certificate::from_pem(pem("ca.crt".into())));
        if let Some(name) = identity {
            let (crt, key) = (pem(format!("{name}.crt")), pem(format!("{name}.key")));
            tls = tls.identity(Identity::from_pem(crt, key));
        }
        let channel = Endpoint::from_shared(format!("https://127.0.0.1:{}", self.port))?
            .timeout(DEADLINE)
            .connect_timeout(DEADLINE)
            .tls_config(tls)?
            .connect()
            .await?;
        Ok(ManagementServiceClient::new(channel))
    }

    /// Whether TLS lets this client make a request. With TLS 1.3 a client learns
    /// only after connecting that its certificate was refused.
    async fn reachable(&self, identity: Option<&str>) -> bool {
        match self.connect(identity).await {
            Ok(mut client) => client.get_version(GetVersionRequest {}).await.is_ok(),
            Err(_) => false,
        }
    }

    async fn stop(self) {
        self.stop.send(true).unwrap();
        tokio::time::timeout(DEADLINE, self.server)
            .await
            .expect("server did not stop")
            .unwrap();
        fs::remove_dir_all(&self.dir).unwrap();
    }
}

#[tokio::test]
async fn valid_certificate_is_accepted() {
    let node = Node::start("valid", FakePower::default()).await;
    let reader = node.client_cert("reader");
    let mut client = node.connect(Some(&reader)).await.unwrap();
    let version = client.get_version(GetVersionRequest {}).await.unwrap();
    assert_eq!(version.into_inner().version, env!("CARGO_PKG_VERSION"));
    node.stop().await;
}

#[tokio::test]
async fn clients_without_a_trusted_certificate_are_refused() {
    let node = Node::start("untrusted", FakePower::default()).await;
    assert!(!node.reachable(None).await, "no certificate");

    make_ca(&node.dir, "other");
    make_cert(
        &node.dir,
        "other",
        "stranger",
        "clientAuth",
        &client_san("admin"),
    );
    assert!(!node.reachable(Some("stranger")).await, "other CA");

    make_cert(
        &node.dir,
        "ca",
        "server-only",
        "serverAuth",
        &client_san("admin"),
    );
    assert!(!node.reachable(Some("server-only")).await, "wrong usage");

    // The same checks let a good certificate in.
    let admin = node.client_cert("admin");
    assert!(node.reachable(Some(&admin)).await);
    node.stop().await;
}

#[tokio::test]
async fn plaintext_is_refused() {
    let node = Node::start("plain", FakePower::default()).await;
    let mut stream = TcpStream::connect(("127.0.0.1", node.port)).await.unwrap();
    let _ = stream.write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n").await;
    let mut answer = Vec::new();
    let read = tokio::time::timeout(DEADLINE, stream.read_to_end(&mut answer)).await;
    read.expect("the server must close the connection").ok();
    // At most a TLS alert (record type 21), never HTTP.
    assert!(
        answer.is_empty() || answer[0] == 21,
        "unexpected answer {answer:?}"
    );
    node.stop().await;
}

#[tokio::test]
async fn certificate_without_role_is_refused() {
    let node = Node::start("norole", FakePower::default()).await;
    make_cert(
        &node.dir,
        "ca",
        "norole",
        "clientAuth",
        "URI:urn:nokos:user:kim",
    );
    let mut client = node.connect(Some("norole")).await.unwrap();
    let error = client.get_version(GetVersionRequest {}).await.unwrap_err();
    assert_eq!(error.code(), Code::Unauthenticated);
    let error = client.reboot(RebootRequest {}).await.unwrap_err();
    assert_eq!(error.code(), Code::Unauthenticated);
    let error = client
        .get_boot_timeline(GetBootTimelineRequest {})
        .await
        .unwrap_err();
    assert_eq!(error.code(), Code::Unauthenticated);
    assert!(node.power.requests.lock().unwrap().is_empty());
    node.stop().await;
}

#[tokio::test]
async fn readers_get_the_boot_timeline() {
    let node = Node::start("timeline", FakePower::default()).await;
    let reader = node.client_cert("reader");
    let mut client = node.connect(Some(&reader)).await.unwrap();
    let timeline = client
        .get_boot_timeline(GetBootTimelineRequest {})
        .await
        .unwrap()
        .into_inner();
    assert_eq!(timeline.boot_id, "boot-1");
    let stages: Vec<_> = timeline
        .stages
        .iter()
        .map(|s| (s.name.as_str(), s.since_boot_ns, s.detail.as_str()))
        .collect();
    assert_eq!(
        stages,
        [
            ("kernel", 0, ""),
            ("init.start", 400_000_000, ""),
            ("nokd.start", 900_000_000, "test"),
        ]
    );
    assert!(!timeline.clock_synchronized);
    assert!(timeline.boot_unix_ns > 0);
    node.stop().await;
}

#[tokio::test]
async fn reader_cannot_change_anything() {
    let node = Node::start("reader", FakePower::default()).await;
    let reader = node.client_cert("reader");
    let mut client = node.connect(Some(&reader)).await.unwrap();
    let error = client.reboot(RebootRequest {}).await.unwrap_err();
    assert_eq!(error.code(), Code::PermissionDenied);
    let error = client.power_off(PowerOffRequest {}).await.unwrap_err();
    assert_eq!(error.code(), Code::PermissionDenied);
    assert!(node.power.requests.lock().unwrap().is_empty());
    node.stop().await;
}

#[tokio::test]
async fn operator_and_admin_can_reboot_and_power_off() {
    let node = Node::start("operator", FakePower::default()).await;
    for role in ["operator", "admin"] {
        let name = node.client_cert(role);
        let mut client = node.connect(Some(&name)).await.unwrap();
        client.reboot(RebootRequest {}).await.unwrap();
        client.power_off(PowerOffRequest {}).await.unwrap();
    }
    let expected = [Action::Reboot, Action::PowerOff].repeat(2);
    assert_eq!(*node.power.requests.lock().unwrap(), expected);
    node.stop().await;
}

#[tokio::test]
async fn failed_reboot_is_reported() {
    let power = FakePower {
        fails: true,
        ..FakePower::default()
    };
    let node = Node::start("fails", power).await;
    let operator = node.client_cert("operator");
    let mut client = node.connect(Some(&operator)).await.unwrap();
    let error = client.reboot(RebootRequest {}).await.unwrap_err();
    assert_eq!(error.code(), Code::Internal);
    node.stop().await;
}

#[tokio::test]
async fn logs_are_validated_streamed_and_end_with_the_server() {
    let node = Node::start("logs", FakePower::default()).await;
    let reader = node.client_cert("reader");
    let mut client = node.connect(Some(&reader)).await.unwrap();
    let request = |source, tail_lines, follow| StreamLogsRequest {
        source,
        tail_lines,
        follow,
    };
    let nokd = LogSource::Nokd as i32;

    for bad in [
        request(0, 1, false),
        request(99, 1, false),
        request(nokd, 10_001, false),
    ] {
        let error = client.stream_logs(bad).await.unwrap_err();
        assert_eq!(error.code(), Code::InvalidArgument);
    }
    let kernel = request(LogSource::Kernel as i32, 1, false);
    let error = client.stream_logs(kernel).await.unwrap_err();
    assert_eq!(error.code(), Code::Unavailable);

    for line in ["one", "two", "three"] {
        node.logs.push(line);
    }
    let mut stream = client
        .stream_logs(request(nokd, 2, false))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(stream.message().await.unwrap().unwrap().line, "two");
    assert_eq!(stream.message().await.unwrap().unwrap().line, "three");
    assert!(stream.message().await.unwrap().is_none());

    let mut stream = client
        .stream_logs(request(nokd, 1, true))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(stream.message().await.unwrap().unwrap().line, "three");
    node.logs.push("four");
    assert_eq!(stream.message().await.unwrap().unwrap().line, "four");

    // An open stream must not keep the server from stopping.
    node.stop().await;
    assert!(matches!(stream.message().await, Ok(None) | Err(_)));
}

#[tokio::test]
async fn open_streams_are_limited() {
    let node = Node::start("streams", FakePower::default()).await;
    let reader = node.client_cert("reader");
    let mut client = node.connect(Some(&reader)).await.unwrap();
    let request = StreamLogsRequest {
        source: LogSource::Nokd as i32,
        tail_lines: 1,
        follow: true,
    };
    let mut open = Vec::new();
    for _ in 0..4 {
        open.push(client.stream_logs(request).await.unwrap());
    }
    let error = client.stream_logs(request).await.unwrap_err();
    assert_eq!(error.code(), Code::ResourceExhausted);
    // Closing a stream makes room again.
    open.clear();
    let mut reopened = false;
    for _ in 0..50 {
        if client.stream_logs(request).await.is_ok() {
            reopened = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(reopened);
    node.stop().await;
}
