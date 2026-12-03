//! Event loop wakeups: epoll on a signalfd for SIGCHLD.

use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::time::Duration;

use nix::sys::signal::{SigSet, Signal};
use nix::sys::signalfd::{SfdFlags, SignalFd};
use rustix::event::{Timespec, epoll};

/// Wakes the main loop when a child ends.
#[derive(Debug)]
pub struct Events {
    epoll: OwnedFd,
    signals: SignalFd,
}

impl Events {
    /// Must be called before the first child is started, so that no SIGCHLD
    /// is missed.
    pub fn new() -> io::Result<Self> {
        let mut mask = SigSet::empty();
        mask.add(Signal::SIGCHLD);
        mask.thread_block()?;
        let signals = SignalFd::with_flags(&mask, SfdFlags::SFD_CLOEXEC | SfdFlags::SFD_NONBLOCK)?;
        let epoll = epoll::create(epoll::CreateFlags::CLOEXEC)?;
        epoll::add(
            &epoll,
            signals.as_fd(),
            epoll::EventData::new_u64(0),
            epoll::EventFlags::IN,
        )?;
        Ok(Self { epoll, signals })
    }

    /// Waits for a child to end, or until `timeout` (`None`: no limit).
    /// May return early.
    pub fn wait(&self, timeout: Option<Duration>) -> io::Result<()> {
        let timeout = timeout.and_then(|t| Timespec::try_from(t).ok());
        let mut events = [epoll::Event {
            flags: epoll::EventFlags::empty(),
            data: epoll::EventData::new_u64(0),
        }];
        match epoll::wait(&self.epoll, &mut events, timeout.as_ref()) {
            Ok(_) | Err(rustix::io::Errno::INTR) => {}
            Err(e) => return Err(e.into()),
        }
        // Several SIGCHLD can merge into one, so the content does not matter:
        // the caller reaps every ended child.
        while let Ok(Some(_)) = self.signals.read_signal() {}
        Ok(())
    }
}
