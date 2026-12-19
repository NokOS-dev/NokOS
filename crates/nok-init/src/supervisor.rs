//! Service supervision state machine (docs/plan.md §5.2).
//!
//! Pure logic: time and process creation are passed in, so it is tested
//! without starting processes.

use std::io;
use std::time::{Duration, Instant};

use crate::log::Logger;

/// A program started and supervised by nok-init.
#[derive(Debug)]
pub struct Spec {
    pub name: &'static str,
    pub path: &'static str,
    /// Gets its own end of the vault socket at each start (ADR-016).
    pub vault: bool,
    /// A file of arguments, one per line, read at each start (ADR-021).
    /// The service waits until the file exists.
    pub args: Option<&'static str>,
}

/// How a process ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Code(i32),
    Signal(i32),
}

const FIRST_DELAY: Duration = Duration::from_millis(200);
const MAX_DELAY: Duration = Duration::from_secs(30);
/// A service that ran this long is healthy: the next failure starts over
/// with the shortest delay.
const STABLE: Duration = Duration::from_secs(60);
/// How often a service that is not ready to start is looked at again.
const NOT_READY_POLL: Duration = Duration::from_secs(2);

#[derive(Debug)]
enum State {
    /// Starts at the given time.
    Waiting(Instant),
    Running {
        pid: u32,
        since: Instant,
    },
    /// Exited with code 0; not started again.
    Stopped,
}

#[derive(Debug)]
struct Service {
    spec: &'static Spec,
    state: State,
    /// Failures in a row, used for the delay.
    failures: u32,
    /// Whether the wait for it to be ready was logged; once is enough.
    said_waiting: bool,
}

impl Service {
    fn retry(&mut self, now: Instant, reason: &str, log: &mut Logger) {
        let delay = delay(self.failures);
        self.failures = self.failures.saturating_add(1);
        self.state = State::Waiting(now + delay);
        log.warning(&format!(
            "{} {reason}, restarting in {} ms",
            self.spec.name,
            delay.as_millis()
        ));
    }
}

/// Doubles with each failure in a row, up to [`MAX_DELAY`].
fn delay(failures: u32) -> Duration {
    2u32.checked_pow(failures)
        .and_then(|factor| FIRST_DELAY.checked_mul(factor))
        .map_or(MAX_DELAY, |d| d.min(MAX_DELAY))
}

#[derive(Debug)]
pub struct Supervisor {
    services: Vec<Service>,
}

impl Supervisor {
    /// All services are due immediately, in the given order.
    pub fn new(specs: &'static [Spec], now: Instant) -> Self {
        let services = specs
            .iter()
            .map(|spec| Service {
                spec,
                state: State::Waiting(now),
                failures: 0,
                said_waiting: false,
            })
            .collect();
        Self { services }
    }

    /// Starts every service whose time has come. `spawn` returns the PID, or
    /// `None` when the service is not ready yet: it is looked at again
    /// later, and that is not a failure.
    pub fn start_due(
        &mut self,
        now: Instant,
        log: &mut Logger,
        mut spawn: impl FnMut(&Spec) -> io::Result<Option<u32>>,
    ) {
        for service in &mut self.services {
            let State::Waiting(at) = service.state else {
                continue;
            };
            if at > now {
                continue;
            }
            match spawn(service.spec) {
                Ok(Some(pid)) => {
                    service.state = State::Running { pid, since: now };
                    service.said_waiting = false;
                    log.info(&format!("{} started as pid {pid}", service.spec.name));
                }
                Ok(None) => {
                    service.state = State::Waiting(now + NOT_READY_POLL);
                    if !service.said_waiting {
                        service.said_waiting = true;
                        let what = service.spec.args.unwrap_or("its turn");
                        log.info(&format!("{} waits for {what}", service.spec.name));
                    }
                }
                Err(e) => service.retry(now, &format!("could not start: {e}"), log),
            }
        }
    }

    /// Records that a process ended. Other PIDs are orphans and are ignored.
    pub fn on_exit(&mut self, pid: u32, exit: Exit, now: Instant, log: &mut Logger) {
        for service in &mut self.services {
            let State::Running {
                pid: running,
                since,
            } = service.state
            else {
                continue;
            };
            if running != pid {
                continue;
            }
            if now.saturating_duration_since(since) >= STABLE {
                service.failures = 0;
            }
            match exit {
                Exit::Code(0) => {
                    service.state = State::Stopped;
                    log.info(&format!("{} exited with code 0", service.spec.name));
                }
                Exit::Code(code) => service.retry(now, &format!("exited with code {code}"), log),
                Exit::Signal(signal) => {
                    service.retry(now, &format!("was killed by signal {signal}"), log);
                }
            }
        }
    }

    /// Name and PID of each running service, in start order.
    pub fn running(&self) -> Vec<(&'static str, u32)> {
        self.services
            .iter()
            .filter_map(|s| match s.state {
                State::Running { pid, .. } => Some((s.spec.name, pid)),
                _ => None,
            })
            .collect()
    }

    /// Time until the next service is due, or `None` if nothing is waiting.
    pub fn next_start(&self, now: Instant) -> Option<Duration> {
        self.services
            .iter()
            .filter_map(|s| match s.state {
                State::Waiting(at) => Some(at.saturating_duration_since(now)),
                _ => None,
            })
            .min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: &[Spec] = &[Spec {
        name: "a",
        path: "/a",
        vault: false,
        args: None,
    }];
    const TWO: &[Spec] = &[
        Spec {
            name: "a",
            path: "/a",
            vault: false,
            args: None,
        },
        Spec {
            name: "b",
            path: "/b",
            vault: false,
            args: Some("/b.args"),
        },
    ];

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// Starts what is due and returns the names started; PIDs count from 10.
    fn start(s: &mut Supervisor, now: Instant) -> Vec<&'static str> {
        let mut names = Vec::new();
        s.start_due(now, &mut Logger::default(), |spec| {
            names.push(spec.name);
            Ok(Some(9 + names.len() as u32))
        });
        names
    }

