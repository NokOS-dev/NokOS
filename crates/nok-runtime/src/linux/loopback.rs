//! Brings up `lo` in a new network namespace with one rtnetlink request, in
//! place of the `loopback` CNI plugin (#94 decision 3).

use rustix::net::netlink::SocketAddrNetlink;
use rustix::net::{AddressFamily, RecvFlags, SendFlags, SocketType};

/// The loopback device's index in every network namespace
/// (`LOOPBACK_IFINDEX` in the kernel).
const LOOPBACK_INDEX: i32 = 1;
const RTM_NEWLINK: u16 = 16;
const NLMSG_ERROR: u16 = 2;
const NLM_F_REQUEST: u16 = 0x1;
const NLM_F_ACK: u16 = 0x4;
const IFF_UP: u32 = 0x1;
/// `nlmsghdr` (16 bytes) and `ifinfomsg` (16 bytes).
const REQUEST_LEN: usize = 32;
const SEQUENCE: u32 = 1;

/// Sets `lo` up in the calling thread's network namespace.
pub fn up() -> Result<(), String> {
    // NETLINK_ROUTE is protocol 0, which rustix spells `None`.
    let socket = rustix::net::socket(AddressFamily::NETLINK, SocketType::RAW, None)
        .map_err(|e| format!("netlink socket: {e}"))?;
    rustix::net::sendto(
        &socket,
        &request(),
        SendFlags::empty(),
        &SocketAddrNetlink::new(0, 0),
    )
    .map_err(|e| format!("netlink send: {e}"))?;
    let mut reply = [0u8; 256];
    let (len, _) = rustix::net::recv(&socket, &mut reply[..], RecvFlags::empty())
        .map_err(|e| format!("netlink receive: {e}"))?;
    match ack(reply.get(..len).unwrap_or_default()) {
        Some(0) => Ok(()),
        Some(code) => Err(format!(
            "set lo up: {}",
            rustix::io::Errno::from_raw_os_error(-code)
        )),
        None => Err("set lo up: no acknowledgement".to_owned()),
    }
}

/// `RTM_NEWLINK` for the loopback device with `IFF_UP` set and changed.
fn request() -> [u8; REQUEST_LEN] {
    let mut out = [0u8; REQUEST_LEN];
    // nlmsghdr: length, type, flags, sequence, port (0: the kernel picks).
    out[0..4].copy_from_slice(&(REQUEST_LEN as u32).to_ne_bytes());
    out[4..6].copy_from_slice(&RTM_NEWLINK.to_ne_bytes());
    out[6..8].copy_from_slice(&(NLM_F_REQUEST | NLM_F_ACK).to_ne_bytes());
    out[8..12].copy_from_slice(&SEQUENCE.to_ne_bytes());
    // ifinfomsg: family (AF_UNSPEC), padding, type, index, flags, change.
    out[20..24].copy_from_slice(&LOOPBACK_INDEX.to_ne_bytes());
    out[24..28].copy_from_slice(&IFF_UP.to_ne_bytes());
    out[28..32].copy_from_slice(&IFF_UP.to_ne_bytes());
    out
}

/// The error code of the kernel's acknowledgement of our request (0 is
/// success, otherwise a negative errno), or `None` if `reply` is not one.
fn ack(reply: &[u8]) -> Option<i32> {
    let field = |at: usize| -> Option<[u8; 4]> { reply.get(at..at + 4)?.try_into().ok() };
    let len = u32::from_ne_bytes(field(0)?) as usize;
    let kind = u16::from_ne_bytes(reply.get(4..6)?.try_into().ok()?);
    let sequence = u32::from_ne_bytes(field(8)?);
    if kind != NLMSG_ERROR || sequence != SEQUENCE || len < 20 || len > reply.len() {
        return None;
    }
    Some(i32::from_ne_bytes(field(16)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(kind: u16, sequence: u32, code: i32) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&36u32.to_ne_bytes());
        out.extend_from_slice(&kind.to_ne_bytes());
        out.extend_from_slice(&0u16.to_ne_bytes());
        out.extend_from_slice(&sequence.to_ne_bytes());
        out.extend_from_slice(&0u32.to_ne_bytes());
        out.extend_from_slice(&code.to_ne_bytes());
        out.extend_from_slice(&request()[..16]);
        out
    }

    #[test]
    fn request_sets_lo_up() {
        let request = request();
        assert_eq!(u32::from_ne_bytes(request[0..4].try_into().unwrap()), 32);
        assert_eq!(u16::from_ne_bytes(request[4..6].try_into().unwrap()), 16);
        assert_eq!(u16::from_ne_bytes(request[6..8].try_into().unwrap()), 5);
        assert_eq!(i32::from_ne_bytes(request[20..24].try_into().unwrap()), 1);
        assert_eq!(u32::from_ne_bytes(request[24..28].try_into().unwrap()), 1);
        assert_eq!(u32::from_ne_bytes(request[28..32].try_into().unwrap()), 1);
    }

    #[test]
    fn acknowledgements_are_read() {
        assert_eq!(ack(&reply(NLMSG_ERROR, SEQUENCE, 0)), Some(0));
        assert_eq!(ack(&reply(NLMSG_ERROR, SEQUENCE, -1)), Some(-1));
        assert_eq!(ack(&reply(RTM_NEWLINK, SEQUENCE, 0)), None);
        assert_eq!(ack(&reply(NLMSG_ERROR, 7, 0)), None);
        assert_eq!(ack(&reply(NLMSG_ERROR, SEQUENCE, 0)[..10]), None);
        assert_eq!(ack(&[]), None);
    }
}
