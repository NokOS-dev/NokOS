//! Runs the nokctl program against the real nokd server on localhost.
//!
//! The server gets a fake power control that only records requests, so no test
//! can reboot this computer or signal its PID 1.

use std::fs::{self, Permissions};
use std::io;
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nok_telemetry::LogBuffer;
use nokd::boot::Recorder;
use nokd::pki::{self, Paths};
use nokd::power::{Action, Power};
use nokd::server;
use nokd::service::{Management, StreamSlots};
use tokio::net::TcpListener;
use tokio::sync::watch;

#[path = "../../nokd/src/test_pki.rs"]
mod test_pki;
use test_pki::{client_san, make_ca, make_cert};

const DEADLINE: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Default)]
struct FakePower {
    requests: Arc<Mutex<Vec<Action>>>,
}

impl Power for FakePower {
    fn request(&self, action: Action) -> io::Result<()> {
        self.requests.lock().unwrap().push(action);
        Ok(())
    }
}

struct Node {
    dir: PathBuf,
    port: u16,
    power: FakePower,
    logs: LogBuffer,
    stop: watch::Sender<bool>,
    server: tokio::task::JoinHandle<()>,
}

impl Node {
    /// Its certificate is valid for `localhost` only.
    async fn start(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("nokctl-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        make_ca(&dir, "ca");
        make_cert(&dir, "ca", "node", "serverAuth", "DNS:localhost");
        for role in ["reader", "operator", "admin"] {
            make_cert(&dir, "ca", role, "clientAuth", &client_san(role));
        }
        let tls = pki::load(&Paths {
            ca: dir.join("ca.crt"),
            cert: dir.join("node.crt"),
            key: dir.join("node.key"),
        })
        .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (stop, stopping) = watch::channel(false);
        let power = FakePower::default();
        let logs = LogBuffer::default();
        let boot = dir.join("boot");
        fs::create_dir_all(&boot).unwrap();
        fs::write(
            boot.join("init"),
            "init.start 400000000\nstate.done 880000000 disk\n",
        )
        .unwrap();
        let boot = Recorder::new(Some(boot), dir.join("fpdt"), "boot-1".into(), || {
            1_950_000_000
        });
        boot.record("network.up", "eth0 10.0.2.15/24");
        let service = Management {
            power: power.clone(),
            logs: logs.clone(),
            kmsg: dir.join("no-kmsg"),
            stopping: stopping.clone(),
            streams: StreamSlots::default(),
            boot: Arc::new(boot),
            containers: Arc::new(nokd::containers::Unsupported),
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
            logs,
            stop,
            server,
        }
    }

    fn command(&self, host: &str, identity: &str, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_nokctl"));
        cmd.current_dir(&self.dir)
            .args(["--node", &format!("{host}:{}", self.port)])
            .args(["--ca", "ca.crt"])
            .args(["--cert", &format!("{identity}.crt")])
            .args(["--key", &format!("{identity}.key")])
            .args(args)
            // Not a terminal, and safe default paths.
            .stdin(Stdio::null())
            .env("HOME", &self.dir);
        cmd
    }

    async fn nokctl(&self, identity: &str, args: &[&str]) -> Output {
        run(self.command("localhost", identity, args)).await
    }

    fn requests(&self) -> Vec<Action> {
        self.power.requests.lock().unwrap().clone()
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

async fn run(mut cmd: Command) -> Output {
    let running = tokio::task::spawn_blocking(move || cmd.output().unwrap());
    tokio::time::timeout(DEADLINE, running)
        .await
        .expect("nokctl did not end")
        .unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

/// Checks the exit code and returns the error message.
#[track_caller]
fn fails(output: &Output, code: i32) -> String {
    let error = String::from_utf8(output.stderr.clone()).unwrap();
    assert_eq!(output.status.code(), Some(code), "{error}");
    assert!(error.starts_with("nokctl: "), "{error}");
    error
}

#[track_caller]
fn succeeds(output: &Output) {
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn version_shows_client_and_node() {
    let node = Node::start("version").await;
    let output = node.nokctl("reader", &["version"]).await;
    succeeds(&output);
    let version = env!("CARGO_PKG_VERSION");
    assert_eq!(
        stdout(&output),
        format!("nokctl {version}\nnokd {version}\n")
    );
    node.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn boot_timeline_is_a_table() {
    let node = Node::start("timeline").await;
    let output = node.nokctl("reader", &["boot-timeline"]).await;
    succeeds(&output);
    assert_eq!(
        stdout(&output),
        "STAGE            AT    +DELTA  DETAIL\n\
         kernel      0.000 s\n\
         init.start  0.400 s  +0.400 s\n\
         state.done  0.880 s  +0.480 s  disk\n\
         network.up  1.950 s  +1.070 s  eth0 10.0.2.15/24\n\
         boot time unknown: the node clock is not synchronized, boot id boot-1\n"
    );
    node.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn version_without_node_needs_no_certificates() {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_nokctl"));
    cmd.arg("version").env_remove("HOME");
    succeeds(&run(cmd).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn missing_or_exposed_files_are_refused() {
    let node = Node::start("files").await;
    let output = node.nokctl("nobody", &["version"]).await;
    assert!(fails(&output, 2).contains("nobody.crt"));

    let key = node.dir.join("reader.key");
    fs::set_permissions(key, Permissions::from_mode(0o644)).unwrap();
    let output = node.nokctl("reader", &["version"]).await;
    assert!(fails(&output, 2).contains("owner only"));
    node.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn node_refuses_a_certificate_of_another_ca() {
    let node = Node::start("otherclient").await;
    make_ca(&node.dir, "other");
    let san = client_san("admin");
    make_cert(&node.dir, "other", "stranger", "clientAuth", &san);
    let output = node.nokctl("stranger", &["reboot", "--yes"]).await;
    fails(&output, 3);
    assert!(node.requests().is_empty());
    node.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn nokctl_refuses_a_node_of_another_ca() {
    let node = Node::start("otherserver").await;
    make_ca(&node.dir, "other");
    // nokctl now trusts another CA than the one that signed the node.
    fs::copy(node.dir.join("other.crt"), node.dir.join("ca.crt")).unwrap();
    let output = node.nokctl("operator", &["reboot", "--yes"]).await;
    let error = fails(&output, 3);
    assert!(error.contains("certificate"), "{error}");
    assert!(node.requests().is_empty());
    node.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn nokctl_refuses_a_node_with_another_name() {
    let node = Node::start("name").await;
    let output = run(node.command("127.0.0.1", "operator", &["reboot", "--yes"])).await;
    let error = fails(&output, 3);
    assert!(error.contains("not valid for"), "{error}");
    assert!(node.requests().is_empty());
    node.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn reader_cannot_reboot_or_power_off() {
    let node = Node::start("role").await;
    for command in ["reboot", "poweroff"] {
        let output = node.nokctl("reader", &[command, "--yes"]).await;
        assert!(fails(&output, 4).contains("Operator"));
    }
    assert!(node.requests().is_empty());
    node.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn changes_need_confirmation_and_reach_the_node_once() {
    let node = Node::start("changes").await;
    for command in ["reboot", "poweroff"] {
        let output = node.nokctl("operator", &[command]).await;
        assert!(fails(&output, 2).contains("--yes"));
    }
    assert!(node.requests().is_empty());

    for command in ["reboot", "poweroff"] {
        succeeds(&node.nokctl("operator", &[command, "--yes"]).await);
    }
    assert_eq!(node.requests(), [Action::Reboot, Action::PowerOff]);
    node.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn logs_are_printed_without_control_characters() {
    let node = Node::start("logs").await;
    for line in ["one", "two", "\x1b[31mthree\u{202e}"] {
        node.logs.push(line);
    }
    let output = node
        .nokctl("reader", &["logs", "nokd", "--tail", "2"])
        .await;
    succeeds(&output);
    assert_eq!(stdout(&output), "two\n\\u{1b}[31mthree\\u{202e}\n");

    // This server has no kernel log.
    let output = node.nokctl("reader", &["logs", "kernel"]).await;
    assert!(fails(&output, 1).contains("kernel log"));
    node.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn following_prints_new_lines_until_the_node_stops() {
    let node = Node::start("follow").await;
    node.logs.push("old");
    let cmd = node.command("localhost", "reader", &["logs", "nokd", "--follow"]);
    let following = tokio::spawn(run(cmd));
    tokio::time::sleep(Duration::from_secs(2)).await;
    node.logs.push("new");
    tokio::time::sleep(Duration::from_secs(2)).await;
    node.stop().await;
    let output = following.await.unwrap();
    assert_eq!(stdout(&output), "old\nnew\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn unreachable_and_silent_nodes_end_with_an_error() {
    let node = Node::start("silent").await;
    // A port that was just closed.
    let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = closed.local_addr().unwrap();
    drop(closed);
    let with_port = |address: SocketAddr| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_nokctl"));
        cmd.current_dir(&node.dir)
            .args(["--node", &format!("localhost:{}", address.port())])
            .args(["--ca", "ca.crt", "--cert", "reader.crt"])
            .args(["--key", "reader.key", "version"]);
        cmd
    };
    let error = fails(&run(with_port(address)).await, 3);
    assert!(error.contains("cannot connect"), "{error}");

    // Accepts connections but never answers.
    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = silent.local_addr().unwrap();
    let error = fails(&run(with_port(address)).await, 5);
    assert!(error.contains("no answer"), "{error}");
    node.stop().await;
}

/// The node of this test runs no containers; what matters is who may ask.
#[tokio::test(flavor = "multi_thread")]
async fn container_commands_need_admin_to_change() {
    let node = Node::start("containers").await;
    let output = node.nokctl("reader", &["ps"]).await;
    succeeds(&output);
    assert!(stdout(&output).starts_with("CONTAINER  IMAGE  STATUS  PID  COMMAND"));
    for change in [
        &["pull", "busybox"][..],
        &["run", "busybox", "sh"],
        &["stop", "a"],
        &["rm", "a"],
    ] {
        for identity in ["reader", "operator"] {
            let error = fails(&node.nokctl(identity, change).await, 4);
            assert!(error.contains("needs role Admin"), "{change:?}: {error}");
        }
        let error = fails(&node.nokctl("admin", change).await, 1);
        assert!(
            error.contains("cannot run containers"),
            "{change:?}: {error}"
        );
    }
    let error = fails(&node.nokctl("reader", &["logs", "a"]).await, 1);
    assert!(error.contains("cannot run containers"), "{error}");
    node.stop().await;
}
