//! NokOS node daemon.
//!
//! Hosts the CRI server, container runtime, image store, networking, management
//! API and update modules in one process. nokd may be restarted at any time;
//! running containers must survive that (see docs/plan.md §4).

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use clap::Parser;
use nok_common::boot::stage;
use nok_config::MachineConfig;
use nok_telemetry::LogBuffer;
use nokd::containers::{Containers, Unsupported};
use nokd::network::NetworkArgs;
use nokd::{boot, machine, pki, power, server, service};
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;

/// The CRI image service, when the image store is open (WBS 3.7).
#[cfg(target_os = "linux")]
type CriImages = Option<nok_cri::images::Images>;
#[cfg(not(target_os = "linux"))]
type CriImages = Option<std::convert::Infallible>;

/// What the CRI server gets from the node: images (WBS 3.7) and what runs
/// containers (WBS 3.8). Without the node, neither.
struct CriParts {
    images: CriImages,
    containers: Arc<dyn nok_cri::containers::Backend>,
}

impl CriParts {
    fn none() -> Self {
        Self {
            images: None,
            containers: Arc::new(nok_cri::containers::NoContainers),
        }
    }
}

/// How long to wait before trying to open the management API again.
const RETRY: Duration = Duration::from_secs(10);
/// Longest wait for unfinished blocking work at exit.
const EXIT_WAIT: Duration = Duration::from_secs(1);
/// The root file system is read-only; /etc/resolv.conf will be a link to this.
#[cfg(target_os = "linux")]
const RESOLV_CONF: &str = "/run/nok/resolv.conf";

#[derive(Debug, Parser)]
#[command(name = "nokd", version, about = "NokOS node daemon")]
struct Args {
    /// Address of the management API.
    #[arg(long, default_value = "[::]:50443")]
    listen: SocketAddr,
    /// CA that signs client certificates (PEM). Certificates on the
    /// configuration drive win over these three options.
    #[arg(long, default_value = pki::DEFAULT_CA)]
    ca: PathBuf,
    /// Certificate of this node (PEM).
    #[arg(long, default_value = pki::DEFAULT_CERT)]
    cert: PathBuf,
    /// Private key of this node (PEM, mode 0600).
    #[arg(long, default_value = pki::DEFAULT_KEY)]
    key: PathBuf,
    #[command(flatten)]
    network: NetworkArgs,
}

fn main() -> anyhow::Result<()> {
    // The container helper (ADR-004): before anything starts a thread.
    #[cfg(target_os = "linux")]
    if std::env::args().nth(1).as_deref() == Some("runtime-init") {
        let args: Vec<String> = std::env::args().skip(2).collect();
        std::process::exit(nok_runtime::helper_main(&args));
    }
    // Before any thread or child: taking it marks it close-on-exec.
    let vault = take_vault();
    let args = Args::parse();
    let logs = nok_telemetry::init_logging("nokd")?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .context("start the async runtime")?;
    let result = runtime.block_on(run(args, logs, vault));
    // A name lookup can still be running in a thread of its own; dropping the
    // runtime would wait for it, past the time nok-init allows.
    runtime.shutdown_timeout(EXIT_WAIT);
    result
}

