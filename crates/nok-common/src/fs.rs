//! Filesystem helpers.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

/// Errors returned by [`write_atomic`].
#[derive(Debug, thiserror::Error)]
pub enum AtomicWriteError {
    /// The target path has no parent directory or no file name.
    #[error("invalid target path: {0}")]
    InvalidPath(PathBuf),
    /// An I/O step failed.
    #[error("{op} {path}: {source}")]
    Io {
        op: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

/// Atomically replaces the contents of `path` with `data`.
///
/// The data is written to a unique temporary file in the same directory, flushed to disk,
/// and renamed over `path`; the directory is then synced so the rename survives a crash.
/// Readers see either the old contents or the new contents, never a partial write.
pub fn write_atomic(path: &Path, data: &[u8]) -> Result<(), AtomicWriteError> {
    write_atomic_inner(path, data, None)
}

/// Like [`write_atomic`], for data only the owner may read: the file has `mode`
/// from the moment it is created.
pub fn write_atomic_private(path: &Path, data: &[u8]) -> Result<(), AtomicWriteError> {
    write_atomic_inner(path, data, Some(0o600))
}

fn write_atomic_inner(path: &Path, data: &[u8], mode: Option<u32>) -> Result<(), AtomicWriteError> {
    let invalid = || AtomicWriteError::InvalidPath(path.to_path_buf());
    let dir = path.parent().ok_or_else(invalid)?;
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    let name = path.file_name().ok_or_else(invalid)?;

    let io_err = |op, p: &Path| {
        let p = p.to_path_buf();
        move |source| AtomicWriteError::Io {
            op,
            path: p,
            source,
        }
    };

    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    if let Some(mode) = mode {
        options.mode(mode);
    }
    // A concurrent writer of the same target owns a different temporary
    // file. Never remove a file when we did not successfully create it.
    let (tmp, mut file) = loop {
        let sequence = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let mut tmp_name = std::ffi::OsString::from(".");
        tmp_name.push(name);
        tmp_name.push(format!(".tmp.{}.{sequence}", std::process::id()));
        let tmp = dir.join(tmp_name);
        match options.open(&tmp) {
            Ok(file) => break (tmp, file),
            // A stale file from a previous process with the same PID.
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(io_err("create", &tmp)(error)),
        }
    };
    let result = (|| {
        file.write_all(data).map_err(io_err("write", &tmp))?;
        file.sync_all().map_err(io_err("fsync", &tmp))?;
        fs::rename(&tmp, path).map_err(io_err("rename", path))?;
        File::open(dir)
            .and_then(|d| d.sync_all())
            .map_err(io_err("fsync", dir))
    })();

    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nok-common-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn creates_and_replaces() {
        let dir = temp_dir("replace");
        let target = dir.join("state.json");
        write_atomic(&target, b"one").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"one");
        write_atomic(&target, b"two").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"two");
        // No temporary files left behind.
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn concurrent_writers_publish_only_whole_files() {
        let dir = temp_dir("concurrent");
        let target = dir.join("state.json");
        let barrier = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for writer in 0..8 {
                let barrier = &barrier;
                let target = &target;
                scope.spawn(move || {
                    let data = vec![writer; 64 * 1024];
                    barrier.wait();
                    write_atomic(target, &data).unwrap();
                });
            }
        });
        let data = fs::read(&target).unwrap();
        assert_eq!(data.len(), 64 * 1024);
        assert!(data[0] < 8 && data.iter().all(|&byte| byte == data[0]));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn missing_directory_fails_cleanly() {
        let dir = temp_dir("missing");
        let target = dir.join("nope").join("state.json");
        let err = write_atomic(&target, b"x").unwrap_err();
        assert!(matches!(err, AtomicWriteError::Io { op: "create", .. }));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn private_files_are_readable_by_the_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("private");
        let target = dir.join("secret");
        write_atomic_private(&target, b"one").unwrap();
        let mode = fs::metadata(&target).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(fs::read(&target).unwrap(), b"one");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rejects_path_without_file_name() {
        let err = write_atomic(Path::new("/"), b"x").unwrap_err();
        assert!(matches!(err, AtomicWriteError::InvalidPath(_)));
    }
}
