//! DHCPv4 messages (RFC 2131, RFC 2132).
//!
//! Received bytes come from the network and are not trusted: parsing never
//! panics and refuses anything unclear.

use std::net::Ipv4Addr;

use crate::config::{self, Cidr, ConfigError, Ipv4Config};

pub type Mac = [u8; 6];

/// Fixed part and magic cookie.
const HEADER: usize = 240;
/// Larger than an Ethernet frame can carry.
pub const MAX_PACKET: usize = 1500;
/// Some servers and relays drop shorter messages.
const MIN_SEND: usize = 300;
const COOKIE: [u8; 4] = [99, 130, 83, 99];
const BROADCAST_FLAG: u16 = 0x8000;
/// Shorter leases would mean constant renewing.
const MIN_LEASE: u32 = 60;
pub const INFINITE: u32 = u32::MAX;
/// More time servers would only slow down a check.
const MAX_NTP: usize = 3;

mod option {
    pub const MASK: u8 = 1;
    pub const ROUTER: u8 = 3;
    pub const DNS: u8 = 6;
    pub const NTP: u8 = 42;
    pub const REQUESTED: u8 = 50;
    pub const LEASE: u8 = 51;
    pub const OVERLOAD: u8 = 52;
    pub const TYPE: u8 = 53;
    pub const SERVER: u8 = 54;
    pub const PARAMETERS: u8 = 55;
    pub const MAX_SIZE: u8 = 57;
    pub const T1: u8 = 58;
    pub const T2: u8 = 59;
    pub const CLIENT_ID: u8 = 61;
    pub const END: u8 = 255;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PacketError {
    #[error("wrong size")]
    Size,
    #[error("not a DHCP reply for Ethernet")]
    Format,
    #[error("for another request")]
    Transaction,
    #[error("for another machine")]
    Mac,
    #[error("cut off options")]
    Truncated,
    #[error("option {0} appears twice")]
    Duplicate(u8),
    #[error("option {0} has a wrong length or value")]
    Option(u8),
    #[error("option {0} is missing")]
    Missing(u8),
    #[error("unusable settings: {0}")]
    Config(#[from] ConfigError),
}

/// What a server offers or confirms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lease {
    pub config: Ipv4Config,
    pub server: Ipv4Addr,
    /// Seconds, or [`INFINITE`].
    pub seconds: u32,
    /// Seconds until renewing and rebinding start.
    pub t1: u32,
    pub t2: u32,
    /// Time servers (option 42), at most three.
    pub ntp: Vec<Ipv4Addr>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    Offer(Lease),
    Ack(Lease),
    Nak { server: Ipv4Addr },
}

/// What the client asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request {
    /// Looks for servers, hoping for `wanted`.
    Discover { wanted: Option<Ipv4Addr> },
    /// Accepts an offer.
    Select { address: Ipv4Addr, server: Ipv4Addr },
    /// Renews or rebinds the address in use.
    Extend { address: Ipv4Addr },
}

pub fn build(request: Request, mac: Mac, xid: u32, seconds: u16) -> Vec<u8> {
    let (kind, in_use, flags) = match request {
        Request::Discover { .. } => (1, Ipv4Addr::UNSPECIFIED, BROADCAST_FLAG),
        Request::Select { .. } => (3, Ipv4Addr::UNSPECIFIED, BROADCAST_FLAG),
        // The machine can already receive packets for its address.
        Request::Extend { address } => (3, address, 0),
    };
    let mut out = vec![1, 1, 6, 0];
    out.extend(xid.to_be_bytes());
    out.extend(seconds.to_be_bytes());
    out.extend(flags.to_be_bytes());
    out.extend(in_use.octets());
    // Addresses filled in by servers and relays.
    out.extend([0; 12]);
    out.extend(mac);
    // Rest of the hardware address, server name and file name.
    out.extend([0; 10 + 64 + 128]);
    out.extend(COOKIE);

    let mut add = |code: u8, data: &[u8]| {
        // Every option below is far shorter than 256 bytes.
        out.extend([code, data.len() as u8]);
        out.extend(data);
    };
    add(option::TYPE, &[kind]);
    let [a, b, c, d, e, f] = mac;
    add(option::CLIENT_ID, &[1, a, b, c, d, e, f]);
    match request {
        Request::Discover { wanted } => {
            if let Some(address) = wanted {
                add(option::REQUESTED, &address.octets());
            }
        }
        Request::Select { address, server } => {
            add(option::REQUESTED, &address.octets());
            add(option::SERVER, &server.octets());
        }
        Request::Extend { .. } => {}
    }
    add(
        option::PARAMETERS,
        &[
            option::MASK,
            option::ROUTER,
            option::DNS,
            option::NTP,
            option::LEASE,
            option::T1,
            option::T2,
        ],
    );
    add(option::MAX_SIZE, &(MAX_PACKET as u16).to_be_bytes());
    out.push(option::END);
    if out.len() < MIN_SEND {
        out.resize(MIN_SEND, 0);
    }
    out
}

