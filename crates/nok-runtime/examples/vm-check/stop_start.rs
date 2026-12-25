//! Observe TERM on either side of exec, before and after the payload can receive it.

use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use nix::sys::signal::{SigSet, Signal as NixSignal};
use nix::sys::signalfd::{SfdFlags, SignalFd};
use nok_runtime::{Container, Exit, Runtime, Stdio};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::process::{Pid, Signal, getpid};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const LIMIT: Duration = Duration::from_secs(5);
const RECEIVED_TERM: i32 = 42;
const ENTERED: u8 = b'E';
const ARM: u8 = b'A';
const ARMED: u8 = b'R';

pub fn check(runtime: &Runtime) -> Result<()> {
    check_case(runtime, "stop-before-exec", true)?;
    check_case(runtime, "stop-before-arm", false)
}

fn check_case(runtime: &Runtime, id: &str, before_exec: bool) -> Result<()> {
    let (mut control, child) = UnixStream::pair()?;
    control.set_read_timeout(Some(LIMIT))?;
    let stdio = Stdio {
        stdin: Some(OwnedFd::from(child.try_clone()?)),
        stdout: Some(OwnedFd::from(child)),
        stderr: Some(io::stderr().as_fd().try_clone_to_owned()?),
    };
    let mut container = runtime.create(id, &super::linux::config(id, "stop-start"), stdio)?;
    let checked = exercise(runtime, &mut container, &mut control, before_exec);
    let removed = (|| -> Result<()> {
        if checked.is_err() {
            // Release the owned leaf even when its init is still frozen.
            if before_exec {
                fs::write(container.cgroup().join("cgroup.freeze"), b"0")?;
            }
            match runtime.kill(&container, Signal::KILL) {
                Ok(()) | Err(nok_runtime::Error::Ended(_)) => {}
                Err(error) => return Err(error.into()),
            }
            collect(runtime, &mut container)?;
        }
        super::linux::finish(runtime, container).map_err(Into::into)
    })();
    if let (Err(check), Err(cleanup)) = (&checked, &removed) {
        return Err(format!("{check}; fixture cleanup: {cleanup}").into());
    }
    checked.and(removed)
}

fn exercise(
    runtime: &Runtime,
    container: &mut Container,
    control: &mut UnixStream,
    before_exec: bool,
) -> Result<()> {
    let proc = format!("/proc/{}", container.pid().as_raw_nonzero());
    let freeze = container.cgroup().join("cgroup.freeze");
    if before_exec {
        fs::write(&freeze, b"1")?;
        wait_frozen(container.cgroup())?;
    }
    let start = Instant::now();
    runtime.start(container)?;
    let replied = start.elapsed();
    let stage = if before_exec {
        "before-exec"
    } else {
        expect_byte(control, ENTERED)?;
        "before-arm"
    };
    let cmdline = fs::read(Path::new(&proc).join("cmdline"))?;
    let second_arg = cmdline.split(|byte| *byte == 0).nth(1);
    let expected: &[u8] = if before_exec {
        b"runtime-init"
    } else {
        b"payload"
    };
    if second_arg != Some(expected) {
        return Err(format!("{stage}: expected {:?} argv[1], got {cmdline:?}", expected).into());
    }
    println!(
        "stop-start: {stage} argv1={}",
        String::from_utf8_lossy(expected)
    );
    send_term(runtime, container, stage, start, replied)?;

    if before_exec {
        fs::write(&freeze, b"0")?;
        expect_byte(control, ENTERED)?;
    }
    println!("stop-start: {stage} payload entered");
    control.write_all(&[ARM])?;
    // The payload checks for a pending TERM before sending this marker.
    expect_byte(control, ARMED)?;
    println!("stop-start: {stage} receiver armed; early TERM absent");
    send_term(runtime, container, "armed", start, replied)?;
    let exit = collect(runtime, container)?;
    println!("stop-start: {stage} exit={exit:?}");
    if exit != Exit::Code(RECEIVED_TERM) {
        return Err(
            format!("{stage}: expected payload to read the armed TERM, got {exit:?}").into(),
        );
    }
    Ok(())
}

fn send_term(
    runtime: &Runtime,
    container: &Container,
    stage: &str,
    start: Instant,
    replied: Duration,
) -> Result<()> {
    let pid = container.pid().as_raw_nonzero();
    let status = fs::read_to_string(format!("/proc/{pid}/status"))?;
    let masks = status
        .lines()
        .filter(|line| {
            ["SigBlk:", "SigCgt:", "ShdPnd:"]
                .into_iter()
                .any(|key| line.starts_with(key))
        })
        .collect::<Vec<_>>()
        .join(" ");
    let sent = start.elapsed();
    let result = runtime.kill(container, Signal::TERM);
    println!(
        "stop-start: {} {stage} host_pid={pid} start_return_us={} term_call_us={} pidfd_send_term={result:?} {masks}",
        container.id(),
        replied.as_micros(),
        sent.as_micros(),
    );
    result?;
    Ok(())
}

fn wait_frozen(cgroup: &Path) -> Result<()> {
    let start = Instant::now();
    while !fs::read_to_string(cgroup.join("cgroup.events"))?
        .lines()
        .any(|line| line == "frozen 1")
    {
        if start.elapsed() >= LIMIT {
            return Err("fixture cgroup did not freeze".into());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

fn wait_readable(fd: impl AsFd, what: &str) -> Result<()> {
    let mut fds = [PollFd::new(&fd, PollFlags::IN)];
    if poll(&mut fds, Some(&Timespec::try_from(LIMIT)?))? == 0 {
        return Err(format!("timed out waiting for {what}").into());
    }
    Ok(())
}

fn collect(runtime: &Runtime, container: &mut Container) -> Result<Exit> {
    if let Some(pidfd) = container.pidfd() {
        wait_readable(pidfd, "fixture exit")?;
    }
    Ok(runtime.wait(container)?)
}

fn expect_byte(input: &mut impl Read, expected: u8) -> Result<()> {
    let mut actual = [0];
    input.read_exact(&mut actual).map_err(|error| {
        format!(
            "waiting for fixture marker {}: {error}",
            char::from(expected)
        )
    })?;
    if actual != [expected] {
        return Err(format!("expected fixture byte {expected}, got {actual:?}").into());
    }
    Ok(())
}

pub fn payload() -> Result<i32> {
    if getpid() != Pid::INIT {
        return Err("expected fixture PID 1".into());
    }
    let mut output = io::stdout().lock();
    output.write_all(&[ENTERED])?;
    output.flush()?;
    expect_byte(&mut io::stdin().lock(), ARM)?;

    let mut mask = SigSet::empty();
    mask.add(NixSignal::SIGTERM);
    mask.thread_block()?;
    let signals = SignalFd::with_flags(&mask, SfdFlags::SFD_CLOEXEC | SfdFlags::SFD_NONBLOCK)?;
    if signals.read_signal()?.is_some() {
        return Err("early TERM was already pending at receiver initialization".into());
    }
    output.write_all(&[ARMED])?;
    output.flush()?;
    wait_readable(&signals, "armed TERM")?;
    let received = signals.read_signal()?.ok_or("armed TERM was not pending")?;
    if received.ssi_signo != NixSignal::SIGTERM as u32 {
        return Err(format!("received unexpected signal {}", received.ssi_signo).into());
    }
    Ok(RECEIVED_TERM)
}
