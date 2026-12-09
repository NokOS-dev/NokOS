//! Keeps the clock right with SNTP once the network is up.

use std::io::{self, Read};
use std::net::SocketAddr;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rustix::time::{ClockId, Timespec, clock_settime};
use tokio::net::UdpSocket;
use tokio::sync::watch;
use tracing::{debug, info, warn};

use crate::Online;
use crate::sntp::{self, Decision, MAX_DELAY, MAX_PACKET, Nanos, Sample, Schedule, Server};

/// Questions to each server; only the quickest answer counts.
const SAMPLES: usize = 4;
/// Pause between questions, so that servers do not see a burst.
const SPACING: Duration = Duration::from_millis(250);
/// Longest wait for one answer; slower ones are too unsure anyway.
const ANSWER: Duration = MAX_DELAY;
const LOOKUP: Duration = Duration::from_secs(5);

/// Runs until `stopping` becomes true; never gives up. Uses the time servers from
/// DHCP if there are any, else `fallback`. `synchronized` becomes true after
/// the first successful check.
pub async fn run(
    fallback: Vec<Server>,
    mut online: watch::Receiver<Option<Online>>,
    synchronized: watch::Sender<bool>,
    mut stopping: watch::Receiver<bool>,
) {
    let mut schedule = Schedule::new();
    loop {
        let servers = tokio::select! {
            _ = stopping.wait_for(|stop| *stop) => return,
            state = online.wait_for(Option::is_some) => match state {
                Ok(state) => servers(state.as_ref(), &fallback),
                // nokd is ending.
                Err(_) => return,
            },
        };
        let wait = match check(&servers).await {
            Ok(()) => {
                synchronized.send_if_modified(|done| !std::mem::replace(done, true));
                schedule.succeeded()
            }
            Err(e) => {
                let wait = schedule.failed();
                warn!(
                    "time not synchronized: {e}; next try in {} s",
                    wait.as_secs()
                );
                wait
            }
        };
        if tokio::time::timeout(wait, stopping.wait_for(|stop| *stop))
            .await
            .is_ok()
        {
            return;
        }
    }
}

fn servers(online: Option<&Online>, fallback: &[Server]) -> Vec<Server> {
    let from_dhcp: Vec<_> = online.map_or(&[][..], |o| &o.ntp).iter().collect();
    if from_dhcp.is_empty() {
        return fallback.to_vec();
    }
    from_dhcp
        .into_iter()
        .map(|address| Server {
            host: address.to_string(),
            port: sntp::DEFAULT_PORT,
        })
        .collect()
}

async fn check(servers: &[Server]) -> Result<(), String> {
    let mut samples = Vec::new();
    let mut problems = Vec::new();
    for server in servers {
        match ask(server).await {
            Ok(mut more) => samples.append(&mut more),
            Err(e) => problems.push(format!("{server}: {e}")),
        }
    }
    let Some(best) = sntp::best(&samples) else {
        return Err(problems.join("; "));
    };
    match sntp::decide(now(), best) {
        Decision::Keep => {}
        Decision::Step { to, backwards } => step(to, backwards, best)?,
        Decision::Refuse => {
            return Err(format!(
                "the servers say it is before {}, which cannot be",
                sntp::MIN_TIME / 1_000_000_000
            ));
        }
    }
    // After every successful check; `cargo xtask test vm` waits for it.
    info!(
        offset_ms = best.offset / 1_000_000,
        delay_ms = best.delay.as_millis(),
        "time synchronized"
    );
    Ok(())
}

fn step(to: Nanos, backwards: bool, sample: Sample) -> Result<(), String> {
    let seconds = to.div_euclid(1_000_000_000);
    let timespec = Timespec {
        tv_sec: i64::try_from(seconds).map_err(|e| e.to_string())?,
        // In 0..1e9, so it fits.
        tv_nsec: to.rem_euclid(1_000_000_000) as _,
    };
    clock_settime(ClockId::Realtime, timespec).map_err(|e| format!("cannot set the clock: {e}"))?;
    let offset_s = sample.offset as f64 / 1e9;
    if backwards {
        // Later times already written, for example in logs, now look like the
        // future.
        warn!(offset_s, "clock moved back");
    }
    info!(offset_s, "clock set");
    Ok(())
}