async fn run(args: Args, logs: LogBuffer, vault: VaultStart) -> anyhow::Result<()> {
    // Before anything else, so that an early SIGTERM also ends nokd cleanly.
    let mut term = signal(SignalKind::terminate()).context("handle SIGTERM")?;
    let mut int = signal(SignalKind::interrupt()).context("handle SIGINT")?;
    tracing::info!(version = env!("CARGO_PKG_VERSION"), "nokd started");
    let boot = Arc::new(boot::Recorder::system(power::started_by_init()));
    boot.record(stage::NOKD_START, env!("CARGO_PKG_VERSION"));
    #[cfg(target_os = "linux")]
    machine_id();
    // The runtime keeps the vault open while nokd runs: nok-init closes its
    // end when this one closes.
    let (_runtime, node) = containers(vault_hello(vault).await).await;

    let given = pki::Paths {
        ca: args.ca.clone(),
        cert: args.cert.clone(),
        key: args.key.clone(),
    };
    // The configuration drive is read once, before the management API opens,
    // so that its certificates are used from the start.
    let (config, pki_paths) = prepare(given).await;
    #[cfg(target_os = "linux")]
    {
        machine::write_hosts(config.as_ref().and_then(|c| c.hostname.as_ref()));
        kubelet_files(config.as_ref());
    }
    let registries = config.as_ref().and_then(|c| c.registries.clone());
    let (containers, cri_parts) = node.open(registries).await;
    let nri = config.as_ref().and_then(|config| config.nri.clone());

    let (stop, stopping) = watch::channel(false);
    let network = tokio::spawn(network(
        args.network.clone(),
        config,
        boot.clone(),
        stopping.clone(),
    ));
    let cri = tokio::spawn(cri(cri_parts, nri, stopping.clone()));
    let api = tokio::spawn(management_api(
        args.listen,
        pki_paths,
        ApiParts {
            logs,
            boot,
            containers,
        },
        stopping,
    ));
    tokio::select! {
        _ = term.recv() => {}
        _ = int.recv() => {}
    }
    tracing::info!("nokd stopping");
    let _ = stop.send(true);
    if let Err(e) = api.await {
        tracing::error!("management API task failed: {e}");
    }
    if let Err(e) = cri.await {
        tracing::error!("CRI server task failed: {e}");
    }
    if let Err(e) = network.await {
        tracing::error!("network task failed: {e}");
    }
    tracing::info!("nokd stopped");
    Ok(())
}

/// `/etc/machine-id`, before kubelet reads it (#97). Small files: no need to
/// leave the async thread.
#[cfg(target_os = "linux")]
fn machine_id() {
    use nokd::machine_id::{KEPT, Origin, PUBLISHED, ensure, urandom};
    match ensure(KEPT.as_ref(), PUBLISHED.as_ref(), urandom) {
        Ok(Origin::Created) => tracing::info!("machine id created"),
        Ok(Origin::Kept) => tracing::info!("machine id kept"),
        Err(e) => tracing::error!("no machine id: {e}"),
    }
}

/// kubelet's files, which let nok-init start it (ADR-021). Small files: no
/// need to leave the async thread.
#[cfg(target_os = "linux")]
fn kubelet_files(config: Option<&MachineConfig>) {
    let Some(config) = config else {
        return;
    };
    let (Some(cluster), Some(hostname)) = (&config.cluster, &config.hostname) else {
        tracing::info!("no cluster in the machine configuration: kubelet does not run");
        return;
    };
    match nokd::kubelet::Files::new(cluster, hostname).write(std::path::Path::new("/")) {
        Ok(()) => tracing::info!(server = cluster.server, "kubelet settings written"),
        Err(e) => tracing::error!("kubelet settings not written: {e}"),
    }
}

/// The vault socket nok-init passed, if any (ADR-016).
#[cfg(target_os = "linux")]
type VaultStart = Result<Option<nok_runtime::vault::VaultClient>, nok_runtime::vault::VaultError>;
/// No vault outside Linux.
#[cfg(not(target_os = "linux"))]
#[derive(Debug)]
struct VaultStart;

#[cfg(target_os = "linux")]
fn take_vault() -> VaultStart {
    nok_runtime::vault::VaultClient::from_env()
}

#[cfg(not(target_os = "linux"))]
fn take_vault() -> VaultStart {
    VaultStart
}

/// Says hello to the vault and logs what it holds.
#[cfg(target_os = "linux")]
async fn vault_hello(vault: VaultStart) -> Option<nok_runtime::vault::VaultClient> {
    let mut client = match vault {
        Ok(Some(client)) => client,
        Ok(None) => {
            tracing::info!("vault: not started by nok-init");
            return None;
        }
        Err(e) => {
            tracing::error!("vault: {e}");
            return None;
        }
    };
    let said = tokio::task::spawn_blocking(move || {
        let hello = client.hello();
        (client, hello)
    })
    .await;
    match said {
        Ok((client, Ok(hello))) => {
            tracing::info!(
                "vault: {} keys, {} exit records, {} dropped",
                hello.keys,
                hello.exits,
                hello.dropped
            );
            Some(client)
        }
        Ok((_, Err(e))) => {
            tracing::error!("vault: {e}");
            None
        }
        Err(e) => {
            tracing::error!("vault: {e}");
            None
        }
    }
}

