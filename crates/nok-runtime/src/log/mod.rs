//! Container logs in the CRI format (WBS 2.12, #81).
//!
//! Each entry is one line: `<time> <stdout|stderr> <F|P> <content>`. `F`
//! ends a line of the container's output; `P` is a part of one that goes on
//! in the next entry of the same stream. Both streams go to one file, by
//! default `/var/log/pods/<namespace>_<pod>_<uid>/<container>/<n>.log`.

#[cfg(target_os = "linux")]
mod copy;
pub mod entry;
mod file;
mod read;
pub mod time;

use std::path::PathBuf;

#[cfg(target_os = "linux")]
pub use copy::{CHUNK, Copied, Event, Output, PIPE_SIZE, Pipes, pipes};
pub use file::{LogFile, MAX_ROTATED, Rotation, rotated};
pub use read::{Follow, Line, MAX_JOINED, tail};

/// Where kubelet and nokd keep container logs.
pub const PODS_DIR: &str = "/var/log/pods";

/// Which output of the container an entry comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Stream {
    Stdout,
    Stderr,
}

impl Stream {
    pub fn as_str(self) -> &'static str {
        match self {
            Stream::Stdout => "stdout",
            Stream::Stderr => "stderr",
        }
    }
}

/// The log of a container run by `nokctl run` (Phase 2): there is no Pod,
/// so the namespace is `nok-debug` and the Pod name, UID and container name
/// are the container ID. `id` must be a valid container ID.
pub fn debug_log_path(id: &str) -> PathBuf {
    PathBuf::from(PODS_DIR)
        .join(format!("nok-debug_{id}_{id}"))
        .join(id)
        .join("0.log")
}

/// A directory for one test, removed afterwards.
#[cfg(test)]
pub(crate) struct TempDir(pub PathBuf);

#[cfg(test)]
impl TempDir {
    pub fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("nok-log-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Self(dir)
    }
}

#[cfg(test)]
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_logs_go_below_pods() {
        assert_eq!(
            debug_log_path("web-1"),
            PathBuf::from("/var/log/pods/nok-debug_web-1_web-1/web-1/0.log")
        );
    }
}
