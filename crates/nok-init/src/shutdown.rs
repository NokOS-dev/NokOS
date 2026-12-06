//! Shutdown sequence (docs/plan.md §5.2).
//!
//! Every wait has a limit, and a step that fails or hangs is logged and skipped.
//! Time and system calls come in through [`System`], so the sequence is tested
//! without stopping anything.

use std::ffi::OsString;
use std::fmt;
use std::io;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::log::Logger;
use crate::supervisor::Exit;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Reboot,
    PowerOff,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Pid(u32),
    /// Every process except PID 1.
    All,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    Term,
    Kill,
}

/// A system call that can hang, for example on a dead disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    Sync,
    Unmount(PathBuf),
    RootReadOnly,
    Finish(Action),
}

impl fmt::Display for Step {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Step::Sync => f.write_str("sync"),
            Step::Unmount(path) => write!(f, "unmount {}", path.display()),
            Step::RootReadOnly => f.write_str("remount / read-only"),
            Step::Finish(Action::Reboot) => f.write_str("reboot"),
            Step::Finish(Action::PowerOff) => f.write_str("power off"),
        }
    }
}

pub trait System {
    fn now(&self) -> Instant;
    /// Waits for a child to end, or until `timeout`. May return early.
    fn wait(&mut self, timeout: Duration);
    fn reap(&mut self) -> Option<(u32, Exit)>;
    /// Whether any child process is left.
    fn any_left(&self) -> bool;
    fn signal(&mut self, target: Target, signal: Signal) -> io::Result<()>;
    /// Mount points, in the order they were mounted.
    fn mounts(&self) -> io::Result<Vec<PathBuf>>;
    /// Runs a step in a child process that exits with 0 or an errno.
    fn start(&mut self, step: &Step) -> io::Result<u32>;
}

const SERVICE_TERM: Duration = Duration::from_secs(10);
const OTHERS_TERM: Duration = Duration::from_secs(5);
/// A killed process can stay for a while if it is inside a system call.
const KILL: Duration = Duration::from_secs(5);
const SYNC: Duration = Duration::from_secs(30);
const UNMOUNT_ONE: Duration = Duration::from_secs(5);
const UNMOUNT_ALL: Duration = Duration::from_secs(30);
const FINISH: Duration = Duration::from_secs(30);

