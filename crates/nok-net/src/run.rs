//! Keeps the node network working: sets it up, renews it, tries again.

use std::io::{self, Read};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use tokio::net::UdpSocket;
use tokio::sync::watch;
use tracing::{debug, error, info, warn};

use crate::config::Ipv4Config;
use crate::lease::{Action, Client};
use crate::link::{Interface, Netlink};
use crate::packet::{INFINITE, MAX_PACKET};
use crate::{Mode, NodeNetwork, Online, resolv};

/// Pause after a failure.
const RETRY: Duration = Duration::from_secs(5);
/// How often static settings are set again, in case they were lost.
const CHECK: Duration = Duration::from_secs(30);
const SERVER_PORT: u16 = 67;
const CLIENT_PORT: u16 = 68;

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error("no network card found")]
    NoCard,
    #[error("no network card called {0} found")]
    NoSuchCard(String),
    #[error("netlink: {0}")]
    Netlink(#[from] rtnetlink::Error),
    #[error("cannot open netlink: {0}")]
    Open(io::Error),
    #[error("DHCP socket: {0}")]
    Socket(io::Error),
    #[error("random numbers: {0}")]
    Random(io::Error),
    #[error("resolv.conf: {0}")]
    Resolv(#[from] nok_common::fs::AtomicWriteError),
}

/// Runs until `stopping` becomes true. Problems are logged and never end it.
/// Addresses stay set at the end: nokd may only be restarting. `online` tells
/// whether the network is configured.
pub async fn run(
    network: NodeNetwork,
    resolv: PathBuf,
    online: watch::Sender<Option<Online>>,
    mut stopping: watch::Receiver<bool>,
) {
    let mut last_error = String::new();
    loop {
        tokio::select! {
            _ = stopping.wait_for(|stop| *stop) => return,
            Err(e) = attempt(&network, &resolv, &online) => {
                // Logged once for each new problem, not at every attempt.
                let error = e.to_string();
                if error != last_error {
                    error!("network not working: {error}");
                    last_error = error;
                }
            }
        }
        if let Ok(_stopped) = tokio::time::timeout(RETRY, stopping.wait_for(|stop| *stop)).await {
            return;
        }
    }
}

async fn attempt(
    network: &NodeNetwork,
    resolv: &Path,
    online: &watch::Sender<Option<Online>>,
) -> Result<(), Error> {
    let netlink = Netlink::open().map_err(Error::Open)?;
    netlink.loopback_up().await?;
    let name = network.interface.as_deref();
    let card = netlink.find(name).await?.ok_or_else(|| match name {
        Some(name) => Error::NoSuchCard(name.to_owned()),
        None => Error::NoCard,
    })?;
    netlink.up(card.index).await?;
    let setup = Setup {
        netlink,
        card,
        resolv,
        online,
    };
    match &network.mode {
        Mode::Static(config) => setup.keep_static(config).await,
        Mode::Dhcp => setup.dhcp().await,
    }
}

struct Setup<'a> {
    netlink: Netlink,
    card: Interface,
    resolv: &'a Path,
    online: &'a watch::Sender<Option<Online>>,
}

