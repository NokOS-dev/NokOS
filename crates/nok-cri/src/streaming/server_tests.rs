use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;
use crate::containers::NoContainers;
use crate::sandbox::NoSandboxes;

async fn start() -> Arc<Streaming> {
    let pods =
        Arc::new(Pods::open("/nonexistent/nok-cri-sandboxes", Arc::new(NoSandboxes)).unwrap());
    let containers = Arc::new(
        Containers::open(
            "/nonexistent/nok-cri-containers",
            Arc::new(NoContainers),
            Arc::clone(&pods),
        )
        .unwrap(),
    );
    let (streaming, listener) = Streaming::bind(containers, pods).await.unwrap();
    let streaming_for_server = Arc::clone(&streaming);
    let (stop, stopping) = watch::channel(false);
    tokio::spawn(async move {
        // Kept for the test's life: a dropped sender stops the server.
        let _stop = stop;
        serve(listener, streaming_for_server, stopping).await;
    });
    streaming
}

fn forward() -> Request {
    Request::PortForward {
        sandbox_id: "pod".to_owned(),
        ports: Vec::new(),
    }
}

/// Sends a request for `url` and returns the status line and headers.
async fn ask(url: &str, headers: &str) -> String {
    let rest = url.strip_prefix("http://").unwrap();
    let (address, path) = rest.split_once('/').unwrap();
    let mut tcp = tokio::net::TcpStream::connect(address).await.unwrap();
    let request = format!("POST /{path} HTTP/1.1\r\nHost: {address}\r\n{headers}\r\n");
    tcp.write_all(request.as_bytes()).await.unwrap();
    let mut buf = vec![0u8; 4096];
    let n = tcp.read(&mut buf).await.unwrap();
    String::from_utf8_lossy(&buf[..n]).into_owned()
}

const UPGRADE_HEADERS: &str =
    "Connection: Upgrade\r\nUpgrade: SPDY/3.1\r\nX-Stream-Protocol-Version: portforward.k8s.io\r\n";

#[tokio::test]
async fn urls_are_local_and_carry_the_kind() {
    let streaming = start().await;
    let url = streaming.url(forward()).unwrap();
    assert!(url.starts_with("http://127.0.0.1:"), "{url}");
    assert!(url.contains("/portforward/"), "{url}");
}

#[tokio::test]
async fn a_token_upgrades_once() {
    let streaming = start().await;
    let url = streaming.url(forward()).unwrap();
    let first = ask(&url, UPGRADE_HEADERS).await;
    assert!(first.starts_with("HTTP/1.1 101"), "{first}");
    assert!(
        first
            .to_ascii_lowercase()
            .contains("x-stream-protocol-version: portforward.k8s.io")
    );
    let again = ask(&url, UPGRADE_HEADERS).await;
    assert!(again.starts_with("HTTP/1.1 404"), "{again}");
}

#[tokio::test]
async fn the_kind_must_match_the_token() {
    let streaming = start().await;
    let url = streaming
        .url(forward())
        .unwrap()
        .replace("/portforward/", "/exec/");
    let reply = ask(&url, UPGRADE_HEADERS).await;
    assert!(reply.starts_with("HTTP/1.1 404"), "{reply}");
}

#[tokio::test]
async fn only_spdy_upgrades() {
    let streaming = start().await;
    let url = streaming.url(forward()).unwrap();
    let reply = ask(&url, "Connection: Upgrade\r\nUpgrade: websocket\r\n").await;
    assert!(reply.starts_with("HTTP/1.1 400"), "{reply}");
}

#[tokio::test]
async fn an_unknown_protocol_is_refused_with_ours() {
    let streaming = start().await;
    let url = streaming.url(forward()).unwrap();
    let headers = "Connection: Upgrade\r\nUpgrade: SPDY/3.1\r\nX-Stream-Protocol-Version: v5.channel.k8s.io\r\n";
    let reply = ask(&url, headers).await;
    assert!(reply.starts_with("HTTP/1.1 403"), "{reply}");
    assert!(
        reply
            .to_ascii_lowercase()
            .contains("x-accepted-stream-protocol-versions: portforward.k8s.io"),
        "{reply}"
    );
}