#[cfg(not(target_os = "linux"))]
async fn vault_hello(_vault: VaultStart) -> Option<()> {
    None
}

/// Becomes the containers' subreaper and, when started by nok-init, finds
/// the containers an earlier nokd left (WBS 2.11). Returns the runtime and
/// what opens the node's containers once the machine configuration is read.
#[cfg(target_os = "linux")]
async fn containers(
    vault: Option<nok_runtime::vault::VaultClient>,
) -> (nok_runtime::Runtime, NodeStart) {
    if let Err(e) = nokd::supervision::become_subreaper() {
        tracing::error!("supervision: cannot become a child subreaper: {e}");
    }
    let by_init = power::started_by_init();
    if !by_init {
        tracing::info!("supervision: not started by nok-init: no containers to recover");
    }
    let (runtime, found) = nokd::supervision::start(vault, by_init).await;
    let start = NodeStart {
        runtime: by_init.then(|| runtime.clone()),
        found,
    };
    (runtime, start)
}

/// No containers outside Linux.
#[cfg(not(target_os = "linux"))]
async fn containers(_vault: Option<()>) -> ((), NodeStart) {
    ((), NodeStart)
}

/// The debug containers of the management API, once opened (WBS 2.13).
#[cfg(target_os = "linux")]
#[derive(Debug)]
struct NodeStart {
    /// `None` when not started by nok-init: a nokd started by hand leaves
    /// `/var/lib/nok` alone.
    runtime: Option<nok_runtime::Runtime>,
    found: Vec<nokd::supervision::Recovered>,
}

#[cfg(not(target_os = "linux"))]
#[derive(Debug)]
struct NodeStart;

impl NodeStart {
    /// The debug containers, the CRI image service and the CRI containers,
    /// which share the image store and the node (WBS 3.7, 3.8). None of them
    /// runs without nok-init.
    #[cfg(target_os = "linux")]
    async fn open(
        self,
        registries: Option<nok_config::Registries>,
    ) -> (Arc<dyn Containers>, CriParts) {
        use nokd::containers::node::{ImageParts, Node, Shared};
        let Some(runtime) = self.runtime else {
            tracing::info!("containers: not started by nok-init: the management API runs none");
            return (Arc::new(Unsupported), CriParts::none());
        };
        let settings =
            nokd::containers::registry::settings(registries.as_ref()).unwrap_or_else(|e| {
                tracing::error!("{e}; the registry settings are not used");
                Default::default()
            });
        let found = self.found;
        let started = tokio::task::spawn_blocking(move || {
            let policy = nokd::apparmor::Policy::load();
            if let nokd::apparmor::Policy::Failed(error) = &policy {
                tracing::error!("AppArmor policy unavailable: {error}");
            }
            let parts = ImageParts::open(settings)?;
            let node = Node::start(runtime, found, parts.clone(), &policy)?;
            Ok::<_, nokd::containers::ContainerError>((node, parts, policy))
        })
        .await;
        match started {
            Ok(Ok((node, parts, policy))) => {
                let images = nok_cri::images::Images::new(
                    parts.store,
                    parts.layers,
                    parts.client,
                    nok_image::snapshot::ROOT,
                );
                let cri = CriParts {
                    images: Some(images),
                    containers: Arc::new(nokd::containers::cri::Cri::new(
                        Arc::clone(&node),
                        policy,
                    )),
                };
                (Arc::new(Shared(node)), cri)
            }
            Ok(Err(e)) => {
                tracing::error!("containers: {e}");
                (Arc::new(Unsupported), CriParts::none())
            }
            Err(e) => {
                tracing::error!("containers: {e}");
                (Arc::new(Unsupported), CriParts::none())
            }
        }
    }

    #[cfg(not(target_os = "linux"))]
    async fn open(
        self,
        _registries: Option<nok_config::Registries>,
    ) -> (Arc<dyn Containers>, CriParts) {
        (Arc::new(Unsupported), CriParts::none())
    }
}

