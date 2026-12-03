//! Starting service processes and reaping children.

use std::io;
use std::process::{Command, Stdio};

use rustix::process::{WaitOptions, wait};

use crate::supervisor::{Exit, Spec};

/// Starts a service and returns its PID.
///
/// The standard library gives the child an empty signal mask, so the signals
/// nok-init blocks are not blocked in services.
pub fn spawn(spec: &Spec) -> io::Result<u32> {
    let child = Command::new(spec.path)
        .env_clear()
        .env("PATH", "/usr/bin:/usr/sbin")
        .stdin(Stdio::null())
        .spawn()?;
    // Dropping `Child` does not wait for it; `reap` does.
    Ok(child.id())
}

/// Reaps one ended child, including orphans whose parent was PID 1's
/// descendant. Returns `None` when there is nothing left to reap.
pub fn reap() -> Option<(u32, Exit)> {
    loop {
        match wait(WaitOptions::NOHANG) {
            Ok(Some((pid, status))) => {
                let pid = pid.as_raw_nonzero().get().unsigned_abs();
                if let Some(code) = status.exit_status() {
                    return Some((pid, Exit::Code(code)));
                }
                if let Some(signal) = status.terminating_signal() {
                    return Some((pid, Exit::Signal(signal)));
                }
                // Not an exit; look for the next child.
            }
            Err(rustix::io::Errno::INTR) => {}
            // Nothing has ended, or there are no children.
            Ok(None) | Err(_) => return None,
        }
    }
}