pub fn parse(data: &[u8], mac: Mac, xid: u32) -> Result<Reply, PacketError> {
    if data.len() > MAX_PACKET {
        return Err(PacketError::Size);
    }
    let (header, rest) = data.split_at_checked(HEADER).ok_or(PacketError::Size)?;
    let field = |start: usize, len: usize| header.get(start..start + len).unwrap_or_default();
    // Operation, hardware type and hardware address length.
    if field(0, 3) != [2, 1, 6] || field(236, 4) != COOKIE {
        return Err(PacketError::Format);
    }
    if field(4, 4) != xid.to_be_bytes() {
        return Err(PacketError::Transaction);
    }
    if field(28, 6) != mac {
        return Err(PacketError::Mac);
    }
    let mut options = Options::default();
    options.read(rest)?;
    // The options can continue in the fields for the file and server names.
    let overload = match options.overload {
        None => 0,
        Some([n @ 1..=3]) => *n,
        Some(_) => return Err(PacketError::Option(option::OVERLOAD)),
    };
    if overload & 1 != 0 {
        options.read(field(108, 128))?;
    }
    if overload & 2 != 0 {
        options.read(field(44, 64))?;
    }
    let address = quad(field(16, 4)).ok_or(PacketError::Format)?;
    options.reply(address)
}

#[derive(Debug, Default)]
struct Options<'a> {
    mask: Option<&'a [u8]>,
    router: Option<&'a [u8]>,
    dns: Option<&'a [u8]>,
    ntp: Option<&'a [u8]>,
    lease: Option<&'a [u8]>,
    overload: Option<&'a [u8]>,
    kind: Option<&'a [u8]>,
    server: Option<&'a [u8]>,
    t1: Option<&'a [u8]>,
    t2: Option<&'a [u8]>,
}

impl<'a> Options<'a> {
    fn read(&mut self, mut data: &'a [u8]) -> Result<(), PacketError> {
        loop {
            let (&code, rest) = data.split_first().ok_or(PacketError::Truncated)?;
            data = rest;
            match code {
                0 => continue,
                option::END => return Ok(()),
                _ => {}
            }
            let (&len, rest) = data.split_first().ok_or(PacketError::Truncated)?;
            let (value, rest) = rest
                .split_at_checked(usize::from(len))
                .ok_or(PacketError::Truncated)?;
            data = rest;
            let slot = match code {
                option::MASK => &mut self.mask,
                option::ROUTER => &mut self.router,
                option::DNS => &mut self.dns,
                option::NTP => &mut self.ntp,
                option::LEASE => &mut self.lease,
                option::OVERLOAD => &mut self.overload,
                option::TYPE => &mut self.kind,
                option::SERVER => &mut self.server,
                option::T1 => &mut self.t1,
                option::T2 => &mut self.t2,
                _ => continue,
            };
            if slot.replace(value).is_some() {
                return Err(PacketError::Duplicate(code));
            }
        }
    }

    fn reply(&self, address: Ipv4Addr) -> Result<Reply, PacketError> {
        let [kind] = need(self.kind, option::TYPE)? else {
            return Err(PacketError::Option(option::TYPE));
        };
        let server = one(need(self.server, option::SERVER)?, option::SERVER)?;
        if !config::is_machine(server) {
            return Err(PacketError::Option(option::SERVER));
        }
        match kind {
            2 => Ok(Reply::Offer(self.lease(address, server)?)),
            5 => Ok(Reply::Ack(self.lease(address, server)?)),
            6 => Ok(Reply::Nak { server }),
            _ => Err(PacketError::Option(option::TYPE)),
        }
    }

