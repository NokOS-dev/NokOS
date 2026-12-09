//! The boot timeline (docs/plan.md §5.11, WBS 1.12): the stages of nok-init
//! and nokd in this boot, for the management API.
//!
//! nokd keeps its own stages in a file next to the one of nok-init
//! ([`nok_common::boot::DIR`]), so that a restarted nokd keeps the times of its
//! first run. The firmware stage comes from ACPI FPDT if the firmware fills it.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use nok_common::boot::{self, Stage, Timeline, stage};

/// Firmware boot times from ACPI FPDT, in nanoseconds since the reset.
const FPDT: &str = "/sys/firmware/acpi/fpdt/boot";
const BOOT_ID: &str = "/proc/sys/kernel/random/boot_id";

#[derive(Debug)]
pub struct Recorder {
    /// Where the stage files are; `None` keeps the stages of nokd in memory
    /// only, when nokd runs outside NokOS.
    dir: Option<PathBuf>,
    firmware: PathBuf,
    boot_id: String,
    /// Nanoseconds since the kernel started.
    clock: fn() -> u64,
    own: Mutex<Timeline>,
}

impl Recorder {
    /// Reads the stages of an earlier run of nokd in this boot.
    pub fn new(
        dir: Option<PathBuf>,
        firmware: PathBuf,
        boot_id: String,
        clock: fn() -> u64,
    ) -> Self {
        let own = dir
            .as_ref()
            .map(|dir| load(&dir.join(boot::NOKD_FILE)))
            .unwrap_or_default();
        if !own.is_empty() {
            tracing::info!(
                "boot timeline: {} stages kept from an earlier run of nokd",
                own.len()
            );
        } else if let Some(dir) = &dir {
            // Once per boot, so that boots without the management API show the
            // stages before nokd too.
            if let Some(detail) = self::firmware(&firmware) {
                tracing::info!("boot stage {} ({detail})", stage::FIRMWARE);
            }
            for stage in load(&dir.join(boot::INIT_FILE)).stages() {
                tracing::info!("{}, recorded by nok-init", message(stage));
            }
        }
        Self {
            dir,
            firmware,
            boot_id,
            clock,
            own: Mutex::new(own),
        }
    }

    /// For the running system; the files are kept only under nok-init.
    pub fn system(started_by_init: bool) -> Self {
        let boot_id = std::fs::read_to_string(BOOT_ID)
            .map(|id| id.trim().to_owned())
            .unwrap_or_default();
        let dir = started_by_init.then(|| PathBuf::from(boot::DIR));
        Self::new(dir, PathBuf::from(FPDT), boot_id, now)
    }

    /// Records `name` now unless it was recorded before in this boot.
    /// Problems are logged and never end nokd.
    pub fn record(&self, name: &str, detail: &str) {
        let mut own = self.lock();
        if !own.record(name, (self.clock)(), detail) {
            return;
        }
        if let Some(stage) = own.get(name) {
            tracing::info!("{}", message(stage));
        }
        let Some(dir) = &self.dir else {
            return;
        };
        let saved = std::fs::create_dir_all(dir)
            .map_err(|e| e.to_string())
            .and_then(|()| {
                own.save(&dir.join(boot::NOKD_FILE))
                    .map_err(|e| e.to_string())
            });
        if let Err(e) = saved {
            tracing::warn!("cannot save the boot timeline: {e}");
        }
    }

    /// All stages of this boot so far, in time order.
    pub fn timeline(&self) -> Timeline {
        let mut all = Timeline::default();
        if let Some(detail) = firmware(&self.firmware) {
            all.record(stage::FIRMWARE, 0, &detail);
        }
        all.record(stage::KERNEL, 0, "");
        if let Some(dir) = &self.dir {
            all.merge(&load(&dir.join(boot::INIT_FILE)));
        }
        all.merge(&self.lock());
        all.sort();
        all
    }

    /// `/proc/sys/kernel/random/boot_id`, empty if unknown.
    pub fn boot_id(&self) -> &str {
        &self.boot_id
    }

    /// When the kernel started by the wall clock, in nanoseconds since 1970.
    /// Right only once the clock is synchronized.
    pub fn boot_unix_ns(&self) -> i64 {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX));
        now.saturating_sub(i64::try_from((self.clock)()).unwrap_or(i64::MAX))
    }

    fn lock(&self) -> MutexGuard<'_, Timeline> {
        self.own.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Nanoseconds since the kernel started; a jump of the wall clock does not
/// change it.
pub fn now() -> u64 {
    #[cfg(target_os = "linux")]
    let clock = rustix::time::ClockId::Boottime;
    #[cfg(not(target_os = "linux"))]
    let clock = rustix::time::ClockId::Monotonic;
    let time = rustix::time::clock_gettime(clock);
    boot::nanos(time.tv_sec, time.tv_nsec)
}

/// The log line for a stage; `cargo xtask test vm` looks for it.
fn message(stage: &Stage) -> String {
    let mut text = format!(
        "boot stage {} at {:.3} s",
        stage.name,
        seconds(stage.since_boot_ns)
    );
    if !stage.detail.is_empty() {
        text.push_str(&format!(" ({})", stage.detail));
    }
    text
}

fn seconds(nanos: u64) -> f64 {
    nanos as f64 / 1e9
}

