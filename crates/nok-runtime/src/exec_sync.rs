//! Private Linux control channels for one supervised non-TTY ExecSync.

use std::io::{self, IoSlice, IoSliceMut};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use rustix::net::{
    AddressFamily, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags,
    SendAncillaryBuffer, SendAncillaryMessage, SendFlags, Shutdown, SocketFlags, SocketType,
    recvmsg, sendmsg, shutdown, socketpair,
};

/// The helper channel carries Relay. The command uses the separate registration
/// channel before its exec. EOF on either channel cancels its reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Message {
    /// Helper to nokd, with the registration socket before fork.
    Relay = 1,
    /// The gated command to nokd, with its own pidfd.
    Register = 2,
    /// Nokd to the gated command, after verifying registration.
    Release = 3,
    /// Nokd to the helper, after retaining its exact pidfd.
    Begin = 4,
    /// Nokd to the helper, after installing the registration receiver.
    Launch = 5,
}

impl Message {
    fn fd_count(self) -> usize {
        match self {
            Self::Relay | Self::Register => 1,
            Self::Release | Self::Begin | Self::Launch => 0,
        }
    }
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid ExecSync control packet",
    )
}

#[derive(Debug)]
pub struct Packet {
    pub message: Message,
    pub fd: Option<OwnedFd>,
}

pub fn pair() -> io::Result<(OwnedFd, OwnedFd)> {
    Ok(socketpair(
        AddressFamily::UNIX,
        SocketType::SEQPACKET,
        SocketFlags::CLOEXEC,
        None,
    )?)
}

pub fn send(socket: impl AsFd, message: Message, fds: &[BorrowedFd<'_>]) -> io::Result<()> {
    if fds.len() != message.fd_count() {
        return Err(invalid());
    }
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(2))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    if !fds.is_empty() && !control.push(SendAncillaryMessage::ScmRights(fds)) {
        return Err(invalid());
    }
    // At most one small packet is outstanding in this direction per phase.
    // Never wait for the peer to read, nor deliver SIGPIPE on disconnection.
    let flags = SendFlags::NOSIGNAL | SendFlags::DONTWAIT;
    loop {
        match sendmsg(
            &socket,
            &[IoSlice::new(&[message as u8])],
            &mut control,
            flags,
        ) {
            Ok(1) => return Ok(()),
            Ok(_) => return Err(invalid()),
            Err(rustix::io::Errno::INTR) => {}
            Err(error) => return Err(error.into()),
        }
    }
}

pub fn receive(socket: impl AsFd, nonblocking: bool) -> io::Result<Option<Packet>> {
    let mut byte = [0; 1];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(2))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    let mut flags = RecvFlags::CMSG_CLOEXEC | RecvFlags::TRUNC;
    if nonblocking {
        flags |= RecvFlags::DONTWAIT;
    }
    let received = loop {
        match recvmsg(
            &socket,
            &mut [IoSliceMut::new(&mut byte)],
            &mut control,
            flags,
        ) {
            Err(rustix::io::Errno::INTR) => {}
            result => break result?,
        }
    };
    let mut fd = None;
    let mut excess = false;
    for item in control.drain() {
        if let RecvAncillaryMessage::ScmRights(rights) = item {
            for right in rights {
                excess |= fd.replace(right).is_some();
            }
        }
    }
    if excess
        || received
            .flags
            .intersects(ReturnFlags::TRUNC | ReturnFlags::CTRUNC)
    {
        return Err(invalid());
    }
    if received.bytes == 0 && fd.is_none() {
        return Ok(None);
    }
    let message = match byte[0] {
        1 => Message::Relay,
        2 => Message::Register,
        3 => Message::Release,
        4 => Message::Begin,
        5 => Message::Launch,
        _ => return Err(invalid()),
    };
    if received.bytes != 1 || usize::from(fd.is_some()) != message.fd_count() {
        return Err(invalid());
    }
    Ok(Some(Packet { message, fd }))
}

/// Delivers EOF to the reader while retaining the receive side for an already
/// spawned trampoline's late registration.
pub fn cancel(socket: impl AsFd) {
    let _ = shutdown(socket, Shutdown::Write);
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::io::{FdFlags, fcntl_getfd};

    #[test]
    fn descriptors_are_close_on_exec_and_eof_keeps_late_registration() {
        let (owner, peer) = pair().unwrap();
        let (fd, _) = pair().unwrap();
        cancel(&owner);
        assert!(receive(&peer, false).unwrap().is_none());
        send(&peer, Message::Register, &[fd.as_fd()]).unwrap();
        let packet = receive(&owner, false).unwrap().unwrap();
        assert_eq!(packet.message, Message::Register);
        assert!(
            fcntl_getfd(packet.fd.unwrap())
                .unwrap()
                .contains(FdFlags::CLOEXEC)
        );
    }

    #[test]
    fn rejects_wrong_size_and_descriptor_count() {
        let (owner, peer) = pair().unwrap();
        rustix::net::send(&peer, &[Message::Release as u8, 0], SendFlags::NOSIGNAL).unwrap();
        assert_eq!(
            receive(&owner, false).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        rustix::net::send(&peer, &[Message::Register as u8], SendFlags::NOSIGNAL).unwrap();
        assert_eq!(
            receive(&owner, false).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
}