    fn lease(&self, address: Ipv4Addr, server: Ipv4Addr) -> Result<Lease, PacketError> {
        let mask = one(need(self.mask, option::MASK)?, option::MASK)?;
        // The first router is the preferred one. Extra DNS servers are dropped.
        let gateway = list(self.router, option::ROUTER)?.first().copied();
        let mut dns = list(self.dns, option::DNS)?;
        dns.truncate(config::MAX_DNS);
        let mut ntp = list(self.ntp, option::NTP)?;
        if !ntp.iter().all(|a| config::is_machine(*a)) {
            return Err(PacketError::Option(option::NTP));
        }
        ntp.truncate(MAX_NTP);
        let config = Ipv4Config::new(Cidr::from_mask(address, mask)?, gateway, dns)?;

        let seconds = number(need(self.lease, option::LEASE)?, option::LEASE)?;
        if seconds < MIN_LEASE {
            return Err(PacketError::Option(option::LEASE));
        }
        let t1 = self.t1.map(|v| number(v, option::T1)).transpose()?;
        let t2 = self.t2.map(|v| number(v, option::T2)).transpose()?;
        let t2 = t2.unwrap_or(seconds - seconds / 8);
        let t1 = t1.unwrap_or(seconds / 2);
        // Values that make no sense together are replaced.
        let (t1, t2) = if 0 < t1 && t1 < t2 && t2 < seconds {
            (t1, t2)
        } else {
            (seconds / 2, seconds - seconds / 8)
        };
        Ok(Lease {
            config,
            server,
            seconds,
            t1,
            t2,
            ntp,
        })
    }
}

fn need(value: Option<&[u8]>, code: u8) -> Result<&[u8], PacketError> {
    value.ok_or(PacketError::Missing(code))
}

fn quad(value: &[u8]) -> Option<Ipv4Addr> {
    <[u8; 4]>::try_from(value).ok().map(Ipv4Addr::from)
}

fn one(value: &[u8], code: u8) -> Result<Ipv4Addr, PacketError> {
    quad(value).ok_or(PacketError::Option(code))
}

fn number(value: &[u8], code: u8) -> Result<u32, PacketError> {
    Ok(u32::from(one(value, code)?))
}

