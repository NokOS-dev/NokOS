//! Reading container logs: the last lines ([`tail`]) and what is written
//! after them ([`Follow`]). `P` parts are joined into one [`Line`] per
//! stream. Entries that do not parse are skipped: a file may be damaged.

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use super::entry::{self, Entry, MAX_LINE, MAX_TIME};
use super::{MAX_ROTATED, Stream, rotated};

/// Longest line [`tail`] and [`Follow`] join from `P` parts; a longer one
/// is returned in pieces of this size, each marked partial.
pub const MAX_JOINED: usize = 1024 * 1024;
/// Longest entry a writer makes, with room to spare. Bytes past the last
/// `\n` beyond this are damage and dropped.
const MAX_ENTRY: usize = MAX_TIME + MAX_LINE + 64;

/// One line of a container's output, without its `\n`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    /// Of its first part.
    pub time: String,
    pub stream: Stream,
    pub content: Vec<u8>,
    /// The line has no end (yet): its last entry was `P`.
    pub partial: bool,
}

/// Joins `P` entries into lines, for each stream on its own.
#[derive(Debug, Default)]
struct Joiner {
    stdout: Option<Line>,
    stderr: Option<Line>,
}

impl Joiner {
    fn slot(&mut self, stream: Stream) -> &mut Option<Line> {
        match stream {
            Stream::Stdout => &mut self.stdout,
            Stream::Stderr => &mut self.stderr,
        }
    }

    /// Adds the entries in `bytes` (whole lines) and appends the lines they
    /// end to `out`.
    fn push_all(&mut self, bytes: &[u8], out: &mut Vec<Line>) {
        for raw in bytes.split(|&b| b == b'\n') {
            if let Ok(entry) = entry::parse(raw) {
                self.push(entry, out);
            }
        }
    }

    fn push(&mut self, entry: Entry<'_>, out: &mut Vec<Line>) {
        let slot = self.slot(entry.stream);
        if let Some(line) = slot
            && line.content.len() + entry.content.len() > MAX_JOINED
            && let Some(mut line) = slot.take()
        {
            line.partial = true;
            out.push(line);
        }
        let line = slot.get_or_insert_with(|| Line {
            time: entry.time.to_owned(),
            stream: entry.stream,
            content: Vec::new(),
            partial: true,
        });
        line.content.extend_from_slice(entry.content);
        if !entry.partial
            && let Some(mut line) = slot.take()
        {
            line.partial = false;
            out.push(line);
        }
    }

    /// Lines that have no end yet, oldest first.
    fn unfinished(&self) -> Vec<Line> {
        let mut lines: Vec<Line> = [&self.stdout, &self.stderr]
            .into_iter()
            .flatten()
            .cloned()
            .collect();
        lines.sort_by(|a, b| a.time.cmp(&b.time));
        lines
    }
}

/// The last `n` lines of the log at `path` (`None`: all), oldest first,
/// going back into rotated files when the current one has fewer. A line
/// whose end is not written yet comes last, marked partial. A missing file
/// has no lines.
pub fn tail(path: &Path, n: Option<usize>) -> io::Result<Vec<Line>> {
    let current = match File::open(path) {
        Ok(mut file) => read_all(&mut file)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e),
    };
    let (whole, _) = split_whole(&current);
    let (mut lines, joiner) = collect(path, whole, n)?;
    lines.extend(joiner.unfinished());
    Ok(last(lines, n))
}

