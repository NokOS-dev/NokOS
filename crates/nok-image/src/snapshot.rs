//! Container root filesystems from unpacked layers (#73 decisions 5 and 6).
//!
//! ADR-005 asks for a layer that can be swapped: [`Snapshotter`] is that
//! layer, [`Overlay`] (overlayfs) its Phase 2 implementation; erofs images
//! come in Phase 5. The runtime (2.8) only sees the returned path, which
//! goes into the OCI `root.path`.
//!
//! ```text
//! <root>/<id>/upper    the container's writes
//! <root>/<id>/work     overlayfs work directory
//! <root>/<id>/rootfs   the overlay mount: the container's root
//! <root>/<id>/lowers   its lowerdirs, for garbage collection (WBS 3.7)
//! ```
//!
//! Hold [`crate::store::Store::gc_lock`] shared from unpacking the layers
//! until [`Snapshotter::prepare`] returns.

use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

mod metrics;
pub use metrics::{UpperMetrics, read_upper_metrics};

/// Where container root filesystems go on a node.
pub const ROOT: &str = "/var/lib/nok/containers";
/// Longest container ID (as nok-runtime).
pub const MAX_ID: usize = 64;

#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    #[error("container ID {0:?}: use 1 to {MAX_ID} of A-Z a-z 0-9 _ . -, not . or ..")]
    Id(String),
    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: io::Error,
    },
}

fn io_error(context: impl std::fmt::Display) -> impl FnOnce(io::Error) -> SnapshotError {
    let context = context.to_string();
    move |source| SnapshotError::Io { context, source }
}

/// Makes and removes container root filesystems.
pub trait Snapshotter {
    /// The root filesystem of container `id` on `lowers` (bottom first),
    /// ready to be the OCI `root.path`. Doing it again is harmless.
    fn prepare(&self, id: &str, lowers: &[PathBuf]) -> Result<PathBuf, SnapshotError>;
    /// Unmounts it and removes its writes. Doing it again is harmless.
    fn remove(&self, id: &str) -> Result<(), SnapshotError>;
}

/// The same rule as nok-runtime: the ID becomes a directory name.
fn check_id(id: &str) -> Result<(), SnapshotError> {
    let ok = !id.is_empty()
        && id.len() <= MAX_ID
        && id != "."
        && id != ".."
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
    if ok {
        Ok(())
    } else {
        Err(SnapshotError::Id(id.to_owned()))
    }
}

/// overlayfs: one lowerdir per layer, an upper and work directory per
/// container. Mounted with the new mount API (`fsopen`), adding lowerdirs
/// one at a time (`lowerdir+`, Linux 6.8) so that 128 layers with long
/// paths do not hit the one-page limit of the `lowerdir=` option.
#[derive(Debug, Clone)]
pub struct Overlay {
    root: PathBuf,
}

impl Overlay {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    fn dir(&self, id: &str) -> Result<PathBuf, SnapshotError> {
        check_id(id)?;
        Ok(self.root.join(id))
    }
}

/// Whether `path` is the root of a mount other than its parent's.
fn is_mount_point(path: &Path) -> Result<bool, SnapshotError> {
    let parent = path.parent().unwrap_or(path);
    let here = fs::metadata(path).map_err(io_error(path.display()))?;
    let up = fs::metadata(parent).map_err(io_error(parent.display()))?;
    Ok(here.dev() != up.dev())
}

impl Snapshotter for Overlay {
    fn prepare(&self, id: &str, lowers: &[PathBuf]) -> Result<PathBuf, SnapshotError> {
        use rustix::fs::CWD;
        use rustix::mount::{
            FsMountFlags, FsOpenFlags, MountAttrFlags, MoveMountFlags, fsconfig_create,
            fsconfig_set_string, fsmount, fsopen, move_mount,
        };

        let dir = self.dir(id)?;
        let (upper, work, rootfs) = (dir.join("upper"), dir.join("work"), dir.join("rootfs"));
        for d in [&upper, &work, &rootfs] {
            fs::create_dir_all(d).map_err(io_error(d.display()))?;
        }
        if is_mount_point(&rootfs)? {
            return Ok(rootfs);
        }
        // Before the mount: garbage collection must never miss a layer in use.
        crate::gc::write_lowers(&dir, lowers)
            .map_err(io_error(dir.join(crate::gc::LOWERS).display()))?;
        // An image without layers still needs one lowerdir.
        let empty = dir.join("empty");
        let lowers: Vec<&Path> = if lowers.is_empty() {
            fs::create_dir_all(&empty).map_err(io_error(empty.display()))?;
            vec![&empty]
        } else {
            lowers.iter().map(PathBuf::as_path).collect()
        };
        let context = format!("mount overlay on {}", rootfs.display());
        let mount = || -> rustix::io::Result<()> {
            let fs_fd = fsopen("overlay", FsOpenFlags::FSOPEN_CLOEXEC)?;
            // overlayfs lists the top layer first.
            for lower in lowers.iter().rev() {
                fsconfig_set_string(&fs_fd, "lowerdir+", *lower)?;
            }
            fsconfig_set_string(&fs_fd, "upperdir", &upper)?;
            fsconfig_set_string(&fs_fd, "workdir", &work)?;
            fsconfig_create(&fs_fd)?;
            let mnt = fsmount(
                &fs_fd,
                FsMountFlags::FSMOUNT_CLOEXEC,
                MountAttrFlags::empty(),
            )?;
            move_mount(
                &mnt,
                "",
                CWD,
                &rootfs,
                MoveMountFlags::MOVE_MOUNT_F_EMPTY_PATH,
            )
        };
        mount().map_err(|e| io_error(context)(e.into()))?;
        Ok(rootfs)
    }

    fn remove(&self, id: &str) -> Result<(), SnapshotError> {
        use rustix::io::Errno;
        use rustix::mount::{UnmountFlags, unmount};

        let dir = self.dir(id)?;
        let rootfs = dir.join("rootfs");
        // EINVAL: not mounted; ENOENT: already gone.
        match unmount(&rootfs, UnmountFlags::DETACH) {
            Ok(()) | Err(Errno::INVAL) | Err(Errno::NOENT) => {}
            Err(e) => return Err(io_error(rootfs.display())(e.into())),
        }
        match fs::remove_dir_all(&dir) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(io_error(dir.display())(e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_directory_names() {
        let overlay = Overlay::new("/var/lib/nok/containers");
        assert_eq!(
            overlay.dir("pod-1_a.b").unwrap(),
            Path::new("/var/lib/nok/containers/pod-1_a.b")
        );
        let long = "a".repeat(MAX_ID + 1);
        for bad in ["", ".", "..", "a/b", "../x", long.as_str(), "a b"] {
            assert!(
                matches!(overlay.dir(bad), Err(SnapshotError::Id(_))),
                "{bad}"
            );
        }
    }
}
