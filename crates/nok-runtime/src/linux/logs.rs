//! A container's output to its log, across nokd restarts (WBS 2.12).
//!
//! [`Runtime::log_to`] keeps the reading ends of the output pipes in
//! nok-init's vault and writes the log's path into the container's state,
//! so a restarted nokd builds the same [`Output`] with [`Output::recovered`]
//! and goes on appending to the same file.

use std::os::fd::{AsFd, OwnedFd};
use std::path::Path;

use super::supervise::vault_key;
use super::{Container, Error, Runtime};
use crate::log::{Output, Pipes, Stream};
use crate::state::{self, MAX_LOG_PATH};

/// Vault names of the reading ends.
const STDOUT: &str = "stdout";
const STDERR: &str = "stderr";

impl Runtime {
    /// Sends the container's output to the log at `path`: keeps the reading
    /// ends of `pipes` in the vault and records `path` in its state. Call it
    /// before [`Runtime::start`], then run [`Output::copy`] in a thread.
    ///
    /// Without a vault (not started by nok-init) the output is still copied,
    /// but it no longer is once this process ends.
    pub fn log_to(
        &self,
        container: &mut Container,
        pipes: Pipes,
        path: &Path,
    ) -> Result<Output, Error> {
        let text = path
            .to_str()
            .filter(|p| p.len() <= MAX_LOG_PATH && state::below_root(p))
            .ok_or_else(|| {
                Error::Setup(format!(
                    "log path {}: not an absolute path of at most {MAX_LOG_PATH} bytes",
                    path.display()
                ))
            })?;
        container.log_path = Some(text.to_owned());
        for (name, fd) in [(STDOUT, &pipes.stdout), (STDERR, &pipes.stderr)] {
            match self.keep(container, name, fd.as_fd()) {
                Ok(()) | Err(Error::NoVault) => {}
                Err(e) => return Err(e),
            }
        }
        self.persist(container)?;
        Ok(Output::new(pipes))
    }
}

impl Output {
    /// The output of a container found after a restart, from what the vault
    /// kept for it (`kept` of [`crate::Recovered`]). `None` if it has no log
    /// or no pipe was kept.
    pub fn recovered(container: &Container, kept: Vec<(String, Vec<OwnedFd>)>) -> Option<Output> {
        container.log_path.as_ref()?;
        let stdout = vault_key(&container.id, STDOUT);
        let stderr = vault_key(&container.id, STDERR);
        let sources: Vec<(Stream, OwnedFd)> = kept
            .into_iter()
            .filter_map(|(key, fds)| {
                let stream = if key == stdout {
                    Stream::Stdout
                } else if key == stderr {
                    Stream::Stderr
                } else {
                    return None;
                };
                Some((stream, fds.into_iter().next()?))
            })
            .collect();
        (!sources.is_empty()).then(|| Output::from_sources(sources))
    }
}
