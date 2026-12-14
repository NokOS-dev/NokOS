//! What a restarted nokd does with each container it finds (WBS 2.11).
//!
//! When nokd dies, its containers become children of nok-init, which records
//! how each one ends (ADR-016). A new nokd reads the state files, looks at
//! each recorded process and the records, and decides here. The decision is
//! a pure function so every case is tested without processes.

use crate::state::{ContainerState, Exit, Status};

/// What nokd sees of a recorded process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Probe {
    /// The same process (pid and start time), still running.
    Alive,
    /// The same process, ended but not reaped yet: nok-init records it soon.
    Exited,
    /// No such process, or another one that got the same pid.
    Gone,
}

impl Probe {
    /// Reads what nokd observed, in this order: whether `pidfd_open` worked,
    /// the start time read from `/proc/<pid>/stat` after that (`None` if it
    /// could not be read), and whether the pidfd polls readable (ended).
    ///
    /// Opening first matters: if the start time then matches, the pidfd is
    /// known to refer to the recorded process, not one that took its pid.
    pub fn observe(opened: bool, start_time: Option<u64>, recorded: u64, ended: bool) -> Self {
        match (opened, start_time) {
            (true, Some(now)) if now == recorded => {
                if ended {
                    Probe::Exited
                } else {
                    Probe::Alive
                }
            }
            _ => Probe::Gone,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Recorded as stopped: nothing changes.
    Keep,
    /// Still running (or created and waiting): watch it again through a new
    /// pidfd. Its status stays.
    Adopt,
    /// It ended while nokd was not running: record this exit.
    Ended(Exit),
    /// It ended a moment ago and nok-init has no record yet: ask again.
    AskAgain,
}

/// Decides for one container. `record` is nok-init's exit record for the
/// container's (pid, start time), if any; `gave_up` is set once nokd has
/// asked again long enough.
pub fn decide(
    state: &ContainerState,
    probe: Probe,
    record: Option<Exit>,
    gave_up: bool,
) -> Decision {
    if state.status == Status::Stopped {
        return Decision::Keep;
    }
    match (probe, record) {
        (Probe::Alive, _) => Decision::Adopt,
        (_, Some(exit)) => Decision::Ended(exit),
        (Probe::Exited, None) if !gave_up => Decision::AskAgain,
        (Probe::Exited | Probe::Gone, None) => Decision::Ended(Exit::Unknown),
    }
}
