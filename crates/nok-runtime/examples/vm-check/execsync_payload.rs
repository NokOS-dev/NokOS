//! Workload for the existing CRI VM. It never forks.

use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::time::{Duration, Instant};

pub fn run(label: &str) -> i32 {
    let result: Result<i32, Box<dyn std::error::Error>> = match label {
        "output" => large_output().map(|()| 0).map_err(Into::into),
        "normal" | "timeout" | "cancel" | "peer" | "helper" | "restart" => gated(label),
        "pre-register-helper" => fs::File::create_new("/tmp/execsync-reap-pre-register-helper.ran")
            .map(|_| 125)
            .map_err(Into::into),
        _ => Err("unknown ExecSync fixture label".into()),
    };
    match result {
        Ok(code) => code,
        Err(error) => {
            eprintln!("execsync-reap payload: {error}");
            125
        }
    }
}

fn gated(label: &str) -> Result<i32, Box<dyn std::error::Error>> {
    let pid = rustix::process::getpid();
    let start = nok_common::proc_stat::start_time(&fs::read("/proc/self/stat")?)
        .ok_or("missing workload start ticks")?;
    let marker = format!("/tmp/execsync-reap-{label}");
    let temporary = format!("{marker}.tmp");
    fs::write(&temporary, format!("{pid} {start}\n"))?;
    fs::rename(temporary, format!("{marker}.ready"))?;

    let release = format!("{marker}.release");
    let deadline = Instant::now() + Duration::from_secs(20);
    while !Path::new(&release).try_exists()? {
        if Instant::now() >= deadline {
            return Err("workload reached its watchdog without being released or stopped".into());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    println!("execsync stdout");
    eprintln!("execsync stderr");
    Ok(7)
}

fn large_output() -> io::Result<()> {
    const BLOCK: usize = 64 * 1024;
    let mut out = io::stdout().lock();
    let mut err = io::stderr().lock();
    let stdout = [b'o'; BLOCK];
    let stderr = [b'e'; BLOCK];
    for _ in 0..80 {
        out.write_all(&stdout)?;
        err.write_all(&stderr)?;
    }
    out.flush()?;
    err.flush()
}
