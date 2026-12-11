//! Client of nok-init's vault (ADR-016), for nokd.
//!
//! nok-init gives each start of nokd one end of a socket pair and puts its
//! number in [`ENV_FD`]. [`VaultClient::from_env`] takes it once, early: it
//! marks it close-on-exec so no child (container helper, container) ever gets
//! a line to PID 1. Calls block, with a time limit; use them from a blocking
//! thread in async code.

use std::io::{self, IoSlice, IoSliceMut};
use std::mem::MaybeUninit;
use std::os::fd::{BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use nok_common::init_proto::{
    self as proto, DecodeError, ENV_FD, ErrorCode, ExitRecord, MAX_ACK, MAX_FDS, MAX_KEY,
    MAX_MESSAGE, ProcessId, Reply, Request, VERSION,
};
use rustix::fs::OFlags;
use rustix::io::FdFlags;
use rustix::net::sockopt::{self, Timeout};
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, SocketType, recvmsg, sendmsg,
};

/// Longest wait for nok-init to read or answer.
const TIMEOUT: Duration = Duration::from_secs(5);

/// Whether the socket in [`ENV_FD`] was already taken.
static TAKEN: AtomicBool = AtomicBool::new(false);

#[derive(Debug, thiserror::Error)]
pub enum VaultError {
    #[error("{ENV_FD}={0:?} is not a descriptor number above 2")]
    Env(String),
    #[error("descriptor {0} in {ENV_FD} is not an open socket")]
    NotSocket(RawFd),
    #[error("the vault socket was already taken")]
    Taken,
    #[error("a key must be 1 to {MAX_KEY} bytes, not {0}")]
    Key(usize),
    #[error("1 to {MAX_FDS} descriptors can be stored under a key, not {0}")]
    Fds(usize),
    #[error("vault socket: {0}")]
    Io(#[from] io::Error),
    #[error("vault reply: {0}")]
    Decode(#[from] DecodeError),
    #[error("nok-init closed the vault socket")]
    Closed,
    #[error("unexpected vault reply {0:?}")]
    Unexpected(Reply),
    #[error("nok-init refused: {0:?}")]
    Refused(ErrorCode),
}

impl From<rustix::io::Errno> for VaultError {
    fn from(e: rustix::io::Errno) -> Self {
        VaultError::Io(e.into())
    }
}

/// What `HELLO` says about the vault.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hello {
    pub keys: u32,
    pub exits: u32,
    /// Exit records dropped because the vault was full.
    pub dropped: u64,
}

/// A key and the descriptors stored under it.
#[derive(Debug)]
pub struct Entry {
    pub key: Vec<u8>,
    pub fds: Vec<OwnedFd>,
}

#[derive(Debug)]
pub struct VaultClient {
    socket: OwnedFd,
    next_id: u32,
}

impl VaultClient {
    /// Takes the socket nok-init passed, once. `None` when not started by
    /// nok-init. Call it before starting threads or children.
    pub fn from_env() -> Result<Option<Self>, VaultError> {
        let Ok(text) = std::env::var(ENV_FD) else {
            return Ok(None);
        };
        let raw: RawFd = match text.trim().parse() {
            Ok(n) if n > 2 => n,
            _ => return Err(VaultError::Env(text)),
        };
        // Checked without touching the descriptor: it must be open, and a socket.
        let target = std::fs::read_link(format!("/proc/self/fd/{raw}"))
            .map_err(|_| VaultError::NotSocket(raw))?;
        if !target.to_string_lossy().starts_with("socket:") {
            return Err(VaultError::NotSocket(raw));
        }
        if TAKEN.swap(true, Ordering::SeqCst) {
            return Err(VaultError::Taken);
        }
        // SAFETY: nok-init opened this descriptor for this process and named
        // it in NOK_INIT_FD (ADR-016). It is open (checked above), nothing in
        // this process owns it, and TAKEN makes this the only owner.
        let socket = unsafe { OwnedFd::from_raw_fd(raw) };
        rustix::io::fcntl_setfd(&socket, FdFlags::CLOEXEC)?;
        if sockopt::socket_type(&socket)? != SocketType::SEQPACKET {
            return Err(VaultError::NotSocket(raw));
        }
        let flags = rustix::fs::fcntl_getfl(&socket)?;
        rustix::fs::fcntl_setfl(&socket, flags - OFlags::NONBLOCK)?;
        sockopt::set_socket_timeout(&socket, Timeout::Recv, Some(TIMEOUT))?;
        sockopt::set_socket_timeout(&socket, Timeout::Send, Some(TIMEOUT))?;
        Ok(Some(Self { socket, next_id: 1 }))
    }

    pub fn hello(&mut self) -> Result<Hello, VaultError> {
        match self.call(&Request::Hello { version: VERSION }, &[])? {
            Reply::HelloOk {
                keys,
                exits,
                dropped,
                ..
            } => Ok(Hello {
                keys,
                exits,
                dropped,
            }),
            other => Err(unexpected(other)),
        }
    }

