//! NokOS node daemon.
//!
//! Hosts the CRI server, container runtime, image store, networking, management
//! API and update modules in one process. nokd may be restarted at any time;
//! running containers must survive that (see docs/plan.md §4).

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Context;
use clap::Parser;
use nok_telemetry::LogBuffer;
use nokd::network::NetworkArgs;
use nokd::{machine, pki, power, server, service};
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;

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
    /// CA that signs client certificates (PEM).
    #[arg(long, default_value = "/var/lib/nok/pki/ca.crt")]
    ca: PathBuf,
    /// Certificate of this node (PEM).
    #[arg(long, default_value = "/var/lib/nok/pki/node.crt")]
    cert: PathBuf,
    /// Private key of this node (PEM, mode 0600).
    #[arg(long, default_value = "/var/lib/nok/pki/node.key")]
    key: PathBuf,
    #[command(flatten)]
    network: NetworkArgs,
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let logs = nok_telemetry::init_logging("nokd")?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .context("start the async runtime")?;
    let result = runtime.block_on(run(args, logs));
    // A name lookup can still be running in a thread of its own; dropping the
    // runtime would wait for it, past the time nok-init allows.
    runtime.shutdown_timeout(EXIT_WAIT);
    result
}

async fn run(args: Args, logs: LogBuffer) -> anyhow::Result<()> {
    // Before anything else, so that an early SIGTERM also ends nokd cleanly.
    let mut term = signal(SignalKind::terminate()).context("handle SIGTERM")?;
    let mut int = signal(SignalKind::interrupt()).context("handle SIGINT")?;
    tracing::info!(version = env!("CARGO_PKG_VERSION"), "nokd started");

    let (stop, stopping) = watch::channel(false);
    let network = tokio::spawn(network(args.network.clone(), stopping.clone()));
    let api = tokio::spawn(management_api(args, logs, stopping));
    tokio::select! {
        _ = term.recv() => {}
        _ = int.recv() => {}
    }
    tracing::info!("nokd stopping");
    let _ = stop.send(true);
    if let Err(e) = api.await {
        tracing::error!("management API task failed: {e}");
    }
    if let Err(e) = network.await {
        tracing::error!("network task failed: {e}");
    }
    tracing::info!("nokd stopped");
    Ok(())
}

/// Keeps the node network working. Wrong settings leave it off but never end
/// nokd.
async fn network(args: NetworkArgs, stopping: watch::Receiver<bool>) {
    if !power::started_by_init() {
        tracing::warn!("not started by nok-init: the network is left alone");
        return;
    }
    #[cfg(target_os = "linux")]
    let config = tokio::task::spawn_blocking(machine::load)
        .await
        .unwrap_or_else(|e| {
            tracing::error!("reading the machine configuration failed: {e}");
            None
        });
    #[cfg(not(target_os = "linux"))]
    let config = None;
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
        // The clock is checked once the network is up; the management API does
        // not wait for either.
        let (online, network_state) = watch::channel(None);
        let resolv = PathBuf::from(RESOLV_CONF);
        let (synchronized, _) = watch::channel(false);
        tokio::join!(
            nok_net::run(settings, resolv, online, stopping.clone()),
            nok_net::time::run(servers, network_state, synchronized, stopping),
        );
    }
    #[cfg(not(target_os = "linux"))]
    drop((hostname, settings, servers, stopping));
}

/// Keeps the management API open. Problems such as missing certificates keep it
/// closed but never end nokd, which has other work to do.
async fn management_api(args: Args, logs: LogBuffer, mut stopping: watch::Receiver<bool>) {
    let mut last_error = String::new();
    while !*stopping.borrow() {
        if let Err(e) = open_api(&args, &logs, &stopping).await {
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

async fn open_api(
    args: &Args,
    logs: &LogBuffer,
    stopping: &watch::Receiver<bool>,
) -> anyhow::Result<()> {
    let tls = pki::load(&pki::Paths {
        ca: args.ca.clone(),
        cert: args.cert.clone(),
        key: args.key.clone(),
    })?;
    let listener = TcpListener::bind(args.listen)
        .await
        .with_context(|| format!("listen on {}", args.listen))?;
    let service = service::Management {
        power: power::NokInit,
        logs: logs.clone(),
        kmsg: PathBuf::from("/dev/kmsg"),
        stopping: stopping.clone(),
        streams: service::StreamSlots::default(),
    };
    server::serve(listener, tls, service, stopping.clone())
        .await
        .context("serve")
}