impl Setup<'_> {
    fn report(&self, state: Option<Online>) {
        self.online.send_if_modified(|old| {
            let changed = *old != state;
            *old = state;
            changed
        });
    }

    fn online(&self, config: &Ipv4Config, ntp: Vec<std::net::Ipv4Addr>) -> Online {
        Online {
            interface: self.card.name.clone(),
            address: config.cidr().to_string(),
            ntp,
        }
    }

    async fn configure(&self, config: &Ipv4Config, seconds: u32) -> Result<(), Error> {
        self.netlink
            .configure(self.card.index, config, seconds)
            .await?;
        Ok(resolv::write(self.resolv, config.dns())?)
    }

    async fn keep_static(&self, config: &Ipv4Config) -> Result<(), Error> {
        self.configure(config, INFINITE).await?;
        log_config("static", &self.card, config);
        self.report(Some(self.online(config, Vec::new())));
        loop {
            tokio::time::sleep(CHECK).await;
            self.configure(config, INFINITE).await?;
        }
    }

    async fn dhcp(&self) -> Result<(), Error> {
        // Bound to the card, so broadcasts work before there is an address.
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, CLIENT_PORT))
            .await
            .map_err(Error::Socket)?;
        socket
            .bind_device(Some(self.card.name.as_bytes()))
            .map_err(Error::Socket)?;
        socket.set_broadcast(true).map_err(Error::Socket)?;

        let mut random = Random::open().map_err(Error::Random)?;
        let wanted = self.netlink.our_address(self.card.index).await?;
        let now = Instant::now();
        let mut client = Client::new(self.card.mac, wanted, now, move || random.next());
        let mut used = None;
        // One byte more, so that too large packets are noticed.
        let mut buffer = vec![0; MAX_PACKET + 1];
        loop {
            let actions = client.poll(Instant::now());
            self.perform(actions, &socket, &mut used).await?;

            let deadline = tokio::time::Instant::from_std(client.deadline());
            let received = tokio::select! {
                () = tokio::time::sleep_until(deadline) => continue,
                received = socket.recv_from(&mut buffer) => received,
            };
            let (len, from) = match received {
                Ok(received) => received,
                // For example an ICMP error for an earlier packet.
                Err(e) => {
                    debug!("cannot receive: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };
            let data = buffer.get(..len).unwrap_or_default();
            if from.port() != SERVER_PORT {
                continue;
            }
            match client.receive(data, Instant::now()) {
                Ok(actions) => self.perform(actions, &socket, &mut used).await?,
                Err(e) => debug!("ignored DHCP packet: {e}"),
            }
        }
    }

    async fn perform(
        &self,
        actions: Vec<Action>,
        socket: &UdpSocket,
        used: &mut Option<Ipv4Config>,
    ) -> Result<(), Error> {
        for action in actions {
            match action {
                Action::Send { data, to } => {
                    let to = SocketAddr::from((to.unwrap_or(Ipv4Addr::BROADCAST), SERVER_PORT));
                    // The client sends again later.
                    if let Err(e) = socket.send_to(&data, to).await {
                        debug!("cannot send to {to}: {e}");
                    }
                }
                Action::Configure { lease, seconds } => {
                    self.configure(&lease.config, seconds).await?;
                    let online = self.online(&lease.config, lease.ntp);
                    if used.as_ref() != Some(&lease.config) {
                        log_config("dhcp", &self.card, &lease.config);
                        *used = Some(lease.config);
                    }
                    self.report(Some(online));
                }
                Action::Deconfigure { reason } => {
                    warn!(interface = self.card.name, "address given up: {reason}");
                    *used = None;
                    self.netlink.deconfigure(self.card.index).await?;
                    resolv::write(self.resolv, &[])?;
                    self.report(None);
                }
            }
        }
        Ok(())
    }
}

/// `cargo xtask test vm` waits for this message.
fn log_config(source: &str, card: &Interface, config: &Ipv4Config) {
    info!(
        source,
        interface = card.name,
        address = %config.cidr(),
        gateway = ?config.gateway(),
        dns = ?config.dns(),
        "network configured"
    );
}

/// Random numbers from the kernel.
struct Random {
    file: std::fs::File,
    last: u32,
}

impl Random {
    fn open() -> io::Result<Self> {
        let mut random = Self {
            file: std::fs::File::open("/dev/urandom")?,
            last: 0,
        };
        // Reading must work at least once.
        random.last = random.read()?;
        Ok(random)
    }

    fn read(&mut self) -> io::Result<u32> {
        let mut bytes = [0; 4];
        self.file.read_exact(&mut bytes)?;
        Ok(u32::from_ne_bytes(bytes))
    }

    fn next(&mut self) -> u32 {
        // Not expected to fail; the numbers still change if it does.
        self.last = self.read().unwrap_or(self.last.wrapping_add(0x9e37_79b9));
        self.last
    }
}
