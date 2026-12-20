//! SPDY/3.1 frames and header blocks: only what client-go's spdystream
//! sends and expects (ADR-018). Parsing is a pure function of the bytes
//! from the connection, for fuzzing (`fuzz/fuzz_targets/spdy_frame.rs`).

/// The only version spoken.
pub const VERSION: u16 = 3;
/// Bytes before a frame's payload.
pub const HEADER_LEN: usize = 8;
/// Largest payload accepted. The length field allows 16 MiB; spdystream
/// writes what its caller writes, 32 KiB at a time for io.Copy.
pub const MAX_PAYLOAD: usize = 1 << 20;
/// Most headers in one block: a stream needs three or four.
pub const MAX_HEADERS: usize = 64;

pub const FLAG_FIN: u8 = 0x01;

const SYN_STREAM: u16 = 1;
const SYN_REPLY: u16 = 2;
const RST_STREAM: u16 = 3;
const PING: u16 = 6;
const GOAWAY: u16 = 7;
const HEADERS: u16 = 8;

/// RST_STREAM status: the stream ID was already used or is not the peer's.
pub const PROTOCOL_ERROR: u32 = 1;
/// RST_STREAM status: the stream is refused (no more streams are taken).
pub const REFUSED_STREAM: u32 = 3;

/// Stream IDs are 31 bits.
const ID_MASK: u32 = 0x7fff_ffff;

/// A frame the peer sent; header blocks are still compressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Frame<'a> {
    Data {
        stream: u32,
        fin: bool,
        data: &'a [u8],
    },
    SynStream {
        stream: u32,
        fin: bool,
        block: &'a [u8],
    },
    SynReply {
        stream: u32,
        block: &'a [u8],
    },
    RstStream {
        stream: u32,
        status: u32,
    },
    Ping {
        id: u32,
    },
    GoAway,
    Headers {
        stream: u32,
        block: &'a [u8],
    },
    /// SETTINGS, WINDOW_UPDATE and unknown control frames.
    Ignored,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FrameError {
    #[error("frame payload of {0} bytes is too large")]
    TooLarge(usize),
    #[error("SPDY version {0} is not 3")]
    Version(u16),
    #[error("{kind} frame of {len} bytes is too short")]
    Short { kind: &'static str, len: usize },
    #[error("header block: {0}")]
    Block(&'static str),
    #[error("header block of {0} headers")]
    TooManyHeaders(u32),
}

fn be32(b: &[u8]) -> u32 {
    match b {
        [a, b, c, d, ..] => u32::from_be_bytes([*a, *b, *c, *d]),
        _ => 0,
    }
}

/// The payload length in a frame's first [`HEADER_LEN`] bytes.
pub fn payload_len(head: &[u8; HEADER_LEN]) -> Result<usize, FrameError> {
    let len = be32(&[0, head[5], head[6], head[7]]) as usize;
    if len > MAX_PAYLOAD {
        return Err(FrameError::TooLarge(len));
    }
    Ok(len)
}

/// Parses the frame at the start of `buf` and returns it with its length;
/// `None` until all of it is there.
pub fn parse(buf: &[u8]) -> Result<Option<(Frame<'_>, usize)>, FrameError> {
    let Some(head) = buf.first_chunk::<HEADER_LEN>() else {
        return Ok(None);
    };
    let len = payload_len(head)?;
    let Some(payload) = buf.get(HEADER_LEN..HEADER_LEN + len) else {
        return Ok(None);
    };
    let flags = head[4];
    let fin = flags & FLAG_FIN != 0;
    let frame = if head[0] & 0x80 == 0 {
        Frame::Data {
            stream: be32(head) & ID_MASK,
            fin,
            data: payload,
        }
    } else {
        let version = u16::from_be_bytes([head[0] & 0x7f, head[1]]);
        if version != VERSION {
            return Err(FrameError::Version(version));
        }
        control(u16::from_be_bytes([head[2], head[3]]), fin, payload)?
    };
    Ok(Some((frame, HEADER_LEN + len)))
}

fn control(kind: u16, fin: bool, payload: &[u8]) -> Result<Frame<'_>, FrameError> {
    let need = |name: &'static str, n: usize| {
        if payload.len() < n {
            Err(FrameError::Short {
                kind: name,
                len: payload.len(),
            })
        } else {
            Ok(())
        }
    };
    let stream = be32(payload) & ID_MASK;
    Ok(match kind {
        // Stream ID, associated ID, priority and slot, then the block.
        SYN_STREAM => {
            need("SYN_STREAM", 10)?;
            Frame::SynStream {
                stream,
                fin,
                block: &payload[10..],
            }
        }
        SYN_REPLY => {
            need("SYN_REPLY", 4)?;
            Frame::SynReply {
                stream,
                block: &payload[4..],
            }
        }
        HEADERS => {
            need("HEADERS", 4)?;
            Frame::Headers {
                stream,
                block: &payload[4..],
            }
        }
        RST_STREAM => {
            need("RST_STREAM", 8)?;
            Frame::RstStream {
                stream,
                status: be32(&payload[4..]),
            }
        }
        PING => {
            need("PING", 4)?;
            Frame::Ping { id: be32(payload) }
        }
        GOAWAY => Frame::GoAway,
        _ => Frame::Ignored,
    })
}

