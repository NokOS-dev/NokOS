//! Messages between nok-init and nokd on the vault socket (ADR-016).
//!
//! One datagram is one message: an 8-byte header (magic `NI`, version, kind,
//! request ID) and a little-endian body. File descriptors travel next to it as
//! `SCM_RIGHTS` and are not part of these types. nok-init (PID 1) parses what
//! nokd sends, so parsing never panics: it uses no indexing and returns
//! [`DecodeError`] for anything it does not expect, including trailing bytes.

/// First two bytes of every message.
pub const MAGIC: [u8; 2] = *b"NI";
/// Protocol version in every header.
pub const VERSION: u8 = 1;
/// Largest message, header included.
pub const MAX_MESSAGE: usize = 4096;
/// Most file descriptors in one message.
pub const MAX_FDS: usize = 16;
/// Longest key.
pub const MAX_KEY: usize = 128;
/// Most exit records in one reply.
pub const MAX_EXIT_BATCH: usize = 64;
/// Environment variable with the socket's descriptor number in nokd.
pub const ENV_FD: &str = "NOK_INIT_FD";

const HEADER: usize = 8;
/// Bytes of one (pid, start time) pair.
const PROCESS_ID: usize = 12;
/// Most pairs in one `ACK_EXITS`.
pub const MAX_ACK: usize = (MAX_MESSAGE - HEADER - 2) / PROCESS_ID;

mod kind {
    pub const HELLO: u8 = 1;
    pub const PUT: u8 = 2;
    pub const REMOVE: u8 = 3;
    pub const LIST: u8 = 4;
    pub const EXITS: u8 = 5;
    pub const ACK_EXITS: u8 = 6;

    pub const HELLO_OK: u8 = 0x81;
    pub const OK: u8 = 0x82;
    pub const ERR: u8 = 0x83;
    pub const ENTRY: u8 = 0x84;
    pub const EXIT_BATCH: u8 = 0x85;
    pub const END: u8 = 0x86;
}

/// A process, told apart from a later one with the same PID by the time it
/// started (field 22 of `/proc/<pid>/stat`, in clock ticks since boot).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProcessId {
    pub pid: u32,
    pub start_time: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    Code(i32),
    Signal(i32),
}

/// A process PID 1 reaped that was not one of its services.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExitRecord {
    pub process: ProcessId,
    pub ended: Ended,
    /// `CLOCK_BOOTTIME` when it was reaped, in nanoseconds.
    pub reaped_ns: u64,
}

/// From nokd to nok-init.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    Hello {
        version: u8,
    },
    /// Comes with 1 to [`MAX_FDS`] descriptors.
    Put {
        key: Vec<u8>,
    },
    Remove {
        key: Vec<u8>,
    },
    List,
    Exits,
    AckExits(Vec<ProcessId>),
}

/// Why nok-init refused a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCode {
    /// The message could not be parsed.
    Malformed,
    /// The protocol version is not supported.
    Version,
    /// Descriptors were missing, too many, or not expected.
    Fds,
    /// A limit of the vault was reached.
    Full,
    /// A code this side does not know.
    Other(u16),
}

impl ErrorCode {
    fn to_u16(self) -> u16 {
        match self {
            ErrorCode::Malformed => 1,
            ErrorCode::Version => 2,
            ErrorCode::Fds => 3,
            ErrorCode::Full => 4,
            ErrorCode::Other(code) => code,
        }
    }

    fn from_u16(code: u16) -> Self {
        match code {
            1 => ErrorCode::Malformed,
            2 => ErrorCode::Version,
            3 => ErrorCode::Fds,
            4 => ErrorCode::Full,
            other => ErrorCode::Other(other),
        }
    }
}

