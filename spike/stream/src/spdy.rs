//! SPDY/3.1 framing and the server side of a session: only what client-go's
//! spdystream sends and expects. No flow control (spdystream has none), no
//! server push, no priorities.

use std::collections::HashMap;

use bytes::Bytes;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;

use crate::zlib::{Deflater, Inflater};

const VERSION: u16 = 3;
const SYN_STREAM: u16 = 1;
const SYN_REPLY: u16 = 2;
const RST_STREAM: u16 = 3;
const PING: u16 = 6;
const GOAWAY: u16 = 7;
const HEADERS: u16 = 8;
pub const FLAG_FIN: u8 = 0x01;
/// Data we put in one frame.
const CHUNK: usize = 32 * 1024;
/// Largest frame we read (the 24-bit length allows 16 MiB).
const MAX_FRAME: usize = 1 << 20;

pub type Headers = Vec<(String, String)>;

pub fn header<'a>(h: &'a Headers, name: &str) -> Option<&'a str> {
    h.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

/// Name/value block: count, then (length, name, length, value); values may
/// hold several values separated by NUL.
pub fn parse_block(mut b: &[u8]) -> Result<Headers, String> {
    fn take<'a>(b: &mut &'a [u8], n: usize) -> Result<&'a [u8], String> {
        if n > b.len() {
            return Err("short header block".into());
        }
        let (head, rest) = b.split_at(n);
        *b = rest;
        Ok(head)
    }
    let count = be32(take(&mut b, 4)?) as usize;
    if count > 64 {
        return Err(format!("{count} headers"));
    }
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let n = be32(take(&mut b, 4)?) as usize;
        let name = String::from_utf8_lossy(take(&mut b, n)?).into_owned();
        let n = be32(take(&mut b, 4)?) as usize;
        let value = String::from_utf8_lossy(take(&mut b, n)?).into_owned();
        for v in value.split('\0') {
            out.push((name.clone(), v.to_owned()));
        }
    }
    Ok(out)
}

fn encode_block(h: &Headers) -> Vec<u8> {
    let mut b = (h.len() as u32).to_be_bytes().to_vec();
    for (k, v) in h {
        b.extend((k.len() as u32).to_be_bytes());
        b.extend(k.to_ascii_lowercase().as_bytes());
        b.extend((v.len() as u32).to_be_bytes());
        b.extend(v.as_bytes());
    }
    b
}

fn control(buf: &mut Vec<u8>, kind: u16, flags: u8, len: usize) {
    buf.extend((0x8000 | VERSION).to_be_bytes());
    buf.extend(kind.to_be_bytes());
    buf.push(flags);
    buf.extend(&(len as u32).to_be_bytes()[1..]);
}

/// A stream the peer opened. `data` ends when the peer sends FIN or resets it.
#[derive(Debug)]
pub struct Incoming {
    pub id: u32,
    pub headers: Headers,
    pub data: mpsc::Receiver<Bytes>,
}

#[derive(Debug)]
enum Out {
    Reply(u32),
    Data(u32, Bytes, bool),
    Ping(u32),
    GoAway,
}

/// Writes frames; cheap to clone.
#[derive(Clone, Debug)]
pub struct Sender(mpsc::Sender<Out>);

impl Sender {
    pub async fn data(&self, id: u32, data: &[u8]) -> bool {
        for piece in data.chunks(CHUNK) {
            let frame = Out::Data(id, Bytes::copy_from_slice(piece), false);
            if self.0.send(frame).await.is_err() {
                return false;
            }
        }
        true
    }

    /// Our half of the stream is done.
    pub async fn fin(&self, id: u32) {
        let _ = self.0.send(Out::Data(id, Bytes::new(), true)).await;
    }

    /// Ends the session: no new streams, then the connection closes.
    pub async fn go_away(&self) {
        let _ = self.0.send(Out::GoAway).await;
    }
}

/// Runs a session on an upgraded connection.
pub fn start<IO>(io: IO) -> (Sender, mpsc::Receiver<Incoming>)
where
    IO: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    let (rd, wr) = tokio::io::split(io);
    let (out_tx, out_rx) = mpsc::channel(64);
    let (new_tx, new_rx) = mpsc::channel(16);
    tokio::spawn(writer(wr, out_rx));
    tokio::spawn(reader(rd, out_tx.clone(), new_tx));
    (Sender(out_tx), new_rx)
}

