//! Boot timeline (docs/plan.md §5.11, WBS 1.12): when each boot stage was
//! reached, in nanoseconds of `CLOCK_BOOTTIME`, which counts from the start of
//! the kernel and does not jump when the wall clock is set.
//!
//! nok-init and nokd each keep their stages in a file of [`DIR`], one line per
//! stage: `<name> <nanoseconds> <detail>`. The files are replaced atomically
//! and live in `/run`, so they hold the current boot only. Only the first
//! record of a stage counts: a restarted nokd keeps the times of its first run.

use std::io::{self, Read};
use std::path::Path;

use crate::fs::{AtomicWriteError, write_atomic};

/// Directory of the stage files.
pub const DIR: &str = "/run/nok/boot";
/// Stages of nok-init, written by nok-init.
pub const INIT_FILE: &str = "init";
/// Stages of nokd, written by nokd.
pub const NOKD_FILE: &str = "nokd";
/// Stages a timeline holds; more are ignored.
pub const MAX_STAGES: usize = 64;
const MAX_NAME: usize = 64;
/// In characters; longer details are cut.
const MAX_DETAIL: usize = 256;
/// Larger files are read only up to here.
const MAX_FILE: u64 = 64 * 1024;

/// Names of the stages, in the order they normally happen. Names are part of
/// the management API: new stages get new names, and names never change.
pub mod stage {
    /// Firmware, if it reports its times (ACPI FPDT). Before the kernel.
    pub const FIRMWARE: &str = "firmware";
    /// The kernel started: the zero of the timeline.
    pub const KERNEL: &str = "kernel";
    /// nok-init started as PID 1.
    pub const INIT_START: &str = "init.start";
    /// The early mounts of nok-init are done.
    pub const INIT_MOUNTS: &str = "init.mounts";
    /// `/var` is ready, on disk or in memory (ADR-014).
    pub const STATE_DONE: &str = "state.done";
    /// nokd started for the first time in this boot.
    pub const NOKD_START: &str = "nokd.start";
    /// The machine configuration is read and the host name is set.
    pub const CONFIG_LOADED: &str = "config.loaded";
    /// The node network has its first address.
    pub const NETWORK_UP: &str = "network.up";
    /// The clock was synchronized for the first time.
    pub const TIME_SYNC: &str = "time.sync";
    /// The management API is open.
    pub const API_OPEN: &str = "api.open";
}

/// One stage of the boot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stage {
    pub name: String,
    /// Nanoseconds of `CLOCK_BOOTTIME`.
    pub since_boot_ns: u64,
    /// Free text for people, such as an address; may be empty.
    pub detail: String,
}

/// Stages in the order they were recorded, each name at most once.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Timeline {
    stages: Vec<Stage>,
}

impl Timeline {
    /// Reads a stage file. Lines that are not stages are skipped.
    pub fn parse(text: &str) -> Self {
        let mut timeline = Self::default();
        for line in text.lines() {
            let mut parts = line.splitn(3, ' ');
            let (Some(name), Some(nanos)) = (parts.next(), parts.next()) else {
                continue;
            };
            let Ok(nanos) = nanos.parse() else {
                continue;
            };
            timeline.record(name, nanos, parts.next().unwrap_or(""));
        }
        timeline
    }

    /// Reads the stage file at `path`; a missing file is an empty timeline.
    pub fn load(path: &Path) -> io::Result<Self> {
        let file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e),
        };
        let mut data = Vec::new();
        file.take(MAX_FILE).read_to_end(&mut data)?;
        Ok(Self::parse(&String::from_utf8_lossy(&data)))
    }

    /// The text of a stage file.
    pub fn render(&self) -> String {
        let mut text = String::new();
        for stage in &self.stages {
            text.push_str(&stage.name);
            text.push(' ');
            text.push_str(&stage.since_boot_ns.to_string());
            if !stage.detail.is_empty() {
                text.push(' ');
                text.push_str(&stage.detail);
            }
            text.push('\n');
        }
        text
    }

    /// Replaces the stage file at `path` atomically.
    pub fn save(&self, path: &Path) -> Result<(), AtomicWriteError> {
        write_atomic(path, self.render().as_bytes())
    }

    /// Adds a stage unless one with this name is there already, the name is
    /// not a word of printable ASCII, or the timeline is full. Returns whether
    /// it was added.
    pub fn record(&mut self, name: &str, since_boot_ns: u64, detail: &str) -> bool {
        if !valid_name(name) || self.stages.len() >= MAX_STAGES || self.get(name).is_some() {
            return false;
        }
        self.stages.push(Stage {
            name: name.to_owned(),
            since_boot_ns,
            detail: clean(detail),
        });
        true
    }

    /// Adds the stages of `other` that are not here yet.
    pub fn merge(&mut self, other: &Timeline) {
        for stage in &other.stages {
            self.record(&stage.name, stage.since_boot_ns, &stage.detail);
        }
    }

    /// Orders the stages by time; stages at the same time keep their order.
    pub fn sort(&mut self) {
        self.stages.sort_by_key(|stage| stage.since_boot_ns);
    }

    pub fn get(&self, name: &str) -> Option<&Stage> {
        self.stages.iter().find(|stage| stage.name == name)
    }

    pub fn stages(&self) -> &[Stage] {
        &self.stages
    }

    pub fn is_empty(&self) -> bool {
        self.stages.is_empty()
    }

    pub fn len(&self) -> usize {
        self.stages.len()
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= MAX_NAME && name.bytes().all(|b| b.is_ascii_graphic())
}