/// From nok-init to nokd.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    HelloOk {
        version: u8,
        keys: u32,
        exits: u32,
        /// Exit records dropped because the vault was full.
        dropped: u64,
    },
    Ok,
    Err(ErrorCode),
    /// One stored key; its descriptors come with it.
    Entry {
        key: Vec<u8>,
    },
    ExitBatch(Vec<ExitRecord>),
    /// The last message of a `LIST` or `EXITS` reply.
    End,
}

/// Why a message could not be parsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DecodeError {
    #[error("message too short")]
    Short,
    #[error("message larger than {MAX_MESSAGE} bytes")]
    TooLong,
    #[error("bad magic")]
    Magic,
    #[error("protocol version {0} is not supported")]
    Version(u8),
    #[error("unknown message kind {0:#x}")]
    Kind(u8),
    #[error("key length {0} is not 1 to {MAX_KEY}")]
    Key(usize),
    #[error("{0} entries, more than allowed")]
    Count(usize),
    #[error("unknown exit kind {0}")]
    ExitKind(u8),
    #[error("bytes after the end of the message")]
    Trailing,
}

fn header(kind: u8, id: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    out.extend_from_slice(&MAGIC);
    out.push(VERSION);
    out.push(kind);
    out.extend_from_slice(&id.to_le_bytes());
    out
}

fn put_key(out: &mut Vec<u8>, key: &[u8]) {
    // Callers check the length; a longer key is cut so the length byte is true.
    let key = key.get(..MAX_KEY).unwrap_or(key);
    out.push(u8::try_from(key.len()).unwrap_or(u8::MAX));
    out.extend_from_slice(key);
}

fn put_process(out: &mut Vec<u8>, p: &ProcessId) {
    out.extend_from_slice(&p.pid.to_le_bytes());
    out.extend_from_slice(&p.start_time.to_le_bytes());
}

/// Encodes a request with request ID `id`.
pub fn encode_request(id: u32, request: &Request) -> Vec<u8> {
    match request {
        Request::Hello { version } => {
            let mut out = header(kind::HELLO, id);
            out.push(*version);
            out
        }
        Request::Put { key } => {
            let mut out = header(kind::PUT, id);
            put_key(&mut out, key);
            out
        }
        Request::Remove { key } => {
            let mut out = header(kind::REMOVE, id);
            put_key(&mut out, key);
            out
        }
        Request::List => header(kind::LIST, id),
        Request::Exits => header(kind::EXITS, id),
        Request::AckExits(list) => {
            let mut out = header(kind::ACK_EXITS, id);
            let list = list.get(..MAX_ACK).unwrap_or(list);
            out.extend_from_slice(&u16::try_from(list.len()).unwrap_or(0).to_le_bytes());
            for p in list {
                put_process(&mut out, p);
            }
            out
        }
    }
}

/// Encodes a reply to request `id`.
pub fn encode_reply(id: u32, reply: &Reply) -> Vec<u8> {
    match reply {
        Reply::HelloOk {
            version,
            keys,
            exits,
            dropped,
        } => {
            let mut out = header(kind::HELLO_OK, id);
            out.push(*version);
            out.extend_from_slice(&keys.to_le_bytes());
            out.extend_from_slice(&exits.to_le_bytes());
            out.extend_from_slice(&dropped.to_le_bytes());
            out
        }
        Reply::Ok => header(kind::OK, id),
        Reply::Err(code) => {
            let mut out = header(kind::ERR, id);
            out.extend_from_slice(&code.to_u16().to_le_bytes());
            out
        }
        Reply::Entry { key } => {
            let mut out = header(kind::ENTRY, id);
            put_key(&mut out, key);
            out
        }
        Reply::ExitBatch(records) => {
            let mut out = header(kind::EXIT_BATCH, id);
            let records = records.get(..MAX_EXIT_BATCH).unwrap_or(records);
            out.extend_from_slice(&u16::try_from(records.len()).unwrap_or(0).to_le_bytes());
            for r in records {
                put_process(&mut out, &r.process);
                let (kind, value) = match r.ended {
                    Ended::Code(code) => (0u8, code),
                    Ended::Signal(signal) => (1u8, signal),
                };
                out.push(kind);
                out.extend_from_slice(&value.to_le_bytes());
                out.extend_from_slice(&r.reaped_ns.to_le_bytes());
            }
            out
        }
        Reply::End => header(kind::END, id),
    }
}

