//! One thread that waits for every container to end (issue #82 §3).
//!
//! WBS 2.11 waited for each adopted container in a blocking thread of its
//! own. Registering a pidfd with tokio (`AsyncFd`) would need `unsafe`, so
//! instead this thread polls all pidfds and an eventfd that wakes it for new
//! ones, and calls back with the ID of each container that ended. Only safe
//! rustix calls are used.

use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};

use rustix::event::{EventfdFlags, PollFd, PollFlags, eventfd, poll};

/// Gives the thread new pidfds to watch.
#[derive(Debug)]
pub struct Watcher {
    new: Sender<(String, OwnedFd)>,
    wake: OwnedFd,
}

impl Watcher {
    /// Starts the thread. `ended` runs in it, once for each watched pidfd
    /// that became readable (its process ended).
    pub fn start(ended: impl Fn(&str) + Send + 'static) -> io::Result<Self> {
        let wake = eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)?;
        let theirs = rustix::io::fcntl_dupfd_cloexec(&wake, 0)?;
        let (new, receiver) = mpsc::channel();
        std::thread::Builder::new()
            .name("nokd-watch".to_owned())
            .spawn(move || run(&receiver, &theirs, &ended))?;
        Ok(Self { new, wake })
    }

    /// Watches the process of `pidfd` (a copy is kept) for container `id`.
    pub fn watch(&self, id: &str, pidfd: BorrowedFd<'_>) -> io::Result<()> {
        let copy = rustix::io::fcntl_dupfd_cloexec(pidfd, 0)?;
        self.new
            .send((id.to_owned(), copy))
            .map_err(|_| io::Error::other("the watch thread has ended"))?;
        rustix::io::write(&self.wake, &1u64.to_ne_bytes())?;
        Ok(())
    }
}

fn run(new: &Receiver<(String, OwnedFd)>, wake: &OwnedFd, ended: &dyn Fn(&str)) {
    let mut watched: Vec<(String, OwnedFd)> = Vec::new();
    loop {
        loop {
            match new.try_recv() {
                Ok(entry) => watched.push(entry),
                Err(TryRecvError::Empty) => break,
                // nokd is ending.
                Err(TryRecvError::Disconnected) => return,
            }
        }
        let ready = match wait(wake, &watched) {
            Ok(ready) => ready,
            Err(e) => {
                tracing::error!("container watch: {e}");
                // Such as ENOMEM: try again a little later.
                std::thread::sleep(std::time::Duration::from_millis(200));
                continue;
            }
        };
        // Last first, so that the earlier indexes stay right.
        for index in ready.into_iter().rev() {
            let (id, _pidfd) = watched.swap_remove(index);
            ended(&id);
        }
    }
}

/// Waits until the eventfd or a pidfd is readable; returns the indexes in
/// `watched` of the pidfds that are.
fn wait(wake: &OwnedFd, watched: &[(String, OwnedFd)]) -> io::Result<Vec<usize>> {
    let mut fds = Vec::with_capacity(watched.len() + 1);
    fds.push(PollFd::new(wake, PollFlags::IN));
    for (_, pidfd) in watched {
        fds.push(PollFd::new(pidfd, PollFlags::IN));
    }
    loop {
        match poll(&mut fds, None) {
            Ok(_) => break,
            Err(rustix::io::Errno::INTR) => {}
            Err(e) => return Err(e.into()),
        }
    }
    if !fds[0].revents().is_empty() {
        let mut count = [0u8; 8];
        // Resets the counter; EAGAIN if another read got it first.
        let _ = rustix::io::read(wake.as_fd(), &mut count);
    }
    Ok(fds
        .iter()
        .skip(1)
        .enumerate()
        .filter(|(_, fd)| !fd.revents().is_empty())
        .map(|(index, _)| index)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use rustix::process::{Pid, PidfdFlags, pidfd_open};

    /// The pidfd of a child that sleeps for `seconds`, and the child.
    fn sleeper(seconds: &str) -> (std::process::Child, OwnedFd) {
        let child = std::process::Command::new("sleep")
            .arg(seconds)
            .spawn()
            .unwrap();
        let pid = Pid::from_raw(child.id() as i32).unwrap();
        (child, pidfd_open(pid, PidfdFlags::empty()).unwrap())
    }

    #[test]
    fn each_ended_process_is_reported_once() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&seen);
        let watcher = Watcher::start(move |id| record.lock().unwrap().push(id.to_owned())).unwrap();
        let (mut short, short_fd) = sleeper("0.1");
        let (mut long, long_fd) = sleeper("30");
        watcher.watch("short", short_fd.as_fd()).unwrap();
        watcher.watch("long", long_fd.as_fd()).unwrap();
        drop(short_fd);
        let deadline = Instant::now() + Duration::from_secs(10);
        while seen.lock().unwrap().is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        short.wait().unwrap();
        assert_eq!(*seen.lock().unwrap(), ["short"]);
        long.kill().unwrap();
        while seen.lock().unwrap().len() < 2 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        long.wait().unwrap();
        assert_eq!(*seen.lock().unwrap(), ["short", "long"]);
    }
}