    fn exit(s: &mut Supervisor, pid: u32, exit: Exit, now: Instant) {
        s.on_exit(pid, exit, now, &mut Logger::default());
    }

    #[test]
    fn delay_doubles_up_to_the_maximum() {
        let delays: Vec<_> = (0..4).map(delay).collect();
        assert_eq!(delays, [ms(200), ms(400), ms(800), ms(1600)]);
        for failures in [8, 31, 32, u32::MAX] {
            assert_eq!(delay(failures), MAX_DELAY, "{failures}");
        }
    }

    #[test]
    fn services_start_in_order_and_only_once() {
        let now = Instant::now();
        let mut s = Supervisor::new(TWO, now);
        assert_eq!(start(&mut s, now), ["a", "b"]);
        assert!(start(&mut s, now).is_empty());
        assert_eq!(s.next_start(now), None);
    }

    #[test]
    fn failure_restarts_only_that_service_after_the_delay() {
        let now = Instant::now();
        for reason in [Exit::Code(3), Exit::Signal(9)] {
            let mut s = Supervisor::new(TWO, now);
            start(&mut s, now);
            exit(&mut s, 11, reason, now);
            assert_eq!(s.next_start(now), Some(ms(200)));
            assert!(start(&mut s, now + ms(199)).is_empty());
            assert_eq!(start(&mut s, now + ms(200)), ["b"]);
        }
    }

    #[test]
    fn running_lists_only_running_services_in_start_order() {
        let now = Instant::now();
        let mut s = Supervisor::new(TWO, now);
        assert!(s.running().is_empty());
        start(&mut s, now);
        assert_eq!(s.running(), [("a", 10), ("b", 11)]);
        exit(&mut s, 10, Exit::Code(1), now);
        assert_eq!(s.running(), [("b", 11)]);
    }

    #[test]
    fn exit_code_zero_is_not_restarted() {
        let now = Instant::now();
        let mut s = Supervisor::new(ONE, now);
        start(&mut s, now);
        exit(&mut s, 10, Exit::Code(0), now);
        assert_eq!(s.next_start(now), None);
        assert!(start(&mut s, now + MAX_DELAY).is_empty());
    }

    #[test]
    fn unknown_pids_are_ignored() {
        let now = Instant::now();
        let mut s = Supervisor::new(ONE, now);
        start(&mut s, now);
        exit(&mut s, 99, Exit::Code(1), now);
        assert_eq!(s.next_start(now), None);
        exit(&mut s, 10, Exit::Code(1), now);
        // A second report for the same PID must not count as another failure.
        exit(&mut s, 10, Exit::Code(1), now);
        assert_eq!(s.next_start(now), Some(ms(200)));
    }

    #[test]
    fn quick_failures_back_off_and_a_stable_run_resets() {
        let mut now = Instant::now();
        let mut s = Supervisor::new(ONE, now);
        for expected in [200, 400, 800] {
            start(&mut s, now);
            exit(&mut s, 10, Exit::Code(1), now);
            assert_eq!(s.next_start(now), Some(ms(expected)));
            now += ms(expected);
        }
        start(&mut s, now);
        now += STABLE;
        exit(&mut s, 10, Exit::Code(1), now);
        assert_eq!(s.next_start(now), Some(ms(200)));
    }

    #[test]
    fn failing_to_start_backs_off_and_does_not_block_others() {
        let now = Instant::now();
        let mut s = Supervisor::new(TWO, now);
        let mut started = Vec::new();
        s.start_due(now, &mut Logger::default(), |spec| {
            if spec.name == "a" {
                return Err(io::ErrorKind::NotFound.into());
            }
            started.push(spec.name);
            Ok(Some(10))
        });
        assert_eq!(started, ["b"]);
        assert_eq!(s.next_start(now), Some(ms(200)));
    }

    #[test]
    fn a_service_not_ready_is_looked_at_again_without_backing_off() {
        let now = Instant::now();
        let mut s = Supervisor::new(TWO, now);
        let mut ready = false;
        let mut log = Logger::default();
        let mut round = |s: &mut Supervisor, at: Instant, ready: bool| {
            let mut started = Vec::new();
            s.start_due(at, &mut log, |spec| {
                if spec.name == "b" && !ready {
                    return Ok(None);
                }
                started.push(spec.name);
                Ok(Some(if spec.name == "a" { 10 } else { 20 }))
            });
            started
        };
        assert_eq!(round(&mut s, now, ready), ["a"]);
        assert_eq!(s.next_start(now), Some(NOT_READY_POLL));
        for i in 1..5 {
            let at = now + NOT_READY_POLL * i;
            assert!(round(&mut s, at, ready).is_empty());
            // Never longer: waiting is not failing.
            assert_eq!(s.next_start(at), Some(NOT_READY_POLL));
        }
        ready = true;
        let at = now + NOT_READY_POLL * 5;
        assert_eq!(round(&mut s, at, ready), ["b"]);
        assert_eq!(s.running(), [("a", 10), ("b", 20)]);
        // A failure after that backs off from the shortest delay.
        exit(&mut s, 20, Exit::Code(1), at);
        assert_eq!(s.next_start(at), Some(ms(200)));
    }
}
