//! [`Runtime::recover`]: finding containers again after nokd restarted
//! (WBS 2.11). The decisions are in [`crate::recover`].

use std::collections::BTreeMap;
use std::fs;
use std::os::fd::{AsFd, OwnedFd};
use std::path::Path;
use std::time::{Duration, Instant};

use nok_common::init_proto::ExitRecord;
use nok_common::proc_stat;
use rustix::process::{Pid, PidfdFlags};

use super::supervise::{RECORD_RETRY, RECORD_WAIT, key_container};
use super::{Container, Error, Runtime, readable, remove_cgroup};
use crate::recover::{Decision, Probe, decide};
use crate::state::{Broken, ContainerState, Exit, Status};

/// The cgroup parent of containers without a `cgroupsPath`.
pub(super) const DEFAULT_PARENT: &str = "nok";

/// A container found again.
#[derive(Debug)]
pub struct Recovered {
    /// Adopted when it still runs or waits to start; otherwise its exit is
    /// set.
    pub container: Container,
    pub decision: Decision,
    /// Descriptors the vault kept for it, by key (copies; the vault keeps its
    /// own until the container is deleted).
    pub kept: Vec<(String, Vec<OwnedFd>)>,
}

/// What [`Runtime::recover`] found and did.
#[derive(Debug, Default)]
pub struct Recovery {
    pub containers: Vec<Recovered>,
    /// State files that could not be read. Their containers are left alone.
    pub broken: Vec<Broken>,
    /// Containers whose state file could be read but not acted on.
    pub failed: Vec<(String, Error)>,
    /// What was removed because no state file names it: `cgroup <path>`,
    /// `dir <path>` or `key <key>`.
    pub swept: Vec<String>,
}

impl Runtime {
    /// Finds this runtime's containers again after the process restarted.
    /// Call it once, before creating containers. Without a state store
    /// there is nothing to find.
    ///
    /// Leftovers of containers that have no state file (nokd died between
    /// creating one and writing its state) are removed: the cgroup under
    /// `/nok/` (its process never started), the directory and vault keys.
    pub fn recover(&self) -> Result<Recovery, Error> {
        let Some(store) = &self.store else {
            return Ok(Recovery::default());
        };
        let loaded = store.load()?;
        let mut records = self.records()?;
        let mut kept = self.kept()?;
        let mut recovery = Recovery::default();
        for state in loaded.states.iter().cloned() {
            let id = state.id.clone();
            match self.recover_one(state, &mut records) {
                Ok((mut container, decision)) => {
                    let mut kept = take_kept(&mut kept, &mut container);
                    super::input::take_recovered(&mut container, &mut kept);
                    // Keys found only now are written down.
                    if let Err(e) = self.persist(&container) {
                        recovery.failed.push((id, e));
                    }
                    recovery.containers.push(Recovered {
                        container,
                        decision,
                        kept,
                    });
                }
                Err(e) => recovery.failed.push((id, e)),
            }
        }
        // A new look: records of containers just written as stopped go, and
        // those of containers that ended since they were probed stay.
        if self.vault.is_some() {
            let latest = self.vault()?.exits()?;
            self.acknowledge(&latest)?;
        }
        let known = |name: &str| loaded.has(name);
        let cgroups: Vec<&str> = loaded.states.iter().map(|s| s.cgroup.as_str()).collect();
        self.sweep(&known, &cgroups, kept, &mut recovery.swept);
        recovery.broken = loaded.broken;
        Ok(recovery)
    }

