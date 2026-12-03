//! Logging to the console and `/dev/kmsg`.
//!
//! Never fails and never panics: write errors are ignored. `eprintln!` is not
//! used because it panics when stderr cannot be written.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};

/// syslog facility "daemon"; the kernel reserves facility 0 for itself.
const FACILITY_DAEMON: u8 = 3;

/// The kernel rejects larger records (about 1 KiB), so messages are cut.
const MAX_MESSAGE: usize = 900;

#[derive(Debug, Clone, Copy)]
pub enum Level {
    Error = 3,
    Warning = 4,
    Info = 6,
}

/// Writes each message to stderr (the console) and, once opened, `/dev/kmsg`.
///
/// Without `quiet` on the kernel command line the kernel also prints kmsg
/// records on the console, so messages can appear there twice.
#[derive(Debug, Default)]
pub struct Logger {
    kmsg: Option<File>,
}

impl Logger {
    /// Opens `/dev/kmsg`; needs `/dev` to be mounted.
    pub fn open_kmsg(&mut self) -> io::Result<()> {
        self.kmsg = Some(OpenOptions::new().write(true).open("/dev/kmsg")?);
        Ok(())
    }

    pub fn info(&mut self, message: &str) {
        self.write(Level::Info, message);
    }

    /// Unlike an error, the kernel does not repeat a warning on the console when
    /// booted with `quiet`, so the two copies cannot mix.
    pub fn warning(&mut self, message: &str) {
        self.write(Level::Warning, message);
    }

    pub fn error(&mut self, message: &str) {
        self.write(Level::Error, message);
    }

    fn write(&mut self, level: Level, message: &str) {
        let line = line(message);
        let _ = io::stderr().write_all(line.as_bytes());
        if let Some(kmsg) = &mut self.kmsg {
            // One write is one record.
            let _ = kmsg.write(kmsg_record(level, &line).as_bytes());
        }
    }
}

/// Single line, limited in size, ending in a newline.
fn line(message: &str) -> String {
    let mut text = message.replace(['\n', '\r'], " ");
    text.truncate(text.floor_char_boundary(MAX_MESSAGE));
    format!("nok-init: {text}\n")
}

fn kmsg_record(level: Level, line: &str) -> String {
    format!("<{}>{line}", (FACILITY_DAEMON << 3) | level as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_has_priority_prefix() {
        assert_eq!(kmsg_record(Level::Info, &line("hi")), "<30>nok-init: hi\n");
        assert_eq!(kmsg_record(Level::Error, &line("x")), "<27>nok-init: x\n");
    }

    #[test]
    fn newlines_cannot_split_a_record() {
        assert_eq!(line("a\nb\r"), "nok-init: a b \n");
    }

    #[test]
    fn long_messages_are_cut_on_a_char_boundary() {
        let out = line(&"가".repeat(1000));
        assert!(out.len() <= MAX_MESSAGE + "nok-init: \n".len());
        assert!(out.ends_with("가\n"));
    }
}
