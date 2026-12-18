//! WBS 3.2 spike (#94): a fake CRI runtime with a real streaming server.
//!
//! `nok-stream-spike <cri socket>`: serves Version, ExecSync, Exec, Attach and
//! PortForward on the socket, the streaming server on 127.0.0.1 (random port,
//! one-time tokens) and a TCP echo server on 127.0.0.1:18080 for port-forward.

mod remote;
mod spdy;
mod zlib;

use std::collections::HashMap;
use std::convert::Infallible;
use std::io::Read;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UnixListener};
use tokio_stream::wrappers::UnixListenerStream;

pub mod cri {
    tonic::include_proto!("runtime.v1");
}

use cri::image_service_server::{ImageService, ImageServiceServer};
use cri::runtime_service_server::{RuntimeService, RuntimeServiceServer};

/// crictl exec checks the image service too (ImageFsInfo) before streaming.
#[derive(Debug)]
struct Images;

#[tonic::async_trait]
impl ImageService for Images {
    async fn image_fs_info(
        &self,
        _: tonic::Request<cri::ImageFsInfoRequest>,
    ) -> Result<tonic::Response<cri::ImageFsInfoResponse>, tonic::Status> {
        Ok(tonic::Response::new(cri::ImageFsInfoResponse::default()))
    }
}

#[derive(Clone, Debug)]
enum Pending {
    Exec(remote::ExecOpts),
    Attach(remote::ExecOpts),
    PortForward,
}

#[derive(Debug)]
struct State {
    pending: Mutex<HashMap<String, Pending>>,
    port: u16,
    container: Arc<remote::Container>,
}

impl State {
    fn url(&self, kind: &str, p: Pending) -> String {
        let mut raw = [0u8; 16];
        std::fs::File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(&mut raw))
            .expect("random token");
        let token: String = raw.iter().map(|b| format!("{b:02x}")).collect();
        self.pending.lock().unwrap().insert(token.clone(), p);
        format!("http://127.0.0.1:{}/{kind}/{token}", self.port)
    }
}

#[derive(Debug)]
struct Cri(Arc<State>);

type Res<T> = Result<tonic::Response<T>, tonic::Status>;

#[tonic::async_trait]
impl RuntimeService for Cri {
    async fn version(&self, _: tonic::Request<cri::VersionRequest>) -> Res<cri::VersionResponse> {
        Ok(tonic::Response::new(cri::VersionResponse {
            version: "0.1.0".into(),
            runtime_name: "nok-stream-spike".into(),
            runtime_version: "0.0.0".into(),
            runtime_api_version: "v1".into(),
        }))
    }

    async fn exec_sync(
        &self,
        r: tonic::Request<cri::ExecSyncRequest>,
    ) -> Res<cri::ExecSyncResponse> {
        let r = r.into_inner();
        if r.cmd.is_empty() {
            return Err(tonic::Status::invalid_argument("empty command"));
        }
        let run = tokio::process::Command::new(&r.cmd[0])
            .args(&r.cmd[1..])
            .kill_on_drop(true)
            .output();
        let out = if r.timeout > 0 {
            tokio::time::timeout(Duration::from_secs(r.timeout as u64), run)
                .await
                .map_err(|_| tonic::Status::deadline_exceeded("command timed out"))?
        } else {
            run.await
        }
        .map_err(|e| tonic::Status::internal(e.to_string()))?;
        Ok(tonic::Response::new(cri::ExecSyncResponse {
            stdout: out.stdout,
            stderr: out.stderr,
            exit_code: out.status.code().unwrap_or(-1),
        }))
    }

    async fn exec(&self, r: tonic::Request<cri::ExecRequest>) -> Res<cri::ExecResponse> {
        let r = r.into_inner();
        if r.cmd.is_empty() || !(r.stdin || r.stdout || r.stderr) {
            return Err(tonic::Status::invalid_argument(
                "command and one stream required",
            ));
        }
        let o = remote::ExecOpts {
            cmd: r.cmd,
            tty: r.tty,
            stdin: r.stdin,
            stdout: r.stdout,
            stderr: r.stderr && !r.tty,
        };
        let url = self.0.url("exec", Pending::Exec(o));
        Ok(tonic::Response::new(cri::ExecResponse { url }))
    }

    async fn attach(&self, r: tonic::Request<cri::AttachRequest>) -> Res<cri::AttachResponse> {
        let r = r.into_inner();
        let o = remote::ExecOpts {
            cmd: Vec::new(),
            tty: r.tty,
            stdin: r.stdin,
            stdout: r.stdout,
            stderr: r.stderr && !r.tty,
        };
        let url = self.0.url("attach", Pending::Attach(o));
        Ok(tonic::Response::new(cri::AttachResponse { url }))
    }

