//! A container's log file and its rotation by size.
//!
//! Rotation renames `0.log` to `0.log.1`, after moving `.1` to `.2` and so on
//! (oldest first), then opens a new `0.log`. Each rename is atomic: a writer
//! killed halfway leaves a gap in the numbers but loses nothing, and the next
//! rotation and the readers skip the gap. An entry never spans two files.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use super::{Stream, entry};

/// Most older files [`rotated`] names; readers look no further.
pub const MAX_ROTATED: usize = 64;

/// When the writer starts a new file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rotation {
    /// Never: kubelet rotates and asks for [`LogFile::reopen`] (Phase 3).
    None,
    /// Before the file would grow past `max_size` bytes, keeping `max_files`
    /// files in all (the current one and `max_files - 1` older ones).
    Size { max_size: u64, max_files: usize },
}

impl Default for Rotation {
    /// kubelet's `containerLogMaxSize` and `containerLogMaxFiles`: 10 MiB × 5.
    fn default() -> Self {
        Rotation::Size {
            max_size: 10 * 1024 * 1024,
            max_files: 5,
        }
    }
}

/// The `n`th older file of `path` (`0.log.n`); 0 is `path` itself.
pub fn rotated(path: &Path, n: usize) -> PathBuf {
    if n == 0 {
        return path.to_owned();
    }
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".{n}"));
    PathBuf::from(name)
}

/// A log file open for appending. A file left by an earlier writer is
/// continued.
#[derive(Debug)]
pub struct LogFile {
    path: PathBuf,
    file: File,
    size: u64,
    rotation: Rotation,
    buf: Vec<u8>,
}

impl LogFile {
    /// Opens or creates `path` and its directories.
    pub fn open(path: impl Into<PathBuf>, rotation: Rotation) -> io::Result<Self> {
        let path = path.into();
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let file = open(&path)?;
        let size = file.metadata()?.len();
        Ok(Self {
            path,
            file,
            size,
            rotation,
            buf: Vec::new(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Opens `path` again, as after someone else renamed it (CRI
    /// `ReopenContainerLog`). Keep the old writer on failure.
    pub fn reopen(&mut self) -> io::Result<()> {
        let file = open(&self.path)?;
        // With external rotation, opening the file is the only fallible
        // operation: no size accounting is needed to decide when to rotate.
        self.size = match self.rotation {
            Rotation::None => 0,
            Rotation::Size { .. } => file.metadata()?.len(),
        };
        self.file = file;
        Ok(())
    }

    /// Writes `chunk` of `stream`'s output as entries stamped `time`,
    /// rotating first when an entry would not fit. On an error some entries
    /// may be missing; the next call starts afresh.
    pub fn write(&mut self, stream: Stream, time: &str, chunk: &[u8]) -> io::Result<()> {
        let mut buf = std::mem::take(&mut self.buf);
        buf.clear();
        let result = self.write_entries(&mut buf, stream, time, chunk);
        self.buf = buf;
        result
    }

    fn write_entries(
        &mut self,
        buf: &mut Vec<u8>,
        stream: Stream,
        time: &str,
        chunk: &[u8],
    ) -> io::Result<()> {
        for (partial, content) in entry::split(chunk) {
            let len = entry::len(time, stream, content) as u64;
            if let Rotation::Size { max_size, .. } = self.rotation {
                let used = self.size + buf.len() as u64;
                if used > 0 && used + len > max_size {
                    self.flush(buf)?;
                    self.rotate()?;
                }
            }
            entry::write(buf, time, stream, partial, content);
        }
        self.flush(buf)
    }

    fn flush(&mut self, buf: &mut Vec<u8>) -> io::Result<()> {
        if buf.is_empty() {
            return Ok(());
        }
        let result = self.file.write_all(buf);
        let len = buf.len() as u64;
        buf.clear();
        match result {
            Ok(()) => {
                self.size += len;
                Ok(())
            }
            Err(e) => {
                // Part of it may be in the file.
                self.size = self.file.metadata().map_or(self.size, |m| m.len());
                Err(e)
            }
        }
    }

    fn rotate(&mut self) -> io::Result<()> {
        let Rotation::Size { max_files, .. } = self.rotation else {
            return Ok(());
        };
        let keep = max_files.clamp(1, MAX_ROTATED + 1) - 1;
        if keep == 0 {
            // No older files: start the one file again. Appends follow.
            self.file.set_len(0)?;
            self.size = 0;
            return Ok(());
        }
        remove(&rotated(&self.path, keep))?;
        for n in (1..keep).rev() {
            rename(&rotated(&self.path, n), &rotated(&self.path, n + 1))?;
        }
        fs::rename(&self.path, rotated(&self.path, 1))?;
        self.file = open(&self.path)?;
        self.size = 0;
        Ok(())
    }
}

/// Opens for appending; std adds `O_CLOEXEC`, so no container gets the file.
fn open(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o640)
        .open(path)
}

/// Removes `path`; quiet if it is not there.
fn remove(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Renames `from` to `to`; quiet if `from` is not there (a gap left by an
/// earlier writer).
fn rename(from: &Path, to: &Path) -> io::Result<()> {
    match fs::rename(from, to) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

#[cfg(test)]
#[path = "file_tests.rs"]
mod tests;