/// Reads a message front to back; every read checks the length.
struct Reader<'a> {
    rest: &'a [u8],
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], DecodeError> {
        let (head, rest) = self.rest.split_at_checked(n).ok_or(DecodeError::Short)?;
        self.rest = rest;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], DecodeError> {
        self.take(N)?.try_into().map_err(|_| DecodeError::Short)
    }

    fn u8(&mut self) -> Result<u8, DecodeError> {
        Ok(u8::from_le_bytes(self.array()?))
    }

    fn u16(&mut self) -> Result<u16, DecodeError> {
        Ok(u16::from_le_bytes(self.array()?))
    }

    fn u32(&mut self) -> Result<u32, DecodeError> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    fn i32(&mut self) -> Result<i32, DecodeError> {
        Ok(i32::from_le_bytes(self.array()?))
    }

    fn u64(&mut self) -> Result<u64, DecodeError> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    fn key(&mut self) -> Result<Vec<u8>, DecodeError> {
        let len = usize::from(self.u8()?);
        if len == 0 || len > MAX_KEY {
            return Err(DecodeError::Key(len));
        }
        Ok(self.take(len)?.to_vec())
    }

    fn process(&mut self) -> Result<ProcessId, DecodeError> {
        Ok(ProcessId {
            pid: self.u32()?,
            start_time: self.u64()?,
        })
    }

    fn count(&mut self, max: usize) -> Result<usize, DecodeError> {
        let count = usize::from(self.u16()?);
        if count > max {
            return Err(DecodeError::Count(count));
        }
        Ok(count)
    }

    fn end(self) -> Result<(), DecodeError> {
        if self.rest.is_empty() {
            Ok(())
        } else {
            Err(DecodeError::Trailing)
        }
    }
}

/// Checks the header; returns the kind, the request ID and the body.
fn open(message: &[u8]) -> Result<(u8, u32, Reader<'_>), DecodeError> {
    if message.len() > MAX_MESSAGE {
        return Err(DecodeError::TooLong);
    }
    let mut r = Reader { rest: message };
    if r.array::<2>()? != MAGIC {
        return Err(DecodeError::Magic);
    }
    let version = r.u8()?;
    if version != VERSION {
        return Err(DecodeError::Version(version));
    }
    let kind = r.u8()?;
    let id = r.u32()?;
    Ok((kind, id, r))
}

/// The request ID of a message whose header is readable, to answer even a
/// request that cannot be parsed.
pub fn request_id(message: &[u8]) -> Option<u32> {
    open(message).ok().map(|(_, id, _)| id)
}

/// Parses a request; returns its ID too.
pub fn decode_request(message: &[u8]) -> Result<(u32, Request), DecodeError> {
    let (kind, id, mut r) = open(message)?;
    let request = match kind {
        kind::HELLO => Request::Hello { version: r.u8()? },
        kind::PUT => Request::Put { key: r.key()? },
        kind::REMOVE => Request::Remove { key: r.key()? },
        kind::LIST => Request::List,
        kind::EXITS => Request::Exits,
        kind::ACK_EXITS => {
            let count = r.count(MAX_ACK)?;
            let mut list = Vec::with_capacity(count);
            for _ in 0..count {
                list.push(r.process()?);
            }
            Request::AckExits(list)
        }
        other => return Err(DecodeError::Kind(other)),
    };
    r.end()?;
    Ok((id, request))
}