/// The machine configuration and the certificates of the management API. Only
/// nokd started by nok-init reads the configuration drive.
async fn prepare(given: pki::Paths) -> (Option<MachineConfig>, pki::Paths) {
    if !power::started_by_init() {
        return (None, given);
    }
    #[cfg(target_os = "linux")]
    {
        let fallback = given.clone();
        tokio::task::spawn_blocking(move || machine::prepare(given))
            .await
            .unwrap_or_else(|e| {
                tracing::error!("reading the machine configuration failed: {e}");
                (None, fallback)
            })
    }
    #[cfg(not(target_os = "linux"))]
    (None, given)
}

/// Keeps the node network working. Wrong settings leave it off but never end
/// nokd.
async fn network(
    args: NetworkArgs,
    config: Option<MachineConfig>,
    boot: Arc<boot::Recorder>,
    stopping: watch::Receiver<bool>,
) {
    if !power::started_by_init() {
        tracing::warn!("not started by nok-init: the network is left alone");
        return;
    }
    let (
        machine::Settings {
            hostname,
            network: settings,
            time_servers: servers,
        },
        ignored,
    ) = match machine::merge(config.as_ref(), &args) {
        Ok(merged) => merged,
        Err(e) => return tracing::error!("{e}"),
    };
    for option in ignored {
        tracing::warn!("{option} ignored: the machine configuration sets it");
    }
    #[cfg(target_os = "linux")]
    {
        if let Some(hostname) = &hostname {
            machine::apply_hostname(hostname);
        }
        let source = match config {
            Some(_) => "machine configuration",
            None => "defaults",
        };
        boot.record(stage::CONFIG_LOADED, source);
        // The clock is checked once the network is up; the management API does
        // not wait for either.
        let (online, network_state) = watch::channel(None);
        let resolv = PathBuf::from(RESOLV_CONF);
        let (synchronized, synced) = watch::channel(false);
        tokio::join!(
            nok_net::run(settings, resolv, online, stopping.clone()),
            nok_net::time::run(servers, network_state.clone(), synchronized, stopping),
            record_network_up(network_state, &boot),
            record_time_sync(synced, &boot),
        );
    }
    #[cfg(not(target_os = "linux"))]
    drop((hostname, settings, servers, stopping, boot));
}

/// Ends without a record when the network task ends first.
#[cfg(target_os = "linux")]
async fn record_network_up(
    mut state: watch::Receiver<Option<nok_net::Online>>,
    boot: &boot::Recorder,
) {
    let detail = match state.wait_for(Option::is_some).await {
        Ok(online) => online
            .as_ref()
            .map(|online| format!("{} {}", online.interface, online.address)),
        Err(_) => None,
    };
    if let Some(detail) = detail {
        boot.record(stage::NETWORK_UP, &detail);
    }
}

/// Ends without a record when the time task ends first.
#[cfg(target_os = "linux")]
async fn record_time_sync(mut synced: watch::Receiver<bool>, boot: &boot::Recorder) {
    if synced.wait_for(|done| *done).await.is_ok() {
        boot.record(stage::TIME_SYNC, "");
    }
}

/// Keeps the management API open. Problems such as missing certificates keep it
/// closed but never end nokd, which has other work to do.
async fn management_api(
    listen: SocketAddr,
    paths: pki::Paths,
    parts: ApiParts,
    mut stopping: watch::Receiver<bool>,
) {
    let mut last_error = String::new();
    while !*stopping.borrow() {
        if let Err(e) = open_api(listen, &paths, &parts, &stopping).await {
            let error = format!("{e:#}");
            // Logged once for each new problem, not at every retry.
            if error != last_error {
                tracing::error!("management API closed: {error}");
                last_error = error;
            }
        }
        let _ = tokio::time::timeout(RETRY, stopping.wait_for(|stop| *stop)).await;
    }
}

