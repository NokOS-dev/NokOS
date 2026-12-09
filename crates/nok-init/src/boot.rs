//! Stages of nok-init in the boot timeline (WBS 1.12). nokd reads them from
//! [`nok_common::boot::DIR`] and serves them over the management API.

#[cfg(target_os = "linux")]
use nok_common::boot;
use nok_common::boot::{Timeline, stage};

#[cfg(target_os = "linux")]
use crate::log::Logger;
use crate::state::Verdict;

/// The stages so far, saved after every new one.
#[derive(Debug)]
pub struct BootLog {
    timeline: Timeline,
    /// A failed save is logged once, not for every stage.
    warned: bool,
}

impl BootLog {
    /// `start` is when nok-init started; it is saved with the next stage,
    /// once `/run` is mounted.
    pub fn new(start: u64) -> Self {
        let mut timeline = Timeline::default();
        timeline.record(stage::INIT_START, start, "");
        Self {
            timeline,
            warned: false,
        }
    }

    /// Records `name` now. Problems are logged; booting goes on.
    #[cfg(target_os = "linux")]
    pub fn record(&mut self, name: &str, detail: &str, log: &mut Logger) {
        self.timeline.record(name, now(), detail);
        let dir = std::path::Path::new(boot::DIR);
        let saved = std::fs::create_dir_all(dir)
            .map_err(|e| e.to_string())
            .and_then(|()| {
                self.timeline
                    .save(&dir.join(boot::INIT_FILE))
                    .map_err(|e| e.to_string())
            });
        if let Err(e) = saved
            && !self.warned
        {
            log.warning(&format!("cannot save the boot timeline: {e}"));
            self.warned = true;
        }
    }

    #[cfg(test)]
    fn timeline(&self) -> &Timeline {
        &self.timeline
    }
}

/// Nanoseconds since the kernel started, not counting a jump of the wall clock.
#[cfg(target_os = "linux")]
pub fn now() -> u64 {
    let time = rustix::time::clock_gettime(rustix::time::ClockId::Boottime);
    boot::nanos(time.tv_sec, time.tv_nsec)
}

/// Detail of [`stage::STATE_DONE`]: where `/var` is.
pub fn state_detail(verdict: &Verdict) -> String {
    match verdict {
        Verdict::Disk => "disk".to_owned(),
        Verdict::Reboot => "reboot".to_owned(),
        Verdict::Memory(reason) => format!("memory: {reason}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_start_comes_first() {
        let log = BootLog::new(42);
        assert_eq!(log.timeline().render(), "init.start 42\n");
    }

    #[test]
    fn state_details() {
        assert_eq!(state_detail(&Verdict::Disk), "disk");
        assert_eq!(state_detail(&Verdict::Reboot), "reboot");
        assert_eq!(
            state_detail(&Verdict::Memory("no STATE partition".into())),
            "memory: no STATE partition"
        );
    }
}
