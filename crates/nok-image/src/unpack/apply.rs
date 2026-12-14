//! Writes the entries of a layer's tar stream into a directory, in the form
//! overlayfs reads (#73 decisions 1 to 3). Linux only.
//!
//! | Entry | Written as |
//! |---|---|
//! | file, directory, symbolic link, FIFO | itself, with owner, mode, mtime and kept xattrs |
//! | hard link | a link to an earlier entry of the same layer |
//! | character or block device | skipped: the runtime makes `/dev` |
//! | `dir/.wh.name` | `dir/name` as a character device 0/0 (overlayfs whiteout) |
//! | `dir/.wh..wh..opq` | `trusted.overlay.opaque=y` on `dir` |

use std::fs::File;
use std::io::{self, Read};

use rustix::fd::{AsFd, BorrowedFd};
use rustix::fs::{self, AtFlags, FileType, Gid, Mode, OFlags, Uid, XattrFlags};
use rustix::io::Errno;

use super::archive::Archive;
use super::fsops::{self, os};
use super::path::{Action, PathError, classify, clean, keep_xattr, split};
use super::tar::{Header, Kind, TarError};

/// The overlayfs xattr of an opaque directory.
pub const OPAQUE_XATTR: &str = "trusted.overlay.opaque";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    /// Give entries the owners in the layer; needs root.
    pub owners: bool,
}

impl Options {
    /// Owners when running as root, as nokd does; tests may run as a user.
    pub fn for_this_process() -> Self {
        Self {
            owners: rustix::process::geteuid().is_root(),
        }
    }
}

