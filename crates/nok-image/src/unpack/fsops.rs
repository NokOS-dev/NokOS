//! Filesystem steps of unpacking, all relative to the layer directory and
//! unable to leave it (#73 decision 2). Directories are opened with
//! `openat2(RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS | ...)`: a `..`, an
//! absolute path or a symbolic link anywhere on the way fails instead of
//! being followed. Entries are then made by name inside such a directory,
//! with `O_NOFOLLOW`/`O_EXCL` or calls that never follow the last link.

use std::ffi::OsStr;
use std::io;
use std::os::unix::ffi::OsStrExt;

use rustix::fd::{AsFd, BorrowedFd, OwnedFd};
use rustix::fs::{self, AtFlags, Mode, OFlags, ResolveFlags, Timespec, Timestamps};
use rustix::io::Errno;

const RESOLVE: ResolveFlags = ResolveFlags::BENEATH
    .union(ResolveFlags::NO_SYMLINKS)
    .union(ResolveFlags::NO_MAGICLINKS)
    .union(ResolveFlags::NO_XDEV);
const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::CLOEXEC);

pub(super) fn os(bytes: &[u8]) -> &OsStr {
    OsStr::from_bytes(bytes)
}

/// Opens the directory `dir` below `root`; empty is `root` itself.
pub(super) fn open_dir(root: BorrowedFd<'_>, dir: &[u8]) -> io::Result<OwnedFd> {
    let path = if dir.is_empty() { os(b".") } else { os(dir) };
    Ok(fs::openat2(root, path, DIR_FLAGS, Mode::empty(), RESOLVE)?)
}

/// Like [`open_dir`], making missing directories (0755) on the way, as a
/// layer may leave out the parents of its entries.
pub(super) fn make_dir(root: BorrowedFd<'_>, dir: &[u8]) -> io::Result<OwnedFd> {
    match open_dir(root, dir) {
        Err(e) if e.raw_os_error() == Some(Errno::NOENT.raw_os_error()) => {}
        other => return other,
    }
    let mut at = open_dir(root, b"")?;
    for part in dir.split(|&b| b == b'/') {
        match fs::mkdirat(&at, os(part), Mode::from_bits_truncate(0o755)) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(e) => return Err(e.into()),
        }
        at = open_dir(at.as_fd(), part)?;
    }
    Ok(at)
}

/// Removes `name` in `parent` whatever it is; a directory with all inside.
pub(super) fn remove(parent: BorrowedFd<'_>, name: &OsStr) -> io::Result<()> {
    match fs::unlinkat(parent, name, AtFlags::empty()) {
        Ok(()) | Err(Errno::NOENT) => Ok(()),
        Err(Errno::ISDIR) => {
            let dir = fs::openat(parent, name, DIR_FLAGS | OFlags::NOFOLLOW, Mode::empty())?;
            let mut names = Vec::new();
            for entry in fs::Dir::read_from(&dir)? {
                let entry = entry?;
                let child = entry.file_name().to_bytes();
                if child != b"." && child != b".." {
                    names.push(child.to_vec());
                }
            }
            for child in names {
                remove(dir.as_fd(), os(&child))?;
            }
            Ok(fs::unlinkat(parent, name, AtFlags::REMOVEDIR)?)
        }
        Err(e) => Err(e.into()),
    }
}

/// Whether `name` in `parent` is a directory (not a link to one).
pub(super) fn is_dir(parent: BorrowedFd<'_>, name: &OsStr) -> io::Result<Option<bool>> {
    match fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => Ok(Some(
            fs::FileType::from_raw_mode(st.st_mode) == fs::FileType::Directory,
        )),
        Err(Errno::NOENT) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Access and modification times both `mtime`.
pub(super) fn times(mtime: i64) -> Timestamps {
    let t = Timespec {
        tv_sec: mtime,
        tv_nsec: 0,
    };
    Timestamps {
        last_access: t,
        last_modification: t,
    }
}
