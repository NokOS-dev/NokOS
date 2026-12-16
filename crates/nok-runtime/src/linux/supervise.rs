//! Supervision across nokd restarts (WBS 2.11, ADR-007, ADR-016).
//!
//! nokd is a child subreaper, so a container's init becomes its child once
//! the helper exits. When nokd dies, its containers go to nok-init, which
//! records how each one ends. A restarted nokd *adopts* them: it watches them
//! through a pidfd but cannot reap them, so it gets their exit from the vault.
//!
//! Descriptors that must outlive nokd, such as the reading ends of output
//! pipes, are kept in the vault under `ctr/<id>/<name>`.

use std::os::fd::BorrowedFd;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use nok_common::init_proto::{Ended, ExitRecord, ProcessId};

use super::{Container, Error, Runtime};
use crate::state::{ContainerState, Exit, Status};
use crate::vault::VaultClient;

/// How long to ask nok-init again for the record of a process that just
/// ended: it reaps right away, so this is only a safety margin.
pub(super) const RECORD_WAIT: Duration = Duration::from_secs(2);
pub(super) const RECORD_RETRY: Duration = Duration::from_millis(50);
/// Longest name after `ctr/<id>/`.
const MAX_NAME: usize = 16;

/// nok-init's vault, shared by the runtime's clones.
pub(super) type SharedVault = Arc<Mutex<VaultClient>>;

/// The vault key of a container's descriptor.
pub fn vault_key(id: &str, name: &str) -> String {
    format!("ctr/{id}/{name}")
}

/// The container ID in a key made by [`vault_key`].
pub fn key_container(key: &[u8]) -> Option<&str> {
    let rest = std::str::from_utf8(key).ok()?.strip_prefix("ctr/")?;
    let (id, _) = rest.split_once('/')?;
    Some(id)
}

impl From<Ended> for Exit {
    fn from(ended: Ended) -> Self {
        match ended {
            Ended::Code(code) => Exit::Code(code),
            Ended::Signal(signal) => Exit::Signal(signal),
        }
    }
}

impl Container {
    /// Whether this process found the container after a restart: it is not
    /// its child, so its exit comes from nok-init's vault.
    pub fn adopted(&self) -> bool {
        self.adopted
    }

    /// Vault keys of the descriptors kept for this container.
    pub fn vault_keys(&self) -> &[String] {
        &self.vault_keys
    }

    pub(super) fn process(&self) -> ProcessId {
        ProcessId {
            pid: self.pid.as_raw_nonzero().get().unsigned_abs(),
            start_time: self.start_time,
        }
    }
}

/// Whether a record belongs to a container whose exit is not known yet.
fn pending(states: &[ContainerState], process: ProcessId) -> bool {
    states.iter().any(|s| {
        s.status != Status::Stopped && s.pid == process.pid && s.start_time == process.start_time
    })
}

impl Runtime {
    /// Uses nok-init's vault: to keep descriptors past a restart, and to learn
    /// how adopted containers ended.
    pub fn with_vault(mut self, vault: VaultClient) -> Self {
        self.vault = Some(Arc::new(Mutex::new(vault)));
        self
    }

    pub(super) fn vault(&self) -> Result<MutexGuard<'_, VaultClient>, Error> {
        let vault = self.vault.as_ref().ok_or(Error::NoVault)?;
        // A thread that panicked while holding it left the client usable:
        // every call is one request and its replies.
        Ok(vault.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Keeps `fd` (such as the reading end of the container's output pipe)
    /// in nok-init's vault under `ctr/<id>/<name>`, replacing what was
    /// there. A restarted nokd gets it back with [`Runtime::recover`].
    pub fn keep(
        &self,
        container: &mut Container,
        name: &str,
        fd: BorrowedFd<'_>,
    ) -> Result<(), Error> {
        let good = !name.is_empty()
            && name.len() <= MAX_NAME
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
        if !good {
            return Err(Error::Setup(format!(
                "vault name {name:?}: use 1 to {MAX_NAME} of a-z A-Z 0-9 -"
            )));
        }
        let key = vault_key(&container.id, name);
        self.vault()?.put(key.as_bytes(), &[fd])?;
        if !container.vault_keys.contains(&key) {
            container.vault_keys.push(key);
        }
        self.persist(container)
    }

    /// Forgets the container's descriptors in the vault.
    pub(super) fn release(&self, container: &mut Container) -> Result<(), Error> {
        if container.vault_keys.is_empty() {
            return Ok(());
        }
        let mut vault = self.vault()?;
        while let Some(key) = container.vault_keys.pop() {
            if let Err(e) = vault.remove(key.as_bytes()) {
                container.vault_keys.push(key);
                return Err(e.into());
            }
        }
        Ok(())
    }

    /// Waits for an adopted container to end, then takes its record from
    /// the vault (or [`Exit::Unknown`]) and writes its state.
    pub(super) fn wait_adopted(&self, container: &mut Container) -> Result<Exit, Error> {
        super::readable(container.live_pidfd()?, None);
        let process = container.process();
        let deadline = Instant::now() + RECORD_WAIT;
        loop {
            let records = self.vault()?.exits()?;
            let found = records
                .iter()
                .find(|r| r.process == process)
                .map(|r| r.ended);
            if found.is_some() || Instant::now() >= deadline {
                let exit = found.map_or(Exit::Unknown, Exit::from);
                let exit = self.record_exit(container, exit)?;
                self.acknowledge(&records)?;
                return Ok(exit);
            }
            std::thread::sleep(RECORD_RETRY);
        }
    }

    /// Acknowledges every record except those of containers still waiting
    /// for theirs (ADR-016: nokd takes all records; the others are of
    /// processes that were not containers).
    pub(super) fn acknowledge(&self, records: &[ExitRecord]) -> Result<(), Error> {
        let states = match &self.store {
            Some(store) => store.load()?.states,
            None => Vec::new(),
        };
        let done: Vec<ProcessId> = records
            .iter()
            .map(|r| r.process)
            .filter(|p| !pending(&states, *p))
            .collect();
        if !done.is_empty() {
            self.vault()?.ack_exits(&done)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::VERSION;

    #[test]
    fn keys_name_their_container() {
        let key = vault_key("web-1", "stdout");
        assert_eq!(key, "ctr/web-1/stdout");
        assert_eq!(key_container(key.as_bytes()), Some("web-1"));
        for other in [&b"ctr/"[..], b"ctr/x", b"pod/x/net", b"", b"ctr\xff/x/y"] {
            assert_eq!(key_container(other), None, "{other:?}");
        }
    }

    #[test]
    fn only_records_of_containers_still_running_are_kept() {
        let state = |id: &str, pid, status| ContainerState {
            version: VERSION,
            id: id.to_owned(),
            pid,
            start_time: 50,
            created: 0,
            started: None,
            finished: None,
            cgroup: format!("/nok/{id}"),
            status,
            exit: (status == Status::Stopped).then_some(Exit::Code(0)),
            oom_killed: false,
            vault_keys: Vec::new(),
            log_path: None,
        };
        let states = [
            state("running", 10, Status::Running),
            state("created", 11, Status::Created),
            state("stopped", 12, Status::Stopped),
        ];
        let id = |pid, start_time| ProcessId { pid, start_time };
        assert!(pending(&states, id(10, 50)));
        assert!(pending(&states, id(11, 50)));
        // Recorded already, a later process with the same pid, a stranger.
        assert!(!pending(&states, id(12, 50)));
        assert!(!pending(&states, id(10, 51)));
        assert!(!pending(&states, id(99, 50)));
    }
}
