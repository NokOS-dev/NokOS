//! Rendezvous with the cri-stats fixture between fork and self-registration.

use std::io;

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType, connect, socket_with};

const SOCKET: &str = "/tmp/nok-execsync-pre-register.sock";
const LIMIT: Timespec = Timespec {
    tv_sec: 3,
    tv_nsec: 0,
};

pub(super) fn matches(command: &[String]) -> bool {
    ["pre-register-helper", "pre-register-stop"]
        .into_iter()
        .any(|label| command == ["/bin/check", "payload", "execsync-reap", label])
}

pub(super) fn wait() -> io::Result<()> {
    // Open after fork in the target filesystem, with OCI security already
    // applied. The fixture observes the exact child via SO_PEERCRED on accept.
    let socket = socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
        None,
    )?;
    connect(&socket, &SocketAddrUnix::new(SOCKET)?)?;
    let mut fds = [PollFd::new(&socket, PollFlags::IN)];
    if poll(&mut fds, Some(&LIMIT))? == 0 {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "ExecSync pre-register fixture timed out",
        ));
    }
    // An empty read is EOF. It must never release the command.
    let mut byte = [0];
    match rustix::io::read(&socket, &mut byte) {
        Ok(0) => Err(io::ErrorKind::ConnectionAborted.into()),
        Ok(_) if byte == [b'G'] => Ok(()),
        Ok(_) => Err(io::ErrorKind::InvalidData.into()),
        Err(error) => Err(error.into()),
    }
}
