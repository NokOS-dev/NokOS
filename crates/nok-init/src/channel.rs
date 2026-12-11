//! The vault socket: a `SOCK_SEQPACKET` pair made for each start of nokd
//! (ADR-016). nok-init keeps one end in its event loop; nokd gets the other.
//!
//! Everything here is non-blocking and bounded: at most [`PER_WAKEUP`]
//! messages per call, a reply that would block is dropped, and the long
//! replies (`LIST`, `EXITS`) remember where they stopped and go on when the
//! socket is writable again. While one is being sent, no request is read.

use std::io::{IoSlice, IoSliceMut};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use nok_common::init_proto::{
    self as proto, ErrorCode, MAX_EXIT_BATCH, MAX_FDS, MAX_MESSAGE, Reply, Request, VERSION,
};
use rustix::io::Errno;
use rustix::net::{
    AddressFamily, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags,
    SendAncillaryBuffer, SendAncillaryMessage, SendFlags, SocketFlags, SocketType, recvmsg,
    sendmsg, socketpair,
};

use crate::log::Logger;
use crate::vault::Vault;

/// Requests handled per call, so that supervision is not starved.
const PER_WAKEUP: usize = 32;
/// Bad messages after which the connection is closed until nokd restarts.
const MAX_BAD: u32 = 64;

/// A long reply being sent.
#[derive(Debug)]
enum Pending {
    List { id: u32, after: Option<Vec<u8>> },
    Exits { id: u32, next: usize },
}

/// What the event loop must do with the socket after [`Channel::serve`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// Keep it; also wait until it is writable if `write`.
    Open { write: bool },
    /// Drop it.
    Closed,
}

enum Received {
    Nothing,
    Closed,
    Message {
        bytes: Vec<u8>,
        fds: Vec<OwnedFd>,
        cut: bool,
        too_many_fds: bool,
    },
}

enum Sent {
    Yes,
    Blocked,
    Failed,
}

#[derive(Debug)]
pub struct Channel {
    socket: OwnedFd,
    /// PID of the nokd that holds the other end.
    owner: u32,
    pending: Option<Pending>,
    bad: u32,
}

impl Channel {
    /// A new pair: this end, and the end for nokd. Both are close-on-exec;
    /// the caller clears that on nokd's end only, right before starting it.
    pub fn pair() -> rustix::io::Result<(Self, OwnedFd)> {
        let (ours, theirs) = socketpair(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
            None,
        )?;
        let channel = Self {
            socket: ours,
            owner: 0,
            pending: None,
            bad: 0,
        };
        Ok((channel, theirs))
    }

    pub fn set_owner(&mut self, pid: u32) {
        self.owner = pid;
    }

    pub fn owner(&self) -> u32 {
        self.owner
    }

    pub fn fd(&self) -> BorrowedFd<'_> {
        self.socket.as_fd()
    }

    /// Answers what nokd sent, without blocking.
    pub fn serve(&mut self, vault: &mut Vault, log: &mut Logger) -> Status {
        for _ in 0..PER_WAKEUP {
            if let Some(pending) = self.pending.take() {
                match send_pending(&self.socket, pending, vault) {
                    Ok(()) => {}
                    Err(Some(pending)) => {
                        self.pending = Some(pending);
                        return Status::Open { write: true };
                    }
                    Err(None) => return Status::Closed,
                }
            }
            match receive(&self.socket) {
                Received::Nothing => return Status::Open { write: false },
                Received::Closed => return Status::Closed,
                Received::Message {
                    bytes,
                    fds,
                    cut,
                    too_many_fds,
                } => {
                    if let Some((id, reply)) =
                        self.handle(&bytes, fds, cut, too_many_fds, vault, log)
                    {
                        // A plain reply that would block is dropped (ADR-016).
                        let _ = send(&self.socket, id, &reply, &[]);
                    }
                    if self.bad >= MAX_BAD {
                        log.error(
                            "vault: too many bad messages, closing the socket until nokd restarts",
                        );
                        return Status::Closed;
                    }
                }
            }
        }
        Status::Open {
            write: self.pending.is_some(),
        }
    }

    /// The reply to one message, or `None` for a long reply now pending.
    /// Descriptors that are not stored are closed when `fds` is dropped.
    fn handle(
        &mut self,
        bytes: &[u8],
        fds: Vec<OwnedFd>,
        cut: bool,
        too_many_fds: bool,
        vault: &mut Vault,
        log: &mut Logger,
    ) -> Option<(u32, Reply)> {
        let id = proto::request_id(bytes).unwrap_or(0);
        let mut refuse = |code: ErrorCode, why: &str| {
            self.bad = self.bad.saturating_add(1);
            log.warning(&format!("vault: refused a message: {why}"));
            Some((id, Reply::Err(code)))
        };
        if too_many_fds {
            return refuse(ErrorCode::Fds, "more than 16 descriptors");
        }
        if cut {
            return refuse(ErrorCode::Malformed, "longer than 4096 bytes");
        }
        let request = match proto::decode_request(bytes) {
            Ok((_, request)) => request,
            Err(e) => return refuse(ErrorCode::Malformed, &e.to_string()),
        };
        if !fds.is_empty() && !matches!(request, Request::Put { .. }) {
            return refuse(ErrorCode::Fds, "descriptors with a request that takes none");
        }
        let reply = match request {
            Request::Hello { version } if version != VERSION => Reply::Err(ErrorCode::Version),
            Request::Hello { .. } => Reply::HelloOk {
                version: VERSION,
                keys: u32::try_from(vault.keys()).unwrap_or(u32::MAX),
                exits: u32::try_from(vault.exit_count()).unwrap_or(u32::MAX),
                dropped: vault.dropped(),
            },
            Request::Put { key } => match vault.put(key, fds) {
                Ok(()) => Reply::Ok,
                Err(code) => Reply::Err(code),
            },
            Request::Remove { key } => {
                vault.remove(&key);
                Reply::Ok
            }
            Request::List => {
                self.pending = Some(Pending::List { id, after: None });
                return None;
            }
            Request::Exits => {
                self.pending = Some(Pending::Exits { id, next: 0 });
                return None;
            }
            Request::AckExits(processes) => {
                vault.ack(&processes);
                Reply::Ok
            }
        };
        Some((id, reply))
    }
}