/// One line of text: control characters such as line breaks become spaces.
fn clean(detail: &str) -> String {
    detail
        .chars()
        .take(MAX_DETAIL)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_owned()
}

/// Nanoseconds of a clock reading; negative parts count as zero.
pub fn nanos(seconds: i64, nanoseconds: i64) -> u64 {
    let seconds = u64::try_from(seconds).unwrap_or(0);
    let nanoseconds = u64::try_from(nanoseconds).unwrap_or(0);
    seconds
        .saturating_mul(1_000_000_000)
        .saturating_add(nanoseconds)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_and_parse_round_trip() {
        let mut timeline = Timeline::default();
        assert!(timeline.record(stage::INIT_START, 412_000_000, ""));
        assert!(timeline.record(stage::STATE_DONE, 880_000_000, "memory: no STATE partition"));
        let text = timeline.render();
        assert_eq!(
            text,
            "init.start 412000000\nstate.done 880000000 memory: no STATE partition\n"
        );
        assert_eq!(Timeline::parse(&text), timeline);
    }

    #[test]
    fn only_the_first_record_counts() {
        let mut timeline = Timeline::default();
        assert!(timeline.record(stage::NOKD_START, 5, "first"));
        assert!(!timeline.record(stage::NOKD_START, 9, "second"));
        assert_eq!(timeline.len(), 1);
        assert_eq!(timeline.get(stage::NOKD_START).unwrap().detail, "first");
    }

    #[test]
    fn broken_lines_are_skipped() {
        let text = "\nbad\nx notanumber\ny -1\n bad 1\ninit.start 7 ok\n\u{1}x 3\ninit.start 9\n";
        let timeline = Timeline::parse(text);
        assert_eq!(
            timeline.stages(),
            [Stage {
                name: "init.start".into(),
                since_boot_ns: 7,
                detail: "ok".into(),
            }]
        );
    }

    #[test]
    fn details_stay_on_one_line_and_are_cut() {
        let mut timeline = Timeline::default();
        timeline.record("a", 1, "two\nlines\r");
        assert_eq!(timeline.render(), "a 1 two lines\n");
        timeline.record("b", 2, &"x".repeat(1000));
        assert_eq!(timeline.get("b").unwrap().detail.len(), MAX_DETAIL);
    }

    #[test]
    fn names_and_count_are_limited() {
        let mut timeline = Timeline::default();
        assert!(!timeline.record("", 1, ""));
        assert!(!timeline.record("two words", 1, ""));
        assert!(!timeline.record(&"n".repeat(MAX_NAME + 1), 1, ""));
        for i in 0..MAX_STAGES + 5 {
            timeline.record(&format!("s{i}"), 1, "");
        }
        assert_eq!(timeline.len(), MAX_STAGES);
    }

    #[test]
    fn merge_keeps_existing_stages_and_sort_orders_by_time() {
        let mut nokd = Timeline::default();
        nokd.record(stage::NOKD_START, 30, "");
        nokd.record(stage::INIT_START, 99, "wrong");
        let mut all = Timeline::default();
        all.record(stage::KERNEL, 0, "");
        all.record(stage::INIT_START, 10, "");
        all.record(stage::INIT_MOUNTS, 10, "");
        all.merge(&nokd);
        all.record(stage::FIRMWARE, 0, "");
        all.sort();
        let names: Vec<_> = all.stages().iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "kernel",
                "firmware",
                "init.start",
                "init.mounts",
                "nokd.start"
            ]
        );
        assert_eq!(all.get(stage::INIT_START).unwrap().since_boot_ns, 10);
    }

    #[test]
    fn save_and_load() {
        let dir = std::env::temp_dir().join(format!("nok-common-boot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(INIT_FILE);
        assert!(Timeline::load(&path).unwrap().is_empty());
        let mut timeline = Timeline::default();
        timeline.record(stage::INIT_START, 1, "");
        timeline.save(&path).unwrap();
        assert_eq!(Timeline::load(&path).unwrap(), timeline);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn nanos_of_a_reading() {
        assert_eq!(nanos(2, 5), 2_000_000_005);
        assert_eq!(nanos(-1, 5), 5);
        assert_eq!(nanos(i64::MAX, 0), u64::MAX);
    }
}
