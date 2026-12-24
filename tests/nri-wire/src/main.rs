//! Cross-check ttrpc-rust with the pinned Go NRI Stub. No production integration.

#[allow(dead_code)]
mod schema {
    include!(concat!(env!("OUT_DIR"), "/nri.pkg.api.v1alpha1.rs"));
}
mod mux;

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use prost::Message;
use schema::*;
use tokio::net::UnixListener;
use tokio::process::Command;
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio_stream::wrappers::ReceiverStream;
use ttrpc::asynchronous::transport::{Listener, Socket};
use ttrpc::asynchronous::{Client, MethodHandler, Server, Service, TtrpcContext};
use ttrpc::{Code, Request, Response};

const RUNTIME: &str = "nri.pkg.api.v1alpha1.Runtime";
const PLUGIN: &str = "nri.pkg.api.v1alpha1.Plugin";
const HOOK_TIMEOUT: Duration = Duration::from_secs(2);
const SYNC_TIMEOUT: Duration = Duration::from_secs(5);

struct Registration(Mutex<Option<oneshot::Sender<RegisterPluginRequest>>>);

#[async_trait]
impl MethodHandler for Registration {
    async fn handler(&self, _context: TtrpcContext, request: Request) -> ttrpc::Result<Response> {
        let error = |code, message| ttrpc::Error::RpcStatus(ttrpc::get_status(code, message));
        let registration = RegisterPluginRequest::decode(request.payload.as_slice())
            .map_err(|_| error(Code::INVALID_ARGUMENT, "decode registration"))?;
        if registration.plugin_name != "nokos-wire-check" || registration.plugin_idx != "00" {
            return Err(error(Code::PERMISSION_DENIED, "unexpected test plugin"));
        }
        let sender = self
            .0
            .lock()
            .await
            .take()
            .ok_or_else(|| error(Code::ALREADY_EXISTS, "duplicate registration"))?;
        sender
            .send(registration)
            .map_err(|_| error(Code::UNAVAILABLE, "probe ended"))?;
        Ok(Response {
            status: Some(ttrpc::get_status(Code::OK, "")),
            payload: Vec::new(),
        })
    }
}

async fn request<Req: Message, Res: Message + Default>(
    client: &Client,
    method: &str,
    data: Req,
    limit: Duration,
) -> Result<Res> {
    let response = client
        .request(Request {
            service: PLUGIN.to_owned(),
            method: method.to_owned(),
            payload: data.encode_to_vec(),
            timeout_nano: i64::try_from(limit.as_nanos())?,
            ..Default::default()
        })
        .await
        .with_context(|| format!("Go Stub {method}"))?;
    Ok(Res::decode(response.payload.as_slice())?)
}

async fn check(go: &Path, socket: &Path) -> Result<()> {
    let listener = UnixListener::bind(socket)?;
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))?;
    let mut oracle = Command::new(go)
        .arg(socket)
        .stdin(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;

    let (trunk, _) = listener.accept().await?;
    let peer = trunk.peer_cred()?;
    ensure!(
        peer.uid() == rustix::process::geteuid().as_raw(),
        "unexpected Unix peer uid"
    );
    ensure!(
        peer.pid() == oracle.id().and_then(|id| i32::try_from(id).ok()),
        "unexpected Unix peer pid"
    );
    let (plugin, runtime, _mux) = mux::start(trunk);
    let mut methods: HashMap<String, Box<dyn MethodHandler + Send + Sync>> = HashMap::new();
    let (registered, registration) = oneshot::channel();
    methods.insert(
        "RegisterPlugin".to_owned(),
        Box::new(Registration(Mutex::new(Some(registered)))),
    );
    // The listener stays open until explicit shutdown, even after accepting
    // the only test connection. A finite stream can end the library's
    // accept task before Server::shutdown sends its stop request.
    let (listener_open, incoming) = mpsc::channel(1);
    listener_open.send(Ok(runtime)).await?;
    let mut server = Server::new()
        .add_listener(Listener::new(ReceiverStream::new(incoming)))
        .register_service(HashMap::from([(
            RUNTIME.to_owned(),
            Service {
                methods,
                streams: HashMap::new(),
            },
        )]));
    server.start().await?;
    let client = Client::new(Socket::new(plugin));

    let registration = tokio::time::timeout(SYNC_TIMEOUT, registration).await??;
    println!(
        "registered {}-{} via channel 2; Go NRI version {}",
        registration.plugin_idx, registration.plugin_name, registration.nri_version
    );
    let configured: ConfigureResponse = request(
        &client,
        "Configure",
        ConfigureRequest {
            config: "probe".to_owned(),
            runtime_name: "nokos-wire-check".to_owned(),
            runtime_version: "0.0.0".to_owned(),
            registration_timeout: 5000,
            request_timeout: 2000,
            nri_version: "v0.12.2".to_owned(),
        },
        HOOK_TIMEOUT,
    )
    .await?;
    ensure!(
        configured.events != 0,
        "Go Stub did not subscribe to any hooks"
    );

    let started = Instant::now();
    let sync: SynchronizeResponse = request(
        &client,
        "Synchronize",
        SynchronizeRequest {
            pods: vec![PodSandbox {
                id: "pod-1".to_owned(),
                uid: "uid-1".to_owned(),
                ..Default::default()
            }],
            containers: vec![Container {
                id: "container-1".to_owned(),
                pod_sandbox_id: "pod-1".to_owned(),
                ..Default::default()
            }],
            more: false,
        },
        SYNC_TIMEOUT,
    )
    .await?;
    ensure!(
        started.elapsed() >= Duration::from_secs(2),
        "Go Stub did not hold Synchronize"
    );
    ensure!(
        sync.update.is_empty() && !sync.more,
        "unexpected Synchronize reply"
    );
    println!(
        "Configure and delayed Synchronize via channel 1; elapsed {:?}",
        started.elapsed()
    );

    let run = |id: &str| RunPodSandboxRequest {
        pod: Some(PodSandbox {
            id: id.to_owned(),
            name: "probe".to_owned(),
            namespace: "default".to_owned(),
            ..Default::default()
        }),
    };
    let _: RunPodSandboxResponse =
        request(&client, "RunPodSandbox", run("pod-2"), HOOK_TIMEOUT).await?;
    let rejected: Result<RunPodSandboxResponse> =
        request(&client, "RunPodSandbox", run("pod-denied"), HOOK_TIMEOUT).await;
    ensure!(
        rejected.is_err_and(|error| format!("{error:#}").contains("denied by the test plugin")),
        "expected the Go Stub's hook rejection"
    );
    drop(oracle.stdin.take());
    ensure!(oracle.wait().await?.success(), "Go Stub failed");
    server.shutdown().await?;
    drop(listener_open);
    println!("NRI wire probe passed");
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let [go, socket] = args.as_slice() else {
        anyhow::bail!("expected the Go Stub path and a new Unix socket path");
    };
    tokio::time::timeout(
        Duration::from_secs(15),
        check(Path::new(go), Path::new(socket)),
    )
    .await?
}