async fn writer<W: AsyncWrite + Unpin>(mut wr: W, mut rx: mpsc::Receiver<Out>) {
    let mut z = Deflater::new();
    while let Some(out) = rx.recv().await {
        let mut buf = Vec::new();
        let last = matches!(out, Out::GoAway);
        match out {
            Out::Reply(id) => {
                let block = z.block(&encode_block(&Vec::new()));
                control(&mut buf, SYN_REPLY, 0, 4 + block.len());
                buf.extend((id & 0x7fff_ffff).to_be_bytes());
                buf.extend(block);
            }
            Out::Data(id, data, fin) => {
                buf.extend((id & 0x7fff_ffff).to_be_bytes());
                buf.push(if fin { FLAG_FIN } else { 0 });
                buf.extend(&(data.len() as u32).to_be_bytes()[1..]);
                buf.extend(&data);
            }
            Out::Ping(id) => {
                control(&mut buf, PING, 0, 4);
                buf.extend(id.to_be_bytes());
            }
            Out::GoAway => {
                control(&mut buf, GOAWAY, 0, 8);
                buf.extend(0u32.to_be_bytes());
                buf.extend(0u32.to_be_bytes());
            }
        }
        if wr.write_all(&buf).await.is_err() || last {
            break;
        }
    }
    let _ = wr.shutdown().await;
}

async fn reader<R: AsyncRead + Unpin>(
    mut rd: R,
    out: mpsc::Sender<Out>,
    new_tx: mpsc::Sender<Incoming>,
) {
    let mut z = Inflater::new();
    let mut streams: HashMap<u32, mpsc::Sender<Bytes>> = HashMap::new();
    loop {
        let mut head = [0u8; 8];
        if rd.read_exact(&mut head).await.is_err() {
            break;
        }
        let flags = head[4];
        let len = be32(&[0, head[5], head[6], head[7]]) as usize;
        if len > MAX_FRAME {
            eprintln!("spdy: frame of {len} bytes");
            break;
        }
        let mut payload = vec![0; len];
        if rd.read_exact(&mut payload).await.is_err() {
            break;
        }
        if head[0] & 0x80 == 0 {
            let id = be32(&head) & 0x7fff_ffff;
            if let Some(tx) = streams.get(&id) {
                if !payload.is_empty() {
                    let _ = tx.send(Bytes::from(payload)).await;
                }
            }
            if flags & FLAG_FIN != 0 {
                streams.remove(&id);
            }
            continue;
        }
        let version = u16::from_be_bytes([head[0] & 0x7f, head[1]]);
        if version != VERSION {
            eprintln!("spdy: version {version}");
            break;
        }
        match u16::from_be_bytes([head[2], head[3]]) {
            SYN_STREAM if payload.len() >= 10 => {
                let id = be32(&payload) & 0x7fff_ffff;
                let headers = match z.block(&payload[10..]).and_then(|b| parse_block(&b)) {
                    Ok(h) => h,
                    Err(e) => {
                        eprintln!("spdy: stream {id}: {e}");
                        break;
                    }
                };
                let (tx, rx) = mpsc::channel(64);
                if flags & FLAG_FIN == 0 {
                    streams.insert(id, tx);
                }
                if out.send(Out::Reply(id)).await.is_err() {
                    break;
                }
                let stream = Incoming {
                    id,
                    headers,
                    data: rx,
                };
                if new_tx.send(stream).await.is_err() {
                    break;
                }
            }
            // Keep the decompressor in step even though we ignore these.
            SYN_REPLY | HEADERS if payload.len() >= 4 => {
                if let Err(e) = z.block(&payload[4..]) {
                    eprintln!("spdy: headers: {e}");
                    break;
                }
            }
            RST_STREAM if payload.len() >= 8 => {
                streams.remove(&(be32(&payload) & 0x7fff_ffff));
            }
            PING if payload.len() >= 4 => {
                let _ = out.send(Out::Ping(be32(&payload))).await;
            }
            GOAWAY => break,
            // SETTINGS, WINDOW_UPDATE and anything else.
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_round_trip() {
        let h: Headers = vec![
            ("streamtype".into(), "data".into()),
            ("port".into(), "8080".into()),
        ];
        assert_eq!(parse_block(&encode_block(&h)).unwrap(), h);
    }

    #[test]
    fn short_blocks_are_errors() {
        assert!(parse_block(&[0, 0, 0, 1, 0, 0, 0, 9, b'a']).is_err());
        assert!(parse_block(&[0, 0]).is_err());
    }
}