    /// nok-init's exit records; none without a vault.
    fn records(&self) -> Result<Vec<ExitRecord>, Error> {
        match self.vault() {
            Ok(mut vault) => Ok(vault.exits()?),
            Err(Error::NoVault) => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }

    /// Descriptors in the vault by key; none without a vault.
    fn kept(&self) -> Result<BTreeMap<String, Vec<OwnedFd>>, Error> {
        let entries = match self.vault() {
            Ok(mut vault) => vault.list()?,
            Err(Error::NoVault) => return Ok(BTreeMap::new()),
            Err(e) => return Err(e),
        };
        Ok(entries
            .into_iter()
            .filter_map(|e| Some((String::from_utf8(e.key).ok()?, e.fds)))
            .collect())
    }

    fn recover_one(
        &self,
        state: ContainerState,
        records: &mut Vec<ExitRecord>,
    ) -> Result<(Container, Decision), Error> {
        let pid = i32::try_from(state.pid)
            .ok()
            .and_then(Pid::from_raw)
            .ok_or_else(|| Error::Setup(format!("bad pid {}", state.pid)))?;
        let deadline = Instant::now() + RECORD_WAIT;
        let (pidfd, decision) = loop {
            let (pidfd, probe) = if state.status == Status::Stopped {
                (None, Probe::Gone)
            } else {
                probe(pid, state.start_time)
            };
            let record = records
                .iter()
                .find(|r| r.process.pid == state.pid && r.process.start_time == state.start_time)
                .map(|r| Exit::from(r.ended));
            let decision = decide(&state, probe, record, Instant::now() >= deadline);
            if decision != Decision::AskAgain {
                break (pidfd, decision);
            }
            std::thread::sleep(RECORD_RETRY);
            *records = self.records()?;
        };
        let mut container = Container {
            dir: self.root.join(&state.id),
            cgroup: self.cgroups.join(state.cgroup.trim_start_matches('/')),
            cgroup_path: state.cgroup,
            id: state.id,
            pid,
            start_time: state.start_time,
            pidfd: if decision == Decision::Adopt {
                pidfd
            } else {
                None
            },
            started: state.status != Status::Created,
            apparmor_start_deadline: None,
            exit: state.exit,
            oom_killed: state.oom_killed,
            created: state.created,
            started_at: state.started,
            finished: state.finished,
            adopted: true,
            vault_keys: state.vault_keys,
            log_path: state.log_path,
            stdin: None,
        };
        if let Decision::Ended(exit) = decision {
            self.record_exit(&mut container, exit)?;
        }
        Ok((container, decision))
    }

    /// Removes leftovers no state file names. `known` tells whether a state
    /// file (readable or not) has this ID; `cgroups` are the cgroup paths in
    /// the readable ones.
    fn sweep(
        &self,
        known: &dyn Fn(&str) -> bool,
        cgroups: &[&str],
        kept: BTreeMap<String, Vec<OwnedFd>>,
        swept: &mut Vec<String>,
    ) {
        let parent = self.cgroups.join(DEFAULT_PARENT);
        for name in child_dirs(&parent) {
            let path = format!("/{DEFAULT_PARENT}/{name}");
            if !known(&name) && !cgroups.contains(&path.as_str()) {
                remove_cgroup(&parent.join(&name));
                swept.push(format!("cgroup {path}"));
            }
        }
        for name in child_dirs(&self.root) {
            if !known(&name) {
                let dir = self.root.join(&name);
                if fs::remove_dir_all(&dir).is_ok() {
                    swept.push(format!("dir {}", dir.display()));
                }
            }
        }
        for key in kept.into_keys() {
            // Keys of other kinds are not the runtime's.
            if key_container(key.as_bytes()).is_some_and(|id| !known(id))
                && let Ok(mut vault) = self.vault()
                && vault.remove(key.as_bytes()).is_ok()
            {
                swept.push(format!("key {key}"));
            }
        }
    }
}

/// Takes the container's entries out of `kept`. A key in the vault that its
/// state does not list (nokd died between putting it there and writing the
/// state) is added to it.
fn take_kept(
    kept: &mut BTreeMap<String, Vec<OwnedFd>>,
    container: &mut Container,
) -> Vec<(String, Vec<OwnedFd>)> {
    let keys: Vec<String> = kept
        .keys()
        .filter(|k| key_container(k.as_bytes()) == Some(container.id.as_str()))
        .cloned()
        .collect();
    let mut entries = Vec::new();
    for key in keys {
        if let Some(fds) = kept.remove(&key) {
            if !container.vault_keys.contains(&key) {
                container.vault_keys.push(key.clone());
            }
            entries.push((key, fds));
        }
    }
    entries
}

/// Opens a pidfd first, then compares the start time, so a match proves the
/// pidfd is the recorded process (see [`Probe::observe`]).
fn probe(pid: Pid, start_time: u64) -> (Option<OwnedFd>, Probe) {
    let pidfd = rustix::process::pidfd_open(pid, PidfdFlags::empty()).ok();
    let now = proc_stat::read_start_time(pid.as_raw_nonzero().get().unsigned_abs());
    let ended = pidfd
        .as_ref()
        .is_some_and(|fd| readable(fd.as_fd(), Some(Duration::ZERO)));
    let probe = Probe::observe(pidfd.is_some(), now, start_time, ended);
    (pidfd.filter(|_| probe != Probe::Gone), probe)
}

/// Names of the directories in `dir`; none if it cannot be read.
fn child_dirs(dir: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().into_string().ok())
        .collect()
}