/// Headers of a stream, names in lower case; a value with NULs is several
/// headers of the same name.
pub type Headers = Vec<(String, String)>;

/// The first value of header `name`.
pub fn header<'a>(headers: &'a Headers, name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// Parses an inflated name/value block: a count, then length-prefixed names
/// and values.
pub fn parse_block(mut b: &[u8]) -> Result<Headers, FrameError> {
    fn take<'a>(b: &mut &'a [u8], n: usize) -> Result<&'a [u8], FrameError> {
        if n > b.len() {
            return Err(FrameError::Block("shorter than its lengths"));
        }
        let (head, rest) = b.split_at(n);
        *b = rest;
        Ok(head)
    }
    let count = be32(take(&mut b, 4)?);
    if count as usize > MAX_HEADERS {
        return Err(FrameError::TooManyHeaders(count));
    }
    let mut out = Headers::new();
    for _ in 0..count {
        let n = be32(take(&mut b, 4)?) as usize;
        let name = String::from_utf8_lossy(take(&mut b, n)?).to_ascii_lowercase();
        let n = be32(take(&mut b, 4)?) as usize;
        let value = String::from_utf8_lossy(take(&mut b, n)?).into_owned();
        for v in value.split('\0') {
            if out.len() == MAX_HEADERS {
                return Err(FrameError::TooManyHeaders(count));
            }
            out.push((name.clone(), v.to_owned()));
        }
    }
    Ok(out)
}

/// A name/value block for `headers`, not yet deflated.
pub fn encode_block(headers: &[(&str, &str)]) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend((headers.len() as u32).to_be_bytes());
    for (k, v) in headers {
        b.extend((k.len() as u32).to_be_bytes());
        b.extend(k.to_ascii_lowercase().as_bytes());
        b.extend((v.len() as u32).to_be_bytes());
        b.extend(v.as_bytes());
    }
    b
}

fn write_control(out: &mut Vec<u8>, kind: u16, flags: u8, len: usize) {
    out.extend((0x8000 | VERSION).to_be_bytes());
    out.extend(kind.to_be_bytes());
    out.push(flags);
    out.extend(&(len as u32).to_be_bytes()[1..]);
}

/// SYN_REPLY with an already deflated `block`.
pub fn write_syn_reply(out: &mut Vec<u8>, stream: u32, block: &[u8]) {
    write_control(out, SYN_REPLY, 0, 4 + block.len());
    out.extend((stream & ID_MASK).to_be_bytes());
    out.extend(block);
}

/// A DATA frame; `data` is at most [`MAX_PAYLOAD`] bytes.
pub fn write_data(out: &mut Vec<u8>, stream: u32, fin: bool, data: &[u8]) {
    out.extend((stream & ID_MASK).to_be_bytes());
    out.push(if fin { FLAG_FIN } else { 0 });
    out.extend(&(data.len() as u32).to_be_bytes()[1..]);
    out.extend(data);
}

pub fn write_rst_stream(out: &mut Vec<u8>, stream: u32, status: u32) {
    write_control(out, RST_STREAM, 0, 8);
    out.extend((stream & ID_MASK).to_be_bytes());
    out.extend(status.to_be_bytes());
}

pub fn write_ping(out: &mut Vec<u8>, id: u32) {
    write_control(out, PING, 0, 4);
    out.extend(id.to_be_bytes());
}

/// GOAWAY, status OK.
pub fn write_go_away(out: &mut Vec<u8>, last_stream: u32) {
    write_control(out, GOAWAY, 0, 8);
    out.extend((last_stream & ID_MASK).to_be_bytes());
    out.extend(0u32.to_be_bytes());
}

#[cfg(test)]
#[path = "frame_tests.rs"]
mod tests;
