//! A small SNTP server for `cargo xtask test vm`, on 127.0.0.1 only. The VM
//! reaches it through the gateway of the QEMU user network.

use std::net::UdpSocket;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;

/// How far ahead of this machine the server says it is.
pub const AHEAD: Duration = Duration::from_secs(3 * 60 * 60);
/// A forged answer says this much more, and does not return the request's
/// nonce. A client that uses it is wrong.
const FORGED: Duration = Duration::from_secs(10 * 365 * 24 * 60 * 60);
const NTP_TO_UNIX: u64 = 2_208_988_800;

/// Starts the server and returns its port. It runs until xtask ends.
pub fn start() -> Result<u16> {
    let socket = UdpSocket::bind(("127.0.0.1", 0))?;
    let port = socket.local_addr()?.port();
    std::thread::spawn(move || serve(&socket));
    Ok(port)
}

fn serve(socket: &UdpSocket) {
    let mut buffer = [0; 512];
    loop {
        let Ok((len, from)) = socket.recv_from(&mut buffer) else {
            continue;
        };
        let Some(nonce) = buffer.get(40..48).filter(|_| len >= 48) else {
            continue;
        };
        let nonce = u64::from_be_bytes(nonce.try_into().unwrap_or_default());
        let now = SystemTime::now() + AHEAD;
        // First the forged answer, then the right one.
        let _ = socket.send_to(&reply(!nonce, now + FORGED), from);
        let _ = socket.send_to(&reply(nonce, now), from);
    }
}

fn reply(origin: u64, time: SystemTime) -> [u8; 48] {
    let since = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    // NTP seconds wrap in 2036; the client handles that.
    let seconds = (since.as_secs() + NTP_TO_UNIX) & 0xffff_ffff;
    let fraction = (u64::from(since.subsec_nanos()) << 32) / 1_000_000_000;
    let stamp = (seconds << 32) | fraction;
    let mut out = [0; 48];
    // No leap warning, version 4, server, stratum 2.
    out[0] = (4 << 3) | 4;
    out[1] = 2;
    out[24..32].copy_from_slice(&origin.to_be_bytes());
    out[32..40].copy_from_slice(&stamp.to_be_bytes());
    out[40..48].copy_from_slice(&stamp.to_be_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_answers_twice_and_only_the_second_answer_fits() {
        let port = start().unwrap();
        let client = UdpSocket::bind(("127.0.0.1", 0)).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut request = [0; 48];
        request[0] = (4 << 3) | 3;
        request[40..48].copy_from_slice(&7u64.to_be_bytes());
        client.send_to(&request, ("127.0.0.1", port)).unwrap();
        let mut answer = [0; 48];
        client.recv_from(&mut answer).unwrap();
        assert_ne!(answer[24..32], 7u64.to_be_bytes());
        client.recv_from(&mut answer).unwrap();
        assert_eq!(answer[24..32], 7u64.to_be_bytes());
        assert_eq!(answer[0] & 7, 4);
    }
}