    /// Stores `fds` under `key`, replacing what was there.
    pub fn put(&mut self, key: &[u8], fds: &[BorrowedFd<'_>]) -> Result<(), VaultError> {
        check_key(key)?;
        if fds.is_empty() || fds.len() > MAX_FDS {
            return Err(VaultError::Fds(fds.len()));
        }
        let request = Request::Put { key: key.to_vec() };
        ok(self.call(&request, fds)?)
    }

    pub fn remove(&mut self, key: &[u8]) -> Result<(), VaultError> {
        check_key(key)?;
        ok(self.call(&Request::Remove { key: key.to_vec() }, &[])?)
    }

    /// Everything stored, with copies of the descriptors; the vault keeps its
    /// own until [`VaultClient::remove`].
    pub fn list(&mut self) -> Result<Vec<Entry>, VaultError> {
        let id = self.send(&Request::List, &[])?;
        let mut entries = Vec::new();
        loop {
            match self.receive(id)? {
                (Reply::Entry { key }, fds) => entries.push(Entry { key, fds }),
                (Reply::End, _) => return Ok(entries),
                (other, _) => return Err(unexpected(other)),
            }
        }
    }

    /// Exit records of processes PID 1 reaped; they stay until acknowledged.
    pub fn exits(&mut self) -> Result<Vec<ExitRecord>, VaultError> {
        let id = self.send(&Request::Exits, &[])?;
        let mut records = Vec::new();
        loop {
            match self.receive(id)? {
                (Reply::ExitBatch(batch), _) => records.extend(batch),
                (Reply::End, _) => return Ok(records),
                (other, _) => return Err(unexpected(other)),
            }
        }
    }

    /// Forgets these exit records (ADR-016: nokd acknowledges all it read).
    pub fn ack_exits(&mut self, processes: &[ProcessId]) -> Result<(), VaultError> {
        for chunk in processes.chunks(MAX_ACK) {
            ok(self.call(&Request::AckExits(chunk.to_vec()), &[])?)?;
        }
        Ok(())
    }

    /// Sends raw bytes and returns the first reply, whatever its ID. For
    /// tests of nok-init's handling of bad messages.
    #[doc(hidden)]
    pub fn raw(&mut self, bytes: &[u8], fds: &[BorrowedFd<'_>]) -> Result<Reply, VaultError> {
        send(&self.socket, bytes, fds)?;
        let (_, reply, _) = receive(&self.socket)?;
        Ok(reply)
    }

    fn call(&mut self, request: &Request, fds: &[BorrowedFd<'_>]) -> Result<Reply, VaultError> {
        let id = self.send(request, fds)?;
        Ok(self.receive(id)?.0)
    }

    fn send(&mut self, request: &Request, fds: &[BorrowedFd<'_>]) -> Result<u32, VaultError> {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        send(&self.socket, &proto::encode_request(id, request), fds)?;
        Ok(id)
    }

    /// The next reply to request `id`; late replies to earlier requests (after
    /// a time-out) are skipped.
    fn receive(&mut self, id: u32) -> Result<(Reply, Vec<OwnedFd>), VaultError> {
        loop {
            let (got, reply, fds) = receive(&self.socket)?;
            if got == id {
                return match reply {
                    Reply::Err(code) => Err(VaultError::Refused(code)),
                    reply => Ok((reply, fds)),
                };
            }
        }
    }
}

fn check_key(key: &[u8]) -> Result<(), VaultError> {
    if key.is_empty() || key.len() > MAX_KEY {
        return Err(VaultError::Key(key.len()));
    }
    Ok(())
}

fn ok(reply: Reply) -> Result<(), VaultError> {
    match reply {
        Reply::Ok => Ok(()),
        other => Err(unexpected(other)),
    }
}

fn unexpected(reply: Reply) -> VaultError {
    match reply {
        Reply::Err(code) => VaultError::Refused(code),
        other => VaultError::Unexpected(other),
    }
}

fn send(socket: &OwnedFd, bytes: &[u8], fds: &[BorrowedFd<'_>]) -> Result<(), VaultError> {
    let mut space =
        vec![MaybeUninit::<u8>::uninit(); rustix::cmsg_space!(ScmRights(fds.len().max(1)))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    if !fds.is_empty() && !control.push(SendAncillaryMessage::ScmRights(fds)) {
        return Err(VaultError::Fds(fds.len()));
    }
    sendmsg(
        socket,
        &[IoSlice::new(bytes)],
        &mut control,
        SendFlags::NOSIGNAL,
    )?;
    Ok(())
}

fn receive(socket: &OwnedFd) -> Result<(u32, Reply, Vec<OwnedFd>), VaultError> {
    let mut buffer = [0u8; MAX_MESSAGE];
    let mut space = [MaybeUninit::<u8>::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    let mut iov = [IoSliceMut::new(&mut buffer)];
    let message = loop {
        match recvmsg(socket, &mut iov, &mut control, RecvFlags::CMSG_CLOEXEC) {
            Err(rustix::io::Errno::INTR) => {}
            other => break other?,
        }
    };
    let mut fds = Vec::new();
    for item in control.drain() {
        if let RecvAncillaryMessage::ScmRights(received) = item {
            fds.extend(received);
        }
    }
    if message.bytes == 0 && fds.is_empty() {
        return Err(VaultError::Closed);
    }
    let length = message.bytes.min(MAX_MESSAGE);
    let (id, reply) = proto::decode_reply(buffer.get(..length).unwrap_or_default())?;
    Ok((id, reply, fds))
}