/// Sends what is left of a long reply. `Err(Some)` when the socket is full,
/// `Err(None)` when it failed.
fn send_pending(
    socket: &OwnedFd,
    mut pending: Pending,
    vault: &Vault,
) -> Result<(), Option<Pending>> {
    loop {
        let (id, reply, fds, done) = match &pending {
            Pending::List { id, after } => match vault.after(after.as_deref()) {
                Some((key, fds)) => (*id, Reply::Entry { key: key.to_vec() }, fds, false),
                None => (*id, Reply::End, &[][..], true),
            },
            Pending::Exits { id, next } => {
                let batch = vault.exits(*next, MAX_EXIT_BATCH);
                if batch.is_empty() {
                    (*id, Reply::End, &[][..], true)
                } else {
                    (*id, Reply::ExitBatch(batch), &[][..], false)
                }
            }
        };
        let borrowed: Vec<BorrowedFd<'_>> = fds.iter().map(AsFd::as_fd).collect();
        match send(socket, id, &reply, &borrowed) {
            Sent::Yes => {}
            Sent::Blocked => return Err(Some(pending)),
            Sent::Failed => return Err(None),
        }
        if done {
            return Ok(());
        }
        match (&mut pending, reply) {
            (Pending::List { after, .. }, Reply::Entry { key }) => *after = Some(key),
            (Pending::Exits { next, .. }, Reply::ExitBatch(batch)) => {
                *next = next.saturating_add(batch.len());
            }
            _ => return Ok(()),
        }
    }
}

fn receive(socket: &OwnedFd) -> Received {
    let mut buffer = [0u8; MAX_MESSAGE];
    let mut space = [MaybeUninit::<u8>::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    let mut iov = [IoSliceMut::new(&mut buffer)];
    let flags = RecvFlags::CMSG_CLOEXEC | RecvFlags::DONTWAIT | RecvFlags::TRUNC;
    let message = match recvmsg(socket, &mut iov, &mut control, flags) {
        Ok(message) => message,
        Err(Errno::AGAIN | Errno::INTR) => return Received::Nothing,
        Err(_) => return Received::Closed,
    };
    let mut fds = Vec::new();
    for item in control.drain() {
        if let RecvAncillaryMessage::ScmRights(received) = item {
            fds.extend(received);
        }
    }
    if message.bytes == 0 && fds.is_empty() {
        // The other end is closed; no request is empty.
        return Received::Closed;
    }
    let length = message.bytes.min(MAX_MESSAGE);
    Received::Message {
        bytes: buffer.get(..length).unwrap_or_default().to_vec(),
        fds,
        cut: message.bytes > MAX_MESSAGE || message.flags.contains(ReturnFlags::TRUNC),
        too_many_fds: message.flags.contains(ReturnFlags::CTRUNC),
    }
}

fn send(socket: &OwnedFd, id: u32, reply: &Reply, fds: &[BorrowedFd<'_>]) -> Sent {
    let bytes = proto::encode_reply(id, reply);
    let mut space = [MaybeUninit::<u8>::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    if !fds.is_empty() && !control.push(SendAncillaryMessage::ScmRights(fds)) {
        return Sent::Failed;
    }
    let flags = SendFlags::DONTWAIT | SendFlags::NOSIGNAL;
    match sendmsg(socket, &[IoSlice::new(&bytes)], &mut control, flags) {
        Ok(_) => Sent::Yes,
        Err(Errno::AGAIN | Errno::INTR) => Sent::Blocked,
        Err(_) => Sent::Failed,
    }
}