    async fn port_forward(
        &self,
        _: tonic::Request<cri::PortForwardRequest>,
    ) -> Res<cri::PortForwardResponse> {
        let url = self.0.url("portforward", Pending::PortForward);
        Ok(tonic::Response::new(cri::PortForwardResponse { url }))
    }
}

fn reply(code: StatusCode, msg: &str) -> Response<Full<Bytes>> {
    let mut r = Response::new(Full::new(Bytes::from(msg.to_owned())));
    *r.status_mut() = code;
    r
}

async fn handle(
    mut req: Request<Incoming>,
    st: Arc<State>,
) -> Result<Response<Full<Bytes>>, Infallible> {
    let path = req.uri().path().to_owned();
    let Some((kind, token)) = path.trim_start_matches('/').split_once('/') else {
        return Ok(reply(StatusCode::NOT_FOUND, "not found"));
    };
    let Some(pending) = st.pending.lock().unwrap().remove(token) else {
        return Ok(reply(StatusCode::NOT_FOUND, "unknown or used token"));
    };
    let upgrade = req
        .headers()
        .get(hyper::header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    eprintln!(
        "{} {kind}: upgrade {upgrade:?}, protocols {:?}",
        req.method(),
        req.headers()
            .get_all("x-stream-protocol-version")
            .iter()
            .collect::<Vec<_>>()
    );
    if !upgrade.eq_ignore_ascii_case("SPDY/3.1") {
        return Ok(reply(StatusCode::BAD_REQUEST, "only SPDY/3.1 upgrades"));
    }
    let supported = match (&pending, kind) {
        (Pending::PortForward, "portforward") => "portforward.k8s.io",
        (Pending::Exec(_), "exec") | (Pending::Attach(_), "attach") => "v4.channel.k8s.io",
        _ => return Ok(reply(StatusCode::NOT_FOUND, "wrong kind")),
    };
    let offered = req
        .headers()
        .get_all("x-stream-protocol-version")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|p| p.trim() == supported);
    if !offered {
        let mut r = reply(StatusCode::FORBIDDEN, "no common protocol");
        r.headers_mut().insert(
            "x-accepted-stream-protocol-versions",
            supported.parse().expect("header"),
        );
        return Ok(r);
    }
    let on = hyper::upgrade::on(&mut req);
    let container = st.container.clone();
    tokio::spawn(async move {
        let io = match on.await {
            Ok(io) => TokioIo::new(io),
            Err(e) => {
                eprintln!("upgrade: {e}");
                return;
            }
        };
        let (tx, new) = spdy::start(io);
        match pending {
            Pending::Exec(o) => remote::exec(tx, new, o).await,
            Pending::Attach(o) => remote::attach(tx, new, o, container).await,
            Pending::PortForward => remote::port_forward(tx, new).await,
        }
    });
    let mut r = reply(StatusCode::SWITCHING_PROTOCOLS, "");
    let h = r.headers_mut();
    h.insert(
        hyper::header::CONNECTION,
        "Upgrade".parse().expect("header"),
    );
    h.insert(hyper::header::UPGRADE, "SPDY/3.1".parse().expect("header"));
    h.insert(
        "x-stream-protocol-version",
        supported.parse().expect("header"),
    );
    Ok(r)
}

async fn serve_streaming(listener: TcpListener, st: Arc<State>) {
    while let Ok((tcp, _)) = listener.accept().await {
        let st = st.clone();
        tokio::spawn(async move {
            let svc = service_fn(move |req| handle(req, st.clone()));
            if let Err(e) = http1::Builder::new()
                .serve_connection(TokioIo::new(tcp), svc)
                .with_upgrades()
                .await
            {
                eprintln!("http: {e}");
            }
        });
    }
}

async fn echo() {
    let l = TcpListener::bind("127.0.0.1:18080")
        .await
        .expect("echo port");
    while let Ok((mut c, _)) = l.accept().await {
        tokio::spawn(async move {
            let mut buf = vec![0u8; 32 * 1024];
            while let Ok(n) = c.read(&mut buf).await {
                if n == 0 || c.write_all(&buf[..n]).await.is_err() {
                    break;
                }
            }
        });
    }
}

#[tokio::main]
async fn main() {
    let sock = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "/tmp/nok-cri.sock".into());
    let _ = std::fs::remove_file(&sock);
    let http = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("streaming port");
    let port = http.local_addr().expect("addr").port();
    let st = Arc::new(State {
        pending: Mutex::default(),
        port,
        container: remote::Container::start(),
    });
    tokio::spawn(serve_streaming(http, st.clone()));
    tokio::spawn(echo());
    let uds = UnixListener::bind(&sock).expect("cri socket");
    eprintln!("ready: cri {sock}, streaming 127.0.0.1:{port}");
    tonic::transport::Server::builder()
        .add_service(RuntimeServiceServer::new(Cri(st)))
        .add_service(ImageServiceServer::new(Images))
        .serve_with_incoming(UnixListenerStream::new(uds))
        .await
        .expect("cri server");
}
