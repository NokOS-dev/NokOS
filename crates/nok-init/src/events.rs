//! Event loop wakeups: epoll on a signalfd for SIGCHLD and shutdown requests,
//! and on the vault socket (ADR-016).

use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::time::Duration;

use nix::sys::signal::{SigSet, Signal};
use nix::sys::signalfd::{SfdFlags, SignalFd};
use rustix::event::{Timespec, epoll};

use crate::shutdown::Action;

/// Signals that ask for a shutdown. Same meaning as in BusyBox init; the kernel
/// sends SIGINT for Ctrl-Alt-Del.
const REQUESTS: &[(Signal, Action)] = &[
    (Signal::SIGTERM, Action::Reboot),
    (Signal::SIGINT, Action::Reboot),
    (Signal::SIGUSR2, Action::PowerOff),
];

/// Wakes the main loop when a child ends or a shutdown is requested.
#[derive(Debug)]
struct Events {
    epoll: OwnedFd,
    signals: SignalFd,
    /// The vault socket being watched, and whether for writing too.
    watched: Option<(RawFd, bool)>,
}

impl Events {
    /// Must be called before the first child is started, so that no SIGCHLD
    /// is missed.
    fn new() -> io::Result<Self> {
        let mut mask = SigSet::empty();
        mask.add(Signal::SIGCHLD);
        for (signal, _) in REQUESTS {
            mask.add(*signal);
        }
        mask.thread_block()?;
        let signals = SignalFd::with_flags(&mask, SfdFlags::SFD_CLOEXEC | SfdFlags::SFD_NONBLOCK)?;
        let epoll = epoll::create(epoll::CreateFlags::CLOEXEC)?;
        epoll::add(
            &epoll,
            signals.as_fd(),
            epoll::EventData::new_u64(0),
            epoll::EventFlags::IN,
        )?;
        Ok(Self {
            epoll,
            signals,
            watched: None,
        })
    }

    /// Also wakes when `fd` is readable, and writable too if `write`.
    fn watch(&mut self, fd: BorrowedFd<'_>, write: bool) -> io::Result<()> {
        let raw = fd.as_raw_fd();
        if self.watched == Some((raw, write)) {
            return Ok(());
        }
        let mut flags = epoll::EventFlags::IN;
        if write {
            flags |= epoll::EventFlags::OUT;
        }
        let data = epoll::EventData::new_u64(1);
        let changed = match self.watched {
            Some((old, _)) if old == raw => epoll::modify(&self.epoll, fd, data, flags),
            _ => epoll::add(&self.epoll, fd, data, flags),
        };
        // A socket closed and reopened under the same number left the set.
        match changed {
            Err(rustix::io::Errno::NOENT) => epoll::add(&self.epoll, fd, data, flags)?,
            Err(rustix::io::Errno::EXIST) => epoll::modify(&self.epoll, fd, data, flags)?,
            other => other?,
        }
        self.watched = Some((raw, write));
        Ok(())
    }

    /// Waits for a signal, or until `timeout` (`None`: no limit).
    fn wait(&self, timeout: Option<Duration>) -> io::Result<()> {
        let timeout = timeout.and_then(|t| Timespec::try_from(t).ok());
        let mut events = [epoll::Event {
            flags: epoll::EventFlags::empty(),
            data: epoll::EventData::new_u64(0),
        }];
        match epoll::wait(&self.epoll, &mut events, timeout.as_ref()) {
            Ok(_) | Err(rustix::io::Errno::INTR) => {}
            Err(e) => return Err(e.into()),
        }
        Ok(())
    }

    /// Reads all pending signals and returns the first request among them.
    ///
    /// Several SIGCHLD can merge into one, so they are only dropped here: the
    /// caller reaps every ended child.
    fn request(&self) -> Option<Action> {
        let mut request = None;
        while let Ok(Some(info)) = self.signals.read_signal() {
            let action = REQUESTS
                .iter()
                .find(|(signal, _)| u32::try_from(*signal as i32) == Ok(info.ssi_signo))
                .map(|(_, action)| *action);
            request = request.or(action);
        }
        request
    }
}

/// [`Events`], or sleeping in short steps when they do not work.
#[derive(Debug)]
pub struct Waiter {
    events: Option<Events>,
}

impl Waiter {
    /// Longest sleep without a working event loop.
    const FALLBACK: Duration = Duration::from_millis(500);

    /// Also returns the error that made it fall back to sleeping.
    pub fn new() -> (Self, Option<io::Error>) {
        match Events::new() {
            Ok(events) => (
                Self {
                    events: Some(events),
                },
                None,
            ),
            Err(e) => (Self { events: None }, Some(e)),
        }
    }

    /// Waits for a child to end, a request, or until `timeout` (`None`: no
    /// limit). May return early. After an error it has slept instead.
    pub fn wait(&mut self, timeout: Option<Duration>) -> (Option<Action>, io::Result<()>) {
        let result = match &self.events {
            Some(events) => events.wait(timeout),
            None => Ok(()),
        };
        if self.events.is_none() || result.is_err() {
            std::thread::sleep(timeout.map_or(Self::FALLBACK, |t| t.min(Self::FALLBACK)));
        }
        (self.events.as_ref().and_then(Events::request), result)
    }

    /// Wakes for the vault socket too. Without epoll the loop polls anyway.
    pub fn watch(&mut self, fd: BorrowedFd<'_>, write: bool) -> io::Result<()> {
        match &mut self.events {
            Some(events) => events.watch(fd, write),
            None => Ok(()),
        }
    }

    /// Forgets the vault socket after it was closed; closing took it out of
    /// the epoll set.
    pub fn unwatch(&mut self) {
        if let Some(events) = &mut self.events {
            events.watched = None;
        }
    }
}
