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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::VERSION;

    fn state(status: Status) -> ContainerState {
        let stopped = status == Status::Stopped;
        ContainerState {
            version: VERSION,
            id: "c".to_owned(),
            pid: 10,
            start_time: 500,
            created: 1,
            started: (status != Status::Created).then_some(2),
            finished: None,
            cgroup: "/nok/c".to_owned(),
            status,
            exit: stopped.then_some(Exit::Code(3)),
            oom_killed: false,
            vault_keys: Vec::new(),
            log_path: None,
        }
    }

    #[test]
    fn observing_a_process() {
        let cases = [
            // opened, start time now, ended => probe
            (true, Some(500), false, Probe::Alive),
            (true, Some(500), true, Probe::Exited),
            // The pid was taken by a later process.
            (true, Some(501), false, Probe::Gone),
            (true, Some(501), true, Probe::Gone),
            // Reaped between pidfd_open and reading /proc.
            (true, None, true, Probe::Gone),
            (true, None, false, Probe::Gone),
            // ESRCH.
            (false, Some(500), false, Probe::Gone),
            (false, None, false, Probe::Gone),
        ];
        for (opened, now, ended, want) in cases {
            assert_eq!(
                Probe::observe(opened, now, 500, ended),
                want,
                "{opened} {now:?} {ended}"
            );
        }
    }

    /// The table of the issue (#78, part 3), every cell.
    #[test]
    fn the_whole_table() {
        use Decision::*;
        let code = Some(Exit::Code(7));
        let killed = Some(Exit::Signal(9));
        let cases = [
            // status, probe, record, gave up => decision
            (Status::Stopped, Probe::Gone, None, false, Keep),
            (Status::Stopped, Probe::Alive, None, false, Keep),
            (Status::Stopped, Probe::Gone, code, false, Keep),
            (Status::Running, Probe::Alive, None, false, Adopt),
            (Status::Created, Probe::Alive, None, false, Adopt),
            (Status::Running, Probe::Exited, None, false, AskAgain),
            (Status::Created, Probe::Exited, None, false, AskAgain),
            (
                Status::Running,
                Probe::Exited,
                None,
                true,
                Ended(Exit::Unknown),
            ),
            (
                Status::Running,
                Probe::Exited,
                code,
                false,
                Ended(Exit::Code(7)),
            ),
            (
                Status::Running,
                Probe::Gone,
                code,
                false,
                Ended(Exit::Code(7)),
            ),
            (
                Status::Running,
                Probe::Gone,
                killed,
                false,
                Ended(Exit::Signal(9)),
            ),
            (
                Status::Created,
                Probe::Gone,
                killed,
                false,
                Ended(Exit::Signal(9)),
            ),
            (
                Status::Running,
                Probe::Gone,
                None,
                false,
                Ended(Exit::Unknown),
            ),
            (
                Status::Created,
                Probe::Gone,
                None,
                true,
                Ended(Exit::Unknown),
            ),
        ];
        for (status, probe, record, gave_up, want) in cases {
            assert_eq!(
                decide(&state(status), probe, record, gave_up),
                want,
                "{status:?} {probe:?} {record:?} {gave_up}"
            );
        }
    }

    #[test]
    fn asking_again_always_ends() {
        for status in [Status::Created, Status::Running] {
            for probe in [Probe::Exited, Probe::Gone] {
                assert_ne!(
                    decide(&state(status), probe, None, true),
                    Decision::AskAgain
                );
            }
        }
    }
}
