//! Stands in for a service in `cargo xtask test vm`.
//!
//! Run 1 leaves an orphan behind and exits with code 3, run 2 aborts, and run 3
//! keeps running and reports whether PID 1 reaped everything. With `nok.test=` on the
//! kernel command line, run 3 then asks PID 1 to shut down:
//!
//! - `reboot`: with SIGTERM; it ends normally itself
//! - `poweroff`: with SIGUSR2; it ignores SIGTERM and leaves an orphan that does too
//!
//! With `nok.test=nokd` or `nok.test=nokd-nocert` it becomes the real nokd instead,
//! and a helper process asks PID 1 to reboot a few seconds later.

use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio, exit};
use std::thread::sleep;
use std::time::Duration;
use std::{env, fs, io, process};

const COUNTER: &str = "/run/supervised-runs";

fn main() {
    match env::args().nth(1).as_deref() {
        Some("orphan") => {
            sleep(Duration::from_millis(100));
            return;
        }
        // Becomes an orphan when the process in the middle exits.
        Some("stubborn-parent") => {
            let me = env::current_exe().expect("own path");
            #[expect(clippy::zombie_processes, reason = "PID 1 has to reap it")]
            let mut child = Command::new(me)
                .arg("stubborn")
                .stdout(Stdio::piped())
                .spawn()
                .expect("stubborn process");
            // Wait until it ignores SIGTERM.
            let mut ready = [0];
            let out = child.stdout.as_mut().expect("pipe");
            out.read_exact(&mut ready).expect("ready byte");
            return;
        }
        Some("stubborn") => {
            signals::ignore_term();
            print!("x");
            io::stdout().flush().expect("report ready");
            forever();
        }
        Some("reboot-later") => {
            sleep(Duration::from_secs(5));
            signals::ask_reboot();
            forever();
        }
        _ => {}
    }
    let cmdline = fs::read_to_string("/proc/cmdline").expect("read command line");
    let words: Vec<_> = cmdline.split_whitespace().collect();
    if words.contains(&"nok.test=nokd") {
        become_nokd(&[]);
    } else if words.contains(&"nok.test=nokd-nocert") {
        become_nokd(&["--cert", "/nonexistent"]);
    }
    let run = fs::read_to_string(COUNTER)
        .ok()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0)
        + 1;
    fs::write(COUNTER, run.to_string()).expect("write run counter");
    match run {
        1 => {
            let me = env::current_exe().expect("own path");
            let orphan = Command::new(me).arg("orphan").spawn().expect("orphan");
            println!("supervised: run 1, orphan pid {}", orphan.id());
            exit(3);
        }
        2 => process::abort(),
        _ => {
            sleep(Duration::from_secs(1));
            println!("supervised: run {run}, {} zombies", zombies());
            if words.contains(&"nok.test=reboot") {
                // Long enough for the test to see PID 1 running normally.
                sleep(Duration::from_secs(1));
                signals::ask_reboot();
            } else if words.contains(&"nok.test=poweroff") {
                signals::ignore_term();
                stubborn_orphan();
                signals::ask_power_off();
            }
            forever()
        }
    }
}

/// Keeps the PID, so nok-init supervises the real nokd.
#[expect(clippy::zombie_processes, reason = "the machine reboots first")]
fn become_nokd(args: &[&str]) -> ! {
    let me = env::current_exe().expect("own path");
    Command::new(me)
        .arg("reboot-later")
        .spawn()
        .expect("helper process");
    let error = Command::new("/usr/bin/nokd-real").args(args).exec();
    panic!("cannot run nokd: {error}");
}

fn forever() -> ! {
    loop {
        sleep(Duration::from_secs(3600));
    }
}

fn stubborn_orphan() {
    let me = env::current_exe().expect("own path");
    let status = Command::new(me)
        .arg("stubborn-parent")
        .status()
        .expect("stubborn parent");
    assert!(status.success());
    println!("supervised: ignoring SIGTERM, with an orphan");
}

#[cfg(target_os = "linux")]
mod signals {
    use nix::sys::signal::{SigSet, Signal, kill};
    use nix::unistd::Pid;

    /// A blocked signal is never delivered.
    pub fn ignore_term() {
        let mut mask = SigSet::empty();
        mask.add(Signal::SIGTERM);
        mask.thread_block().expect("block SIGTERM");
    }

    pub fn ask_reboot() {
        kill(Pid::from_raw(1), Signal::SIGTERM).expect("signal PID 1");
    }

    pub fn ask_power_off() {
        kill(Pid::from_raw(1), Signal::SIGUSR2).expect("signal PID 1");
    }
}

/// Runs only as a service on Linux; this lets it compile elsewhere.
#[cfg(not(target_os = "linux"))]
mod signals {
    pub fn ignore_term() {}
    pub fn ask_reboot() {}
    pub fn ask_power_off() {}
}

fn zombies() -> usize {
    fs::read_dir("/proc")
        .expect("read /proc")
        .flatten()
        .filter_map(|e| fs::read_to_string(e.path().join("stat")).ok())
        // "pid (name) state ..."; the name can contain spaces.
        .filter(|stat| {
            stat.rsplit_once(") ")
                .is_some_and(|(_, rest)| rest.starts_with('Z'))
        })
        .count()
}