/// Samples from one server; errors only if there is none.
async fn ask(server: &Server) -> Result<Vec<Sample>, String> {
    let address = resolve(server).await?;
    let socket = UdpSocket::bind("0.0.0.0:0")
        .await
        .map_err(|e| e.to_string())?;
    let mut random = std::fs::File::open("/dev/urandom").map_err(|e| e.to_string())?;
    let mut samples = Vec::new();
    let mut last = String::from("no answer");
    for i in 0..SAMPLES {
        if i > 0 {
            tokio::time::sleep(SPACING).await;
        }
        match exchange(&socket, address, &mut random).await {
            Ok(sample) => samples.push(sample),
            // The server wants us to stop: do not ask again now.
            Err(e @ sntp::ReplyError::KissOfDeath(_)) => return Err(e.to_string()),
            Err(e) => last = e.to_string(),
        }
    }
    if samples.is_empty() {
        return Err(last);
    }
    Ok(samples)
}

async fn resolve(server: &Server) -> Result<SocketAddr, String> {
    let lookup = tokio::net::lookup_host((server.host.as_str(), server.port));
    let addresses = tokio::time::timeout(LOOKUP, lookup)
        .await
        .map_err(|_| "name lookup took too long".to_owned())?
        .map_err(|e| format!("cannot find the address: {e}"))?;
    // Only IPv4 for now (docs/plan.md §5.7).
    addresses
        .into_iter()
        .find(SocketAddr::is_ipv4)
        .ok_or_else(|| "no IPv4 address".to_owned())
}

/// One question and its answer. Packets from elsewhere, and answers that do not
/// fit the question, are ignored until the time is up.
async fn exchange(
    socket: &UdpSocket,
    server: SocketAddr,
    random: &mut std::fs::File,
) -> Result<Sample, sntp::ReplyError> {
    let timeout = |_| sntp::ReplyError::Delay(ANSWER);
    let nonce = nonce(random).map_err(|_| sntp::ReplyError::Origin)?;
    let asked = now();
    let started = Instant::now();
    socket
        .send_to(&sntp::request(nonce), server)
        .await
        .map_err(|_| sntp::ReplyError::Delay(Duration::ZERO))?;
    let mut buffer = vec![0; MAX_PACKET + 1];
    let deadline = tokio::time::Instant::from_std(started + ANSWER);
    let mut last = sntp::ReplyError::Delay(ANSWER);
    loop {
        let received = tokio::time::timeout_at(deadline, socket.recv_from(&mut buffer)).await;
        let (len, from) = match received.map_err(timeout) {
            Ok(Ok(received)) => received,
            Ok(Err(e)) => {
                debug!("cannot receive: {e}");
                continue;
            }
            // The time is up: report why earlier packets were not used.
            Err(_) => return Err(last),
        };
        let waited = started.elapsed();
        if from != server {
            debug!(%from, "ignored a time packet from another address");
            continue;
        }
        let data = buffer.get(..len).unwrap_or_default();
        match sntp::parse(data, nonce).and_then(|reply| sntp::sample(asked, waited, &reply)) {
            Ok(sample) => return Ok(sample),
            Err(e @ sntp::ReplyError::KissOfDeath(_)) => return Err(e),
            Err(e) => {
                debug!(%server, "ignored a time packet: {e}");
                last = e;
            }
        }
    }
}

fn nonce(random: &mut std::fs::File) -> io::Result<u64> {
    let mut bytes = [0; 8];
    random.read_exact(&mut bytes)?;
    Ok(u64::from_ne_bytes(bytes))
}

/// The clock that is being set; may be anything at first, even before 1970.
fn now() -> Nanos {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(after) => after.as_nanos() as Nanos,
        Err(e) => -(e.duration().as_nanos() as Nanos),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dhcp_servers_win_over_the_fallback() {
        let fallback: Vec<Server> = vec!["time.example.com".parse().unwrap()];
        let online = |ntp| Online {
            interface: "eth0".into(),
            address: "10.0.2.15/24".into(),
            ntp,
        };
        let dhcp = online(vec!["10.0.2.2".parse().unwrap()]);
        let none = online(vec![]);
        let used = servers(Some(&dhcp), &fallback);
        assert_eq!(used, ["10.0.2.2:123".parse::<Server>().unwrap()]);
        assert_eq!(servers(Some(&none), &fallback), fallback);
        assert_eq!(servers(None, &fallback), fallback);
    }
}