/// The CRI server kubelet talks to (docs/plan.md §5.6). It logs "CRI server
/// stopped" only after serving, which the boot test checks.
async fn cri(parts: CriParts, nri: Option<nok_config::nri::Nri>, stopping: watch::Receiver<bool>) {
    let CriParts {
        images,
        containers: backend,
    } = parts;
    let pods = match open_pods() {
        Ok(pods) => pods,
        Err(e) => {
            tracing::error!("CRI server failed: sandboxes: {e:#}");
            return;
        }
    };
    let containers = match nok_cri::containers::Containers::open(
        nok_cri::containers::record::ROOT,
        backend,
        Arc::clone(&pods),
    ) {
        Ok(containers) => Arc::new(containers),
        Err(e) => {
            tracing::error!("CRI server failed: containers: {e:#}");
            return;
        }
    };
    pods.recover_pending().await;
    let path = std::path::Path::new(nok_cri::SOCKET);
    let mut runtime = nok_cri::Runtime::new(Arc::clone(&pods), Arc::clone(&containers));
    let nri_task = if let Some(settings) = nri {
        let nri = nok_cri::nri::Nri::new(settings);
        runtime = runtime.with_nri(Arc::clone(&nri));
        Some(tokio::spawn(nok_cri::nri::serve(
            nri,
            Arc::clone(&pods),
            Arc::clone(&containers),
            stopping.clone(),
        )))
    } else {
        None
    };
    // Exec, Attach and PortForward (WBS 3.11, ADR-018): 127.0.0.1 only.
    match nok_cri::streaming::Streaming::bind(containers, pods).await {
        Ok((streaming, listener)) => {
            tokio::spawn(nok_cri::streaming::serve(
                listener,
                Arc::clone(&streaming),
                stopping.clone(),
            ));
            runtime = runtime.with_streaming(streaming);
        }
        Err(e) => tracing::error!("streaming server failed: {e}"),
    }
    #[cfg(target_os = "linux")]
    let served = match images {
        Some(images) => nok_cri::serve(path, runtime, images, stopping).await,
        None => nok_cri::serve(path, runtime, nok_cri::NoImages, stopping).await,
    };
    #[cfg(not(target_os = "linux"))]
    let served = {
        let _ = images;
        nok_cri::serve(path, runtime, nok_cri::NoImages, stopping).await
    };
    if let Err(e) = served {
        tracing::error!("CRI server failed: {e}");
    }
    if let Some(listener) = nri_task {
        match listener.await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::error!(%error, "NRI listener failed"),
            Err(error) => tracing::error!(%error, "NRI listener task failed"),
        }
    }
}

/// The sandboxes of an earlier nokd, under a private /run/nok/sandboxes.
#[cfg(target_os = "linux")]
fn open_pods() -> anyhow::Result<Arc<nok_cri::sandbox::Pods>> {
    let sandboxes = nok_runtime::Sandboxes::system();
    sandboxes.prepare()?;
    let sandboxes = Arc::new(sandboxes);
    let pods = nok_cri::sandbox::Pods::open(nok_runtime::SANDBOX_DIR, sandboxes.clone())?
        .with_network(Arc::new(nokd::pod_network::CniNetwork::default()))
        .with_network_metrics(move |record| {
            nokd::pod_network::metrics::samples(&sandboxes, record)
                .map_err(|error| error.to_string())
        });
    Ok(Arc::new(pods))
}

/// No sandboxes outside Linux.
#[cfg(not(target_os = "linux"))]
fn open_pods() -> anyhow::Result<Arc<nok_cri::sandbox::Pods>> {
    let root = std::env::temp_dir().join("nok-sandboxes");
    let backend = Arc::new(nok_cri::sandbox::NoSandboxes);
    Ok(Arc::new(nok_cri::sandbox::Pods::open(root, backend)?))
}

/// What the management API serves besides power requests.
#[derive(Debug)]
struct ApiParts {
    logs: LogBuffer,
    boot: Arc<boot::Recorder>,
    containers: Arc<dyn Containers>,
}

async fn open_api(
    listen: SocketAddr,
    paths: &pki::Paths,
    parts: &ApiParts,
    stopping: &watch::Receiver<bool>,
) -> anyhow::Result<()> {
    let tls = pki::load(paths)?;
    let listener = TcpListener::bind(listen)
        .await
        .with_context(|| format!("listen on {listen}"))?;
    parts.boot.record(stage::API_OPEN, &listen.to_string());
    let service = service::Management {
        power: power::NokInit,
        logs: parts.logs.clone(),
        kmsg: PathBuf::from("/dev/kmsg"),
        stopping: stopping.clone(),
        streams: service::StreamSlots::default(),
        boot: parts.boot.clone(),
        containers: Arc::clone(&parts.containers),
    };
    server::serve(listener, tls, service, stopping.clone())
        .await
        .context("serve")
}
