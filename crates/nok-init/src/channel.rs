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

#[cfg(test)]
mod tests {
    use std::io::{self, Read, Write};

    use nok_common::init_proto::{Ended, ExitRecord, ProcessId};

    use super::*;

    type Got = Vec<(u32, Reply, Vec<OwnedFd>)>;

    /// Sends a request as nokd would.
    fn ask(peer: &OwnedFd, bytes: &[u8], fds: &[BorrowedFd<'_>]) -> io::Result<()> {
        let mut space =
            vec![MaybeUninit::<u8>::uninit(); rustix::cmsg_space!(ScmRights(fds.len().max(1)))];
        let mut control = SendAncillaryBuffer::new(&mut space);
        if !fds.is_empty() && !control.push(SendAncillaryMessage::ScmRights(fds)) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        sendmsg(
            peer,
            &[IoSlice::new(bytes)],
            &mut control,
            SendFlags::empty(),
        )?;
        Ok(())
    }

    /// Every reply waiting on the peer's end.
    fn answers(peer: &OwnedFd) -> io::Result<Got> {
        let mut got = Vec::new();
        loop {
            let mut buffer = [0u8; MAX_MESSAGE];
            let mut space = [MaybeUninit::<u8>::uninit(); rustix::cmsg_space!(ScmRights(MAX_FDS))];
            let mut control = RecvAncillaryBuffer::new(&mut space);
            let mut iov = [IoSliceMut::new(&mut buffer)];
            let message = match recvmsg(peer, &mut iov, &mut control, RecvFlags::DONTWAIT) {
                Ok(message) => message,
                Err(Errno::AGAIN) => return Ok(got),
                Err(e) => return Err(e.into()),
            };
            let mut fds = Vec::new();
            for item in control.drain() {
                if let RecvAncillaryMessage::ScmRights(received) = item {
                    fds.extend(received);
                }
            }
            let bytes = buffer.get(..message.bytes).unwrap_or_default();
            let (id, reply) = proto::decode_reply(bytes).map_err(io::Error::other)?;
            got.push((id, reply, fds));
        }
    }

    fn replies(got: &Got) -> Vec<(u32, Reply)> {
        got.iter().map(|(id, r, _)| (*id, r.clone())).collect()
    }

    #[test]
    fn hello_put_and_list_hand_back_working_descriptors() -> io::Result<()> {
        let (mut channel, peer) = Channel::pair()?;
        let (mut vault, mut log) = (Vault::default(), Logger::default());
        let (reader, mut writer) = io::pipe()?;
        let reader = OwnedFd::from(reader);
        ask(
            &peer,
            &proto::encode_request(1, &Request::Hello { version: VERSION }),
            &[],
        )?;
        let put = Request::Put {
            key: b"ctr/a".to_vec(),
        };
        ask(&peer, &proto::encode_request(2, &put), &[reader.as_fd()])?;
        drop(reader);
        ask(&peer, &proto::encode_request(3, &Request::List), &[])?;
        assert_eq!(
            channel.serve(&mut vault, &mut log),
            Status::Open { write: false }
        );
        let got = answers(&peer)?;
        let hello = Reply::HelloOk {
            version: VERSION,
            keys: 0,
            exits: 0,
            dropped: 0,
        };
        let entry = Reply::Entry {
            key: b"ctr/a".to_vec(),
        };
        assert_eq!(
            replies(&got),
            [(1, hello), (2, Reply::Ok), (3, entry), (3, Reply::End)]
        );
        // The copy works, and the vault still holds the original.
        writer.write_all(b"kept")?;
        let copy = got.into_iter().find_map(|(_, _, mut fds)| fds.pop());
        let mut text = [0u8; 4];
        std::fs::File::from(copy.ok_or(io::ErrorKind::NotFound)?).read_exact(&mut text)?;
        assert_eq!(&text, b"kept");
        assert_eq!((vault.keys(), vault.fds()), (1, 1));
        Ok(())
    }

    #[test]
    fn bad_messages_get_err_and_descriptors_are_closed() -> io::Result<()> {
        let (mut channel, peer) = Channel::pair()?;
        let (mut vault, mut log) = (Vault::default(), Logger::default());
        // Every copy of the writing end that is sent must be closed again:
        // then the reading end sees the end of the pipe.
        let (reader, writer) = io::pipe()?;
        let reader = OwnedFd::from(reader);
        let writer = OwnedFd::from(writer);
        let borrowed = vec![writer.as_fd(); 17];
        ask(&peer, b"garbage", &[])?;
        let list = proto::encode_request(7, &Request::List);
        ask(&peer, &list, borrowed.get(..1).unwrap_or_default())?;
        let put = proto::encode_request(8, &Request::Put { key: b"k".to_vec() });
        ask(&peer, &put, &borrowed)?;
        ask(
            &peer,
            &proto::encode_request(9, &Request::Hello { version: 9 }),
            &[],
        )?;
        drop(borrowed);
        drop(writer);
        assert_eq!(
            channel.serve(&mut vault, &mut log),
            Status::Open { write: false }
        );
        let got = answers(&peer)?;
        let expected = [
            (0, Reply::Err(ErrorCode::Malformed)),
            (7, Reply::Err(ErrorCode::Fds)),
            (8, Reply::Err(ErrorCode::Fds)),
            (9, Reply::Err(ErrorCode::Version)),
        ];
        assert_eq!(replies(&got), expected);
        assert_eq!(vault.fds(), 0);
        drop(got);
        rustix::fs::fcntl_setfl(&reader, rustix::fs::OFlags::NONBLOCK)?;
        let mut byte = [0u8; 1];
        let read = rustix::io::read(&reader, &mut byte);
        assert_eq!(read, Ok(0), "no copy of the writing end is left open");
        Ok(())
    }

    #[test]
    fn exits_come_in_batches_and_ack_forgets_them() -> io::Result<()> {
        let (mut channel, peer) = Channel::pair()?;
        let (mut vault, mut log) = (Vault::default(), Logger::default());
        let records: Vec<ExitRecord> = (1..=130)
            .map(|pid| ExitRecord {
                process: ProcessId { pid, start_time: 5 },
                ended: Ended::Code(7),
                reaped_ns: 0,
            })
            .collect();
        for r in &records {
            vault.record(*r);
        }
        ask(&peer, &proto::encode_request(4, &Request::Exits), &[])?;
        assert_eq!(
            channel.serve(&mut vault, &mut log),
            Status::Open { write: false }
        );
        let sizes: Vec<usize> = answers(&peer)?
            .into_iter()
            .map(|(_, reply, _)| match reply {
                Reply::ExitBatch(batch) => batch.len(),
                _ => 0,
            })
            .collect();
        assert_eq!(sizes, [64, 64, 2, 0]);
        let all: Vec<ProcessId> = records.iter().map(|r| r.process).collect();
        ask(
            &peer,
            &proto::encode_request(5, &Request::AckExits(all)),
            &[],
        )?;
        channel.serve(&mut vault, &mut log);
        assert_eq!(replies(&answers(&peer)?), [(5, Reply::Ok)]);
        assert_eq!(vault.exit_count(), 0);
        Ok(())
    }

    #[test]
    fn a_closed_peer_or_too_many_bad_messages_close_the_channel() -> io::Result<()> {
        let (mut vault, mut log) = (Vault::default(), Logger::default());
        let (mut channel, peer) = Channel::pair()?;
        drop(peer);
        assert_eq!(channel.serve(&mut vault, &mut log), Status::Closed);

        let (mut channel, peer) = Channel::pair()?;
        let mut status = Status::Open { write: false };
        for _ in 0..MAX_BAD {
            ask(&peer, b"bad", &[])?;
            status = channel.serve(&mut vault, &mut log);
            let _ = answers(&peer)?;
        }
        assert_eq!(status, Status::Closed);
        Ok(())
    }
}
