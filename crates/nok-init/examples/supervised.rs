//! Stands in for a service in `cargo xtask test vm`.
//!
//! Run 1 leaves an orphan behind and exits with code 3, run 2 aborts, and run 3
//! keeps running and reports whether PID 1 reaped everything.

use std::process::{Command, exit};
use std::thread::sleep;
use std::time::Duration;
use std::{env, fs, process};

const COUNTER: &str = "/run/supervised-runs";

fn main() {
    if env::args().nth(1).as_deref() == Some("orphan") {
        sleep(Duration::from_millis(100));
        return;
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
            loop {
                sleep(Duration::from_secs(3600));
            }
        }
    }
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