fn load(path: &Path) -> Timeline {
    Timeline::load(path).unwrap_or_else(|e| {
        tracing::warn!("cannot read {}: {e}", path.display());
        Timeline::default()
    })
}

fn firmware(dir: &Path) -> Option<String> {
    let read = |name: &str| {
        std::fs::read_to_string(dir.join(name))
            .ok()?
            .trim()
            .parse::<u64>()
            .ok()
    };
    firmware_detail(read("firmware_start_ns"), read("exitbootservice_end_ns"))
}

/// `start` is when the firmware started and `end` when it handed over to the
/// kernel, both since the reset. Zero means the firmware did not say.
fn firmware_detail(start: Option<u64>, end: Option<u64>) -> Option<String> {
    let end = end.filter(|&end| end > 0)?;
    let mut detail = format!("{:.3} s from reset to the kernel", seconds(end));
    if let Some(start) = start.filter(|&start| start > 0 && start <= end) {
        detail.push_str(&format!(", started at {:.3} s", seconds(start)));
    }
    detail.push_str(" (ACPI FPDT)");
    Some(detail)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nokd-boot-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn recorder(dir: &Path, clock: fn() -> u64) -> Recorder {
        Recorder::new(Some(dir.join("boot")), dir.join("fpdt"), "id".into(), clock)
    }

    fn names(timeline: &Timeline) -> Vec<&str> {
        timeline.stages().iter().map(|s| s.name.as_str()).collect()
    }

    #[test]
    fn stages_of_nok_init_and_nokd_are_merged_in_time_order() {
        let dir = temp_dir("merge");
        let boot = dir.join("boot");
        std::fs::create_dir_all(&boot).unwrap();
        std::fs::write(
            boot.join(boot::INIT_FILE),
            "init.start 100\ninit.mounts 200\nstate.done 900 disk\n",
        )
        .unwrap();
        let recorder = recorder(&dir, || 1_000);
        recorder.record(stage::NOKD_START, "0.1.0");
        recorder.record(stage::NETWORK_UP, "eth0 10.0.2.15/24");
        let timeline = recorder.timeline();
        assert_eq!(
            names(&timeline),
            [
                "kernel",
                "init.start",
                "init.mounts",
                "state.done",
                "nokd.start",
                "network.up"
            ]
        );
        assert_eq!(timeline.get(stage::KERNEL).unwrap().since_boot_ns, 0);
        assert_eq!(timeline.get(stage::STATE_DONE).unwrap().detail, "disk");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_restarted_nokd_keeps_its_first_times() {
        let dir = temp_dir("restart");
        let first = recorder(&dir, || 1_000);
        first.record(stage::NOKD_START, "");
        first.record(stage::NETWORK_UP, "");
        drop(first);
        let second = recorder(&dir, || 5_000);
        second.record(stage::NOKD_START, "");
        second.record(stage::TIME_SYNC, "");
        let timeline = second.timeline();
        assert_eq!(
            timeline.get(stage::NOKD_START).unwrap().since_boot_ns,
            1_000
        );
        assert_eq!(
            timeline.get(stage::NETWORK_UP).unwrap().since_boot_ns,
            1_000
        );
        assert_eq!(timeline.get(stage::TIME_SYNC).unwrap().since_boot_ns, 5_000);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn without_a_directory_stages_stay_in_memory() {
        let dir = temp_dir("memory");
        let recorder = Recorder::new(None, dir.join("fpdt"), String::new(), || 7);
        recorder.record(stage::NOKD_START, "");
        assert_eq!(names(&recorder.timeline()), ["kernel", "nokd.start"]);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn firmware_times_come_from_fpdt() {
        let dir = temp_dir("fpdt");
        let fpdt = dir.join("fpdt");
        std::fs::create_dir_all(&fpdt).unwrap();
        std::fs::write(fpdt.join("firmware_start_ns"), "500000000\n").unwrap();
        std::fs::write(fpdt.join("exitbootservice_end_ns"), "2250000000\n").unwrap();
        let timeline = recorder(&dir, || 1).timeline();
        assert_eq!(names(&timeline), ["firmware", "kernel"]);
        assert_eq!(
            timeline.get(stage::FIRMWARE).unwrap().detail,
            "2.250 s from reset to the kernel, started at 0.500 s (ACPI FPDT)"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn missing_firmware_times_leave_the_stage_out() {
        assert_eq!(firmware_detail(None, None), None);
        assert_eq!(firmware_detail(Some(5), Some(0)), None);
        assert_eq!(
            firmware_detail(Some(0), Some(1_000_000_000)).unwrap(),
            "1.000 s from reset to the kernel (ACPI FPDT)"
        );
    }

    #[test]
    fn messages_name_the_stage_and_its_time() {
        let stage = Stage {
            name: "state.done".into(),
            since_boot_ns: 880_000_000,
            detail: "disk".into(),
        };
        assert_eq!(message(&stage), "boot stage state.done at 0.880 s (disk)");
    }

    #[test]
    fn the_boot_time_is_before_now() {
        let recorder = Recorder::new(None, PathBuf::from("/nonexistent"), String::new(), || {
            2_000_000_000
        });
        let boot = recorder.boot_unix_ns();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos() as i64;
        let before = now - boot;
        assert!(
            (2_000_000_000..60_000_000_000).contains(&before),
            "{before}"
        );
    }
}
