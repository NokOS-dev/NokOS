//! `portforward.k8s.io` over a SPDY session, as kubelet's cri-streaming
//! server speaks it: for each forwarded connection the client opens an
//! error stream and a data stream with the same `requestID` and `port`
//! headers. The server connects to the port in the Pod's network and
//! copies both ways; a failure is text on the error stream.

use std::collections::HashMap;
use std::sync::Arc;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;

use super::spdy::{Incoming, Sender, header, session::MAX_STREAMS};

pub const PROTOCOL: &str = "portforward.k8s.io";

/// Connects to a port on 127.0.0.1 in the Pod's network. Blocks.
pub type Connect = Arc<dyn Fn(u16) -> Result<std::net::TcpStream, String> + Send + Sync>;

/// Half of a pair, waiting for the other.
#[derive(Debug, Default)]
struct Pair {
    error: Option<Incoming>,
    data: Option<Incoming>,
}

/// The pair a stream belongs to; clients that send no `requestID` number
/// the data stream two after the error stream (as kubelet reads them).
fn request_id(stream: &Incoming) -> String {
    if let Some(id) = header(&stream.headers, "requestid") {
        return id.to_owned();
    }
    match header(&stream.headers, "streamtype") {
        Some("data") => stream.id.saturating_sub(2).to_string(),
        _ => stream.id.to_string(),
    }
}

/// The port of a stream, if it is one that may be forwarded.
fn port(stream: &Incoming, allowed: &[u16]) -> Result<u16, String> {
    let text = header(&stream.headers, "port").ok_or("no port header")?;
    let port = text
        .parse::<u16>()
        .ok()
        .filter(|p| *p != 0)
        .ok_or_else(|| format!("invalid port {text:?}"))?;
    if !allowed.is_empty() && !allowed.contains(&port) {
        return Err(format!("port {port} was not asked for"));
    }
    Ok(port)
}

/// Serves the session until the client closes it. `allowed` limits the
/// ports when not empty.
pub async fn serve(
    tx: Sender,
    mut new: mpsc::Receiver<Incoming>,
    allowed: Vec<u16>,
    connect: Connect,
) {
    let mut pairs: HashMap<String, Pair> = HashMap::new();
    while let Some(stream) = new.recv().await {
        let request = request_id(&stream);
        if !pairs.contains_key(&request) && pairs.len() >= MAX_STREAMS / 2 {
            tx.fin(stream.id).await;
            continue;
        }
        let pair = pairs.entry(request.clone()).or_default();
        match header(&stream.headers, "streamtype") {
            Some("error") => pair.error = Some(stream),
            Some("data") => pair.data = Some(stream),
            other => {
                tracing::debug!("portforward: stream type {other:?}");
                tx.fin(stream.id).await;
                continue;
            }
        }
        if pair.error.is_some()
            && pair.data.is_some()
            && let Some(Pair {
                error: Some(error),
                data: Some(data),
            }) = pairs.remove(&request)
        {
            let port = port(&data, &allowed);
            tokio::spawn(forward(tx.clone(), error, data, port, Arc::clone(&connect)));
        }
    }
}

async fn forward(
    tx: Sender,
    error: Incoming,
    mut data: Incoming,
    port: Result<u16, String>,
    connect: Connect,
) {
    let connected = match port {
        Ok(port) => tokio::task::spawn_blocking(move || connect(port))
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r)
            .and_then(|tcp| {
                tcp.set_nonblocking(true).map_err(|e| e.to_string())?;
                TcpStream::from_std(tcp).map_err(|e| e.to_string())
            })
            .map_err(|e| format!("error forwarding port {port} to the Pod: {e}")),
        Err(e) => Err(e),
    };
    let tcp = match connected {
        Ok(tcp) => tcp,
        Err(message) => {
            tx.data(error.id, message.as_bytes()).await;
            tx.fin(error.id).await;
            tx.fin(data.id).await;
            return;
        }
    };
    let (mut from_pod, mut to_pod) = tcp.into_split();
    let mut incoming = data.take_data();
    let upload = tokio::spawn(async move {
        while let Some(chunk) = incoming.recv().await {
            if to_pod.write_all(&chunk).await.is_err() {
                break;
            }
        }
        // The client closed its half: so does the Pod's side.
        let _ = to_pod.shutdown().await;
    });
    let mut buf = vec![0u8; 32 * 1024];
    while let Ok(n @ 1..) = from_pod.read(&mut buf).await {
        if !tx.data(data.id, &buf[..n]).await {
            break;
        }
    }
    tx.fin(data.id).await;
    let _ = upload.await;
    tx.fin(error.id).await;
}

#[cfg(test)]
#[path = "portforward_tests.rs"]
mod tests;
