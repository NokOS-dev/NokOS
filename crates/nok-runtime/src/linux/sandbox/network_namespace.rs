//! Pin a sandbox network namespace for a read-only query on a dedicated thread.

use std::fs::File;
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::path::Path;
use std::thread;

use rustix::fs::{FsWord, Mode, OFlags, ResolveFlags, fstat, fstatfs, open, openat2};
use rustix::thread::{LinkNameSpaceType, move_into_link_name_space};

use super::{Error, NS_DIR, NsKind, Sandboxes, check_id, io_error};

const NSFS_MAGIC: FsWord = 0x6e73_6673;

impl Sandboxes {
    /// Run a blocking query inside a sandbox's private, pinned network
    /// namespace. The caller must select a ready, private-network sandbox.
    /// A missing, replaced or host namespace pin causes an error.
    pub fn with_pod_network<T: Send>(
        &self,
        id: &str,
        query: impl FnOnce() -> io::Result<T> + Send,
    ) -> Result<T, Error> {
        check_id(id)?;
        self.query_network(id, query)
            .map_err(io_error(format!("query sandbox {id} network")))
    }

    fn query_network<T: Send>(
        &self,
        id: &str,
        query: impl FnOnce() -> io::Result<T> + Send,
    ) -> io::Result<T> {
        let root = open(
            &self.root,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let path = Path::new(id).join(NS_DIR).join(NsKind::Net.name());
        let namespace = open_pin(&root, &path)?;
        let identity = inode(&namespace)?;
        let host = File::open("/proc/self/ns/net")?;
        if identity == inode(&host)? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "sandbox network pin is the host namespace",
            ));
        }
        let target = namespace.as_fd();
        let result = thread::scope(|scope| {
            let worker = thread::Builder::new()
                .name("pod-network-query".into())
                .spawn_scoped(scope, move || {
                    move_into_link_name_space(target, Some(LinkNameSpaceType::Network))?;
                    query()
                })?;
            worker
                .join()
                .map_err(|_| io::Error::other("pod network query thread panicked"))?
        })?;

        // Keep the original FD open through this comparison so its identity
        // cannot be reused while a removed namespace is still being queried.
        if identity != inode(open_pin(&root, &path)?)? {
            return Err(io::Error::other(
                "sandbox network namespace changed during query",
            ));
        }
        Ok(result)
    }
}

fn open_pin(root: &OwnedFd, path: &Path) -> io::Result<OwnedFd> {
    let fd = openat2(
        root,
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
    )?;
    if fstatfs(&fd)?.f_type != NSFS_MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "sandbox network pin is not an nsfs file",
        ));
    }
    Ok(fd)
}

fn inode(fd: impl AsFd) -> io::Result<(u64, u64)> {
    let stat = fstat(fd)?;
    Ok((stat.st_dev, stat.st_ino))
}
