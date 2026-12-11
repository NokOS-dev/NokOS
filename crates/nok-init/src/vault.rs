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

/// How much the vault holds at most.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub keys: usize,
    pub fds: usize,
    pub exits: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            keys: MAX_KEYS,
            fds: MAX_TOTAL_FDS,
            exits: MAX_EXITS,
        }
    }
}

#[derive(Debug, Default)]
pub struct Vault {
    limits: Limits,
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
        if old == 0 && self.entries.len() >= self.limits.keys {
            return Err(ErrorCode::Full);
        }
        let total = self.fds.saturating_sub(old).saturating_add(fds.len());
        if total > self.limits.fds {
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
        if self.exits.len() >= self.limits.exits {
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

#[cfg(test)]
mod tests {
    use std::io::{self, Write};

    use nok_common::init_proto::Ended;

    use super::*;

    impl Vault {
        fn with_limits(limits: Limits) -> Self {
            Self {
                limits,
                ..Self::default()
            }
        }
    }

    fn nulls(n: usize) -> io::Result<Vec<OwnedFd>> {
        (0..n)
            .map(|_| std::fs::File::open("/dev/null").map(OwnedFd::from))
            .collect()
    }

    fn record(pid: u32) -> ExitRecord {
        ExitRecord {
            process: ProcessId {
                pid,
                start_time: u64::from(pid) * 10,
            },
            ended: Ended::Code(7),
            reaped_ns: 1,
        }
    }

    #[test]
    fn keys_and_fd_counts_are_checked() -> io::Result<()> {
        let mut v = Vault::default();
        assert_eq!(v.put(vec![], nulls(1)?), Err(ErrorCode::Malformed));
        assert_eq!(
            v.put(vec![b'k'; MAX_KEY + 1], nulls(1)?),
            Err(ErrorCode::Malformed)
        );
        assert_eq!(v.put(b"k".to_vec(), vec![]), Err(ErrorCode::Fds));
        assert_eq!(
            v.put(b"k".to_vec(), nulls(MAX_FDS + 1)?),
            Err(ErrorCode::Fds)
        );
        assert_eq!(v.put(b"k".to_vec(), nulls(MAX_FDS)?), Ok(()));
        assert_eq!((v.keys(), v.fds()), (1, MAX_FDS));
        Ok(())
    }

    #[test]
    fn replacing_a_key_closes_the_old_descriptors() -> io::Result<()> {
        let (reader, mut writer) = io::pipe()?;
        let mut v = Vault::default();
        assert_eq!(v.put(b"k".to_vec(), vec![OwnedFd::from(reader)]), Ok(()));
        assert!(writer.write_all(b"x").is_ok(), "the reader is held");
        assert_eq!(v.put(b"k".to_vec(), nulls(2)?), Ok(()));
        let err = writer.write_all(b"x").err().map(|e| e.kind());
        assert_eq!(
            err,
            Some(io::ErrorKind::BrokenPipe),
            "the reader was closed"
        );
        assert_eq!((v.keys(), v.fds()), (1, 2));
        v.remove(b"k");
        v.remove(b"missing");
        assert_eq!((v.keys(), v.fds()), (0, 0));
        Ok(())
    }

    #[test]
    fn the_default_limits_are_those_of_adr_016() {
        let limits = Limits::default();
        assert_eq!((limits.keys, limits.fds, limits.exits), (4096, 8192, 4096));
    }

    /// Small limits: the real ones need more descriptors than a test may open.
    #[test]
    fn the_key_and_fd_limits_hold() -> io::Result<()> {
        let small = Limits {
            keys: 4,
            fds: 3 * MAX_FDS,
            exits: 4,
        };
        let mut v = Vault::with_limits(small);
        for i in 0..small.keys {
            assert_eq!(v.put(i.to_string().into_bytes(), nulls(1)?), Ok(()));
        }
        assert_eq!(v.put(b"one more".to_vec(), nulls(1)?), Err(ErrorCode::Full));
        // Replacing an existing key is still allowed at the key limit.
        assert_eq!(v.put(b"0".to_vec(), nulls(2)?), Ok(()));
        assert_eq!(v.fds(), small.keys + 1);

        let mut v = Vault::with_limits(small);
        for i in 0..small.fds / MAX_FDS {
            assert_eq!(v.put(i.to_string().into_bytes(), nulls(MAX_FDS)?), Ok(()));
        }
        assert_eq!(v.fds(), small.fds);
        assert_eq!(v.put(b"x".to_vec(), nulls(1)?), Err(ErrorCode::Full));
        // Fewer descriptors under the same key fit.
        assert_eq!(v.put(b"0".to_vec(), nulls(1)?), Ok(()));
        assert_eq!(v.fds(), small.fds - MAX_FDS + 1);
        Ok(())
    }

    #[test]
    fn entries_come_in_key_order_one_after_another() -> io::Result<()> {
        let mut v = Vault::default();
        for key in ["b", "a", "c"] {
            assert_eq!(v.put(key.as_bytes().to_vec(), nulls(1)?), Ok(()));
        }
        let mut seen = Vec::new();
        let mut last: Option<Vec<u8>> = None;
        while let Some((key, fds)) = v.after(last.as_deref()) {
            assert_eq!(fds.len(), 1);
            seen.push(String::from_utf8_lossy(key).into_owned());
            last = Some(key.to_vec());
        }
        assert_eq!(seen, ["a", "b", "c"]);
        Ok(())
    }

    #[test]
    fn exit_records_drop_the_oldest_when_full() -> io::Result<()> {
        let mut v = Vault::default();
        for pid in 0..(MAX_EXITS as u32 + 3) {
            v.record(record(pid));
        }
        assert_eq!((v.exit_count(), v.dropped()), (MAX_EXITS, 3));
        assert_eq!(v.exits(0, 1), [record(3)]);
        assert_eq!(v.exits(MAX_EXITS - 1, 64), [record(MAX_EXITS as u32 + 2)]);
        assert!(v.exits(MAX_EXITS, 64).is_empty());
        Ok(())
    }

    #[test]
    fn ack_forgets_only_the_listed_processes() -> io::Result<()> {
        let mut v = Vault::default();
        for pid in 1..=3 {
            v.record(record(pid));
        }
        // Same PID, other start time: a different process.
        let other = ProcessId {
            pid: 2,
            start_time: 99,
        };
        v.ack(&[record(1).process, other]);
        assert_eq!(v.exits(0, 64), [record(2), record(3)]);
        v.ack(&[record(2).process, record(3).process]);
        assert_eq!(v.exit_count(), 0);
        Ok(())
    }
}
