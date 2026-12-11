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