/// Parses a reply; returns the ID of the request it answers too.
pub fn decode_reply(message: &[u8]) -> Result<(u32, Reply), DecodeError> {
    let (kind, id, mut r) = open(message)?;
    let reply = match kind {
        kind::HELLO_OK => Reply::HelloOk {
            version: r.u8()?,
            keys: r.u32()?,
            exits: r.u32()?,
            dropped: r.u64()?,
        },
        kind::OK => Reply::Ok,
        kind::ERR => Reply::Err(ErrorCode::from_u16(r.u16()?)),
        kind::ENTRY => Reply::Entry { key: r.key()? },
        kind::EXIT_BATCH => {
            let count = r.count(MAX_EXIT_BATCH)?;
            let mut records = Vec::with_capacity(count);
            for _ in 0..count {
                let process = r.process()?;
                let ended = match r.u8()? {
                    0 => Ended::Code(r.i32()?),
                    1 => Ended::Signal(r.i32()?),
                    other => return Err(DecodeError::ExitKind(other)),
                };
                records.push(ExitRecord {
                    process,
                    ended,
                    reaped_ns: r.u64()?,
                });
            }
            Reply::ExitBatch(records)
        }
        kind::END => Reply::End,
        other => return Err(DecodeError::Kind(other)),
    };
    r.end()?;
    Ok((id, reply))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn requests() -> Vec<Request> {
        vec![
            Request::Hello { version: VERSION },
            Request::Put {
                key: b"ctr/a/stdout".to_vec(),
            },
            Request::Remove {
                key: vec![b'k'; MAX_KEY],
            },
            Request::List,
            Request::Exits,
            Request::AckExits(vec![]),
            Request::AckExits(
                (0..MAX_ACK as u32)
                    .map(|pid| ProcessId {
                        pid,
                        start_time: u64::from(pid) << 33,
                    })
                    .collect(),
            ),
        ]
    }

    fn replies() -> Vec<Reply> {
        let record = |pid, ended| ExitRecord {
            process: ProcessId {
                pid,
                start_time: 12_345,
            },
            ended,
            reaped_ns: u64::MAX,
        };
        vec![
            Reply::HelloOk {
                version: VERSION,
                keys: 4096,
                exits: 7,
                dropped: 3,
            },
            Reply::Ok,
            Reply::Err(ErrorCode::Full),
            Reply::Err(ErrorCode::Other(999)),
            Reply::Entry { key: b"k".to_vec() },
            Reply::ExitBatch(vec![
                record(1, Ended::Code(7)),
                record(2, Ended::Signal(9)),
                record(3, Ended::Code(-1)),
            ]),
            Reply::ExitBatch(
                (0..MAX_EXIT_BATCH as u32)
                    .map(|p| record(p, Ended::Code(0)))
                    .collect(),
            ),
            Reply::End,
        ]
    }

    #[test]
    fn every_message_round_trips_and_fits() {
        for (i, request) in requests().into_iter().enumerate() {
            let bytes = encode_request(i as u32, &request);
            assert!(bytes.len() <= MAX_MESSAGE, "{request:?}");
            assert_eq!(decode_request(&bytes), Ok((i as u32, request)));
            assert_eq!(request_id(&bytes), Some(i as u32));
        }
        for (i, reply) in replies().into_iter().enumerate() {
            let bytes = encode_reply(u32::MAX - i as u32, &reply);
            assert!(bytes.len() <= MAX_MESSAGE, "{reply:?}");
            assert_eq!(decode_reply(&bytes), Ok((u32::MAX - i as u32, reply)));
        }
    }

    #[test]
    fn every_cut_message_is_refused() {
        for request in requests() {
            let bytes = encode_request(1, &request);
            for len in 0..bytes.len() {
                assert!(
                    decode_request(&bytes[..len]).is_err(),
                    "{request:?} cut at {len}"
                );
            }
        }
        for reply in replies() {
            let bytes = encode_reply(1, &reply);
            for len in 0..bytes.len() {
                assert!(
                    decode_reply(&bytes[..len]).is_err(),
                    "{reply:?} cut at {len}"
                );
            }
        }
    }

    #[test]
    fn trailing_bytes_are_refused() {
        let mut bytes = encode_request(1, &Request::List);
        bytes.push(0);
        assert_eq!(decode_request(&bytes), Err(DecodeError::Trailing));
        let mut bytes = encode_reply(1, &Reply::End);
        bytes.push(0);
        assert_eq!(decode_reply(&bytes), Err(DecodeError::Trailing));
    }

    #[test]
    fn bad_headers_are_refused() {
        let good = encode_request(5, &Request::List);
        let mut bad = good.clone();
        bad[0] = b'X';
        assert_eq!(decode_request(&bad), Err(DecodeError::Magic));
        assert_eq!(request_id(&bad), None);
        let mut bad = good.clone();
        bad[2] = 2;
        assert_eq!(decode_request(&bad), Err(DecodeError::Version(2)));
        let mut bad = good.clone();
        bad[3] = 0x7f;
        assert_eq!(decode_request(&bad), Err(DecodeError::Kind(0x7f)));
        assert_eq!(request_id(&bad), Some(5), "answerable");
        let mut long = good;
        long.resize(MAX_MESSAGE + 1, 0);
        assert_eq!(decode_request(&long), Err(DecodeError::TooLong));
        // A reply kind is not a request, and the other way around.
        let reply = encode_reply(1, &Reply::Ok);
        assert!(matches!(decode_request(&reply), Err(DecodeError::Kind(_))));
        let request = encode_request(1, &Request::List);
        assert!(matches!(decode_reply(&request), Err(DecodeError::Kind(_))));
    }

    #[test]
    fn keys_must_be_1_to_128_bytes() {
        let mut empty = header(kind::PUT, 1);
        empty.push(0);
        assert_eq!(decode_request(&empty), Err(DecodeError::Key(0)));
        let mut long = header(kind::PUT, 1);
        long.push(129);
        long.extend_from_slice(&[b'k'; 129]);
        assert_eq!(decode_request(&long), Err(DecodeError::Key(129)));
        // A length that promises more than is there.
        let mut lying = header(kind::REMOVE, 1);
        lying.push(10);
        lying.extend_from_slice(b"abc");
        assert_eq!(decode_request(&lying), Err(DecodeError::Short));
    }

    #[test]
    fn counts_are_limited() {
        let mut ack = header(kind::ACK_EXITS, 1);
        ack.extend_from_slice(&u16::MAX.to_le_bytes());
        assert_eq!(
            decode_request(&ack),
            Err(DecodeError::Count(usize::from(u16::MAX)))
        );
        let mut batch = header(kind::EXIT_BATCH, 1);
        batch.extend_from_slice(&65u16.to_le_bytes());
        assert_eq!(decode_reply(&batch), Err(DecodeError::Count(65)));
        let mut odd = encode_reply(
            1,
            &Reply::ExitBatch(vec![ExitRecord {
                process: ProcessId {
                    pid: 1,
                    start_time: 1,
                },
                ended: Ended::Code(0),
                reaped_ns: 0,
            }]),
        );
        // The exit kind byte comes after the header, count and process.
        odd[HEADER + 2 + PROCESS_ID] = 9;
        assert_eq!(decode_reply(&odd), Err(DecodeError::ExitKind(9)));
    }

    /// A cheap stand-in for the fuzzer (WBS 2.7): no input may panic.
    #[test]
    fn noise_never_panics() {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for _ in 0..20_000 {
            let len = (next() % 64) as usize;
            let mut bytes: Vec<u8> = (0..len).map(|_| next() as u8).collect();
            if next() % 2 == 0 && bytes.len() >= 4 {
                bytes[..3].copy_from_slice(&[b'N', b'I', VERSION]);
                bytes[3] = [1, 2, 3, 6, 0x81, 0x84, 0x85][(next() % 7) as usize];
            }
            let _ = decode_request(&bytes);
            let _ = decode_reply(&bytes);
        }
    }
}
