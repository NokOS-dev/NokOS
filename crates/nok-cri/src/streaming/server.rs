//! The streaming server on 127.0.0.1 (ADR-018): `/<kind>/<token>` takes a
//! one-time token, upgrades the connection to SPDY/3.1 with the agreed
//! subprotocol and serves exec, attach or port forwarding on it. Paths
//! carry tokens, so they are never logged.

use std::convert::Infallible;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;

use bytes::Bytes;
use http_body_util::Full;
use hyper::body::Incoming as Body;
use hyper::header::{CONNECTION, HeaderValue, UPGRADE};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request as HttpRequest, Response, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, watch};
use tonic::Status;

use super::attach::{self, Target};
use super::remotecommand::{self, Wanted};
use super::spdy;
use super::tokens::{Request, Tokens};
use super::{exec, portforward};
use crate::containers::Containers;
use crate::sandbox::Pods;

const SPDY: &str = "SPDY/3.1";
const PROTOCOL_HEADER: &str = "x-stream-protocol-version";
const ACCEPTED_HEADER: &str = "x-accepted-stream-protocol-versions";
/// Sessions at once; more are refused until one ends.
pub const MAX_SESSIONS: usize = 128;

/// The streaming server's state: pending tokens and what sessions reach.
#[derive(Debug)]
pub struct Streaming {
    tokens: Tokens,
    base: String,
    containers: Arc<Containers>,
    pods: Arc<Pods>,
    sessions: Arc<Semaphore>,
}

impl Streaming {
    /// Listens on a random port of 127.0.0.1.
    pub async fn bind(
        containers: Arc<Containers>,
        pods: Arc<Pods>,
    ) -> io::Result<(Arc<Self>, TcpListener)> {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await?;
        let address = listener.local_addr()?;
        let streaming = Arc::new(Self {
            tokens: Tokens::new(),
            base: format!("http://{address}"),
            containers,
            pods,
            sessions: Arc::new(Semaphore::new(MAX_SESSIONS)),
        });
        Ok((streaming, listener))
    }

    /// The one-time URL for `request`.
    pub fn url(&self, request: Request) -> Result<String, Status> {
        let kind = request.kind();
        let token = self
            .tokens
            .insert(request)
            .map_err(|e| Status::resource_exhausted(e.to_string()))?;
        Ok(format!("{}/{kind}/{token}", self.base))
    }

    pub fn containers(&self) -> &Arc<Containers> {
        &self.containers
    }

    pub fn pods(&self) -> &Arc<Pods> {
        &self.pods
    }
}

/// Serves connections until `stopping` becomes true. Sessions that are
/// running end with the process.
pub async fn serve(
    listener: TcpListener,
    streaming: Arc<Streaming>,
    mut stopping: watch::Receiver<bool>,
) {
    tracing::info!("streaming server listening on {}", streaming.base);
    loop {
        let accepted = tokio::select! {
            accepted = listener.accept() => accepted,
            _ = stopping.wait_for(|stop| *stop) => return,
        };
        let (tcp, _) = match accepted {
            Ok(accepted) => accepted,
            Err(e) => {
                tracing::warn!("streaming: accept: {e}");
                continue;
            }
        };
        let streaming = Arc::clone(&streaming);
        tokio::spawn(async move {
            let service = service_fn(move |req| handle(req, Arc::clone(&streaming)));
            if let Err(e) = http1::Builder::new()
                .serve_connection(TokioIo::new(tcp), service)
                .with_upgrades()
                .await
            {
                tracing::debug!("streaming: connection: {e}");
            }
        });
    }
}

fn reply(code: StatusCode, message: &str) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(Bytes::from(format!("{message}\n"))));
    *response.status_mut() = code;
    response
}

/// The subprotocol a kind of request speaks.
fn protocol(request: &Request) -> &'static str {
    match request {
        Request::PortForward { .. } => portforward::PROTOCOL,
        _ => remotecommand::PROTOCOL,
    }
}

/// Whether the client offers `wanted` among its protocol headers.
fn offers(req: &HttpRequest<Body>, wanted: &str) -> bool {
    req.headers()
        .get_all(PROTOCOL_HEADER)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|p| p.trim() == wanted)
}

