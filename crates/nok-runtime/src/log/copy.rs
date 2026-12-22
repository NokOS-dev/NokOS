//! Copying a container's output pipes into its log (Linux).
//!
//! The reading ends are also kept in nok-init's vault (ADR-016), so the
//! pipes stay open while no nokd runs and a restarted one goes on copying.
//! To lose nothing when nokd is killed in the middle of a chunk, a chunk is
//! not taken out of the pipe before it is in the log: `tee` copies it into a
//! private pipe without consuming it, the copy is written to the log, and
//! only then is the chunk read out of the pipe and thrown away. Killed
//! between writing and throwing away, a restarted nokd writes that chunk
//! (at most [`CHUNK`] bytes) a second time; nothing is missing.

use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use rustix::event::{PollFd, PollFlags, poll};
use rustix::io::Errno;
use rustix::pipe::{PipeFlags, SpliceFlags, fcntl_setpipe_size, pipe_with, tee};

use super::{LogFile, Stream, time};
use crate::Stdio;

/// Pipe buffer for a container's output (ADR-016): what a container can
/// write while no nokd runs before its writes block. Linux's default
/// `/proc/sys/fs/pipe-max-size`.
pub const PIPE_SIZE: usize = 1024 * 1024;
/// Most bytes copied at once: a default pipe buffer, so that the private
/// pipe always takes a whole chunk.
pub const CHUNK: usize = 64 * 1024;

/// The reading ends of a container's output pipes.
#[derive(Debug)]
pub struct Pipes {
    pub stdout: OwnedFd,
    pub stderr: OwnedFd,
}

/// Pipes for a container's output, of [`PIPE_SIZE`]: the writing ends as
/// its standard output and error (no input), and the reading ends.
pub fn pipes() -> io::Result<(Stdio, Pipes)> {
    let (stdout, stdout_w) = pipe_with(PipeFlags::CLOEXEC)?;
    let (stderr, stderr_w) = pipe_with(PipeFlags::CLOEXEC)?;
    fcntl_setpipe_size(&stdout, PIPE_SIZE)?;
    fcntl_setpipe_size(&stderr, PIPE_SIZE)?;
    let stdio = Stdio {
        stdin: None,
        stdout: Some(stdout_w),
        stderr: Some(stderr_w),
    };
    Ok((stdio, Pipes { stdout, stderr }))
}

/// What [`Output::copy`] reports while it runs.
#[derive(Debug)]
pub enum Event {
    /// Writing the log failed, such as on a full disk. The output is read
    /// and dropped, so that the container does not block, until a write
    /// works again. Reported once until then.
    Failing(io::Error),
    /// Writing works again; `dropped` bytes were lost in between.
    Recovered { dropped: u64 },
}

/// What [`Output::copy`] did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Copied {
    /// Bytes written to the log.
    pub bytes: u64,
    /// Bytes that could not be written.
    pub dropped: u64,
}

/// A container's output on its way to its log.
#[derive(Debug)]
pub struct Output {
    sources: Vec<(Stream, OwnedFd)>,
}

impl Output {
    pub fn new(pipes: Pipes) -> Self {
        Self::from_sources(vec![
            (Stream::Stdout, pipes.stdout),
            (Stream::Stderr, pipes.stderr),
        ])
    }

    /// Reading ends of pipes, such as those kept in the vault.
    pub fn from_sources(sources: Vec<(Stream, OwnedFd)>) -> Self {
        Self { sources }
    }

    /// Copies the output into `log` until every pipe has ended: the
    /// container and everything that got its output have exited. Blocks;
    /// run it in a thread of its own.
    pub fn copy(self, log: &mut LogFile, on_event: impl FnMut(Event)) -> io::Result<Copied> {
        self.copy_with(
            |stream, time, chunk| log.write(stream, time, chunk),
            on_event,
        )
    }

