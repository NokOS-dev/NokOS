//! Bounded, read-only RTM_GETLINK snapshots for a single network namespace.

use std::collections::{BTreeMap, HashSet};
use std::io::{self, ErrorKind};
use std::time::{Duration, Instant};

use netlink_packet_route::RouteNetlinkMessage;
use netlink_packet_route::link::{LinkAttribute, LinkMessage, Stats64};
use rtnetlink::packet_core::{
    Emitable, NLM_F_DUMP, NLM_F_DUMP_INTR, NLM_F_REQUEST, NLMSG_ALIGNTO, NetlinkBuffer,
    NetlinkMessage, NetlinkPayload, NlasIterator,
};
use rtnetlink::sys::{Socket, SocketAddr, protocols::NETLINK_ROUTE};
use rustix::event::{PollFd, PollFlags, Timespec, poll};

const DUMP_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_LINKS: usize = 256;
const MAX_DATAGRAM: usize = 64 * 1024;
const SEQUENCE: u32 = 1;

// Linux UAPI if_link.h. We need the first eight u64 fields, before any
// optional trailing fields. The generic decoder zero-pads short attributes.
const IFLA_STATS64: u16 = 23;
const REQUIRED_STATS64_BYTES: usize = size_of::<[u64; 8]>();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Counters {
    pub rx_bytes: u64,
    pub rx_packets: u64,
    pub rx_errors: u64,
    pub rx_dropped: u64,
    pub tx_bytes: u64,
    pub tx_packets: u64,
    pub tx_errors: u64,
    pub tx_dropped: u64,
}

impl From<Stats64> for Counters {
    fn from(stats: Stats64) -> Self {
        Self {
            rx_bytes: stats.rx_bytes,
            rx_packets: stats.rx_packets,
            rx_errors: stats.rx_errors,
            rx_dropped: stats.rx_dropped,
            tx_bytes: stats.tx_bytes,
            tx_packets: stats.tx_packets,
            tx_errors: stats.tx_errors,
            tx_dropped: stats.tx_dropped,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterfaceStats {
    pub ifindex: u32,
    pub name: String,
    /// None means the link did not supply IFLA_STATS64.
    pub counters: Option<Counters>,
}

/// Opens a fresh route socket in the calling thread's network namespace.
/// The caller must establish its scope and run this blocking operation off
/// the async executor. An incomplete dump is an error and yields no snapshot.
pub fn read() -> io::Result<Vec<InterfaceStats>> {
    let deadline = Instant::now() + DUMP_TIMEOUT;
    let mut socket = Socket::new(NETLINK_ROUTE)?;
    socket.set_non_blocking(true)?;
    socket.bind_auto()?;

    let mut request = NetlinkMessage::from(RouteNetlinkMessage::GetLink(LinkMessage::default()));
    request.header.flags = NLM_F_REQUEST | NLM_F_DUMP;
    request.header.sequence_number = SEQUENCE;
    request.finalize();
    let mut message = vec![0; request.buffer_len()];
    request.serialize(&mut message);
    if socket.send_to(&message, &SocketAddr::new(0, 0), 0)? != message.len() {
        return Err(io::Error::new(
            ErrorKind::WriteZero,
            "short RTM_GETLINK request",
        ));
    }

    // Read directly from the rtnetlink socket so neither decoded messages
    // nor datagrams can accumulate in an unbounded connection queue.
    let mut datagram = vec![0; MAX_DATAGRAM];
    let mut dump = LinkDump::default();
    loop {
        wait_readable(&socket, deadline)?;
        let (length, source) = match socket.recv_from(&mut datagram.as_mut_slice(), 0) {
            Ok(received) => received,
            Err(error)
                if matches!(error.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock) =>
            {
                continue;
            }
            Err(error) => return Err(error),
        };
        if source != SocketAddr::new(0, 0) {
            return Err(invalid("RTM_GETLINK reply did not come from the kernel"));
        }
        if length == 0 || length >= datagram.len() {
            return Err(invalid("empty or oversized RTM_GETLINK datagram"));
        }
        if dump.ingest(&datagram[..length])? {
            return Ok(dump.links.into_values().collect());
        }
    }
}

fn wait_readable(socket: &Socket, deadline: Instant) -> io::Result<()> {
    let mut fds = [PollFd::new(socket, PollFlags::IN)];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                ErrorKind::TimedOut,
                "RTM_GETLINK dump timed out",
            ));
        }
        let timeout = Timespec::try_from(remaining).map_err(invalid)?;
        match poll(&mut fds, Some(&timeout)) {
            Ok(0) | Err(rustix::io::Errno::INTR) => continue,
            Ok(_) => return Ok(()),
            Err(error) => return Err(error.into()),
        }
    }
}