async fn handle(
    mut req: HttpRequest<Body>,
    streaming: Arc<Streaming>,
) -> Result<Response<Full<Bytes>>, Infallible> {
    let path = req.uri().path().trim_start_matches('/').to_owned();
    let Some((kind, token)) = path.split_once('/') else {
        return Ok(reply(StatusCode::NOT_FOUND, "not found"));
    };
    let Some(request) = streaming.tokens.take(token) else {
        return Ok(reply(
            StatusCode::NOT_FOUND,
            "unknown, used or expired token",
        ));
    };
    if request.kind() != kind {
        return Ok(reply(StatusCode::NOT_FOUND, "not found"));
    }
    let upgrade = req
        .headers()
        .get(UPGRADE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if !upgrade.eq_ignore_ascii_case(SPDY) {
        return Ok(reply(
            StatusCode::BAD_REQUEST,
            "only SPDY/3.1 upgrades are served",
        ));
    }
    let wanted = protocol(&request);
    if !offers(&req, wanted) {
        let mut response = reply(StatusCode::FORBIDDEN, "no common stream protocol");
        response
            .headers_mut()
            .insert(ACCEPTED_HEADER, HeaderValue::from_static(wanted));
        return Ok(response);
    }
    let Ok(permit) = Arc::clone(&streaming.sessions).try_acquire_owned() else {
        return Ok(reply(
            StatusCode::SERVICE_UNAVAILABLE,
            "too many streaming sessions",
        ));
    };
    let upgrading = hyper::upgrade::on(&mut req);
    tokio::spawn(async move {
        let _permit = permit;
        let kind = request.kind();
        match upgrading.await {
            Ok(io) => session(TokioIo::new(io), request, &streaming).await,
            Err(e) => tracing::debug!("streaming: {kind}: upgrade: {e}"),
        }
    });
    let mut response = reply(StatusCode::SWITCHING_PROTOCOLS, "");
    *response.body_mut() = Full::new(Bytes::new());
    let headers = response.headers_mut();
    headers.insert(CONNECTION, HeaderValue::from_static("Upgrade"));
    headers.insert(UPGRADE, HeaderValue::from_static(SPDY));
    headers.insert(PROTOCOL_HEADER, HeaderValue::from_static(wanted));
    Ok(response)
}

async fn session<IO>(io: IO, request: Request, streaming: &Streaming)
where
    IO: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + 'static,
{
    let (tx, mut new) = spdy::start(io);
    match request {
        Request::Exec(r) => {
            let wanted = Wanted {
                stdin: r.stdin,
                stdout: r.stdout,
                stderr: r.stderr,
                tty: r.tty,
            };
            let mut streams =
                match remotecommand::accept(&mut new, wanted, remotecommand::STREAMS_TIMEOUT).await
                {
                    Ok(streams) => streams,
                    Err(e) => {
                        tracing::debug!("streaming: exec: {e}");
                        return;
                    }
                };
            let Some(prepared) = exec::prepare(
                &mut new,
                streaming
                    .containers
                    .exec_command(&r.container_id, r.cmd, r.tty),
            )
            .await
            else {
                return;
            };
            let code = match prepared {
                Ok(command) => exec::run(&tx, &mut new, &mut streams, command, r.tty).await,
                Err(status) => Err(status.message().to_owned()),
            };
            if let Err(e) = &code {
                tracing::warn!(container = %r.container_id, "exec: {e}");
            }
            remotecommand::finish(&tx, &streams, code).await;
        }
        Request::Attach(r) => {
            let wanted = Wanted {
                stdin: r.stdin,
                stdout: r.stdout,
                stderr: r.stderr,
                tty: r.tty,
            };
            let mut streams =
                match remotecommand::accept(&mut new, wanted, remotecommand::STREAMS_TIMEOUT).await
                {
                    Ok(streams) => streams,
                    Err(e) => {
                        tracing::debug!("streaming: attach: {e}");
                        return;
                    }
                };
            let code = match attach_target(streaming, &r.container_id) {
                Ok(target) => attach::run(&tx, &mut new, &mut streams, target).await,
                Err(status) => Err(status.message().to_owned()),
            };
            remotecommand::finish(&tx, &streams, code).await;
        }
        Request::PortForward { sandbox_id, ports } => match streaming.pods.connector(&sandbox_id) {
            Ok((_, connect)) => portforward::serve(tx, new, ports, connect).await,
            Err(status) => {
                tracing::warn!(sandbox = %sandbox_id, "portforward: {}", status.message());
                tx.go_away().await;
            }
        },
    }
}

/// What attach connects to in running container `id`.
fn attach_target(streaming: &Streaming, id: &str) -> Result<Target, Status> {
    let record = streaming.containers.attach_target(id)?;
    let containers = Arc::clone(&streaming.containers);
    let alive_id = record.id.clone();
    let close_id = record.id.clone();
    let closer = Arc::clone(&streaming.containers);
    let input_ended: Box<dyn FnOnce() + Send> = if record.stdin_once {
        Box::new(move || closer.close_stdin(&close_id))
    } else {
        Box::new(|| {})
    };
    Ok(Target {
        log: (!record.log_path.is_empty()).then(|| record.log_path.clone().into()),
        stdin: if record.stdin {
            streaming.containers.stdin(&record.id)
        } else {
            None
        },
        alive: Box::new(move || containers.is_started(&alive_id)),
        input_ended,
    })
}

#[cfg(test)]
#[path = "server_tests.rs"]
mod tests;