    /// As in [`Output::copy`], with a writer that can synchronize each chunk
    /// with a log reopen. No writer lock needs to be held while polling pipes.
    pub fn copy_with(
        self,
        mut write: impl FnMut(Stream, &str, &[u8]) -> io::Result<()>,
        mut on_event: impl FnMut(Event),
    ) -> io::Result<Copied> {
        let (peek, peek_w) = pipe_with(PipeFlags::CLOEXEC)?;
        let mut open = self.sources;
        let mut buf = vec![0; CHUNK];
        let mut copied = Copied::default();
        // Bytes dropped since writing began to fail, if it is failing.
        let mut failing: Option<u64> = None;
        while !open.is_empty() {
            let ready = wait(&open)?;
            let mut ended = Vec::new();
            for (i, (stream, fd)) in open.iter().enumerate() {
                if !ready.get(i).copied().unwrap_or(false) {
                    continue;
                }
                let n = match peek_chunk(fd.as_fd(), &peek, &peek_w, &mut buf)? {
                    Peeked::Data(n) => n,
                    Peeked::Nothing => continue,
                    Peeked::End => {
                        ended.push(i);
                        continue;
                    }
                };
                let chunk = buf.get(..n).unwrap_or_default();
                match write(*stream, &time::now(), chunk) {
                    Ok(()) => {
                        copied.bytes += n as u64;
                        if let Some(dropped) = failing.take() {
                            on_event(Event::Recovered { dropped });
                        }
                    }
                    Err(e) => {
                        copied.dropped += n as u64;
                        match &mut failing {
                            Some(dropped) => *dropped += n as u64,
                            None => {
                                failing = Some(n as u64);
                                on_event(Event::Failing(e));
                            }
                        }
                    }
                }
                consume(fd.as_fd(), n, &mut buf)?;
            }
            for i in ended.into_iter().rev() {
                open.remove(i);
            }
        }
        Ok(copied)
    }
}

/// Waits until a pipe has data or has ended; which ones.
fn wait(open: &[(Stream, OwnedFd)]) -> io::Result<Vec<bool>> {
    let mut fds: Vec<PollFd<'_>> = open
        .iter()
        .map(|(_, fd)| PollFd::new(fd, PollFlags::IN))
        .collect();
    loop {
        match poll(&mut fds, None) {
            Ok(_) => return Ok(fds.iter().map(|fd| !fd.revents().is_empty()).collect()),
            Err(Errno::INTR) => {}
            Err(e) => return Err(e.into()),
        }
    }
}

enum Peeked {
    Data(usize),
    /// Woken without data.
    Nothing,
    /// Empty, and no writer is left.
    End,
}

/// Copies up to [`CHUNK`] bytes from the pipe `fd` into `buf` without
/// taking them out of it, through the empty private pipe `peek`.
fn peek_chunk(
    fd: BorrowedFd<'_>,
    peek: &OwnedFd,
    peek_w: &OwnedFd,
    buf: &mut [u8],
) -> io::Result<Peeked> {
    let n = loop {
        match tee(fd, peek_w, CHUNK, SpliceFlags::NONBLOCK) {
            Ok(0) => return Ok(Peeked::End),
            Ok(n) => break n,
            Err(Errno::AGAIN) => return Ok(Peeked::Nothing),
            Err(Errno::INTR) => {}
            Err(e) => return Err(e.into()),
        }
    };
    let mut got = 0;
    while got < n {
        let into = buf.get_mut(got..n).unwrap_or_default();
        match rustix::io::read(peek, into) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(read) => got += read,
            Err(Errno::INTR) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(Peeked::Data(n))
}

/// Takes `n` bytes, already in the log, out of the pipe `fd`.
fn consume(fd: BorrowedFd<'_>, n: usize, buf: &mut [u8]) -> io::Result<()> {
    let mut left = n;
    while left > 0 {
        let into = buf.get_mut(..left.min(CHUNK)).unwrap_or_default();
        match rustix::io::read(fd, into) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(read) => left -= read,
            Err(Errno::INTR) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "copy_tests.rs"]
mod tests;