/// A missing option is an empty list.
fn list(value: Option<&[u8]>, code: u8) -> Result<Vec<Ipv4Addr>, PacketError> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    if value.is_empty() {
        return Err(PacketError::Option(code));
    }
    value.chunks(4).map(|chunk| one(chunk, code)).collect()
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub const MAC: Mac = [0x52, 0x54, 0, 0x12, 0x34, 0x56];
    const XID: u32 = 0x1234_5678;

    pub fn ip(text: &str) -> Ipv4Addr {
        text.parse().unwrap()
    }

    /// A server message without options.
    fn header(xid: u32) -> Vec<u8> {
        let mut out = vec![0; HEADER];
        out[..3].copy_from_slice(&[2, 1, 6]);
        out[4..8].copy_from_slice(&xid.to_be_bytes());
        out[16..20].copy_from_slice(&[10, 0, 2, 15]);
        out[28..34].copy_from_slice(&MAC);
        out[236..].copy_from_slice(&COOKIE);
        out
    }

    /// Good options of an offer or confirmation.
    fn options(kind: u8) -> Vec<(u8, Vec<u8>)> {
        vec![
            (53, vec![kind]),
            (54, vec![10, 0, 2, 2]),
            (1, vec![255, 255, 255, 0]),
            (3, vec![10, 0, 2, 2]),
            (6, vec![10, 0, 2, 3, 8, 8, 8, 8]),
            (42, vec![10, 0, 2, 2]),
            (51, vec![0, 0, 14, 16]),
        ]
    }

    fn with(xid: u32, options: &[(u8, Vec<u8>)]) -> Vec<u8> {
        let mut out = header(xid);
        for (code, data) in options {
            out.extend([*code, data.len() as u8]);
            out.extend(data);
        }
        out.push(255);
        out
    }

    /// A good server message, for the tests of the client.
    pub fn message(xid: u32, kind: u8) -> Vec<u8> {
        with(xid, &options(kind))
    }

    fn set(options: &mut Vec<(u8, Vec<u8>)>, code: u8, data: &[u8]) {
        options.retain(|o| o.0 != code);
        options.push((code, data.to_vec()));
    }

    fn parse_with(code: u8, data: &[u8]) -> Result<Reply, PacketError> {
        let mut options = options(5);
        set(&mut options, code, data);
        parse(&with(XID, &options), MAC, XID)
    }

    #[test]
    fn good_messages_are_read() {
        let Ok(Reply::Ack(lease)) = parse(&message(XID, 5), MAC, XID) else {
            panic!("not read");
        };
        assert_eq!(lease.config.cidr().to_string(), "10.0.2.15/24");
        assert_eq!(lease.config.gateway(), Some(ip("10.0.2.2")));
        assert_eq!(lease.config.dns(), [ip("10.0.2.3"), ip("8.8.8.8")]);
        assert_eq!(lease.ntp, [ip("10.0.2.2")]);
        assert_eq!((lease.seconds, lease.t1, lease.t2), (3600, 1800, 3150));
        assert!(matches!(
            parse(&message(XID, 2), MAC, XID),
            Ok(Reply::Offer(_))
        ));
        let nak = with(XID, &[(53, vec![6]), (54, vec![10, 0, 2, 2])]);
        let server = ip("10.0.2.2");
        assert_eq!(parse(&nak, MAC, XID), Ok(Reply::Nak { server }));
    }

    #[test]
    fn messages_for_others_are_refused() {
        let good = message(XID, 5);
        assert_eq!(parse(&good, MAC, 1), Err(PacketError::Transaction));
        assert_eq!(parse(&good, [1; 6], XID), Err(PacketError::Mac));
        for (position, value) in [(0, 1), (1, 6), (2, 8), (236, 0)] {
            let mut bad = good.clone();
            bad[position] = value;
            assert_eq!(parse(&bad, MAC, XID), Err(PacketError::Format));
        }
    }

    #[test]
    fn every_cut_off_message_is_refused() {
        let good = message(XID, 5);
        for len in 0..good.len() {
            assert!(parse(&good[..len], MAC, XID).is_err(), "{len}");
        }
        let mut long = good;
        long.resize(MAX_PACKET + 1, 0);
        assert_eq!(parse(&long, MAC, XID), Err(PacketError::Size));
    }

    #[test]
    fn repeated_and_missing_options_are_refused() {
        for (code, data) in options(5) {
            let mut twice = options(5);
            twice.push((code, data));
            let result = parse(&with(XID, &twice), MAC, XID);
            assert_eq!(result, Err(PacketError::Duplicate(code)));
        }
        for code in [53, 54, 1, 51] {
            let mut missing = options(5);
            missing.retain(|o| o.0 != code);
            let result = parse(&with(XID, &missing), MAC, XID);
            assert_eq!(result, Err(PacketError::Missing(code)));
        }
        for code in [3, 6, 42] {
            let mut missing = options(5);
            missing.retain(|o| o.0 != code);
            assert!(parse(&with(XID, &missing), MAC, XID).is_ok());
        }
    }

    #[test]
    fn bad_values_are_refused() {
        for (code, data) in [
            (53, &[][..]),
            (53, &[5, 5]),
            (53, &[1]),
            (54, &[0, 0, 0, 0]),
            (54, &[10, 0, 2]),
            (1, &[255, 0, 255, 0]),
            (1, &[255, 255, 255, 0, 0]),
            (3, &[]),
            (3, &[10, 0, 2]),
            (3, &[10, 9, 9, 9]),
            (6, &[8, 8, 8, 8, 8]),
            (6, &[0, 0, 0, 0]),
            (6, &[224, 0, 0, 1]),
            (42, &[]),
            (42, &[10, 0, 2]),
            (42, &[0, 0, 0, 0]),
            (42, &[127, 0, 0, 1]),
            (51, &[0, 0, 0, 59]),
            (51, &[0, 0, 60]),
            (52, &[0]),
            (52, &[4]),
            (58, &[1]),
        ] {
            assert!(parse_with(code, data).is_err(), "{code} {data:?}");
        }
        // The offered address itself.
        for address in [[0, 0, 0, 0], [10, 0, 2, 255], [127, 0, 0, 1]] {
            let mut bad = message(XID, 5);
            bad[16..20].copy_from_slice(&address);
            assert!(parse(&bad, MAC, XID).is_err(), "{address:?}");
        }
    }

    #[test]
    fn times_that_make_no_sense_are_replaced() {
        for (t1, t2) in [(0, 100), (200, 100), (100, 3600), (u32::MAX, u32::MAX)] {
            let mut options = options(5);
            set(&mut options, 58, &u32::to_be_bytes(t1));
            set(&mut options, 59, &u32::to_be_bytes(t2));
            let Ok(Reply::Ack(lease)) = parse(&with(XID, &options), MAC, XID) else {
                panic!("not read");
            };
            assert_eq!((lease.t1, lease.t2), (1800, 3150));
        }
    }

    #[test]
    fn options_continue_in_the_name_fields() {
        let mut split = options(5);
        split.retain(|o| o.0 != 1 && o.0 != 51);
        split.push((52, vec![3]));
        let mut data = with(XID, &split);
        data[108..115].copy_from_slice(&[1, 4, 255, 255, 255, 0, 255]);
        data[44..51].copy_from_slice(&[51, 4, 0, 0, 14, 16, 255]);
        assert!(parse(&data, MAC, XID).is_ok());
        // Repeated across fields.
        data[44..51].copy_from_slice(&[1, 4, 255, 255, 255, 0, 255]);
        assert_eq!(parse(&data, MAC, XID), Err(PacketError::Duplicate(1)));
    }

    /// Repeatable random numbers (xorshift).
    struct Random(u64);

    impl Random {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
    }

    #[test]
    fn random_bytes_never_panic() {
        let mut random = Random(0x9e37_79b9_7f4a_7c15);
        for _ in 0..100_000 {
            let len = random.next() as usize % 600;
            let mut data: Vec<u8> = (0..len).map(|_| random.next() as u8).collect();
            let _ = parse(&data, MAC, XID);
            // The same bytes as options behind a good header.
            data.splice(..0, header(XID));
            let _ = parse(&data, MAC, XID);
        }
        // Good messages with a few changed bytes get deeper.
        let good = message(XID, 5);
        for _ in 0..200_000 {
            let mut data = good.clone();
            for _ in 0..=random.next() % 4 {
                let position = random.next() as usize % data.len();
                data[position] = random.next() as u8;
            }
            let _ = parse(&data, MAC, XID);
        }
    }

    #[test]
    fn requests_have_the_right_fields() {
        let (address, server) = (ip("10.0.2.15"), ip("10.0.2.2"));
        let has = |data: &[u8], option: &[u8]| data.windows(option.len()).any(|w| w == option);

        let data = build(Request::Discover { wanted: None }, MAC, XID, 7);
        assert!(data.len() >= MIN_SEND);
        assert_eq!(data[..4], [1, 1, 6, 0]);
        assert_eq!(data[4..8], XID.to_be_bytes());
        assert_eq!(data[8..12], [0, 7, 0x80, 0]);
        assert_eq!(data[28..34], MAC);
        assert_eq!(data[236..243], [99, 130, 83, 99, 53, 1, 1]);
        assert!(!has(&data, &[50, 4]));

        let data = build(Request::Select { address, server }, MAC, XID, 0);
        assert_eq!(data[240..243], [53, 1, 3]);
        assert!(has(&data, &[50, 4, 10, 0, 2, 15, 54, 4, 10, 0, 2, 2]));
        assert_eq!(data[12..16], [0; 4]);

        let data = build(Request::Extend { address }, MAC, XID, 0);
        assert_eq!(data[10..16], [0, 0, 10, 0, 2, 15]);
        assert!(!has(&data, &[50, 4, 10]) && !has(&data, &[54, 4, 10]));
    }
}