/// Reads the current file's whole entries `whole` and, while that gives
/// fewer than `n` lines, the rotated files before it.
fn collect(path: &Path, whole: &[u8], n: Option<usize>) -> io::Result<(Vec<Line>, Joiner)> {
    let mut older: Vec<Vec<u8>> = Vec::new();
    // One more than asked: the first line may have parts in an older file.
    let enough = |count: usize| n.is_some_and(|n| count > n);
    let mut count = ends(whole);
    for k in 1..=MAX_ROTATED {
        if enough(count) || n == Some(0) {
            break;
        }
        match fs::read(rotated(path, k)) {
            Ok(bytes) => {
                count += ends(&bytes);
                older.push(bytes);
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    let mut joiner = Joiner::default();
    let mut lines = Vec::new();
    for bytes in older.iter().rev() {
        joiner.push_all(split_whole(bytes).0, &mut lines);
    }
    joiner.push_all(whole, &mut lines);
    Ok((lines, joiner))
}

/// The number of entries that end a line, roughly: all `F` tags.
fn ends(bytes: &[u8]) -> usize {
    bytes
        .split(|&b| b == b'\n')
        .filter(|raw| entry::parse(raw).is_ok_and(|e| !e.partial))
        .count()
}

fn last(mut lines: Vec<Line>, n: Option<usize>) -> Vec<Line> {
    if let Some(n) = n {
        let skip = lines.len().saturating_sub(n);
        lines.drain(..skip);
    }
    lines
}

/// The bytes up to and with the last `\n`, and those after it.
fn split_whole(bytes: &[u8]) -> (&[u8], &[u8]) {
    let at = bytes.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    bytes.split_at(at)
}

fn read_all(file: &mut File) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Device and inode: a new file at the same path is another one.
fn identity(meta: &fs::Metadata) -> (u64, u64) {
    (meta.dev(), meta.ino())
}

/// Follows a log as it is written, through rotation and reopening. It does
/// not block: the caller calls [`Follow::poll`] now and then (such as every
/// 200 ms) and stops when the container has ended and a last poll is done.
/// A file rotated away and rotated again between two polls is missed, which
/// takes two full files (20 MiB by default) in that time.
#[derive(Debug)]
pub struct Follow {
    path: PathBuf,
    /// `None` until the file exists.
    file: Option<File>,
    identity: Option<(u64, u64)>,
    /// Read bytes after the last `\n`: an entry being written.
    rest: Vec<u8>,
    joiner: Joiner,
}

impl Follow {
    /// The last `n` lines (`None`: all) and a [`Follow`] that returns the
    /// lines after them, with nothing missed in between. A line whose end
    /// is not written yet is returned once it is.
    pub fn new(path: impl Into<PathBuf>, n: Option<usize>) -> io::Result<(Vec<Line>, Follow)> {
        let path = path.into();
        let (file, bytes, identity) = match File::open(&path) {
            Ok(mut file) => {
                let identity = identity(&file.metadata()?);
                let bytes = read_all(&mut file)?;
                (Some(file), bytes, Some(identity))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => (None, Vec::new(), None),
            Err(e) => return Err(e),
        };
        let (whole, rest) = split_whole(&bytes);
        let (lines, joiner) = collect(&path, whole, n)?;
        let follow = Follow {
            rest: rest.to_vec(),
            path,
            file,
            identity,
            joiner,
        };
        Ok((last(lines, n), follow))
    }

    /// The lines written since the last call.
    pub fn poll(&mut self) -> io::Result<Vec<Line>> {
        let mut out = Vec::new();
        self.read_on(&mut out)?;
        let meta = match fs::metadata(&self.path) {
            Ok(meta) => meta,
            // Between a rename and the new file: next time.
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(e),
        };
        if Some(identity(&meta)) != self.identity {
            // Rotated or reopened. The writer may have added to the old file
            // before it moved on: read that first.
            self.read_on(&mut out)?;
            match File::open(&self.path) {
                Ok(file) => {
                    self.identity = Some(identity(&file.metadata()?));
                    self.file = Some(file);
                    // An unfinished entry of the old file stays so.
                    self.rest.clear();
                    self.read_on(&mut out)?;
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(out)
    }

    /// Lines whose end was never written, such as the last output of a
    /// container that ended without `\n`. Call it after the last poll.
    pub fn unfinished(&self) -> Vec<Line> {
        self.joiner.unfinished()
    }

    /// Reads the open file to its end.
    fn read_on(&mut self, out: &mut Vec<Line>) -> io::Result<()> {
        let Some(file) = &mut self.file else {
            return Ok(());
        };
        let position = file.stream_position()?;
        if file.metadata()?.len() < position {
            // Started again (a writer keeping one file): from the top.
            file.seek(SeekFrom::Start(0))?;
            self.rest.clear();
        }
        file.read_to_end(&mut self.rest)?;
        let (whole, rest) = split_whole(&self.rest);
        self.joiner.push_all(whole, out);
        let rest = if rest.len() > MAX_ENTRY {
            Vec::new()
        } else {
            rest.to_vec()
        };
        self.rest = rest;
        Ok(())
    }
}

#[cfg(test)]
#[path = "read_tests.rs"]
mod tests;
