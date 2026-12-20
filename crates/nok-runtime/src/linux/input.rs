//! A container's standard input across nokd restarts (CRI `Attach`, WBS
//! 3.11): the writing end of its input pipe is kept in nok-init's vault, so
//! the container does not see the end of its input when nokd dies, and a
//! restarted nokd gets it back with the container.

use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use super::supervise::vault_key;
use super::{Container, Error, Runtime};

/// Vault name of the writing end.
const STDIN: &str = "stdin";

impl Runtime {
    /// Keeps `writer`, the writing end of the container's input pipe: in
    /// the vault and on the container. Without a vault it is only on the
    /// container, and closes when this process ends.
    pub fn keep_stdin(&self, container: &mut Container, writer: OwnedFd) -> Result<(), Error> {
        match self.keep(container, STDIN, writer.as_fd()) {
            Ok(()) | Err(Error::NoVault) => {}
            Err(e) => return Err(e),
        }
        container.stdin = Some(writer);
        Ok(())
    }

    /// Closes the container's input for good (`stdin_once`): the container
    /// reads its end once nothing else holds the pipe.
    pub fn close_stdin(&self, container: &mut Container) -> Result<(), Error> {
        container.stdin = None;
        let key = vault_key(&container.id, STDIN);
        let Some(at) = container.vault_keys.iter().position(|k| *k == key) else {
            return Ok(());
        };
        self.vault()?.remove(key.as_bytes())?;
        container.vault_keys.remove(at);
        self.persist(container)
    }
}

impl Container {
    /// The writing end of its input pipe, while it is open.
    pub fn stdin(&self) -> Option<BorrowedFd<'_>> {
        self.stdin.as_ref().map(AsFd::as_fd)
    }
}

/// Takes the kept writing end of `container`'s input out of `kept`.
pub(super) fn take_recovered(container: &mut Container, kept: &mut Vec<(String, Vec<OwnedFd>)>) {
    let key = vault_key(&container.id, STDIN);
    if let Some(at) = kept.iter().position(|(k, _)| *k == key) {
        let (_, fds) = kept.remove(at);
        container.stdin = fds.into_iter().next();
    }
}