/// What unpacking did besides writing entries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Unpacked {
    pub entries: u64,
    pub devices_skipped: u64,
    pub xattrs_dropped: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum UnpackError {
    #[error(transparent)]
    Tar(#[from] TarError),
    #[error(transparent)]
    Path(#[from] PathError),
    #[error("{path}: {source}")]
    Io {
        path: String,
        #[source]
        source: io::Error,
    },
    #[error("hard link {path:?} to {target:?}, which is not an earlier entry of the layer")]
    Hardlink { path: String, target: String },
    #[error("{0:?} is owned by user or group -1")]
    Owner(String),
}

fn shown(path: &[u8]) -> String {
    String::from_utf8_lossy(path).into_owned()
}

trait At<T> {
    fn at(self, path: &[u8]) -> Result<T, UnpackError>;
}

impl<T, E: Into<io::Error>> At<T> for Result<T, E> {
    fn at(self, path: &[u8]) -> Result<T, UnpackError> {
        self.map_err(|e| UnpackError::Io {
            path: shown(path),
            source: e.into(),
        })
    }
}

/// Writes the entries of the tar stream `tar` below `root`, which should be
/// a new, empty directory. Stops at the end of the archive; what follows in
/// `tar` is left unread.
pub fn apply<R: Read>(
    root: BorrowedFd<'_>,
    tar: R,
    options: Options,
) -> Result<Unpacked, UnpackError> {
    let mut archive = Archive::new(tar);
    let mut done = Unpacked::default();
    let mut dirs = Vec::new();
    while let Some(h) = archive.next_entry()? {
        done.entries += 1;
        match classify(&h.path)? {
            None => {}
            Some(Action::Entry(path)) => {
                entry(root, &path, &h, &mut archive.data(), options, &mut done)?;
                if h.kind == Kind::Dir {
                    dirs.push((path, h.mtime));
                }
            }
            Some(Action::Whiteout(path)) => whiteout(root, &path)?,
            Some(Action::Opaque(dir)) => {
                let fd = fsops::make_dir(root, &dir).at(&dir)?;
                fs::fsetxattr(&fd, OPAQUE_XATTR, b"y", XattrFlags::empty()).at(&dir)?;
            }
        }
    }
    // Directory times last: writing into a directory changes its mtime.
    // One replaced later by another kind of entry is skipped.
    for (path, mtime) in dirs.iter().rev() {
        let fd = match fsops::open_dir(root, path) {
            Ok(fd) => fd,
            Err(e)
                if [Errno::NOTDIR, Errno::NOENT, Errno::LOOP]
                    .iter()
                    .any(|n| e.raw_os_error() == Some(n.raw_os_error())) =>
            {
                continue;
            }
            Err(e) => return Err(e).at(path),
        };
        fs::futimens(&fd, &fsops::times(*mtime)).at(path)?;
    }
    Ok(done)
}

fn entry(
    root: BorrowedFd<'_>,
    path: &[u8],
    h: &Header,
    data: &mut impl Read,
    options: Options,
    done: &mut Unpacked,
) -> Result<(), UnpackError> {
    let (dir, name) = split(path);
    let parent = fsops::make_dir(root, dir).at(path)?;
    let parent = parent.as_fd();
    let name = os(name);
    let owner = owner(h, path, options)?;
    if h.kind == Kind::Dir {
        // A directory stays (with what is in it) when given again.
        match fsops::is_dir(parent, name).at(path)? {
            Some(true) => {}
            Some(false) => {
                fsops::remove(parent, name).at(path)?;
                fs::mkdirat(parent, name, Mode::from_bits_truncate(0o700)).at(path)?;
            }
            None => fs::mkdirat(parent, name, Mode::from_bits_truncate(0o700)).at(path)?,
        }
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let fd = fs::openat(parent, name, flags, Mode::empty()).at(path)?;
        return describe(fd.as_fd(), h, owner, done).at(path);
    }
    // Anything else replaces what was there, as in tar.
    fsops::remove(parent, name).at(path)?;
    let times = fsops::times(h.mtime);
    match h.kind {
        Kind::File => {
            let flags =
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let fd = fs::openat(parent, name, flags, Mode::from_bits_truncate(0o600)).at(path)?;
            let mut file = File::from(fd);
            io::copy(data, &mut file).at(path)?;
            describe(file.as_fd(), h, owner, done).at(path)?;
            fs::futimens(&file, &times).at(path)?;
        }
        Kind::Symlink => {
            fs::symlinkat(os(&h.link), parent, name).at(path)?;
            if let Some((uid, gid)) = owner {
                fs::chownat(
                    parent,
                    name,
                    Some(uid),
                    Some(gid),
                    AtFlags::SYMLINK_NOFOLLOW,
                )
                .at(path)?;
            }
            fs::utimensat(parent, name, &times, AtFlags::SYMLINK_NOFOLLOW).at(path)?;
        }
        Kind::Hardlink => {
            let bad = || UnpackError::Hardlink {
                path: shown(path),
                target: shown(&h.link),
            };
            let target = clean(&h.link)?.ok_or_else(bad)?;
            let (target_dir, target_name) = split(&target);
            let at = fsops::open_dir(root, target_dir).map_err(|_| bad())?;
            fs::linkat(&at, os(target_name), parent, name, AtFlags::empty()).map_err(|_| bad())?;
        }
        Kind::Fifo => {
            let mode = Mode::from_bits_truncate(h.mode);
            fs::mknodat(parent, name, FileType::Fifo, mode, 0).at(path)?;
            if let Some((uid, gid)) = owner {
                fs::chownat(
                    parent,
                    name,
                    Some(uid),
                    Some(gid),
                    AtFlags::SYMLINK_NOFOLLOW,
                )
                .at(path)?;
            }
            fs::chmodat(parent, name, mode, AtFlags::empty()).at(path)?;
            fs::utimensat(parent, name, &times, AtFlags::SYMLINK_NOFOLLOW).at(path)?;
        }
        Kind::Char | Kind::Block => done.devices_skipped += 1,
        Kind::Dir => {}
    }
    Ok(())
}

/// The owner to give, if any.
fn owner(h: &Header, path: &[u8], options: Options) -> Result<Option<(Uid, Gid)>, UnpackError> {
    if !options.owners {
        return Ok(None);
    }
    if h.uid == u32::MAX || h.gid == u32::MAX {
        return Err(UnpackError::Owner(shown(path)));
    }
    Ok(Some((Uid::from_raw(h.uid), Gid::from_raw(h.gid))))
}

/// Owner, mode and xattrs of an open file or directory. The owner comes
/// first: changing it clears setuid and setgid.
fn describe(
    fd: BorrowedFd<'_>,
    h: &Header,
    owner: Option<(Uid, Gid)>,
    done: &mut Unpacked,
) -> io::Result<()> {
    if let Some((uid, gid)) = owner {
        fs::fchown(fd, Some(uid), Some(gid))?;
    }
    fs::fchmod(fd, Mode::from_bits_truncate(h.mode))?;
    for (name, value) in &h.xattrs {
        // File capabilities need root to set.
        let allowed = keep_xattr(name) && (owner.is_some() || name.starts_with("user."));
        if allowed {
            fs::fsetxattr(fd, name.as_str(), value, XattrFlags::empty())?;
        } else {
            done.xattrs_dropped += 1;
        }
    }
    Ok(())
}

/// `path` hidden from lower layers: a character device 0/0 in its place.
fn whiteout(root: BorrowedFd<'_>, path: &[u8]) -> Result<(), UnpackError> {
    let (dir, name) = split(path);
    let parent = fsops::make_dir(root, dir).at(path)?;
    fsops::remove(parent.as_fd(), os(name)).at(path)?;
    let dev = fs::makedev(0, 0);
    fs::mknodat(
        &parent,
        os(name),
        FileType::CharacterDevice,
        Mode::empty(),
        dev,
    )
    .at(path)
}
