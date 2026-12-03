//! Asking nok-init (PID 1) to reboot or power off.

use std::io;

use rustix::process::{Pid, Signal, getppid, kill_process};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Reboot,
    PowerOff,
}

pub trait Power: Send + Sync + 'static {
    fn request(&self, action: Action) -> io::Result<()>;
}

/// nok-init starts nokd itself. Run by hand on another system, nokd must not
/// signal that system's PID 1 or change its network.
pub fn started_by_init() -> bool {
    getppid() == Some(Pid::INIT)
}

/// Sends the signals that nok-init understands.
#[derive(Debug)]
pub struct NokInit;

impl Power for NokInit {
    fn request(&self, action: Action) -> io::Result<()> {
        if !started_by_init() {
            return Err(io::Error::other("nokd was not started by nok-init"));
        }
        let signal = match action {
            Action::Reboot => Signal::TERM,
            Action::PowerOff => Signal::USR2,
        };
        Ok(kill_process(Pid::INIT, signal)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_when_not_started_by_init() {
        if getppid() != Some(Pid::INIT) {
            assert!(NokInit.request(Action::Reboot).is_err());
        }
    }
}
