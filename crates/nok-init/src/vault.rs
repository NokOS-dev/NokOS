//! What the vault holds: descriptors under keys, and exit records of
//! processes PID 1 reaped that were not its services (ADR-016).
//!
//! Pure state with limits; the socket is in [`crate::channel`]. Descriptors
//! that are refused or replaced are closed by dropping them.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ops::Bound;
use std::os::fd::OwnedFd;

use nok_common::init_proto::{ErrorCode, ExitRecord, MAX_FDS, MAX_KEY, ProcessId};

/// Most keys held.
pub const MAX_KEYS: usize = 4096;
/// Most descriptors held, over all keys.
pub const MAX_TOTAL_FDS: usize = 8192;
/// Most exit records held; the oldest go first.
pub const MAX_EXITS: usize = 4096;

#[derive(Debug, Default)]
pub struct Vault {
    entries: BTreeMap<Vec<u8>, Vec<OwnedFd>>,
    fds: usize,
    exits: VecDeque<ExitRecord>,
    dropped: u64,
}

impl Vault {
    /// Stores `fds` under `key`, closing what was there. Refused descriptors
    /// are closed.
    pub fn put(&mut self, key: Vec<u8>, fds: Vec<OwnedFd>) -> Result<(), ErrorCode> {
        if key.is_empty() || key.len() > MAX_KEY {
            return Err(ErrorCode::Malformed);
        }
        if fds.is_empty() || fds.len() > MAX_FDS {
            return Err(ErrorCode::Fds);
        }
        let old = self.entries.get(&key).map_or(0, Vec::len);
        if old == 0 && self.entries.len() >= MAX_KEYS {
            return Err(ErrorCode::Full);
        }
        let total = self.fds.saturating_sub(old).saturating_add(fds.len());
        if total > MAX_TOTAL_FDS {
            return Err(ErrorCode::Full);
        }
        self.fds = total;
        self.entries.insert(key, fds);
        Ok(())
    }

    /// Closes what is under `key`; nothing if there is none.
    pub fn remove(&mut self, key: &[u8]) {
        if let Some(old) = self.entries.remove(key) {
            self.fds = self.fds.saturating_sub(old.len());
        }
    }

    /// The first entry after `key` in key order (`None`: from the start), for
    /// sending a list a few entries at a time.
    pub fn after(&self, key: Option<&[u8]>) -> Option<(&[u8], &[OwnedFd])> {
        let start = key.map_or(Bound::Unbounded, Bound::Excluded);
        self.entries
            .range::<[u8], _>((start, Bound::Unbounded))
            .next()
            .map(|(k, v)| (k.as_slice(), v.as_slice()))
    }

    pub fn keys(&self) -> usize {
        self.entries.len()
    }

    pub fn fds(&self) -> usize {
        self.fds
    }

    /// Keeps an exit record; when full, drops the oldest and counts it.
    pub fn record(&mut self, record: ExitRecord) {
        if self.exits.len() >= MAX_EXITS {
            self.exits.pop_front();
            self.dropped = self.dropped.saturating_add(1);
        }
        self.exits.push_back(record);
    }

    /// Up to `max` records, starting at the `from`th.
    pub fn exits(&self, from: usize, max: usize) -> Vec<ExitRecord> {
        self.exits.iter().skip(from).take(max).copied().collect()
    }

    pub fn exit_count(&self) -> usize {
        self.exits.len()
    }

    /// Records dropped because the vault was full.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Forgets the records of these processes.
    pub fn ack(&mut self, processes: &[ProcessId]) {
        let done: BTreeSet<&ProcessId> = processes.iter().collect();
        self.exits.retain(|r| !done.contains(&r.process));
    }
}