/// A running service: name and PID.
pub type Service = (&'static str, u32);

/// Stops everything and unmounts. `services` is in start order.
pub fn prepare(system: &mut impl System, services: Vec<Service>, log: &mut Logger) {
    stop_services(system, services, log);
    stop_others(system, log);
    run_step(system, &Step::Sync, SYNC, log);
    unmount(system, log);
}

/// Asks the kernel to reboot or power off. Returns only if that did not work.
///
/// A machine that cannot power off is rebooted instead: left as it is, it would
/// run without services.
pub fn finish(system: &mut impl System, action: Action, log: &mut Logger) {
    for action in [action, Action::Reboot] {
        let step = Step::Finish(action);
        log.info(&format!("shutdown: {step} now"));
        run_step(system, &step, FINISH, log);
        log.error(&format!("shutdown: still running after {step}"));
    }
}

fn stop_services(system: &mut impl System, mut live: Vec<Service>, log: &mut Logger) {
    // Services that already ended must not be signalled: their PID can be reused.
    reap_services(system, &mut live, log);
    while let Some(&(name, pid)) = live.last() {
        log.info(&format!("shutdown: stopping {name} (pid {pid})"));
        for (signal, limit) in [(Signal::Term, SERVICE_TERM), (Signal::Kill, KILL)] {
            if signal == Signal::Kill {
                log.warning(&format!("shutdown: {name} did not stop, killing it"));
            }
            if let Err(e) = system.signal(Target::Pid(pid), signal) {
                log.error(&format!("shutdown: cannot signal {name}: {e}"));
            }
            let ended = wait_until(system, limit, |system| {
                reap_services(system, &mut live, log);
                !live.contains(&(name, pid))
            });
            if ended {
                break;
            }
        }
        if live.contains(&(name, pid)) {
            log.error(&format!("shutdown: {name} cannot be killed, continuing"));
            live.retain(|s| *s != (name, pid));
        }
    }
}

fn reap_services(system: &mut impl System, live: &mut Vec<Service>, log: &mut Logger) {
    while let Some((pid, exit)) = system.reap() {
        if let Some((name, _)) = live.iter().find(|s| s.1 == pid) {
            match exit {
                Exit::Code(code) => log.info(&format!("shutdown: {name} exited with code {code}")),
                Exit::Signal(signal) => {
                    log.info(&format!("shutdown: {name} ended by signal {signal}"));
                }
            }
        }
        live.retain(|s| s.1 != pid);
    }
}

fn stop_others(system: &mut impl System, log: &mut Logger) {
    for (signal, limit) in [(Signal::Term, OTHERS_TERM), (Signal::Kill, KILL)] {
        if none_left(system) {
            break;
        }
        match signal {
            Signal::Term => log.info("shutdown: stopping remaining processes"),
            Signal::Kill => log.warning("shutdown: killing remaining processes"),
        }
        if let Err(e) = system.signal(Target::All, signal) {
            log.error(&format!("shutdown: cannot signal processes: {e}"));
        }
        wait_until(system, limit, none_left);
    }
    if none_left(system) {
        log.info("shutdown: all processes ended");
    } else {
        log.error("shutdown: some processes cannot be killed, continuing");
    }
}

fn none_left<S: System>(system: &mut S) -> bool {
    while system.reap().is_some() {}
    !system.any_left()
}

fn unmount(system: &mut impl System, log: &mut Logger) {
    let mounts = system.mounts().unwrap_or_else(|e| {
        log.error(&format!("shutdown: cannot list mounts: {e}"));
        Vec::new()
    });
    let deadline = system.now() + UNMOUNT_ALL;
    let (mut ok, mut failed) = (0u32, 0u32);
    // Reverse order: a mount comes after the one it sits on.
    for path in mounts.into_iter().rev() {
        // nok-init keeps files open in /dev, and it holds no data.
        if path == Path::new("/") || path == Path::new("/dev") {
            continue;
        }
        let left = deadline.saturating_duration_since(system.now());
        // Out of time: the rest are counted as failed.
        if !left.is_zero() && run_step(system, &Step::Unmount(path), left.min(UNMOUNT_ONE), log) {
            ok = ok.saturating_add(1);
        } else {
            failed = failed.saturating_add(1);
        }
    }
    log.info(&format!("shutdown: unmounted {ok}, {failed} failed"));
    run_step(system, &Step::RootReadOnly, UNMOUNT_ONE, log);
}

/// Runs a step and waits for it at most `limit`. Returns whether it worked.
fn run_step(system: &mut impl System, step: &Step, limit: Duration, log: &mut Logger) -> bool {
    let pid = match system.start(step) {
        Ok(pid) => pid,
        Err(e) => {
            log.error(&format!("shutdown: cannot start {step}: {e}"));
            return false;
        }
    };
    let mut result = None;
    wait_until(system, limit, |system| {
        while let Some((ended, exit)) = system.reap() {
            if ended == pid {
                result = Some(exit);
            }
        }
        result.is_some()
    });
    match result {
        Some(Exit::Code(0)) => return true,
        Some(Exit::Code(errno)) => log.error(&format!(
            "shutdown: {step} failed: {}",
            io::Error::from_raw_os_error(errno)
        )),
        Some(Exit::Signal(signal)) => {
            log.error(&format!("shutdown: {step} was killed by signal {signal}"));
        }
        None => log.error(&format!(
            "shutdown: {step} timed out after {} s, continuing",
            limit.as_secs()
        )),
    }
    false
}

/// Returns whether `done` became true within `limit`.
fn wait_until<S: System>(
    system: &mut S,
    limit: Duration,
    mut done: impl FnMut(&mut S) -> bool,
) -> bool {
    let deadline = system.now() + limit;
    loop {
        if done(system) {
            return true;
        }
        let left = deadline.saturating_duration_since(system.now());
        if left.is_zero() {
            return false;
        }
        system.wait(left);
    }
}

/// Mount points from `/proc/self/mountinfo`.
pub fn parse_mountinfo(text: &[u8]) -> Vec<PathBuf> {
    text.split(|b| *b == b'\n')
        .filter_map(|line| line.split(|b| *b == b' ').nth(4))
        .map(|field| PathBuf::from(OsString::from_vec(unescape(field))))
        .collect()
}

/// Filesystem type of `/` and whether it is mounted `ro` or `rw`, from
/// `/proc/self/mountinfo`. The last line for `/` is the one in use.
pub fn root_mount(text: &[u8]) -> Option<(String, String)> {
    let text = String::from_utf8_lossy(text);
    text.lines().rev().find_map(|line| {
        // "id parent major:minor root mount-point options ... - type source ...".
        let (left, right) = line.split_once(" - ")?;
        let mut left = left.split(' ').skip(4);
        if left.next()? != "/" {
            return None;
        }
        let access = left.next()?.split(',').next()?.to_owned();
        Some((right.split(' ').next()?.to_owned(), access))
    })
}

/// The kernel writes space, tab, newline and backslash as `\` and three octal
/// digits.
fn unescape(mut field: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(field.len());
    while let Some((&first, rest)) = field.split_first() {
        field = rest;
        let code = match rest {
            [a @ b'0'..=b'3', b @ b'0'..=b'7', c @ b'0'..=b'7', tail @ ..] if first == b'\\' => {
                field = tail;
                ((a & 7) << 6) | ((b & 7) << 3) | (c & 7)
            }
            _ => first,
        };
        out.push(code);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_mount_is_the_last_line_for_slash() {
        let info = b"1 1 0:2 / / rw - rootfs rootfs rw\n\
            22 1 253:2 / / ro,relatime shared:1 - erofs /dev/vda2 ro,user_xattr\n\
            23 22 0:5 / /dev rw,nosuid - devtmpfs devtmpfs rw\n";
        assert_eq!(
            root_mount(info),
            Some(("erofs".to_owned(), "ro".to_owned()))
        );
        assert_eq!(root_mount(b"23 22 0:5 / /dev rw - devtmpfs d rw\n"), None);
        assert_eq!(root_mount(b"garbage\n\xff / /\n"), None);
    }

    /// What a fake process or step does.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Mode {
        Normal,
        /// Ends only by SIGKILL.
        IgnoresTerm,
        /// Never ends.
        Stuck,
        Fails,
        CannotStart,
    }

    /// Simulated machine: `wait` moves the clock by the whole timeout unless an
    /// ended child is waiting.
    struct Fake {
        now: Instant,
        begin: Instant,
        processes: Vec<(u32, Mode)>,
        ended: Vec<(u32, Exit)>,
        mounts: Vec<&'static str>,
        step_mode: fn(&Step) -> Mode,
        next_pid: u32,
        events: Vec<String>,
    }

    impl Fake {
        fn new(processes: &[(u32, Mode)]) -> Self {
            let now = Instant::now();
            Self {
                now,
                begin: now,
                processes: processes.to_vec(),
                ended: Vec::new(),
                mounts: vec!["/", "/proc", "/dev", "/dev/pts", "/run"],
                step_mode: |_| Mode::Normal,
                next_pid: 1000,
                events: Vec::new(),
            }
        }

        fn elapsed(&self) -> Duration {
            self.now - self.begin
        }

        fn prepare(&mut self, services: &[Service]) {
            prepare(self, services.to_vec(), &mut Logger::default());
        }
    }

    impl System for Fake {
        fn now(&self) -> Instant {
            self.now
        }
        fn wait(&mut self, timeout: Duration) {
            if self.ended.is_empty() {
                self.now += timeout;
            }
        }
        fn reap(&mut self) -> Option<(u32, Exit)> {
            self.ended.pop()
        }
        fn any_left(&self) -> bool {
            !self.processes.is_empty() || !self.ended.is_empty()
        }
        fn signal(&mut self, target: Target, signal: Signal) -> io::Result<()> {
            self.events.push(format!("{signal:?} {target:?}"));
            let ended = &mut self.ended;
            self.processes.retain(|&(pid, mode)| {
                let hit = target == Target::All || target == Target::Pid(pid);
                let dies =
                    mode == Mode::Normal || (mode == Mode::IgnoresTerm && signal == Signal::Kill);
                if hit && dies {
                    ended.push((pid, Exit::Signal(15)));
                }
                !(hit && dies)
            });
            Ok(())
        }
        fn mounts(&self) -> io::Result<Vec<PathBuf>> {
            Ok(self.mounts.iter().map(PathBuf::from).collect())
        }
        fn start(&mut self, step: &Step) -> io::Result<u32> {
            self.events.push(step.to_string());
            self.next_pid += 1;
            match (self.step_mode)(step) {
                Mode::CannotStart => return Err(io::ErrorKind::OutOfMemory.into()),
                Mode::Fails => self.ended.push((self.next_pid, Exit::Code(16))),
                Mode::Stuck => {}
                _ => self.ended.push((self.next_pid, Exit::Code(0))),
            }
            Ok(self.next_pid)
        }
    }

    const STEPS: [&str; 5] = [
        "sync",
        "unmount /run",
        "unmount /dev/pts",
        "unmount /proc",
        "remount / read-only",
    ];

    /// `first`, then the steps every shutdown ends with.
    fn then_steps(first: &[&'static str]) -> Vec<&'static str> {
        [first, &STEPS].concat()
    }

    #[test]
    fn services_stop_in_reverse_order_then_disks() {
        let mut fake = Fake::new(&[(10, Mode::Normal), (11, Mode::Normal)]);
        fake.prepare(&[("a", 10), ("b", 11)]);
        assert_eq!(fake.events, then_steps(&["Term Pid(11)", "Term Pid(10)"]));
        assert_eq!(fake.elapsed(), Duration::ZERO);
    }

    #[test]
    fn service_ignoring_term_is_killed_after_the_limit() {
        let mut fake = Fake::new(&[(10, Mode::IgnoresTerm)]);
        fake.prepare(&[("a", 10)]);
        assert_eq!(fake.events, then_steps(&["Term Pid(10)", "Kill Pid(10)"]));
        assert_eq!(fake.elapsed(), SERVICE_TERM);
    }

    #[test]
    fn unkillable_service_does_not_block_the_rest() {
        let mut fake = Fake::new(&[(10, Mode::Normal), (11, Mode::Stuck)]);
        fake.prepare(&[("a", 10), ("b", 11)]);
        assert_eq!(
            fake.events,
            then_steps(&[
                "Term Pid(11)",
                "Kill Pid(11)",
                "Term Pid(10)",
                "Term All",
                "Kill All"
            ])
        );
        assert_eq!(fake.elapsed(), SERVICE_TERM + KILL + OTHERS_TERM + KILL);
    }

    #[test]
    fn ended_services_are_not_signalled() {
        let mut fake = Fake::new(&[(11, Mode::Normal)]);
        fake.ended.push((10, Exit::Code(1)));
        fake.prepare(&[("a", 10), ("b", 11)]);
        assert_eq!(fake.events, then_steps(&["Term Pid(11)"]));
    }

    #[test]
    fn leftover_processes_are_terminated_then_killed() {
        let mut fake = Fake::new(&[(50, Mode::IgnoresTerm), (51, Mode::Normal)]);
        fake.prepare(&[]);
        assert_eq!(fake.events, then_steps(&["Term All", "Kill All"]));
        assert_eq!(fake.elapsed(), OTHERS_TERM);
    }

    #[test]
    fn failing_steps_do_not_stop_the_sequence() {
        for mode in [|_: &Step| Mode::Fails, |_: &Step| Mode::CannotStart] {
            let mut fake = Fake::new(&[]);
            fake.step_mode = mode;
            fake.prepare(&[]);
            assert_eq!(fake.events, STEPS);
        }
    }

    #[test]
    fn hanging_steps_are_bounded() {
        let mut fake = Fake::new(&[]);
        fake.step_mode = |_| Mode::Stuck;
        fake.mounts = vec!["/mnt"; 1000];
        fake.prepare(&[]);
        assert_eq!(fake.elapsed(), SYNC + UNMOUNT_ALL + UNMOUNT_ONE);
        assert!(fake.events.ends_with(&["remount / read-only".to_owned()]));
    }

    #[test]
    fn failed_power_off_falls_back_to_reboot() {
        for mode in [|_: &Step| Mode::Stuck, |_: &Step| Mode::Fails] {
            let mut fake = Fake::new(&[]);
            fake.step_mode = mode;
            finish(&mut fake, Action::PowerOff, &mut Logger::default());
            assert_eq!(fake.events, ["power off", "reboot"]);
            assert!(fake.elapsed() <= FINISH * 2);
        }
    }

    #[test]
    fn mountinfo_paths_are_unescaped_in_order() {
        let text = b"1 1 0:2 / / rw - rootfs rootfs rw\n\
            22 1 0:20 / /proc rw,nosuid shared:5 - proc proc rw\n\
            23 1 0:21 / /mnt/a\\040b\\134c rw - tmpfs tmpfs rw\nbad line\n";
        let expected = ["/", "/proc", "/mnt/a b\\c"].map(PathBuf::from);
        assert_eq!(parse_mountinfo(text), expected);
        assert_eq!(unescape(b"a\\9\\777\\04"), b"a\\9\\777\\04");
    }
}