#[derive(Default)]
struct LinkDump {
    links: BTreeMap<u32, InterfaceStats>,
    names: HashSet<String>,
}

impl LinkDump {
    /// Returns true only upon a successful NLMSG_DONE.
    fn ingest(&mut self, mut datagram: &[u8]) -> io::Result<bool> {
        while !datagram.is_empty() {
            let frame = NetlinkBuffer::new_checked(datagram).map_err(invalid)?;
            let length = frame.length() as usize;
            let next = length
                .next_multiple_of(usize::from(NLMSG_ALIGNTO))
                .min(datagram.len());
            if frame.sequence_number() != SEQUENCE {
                return Err(invalid("unexpected RTM_GETLINK sequence"));
            }
            if frame.flags() & NLM_F_DUMP_INTR != 0 {
                return Err(io::Error::new(
                    ErrorKind::Interrupted,
                    "RTM_GETLINK dump interrupted",
                ));
            }
            let message = NetlinkMessage::<RouteNetlinkMessage>::deserialize(&datagram[..length])
                .map_err(invalid)?;
            match message.payload {
                NetlinkPayload::InnerMessage(RouteNetlinkMessage::NewLink(link)) => {
                    if self.links.len() == MAX_LINKS {
                        return Err(invalid("RTM_GETLINK link limit exceeded"));
                    }
                    let sample = parse_link(link, frame.payload())?;
                    if self.links.contains_key(&sample.ifindex)
                        || !self.names.insert(sample.name.clone())
                    {
                        return Err(invalid("duplicate interface identity in RTM_GETLINK dump"));
                    }
                    self.links.insert(sample.ifindex, sample);
                }
                NetlinkPayload::Done(done) if done.code == 0 && next == datagram.len() => {
                    return Ok(true);
                }
                NetlinkPayload::Done(done) if done.code < 0 => {
                    return Err(io::Error::from_raw_os_error(done.code.saturating_neg()));
                }
                NetlinkPayload::Error(error) => {
                    return Err(error.to_io());
                }
                _ => return Err(invalid("unexpected RTM_GETLINK reply")),
            }
            datagram = &datagram[next..];
        }
        Ok(false)
    }
}

fn parse_link(link: LinkMessage, payload: &[u8]) -> io::Result<InterfaceStats> {
    let attributes = payload
        .get(link.header.buffer_len()..)
        .ok_or_else(|| invalid("short link header"))?;
    for attribute in NlasIterator::new(attributes) {
        let attribute = attribute.map_err(invalid)?;
        if attribute.kind() == IFLA_STATS64 && attribute.value().len() < REQUIRED_STATS64_BYTES {
            return Err(invalid("short IFLA_STATS64 counters"));
        }
    }

    let mut name = None;
    let mut counters = None;
    for attribute in link.attributes {
        match attribute {
            LinkAttribute::IfName(value) if name.is_none() => name = Some(value),
            LinkAttribute::Stats64(value) if counters.is_none() => counters = Some(value.into()),
            LinkAttribute::IfName(_) | LinkAttribute::Stats64(_) => {
                return Err(invalid("duplicate interface name or counter attribute"));
            }
            _ => {}
        }
    }
    let name = name
        .filter(|value| !value.is_empty())
        .ok_or_else(|| invalid("missing interface name"))?;
    let ifindex = link.header.index;
    if ifindex == 0 {
        return Err(invalid("missing interface index"));
    }
    Ok(InterfaceStats {
        ifindex,
        name,
        counters,
    })
}

fn invalid(error: impl std::fmt::Display) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, error.to_string())
}

#[cfg(test)]
mod tests;
