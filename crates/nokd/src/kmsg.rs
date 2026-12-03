//! Reading the kernel log from `/dev/kmsg`.

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use rustix::fs::OFlags;

/// Larger than any record the kernel returns.
const MAX_RECORD: usize = 8192;
/// Bounds one call to [`Reader::read_new`] while the log keeps growing.
const MAX_READS: usize = 100_000;
/// syslog facility that nok-init writes with.
const FACILITY_DAEMON: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Kernel,
    NokInit,
}

/// Each reader has its own position, starting at the oldest record.
#[derive(Debug)]
pub struct Reader {
    file: File,
    source: Source,
}

impl Reader {
    pub fn open(path: &Path, source: Source) -> io::Result<Self> {
        let flags = i32::try_from(OFlags::NONBLOCK.bits()).map_err(io::Error::other)?;
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(flags)
            .open(path)?;
        Ok(Self { file, source })
    }

    /// Lines not read yet. Only the last `limit` are kept.
    pub fn read_new(&mut self, limit: usize) -> io::Result<Vec<String>> {
        let mut lines = VecDeque::new();
        let mut record = vec![0; MAX_RECORD];
        for _ in 0..MAX_READS {
            match self.file.read(&mut record) {
                Ok(0) => break,
                Ok(n) => {
                    let Some((source, line)) = record.get(..n).and_then(parse) else {
                        continue;
                    };
                    if source == self.source {
                        lines.push_back(line);
                    }
                    if lines.len() > limit {
                        lines.pop_front();
                    }
                }
                Err(e) => match e.kind() {
                    io::ErrorKind::WouldBlock => break,
                    // BrokenPipe: records were overwritten before we read
                    // them. The next read continues with the oldest one left.
                    io::ErrorKind::BrokenPipe | io::ErrorKind::Interrupted => {}
                    _ => return Err(e),
                },
            }
        }
        Ok(lines.into())
    }
}

/// A record is `<priority>,<number>,<microseconds>,<flags>;<text>`, followed by
/// lines with extra data. The kernel escapes control characters in the text.
fn parse(record: &[u8]) -> Option<(Source, String)> {
    let record = String::from_utf8_lossy(record);
    let (header, rest) = record.split_once(';')?;
    let text = rest.lines().next().unwrap_or_default();
    let mut fields = header.split(',');
    let priority: u32 = fields.next()?.parse().ok()?;
    let micros: u64 = fields.nth(1)?.parse().ok()?;
    let source = if priority >> 3 == FACILITY_DAEMON && text.starts_with("nok-init: ") {
        Source::NokInit
    } else {
        Source::Kernel
    };
    let line = format!(
        "[{:>5}.{:06}] {text}",
        micros / 1_000_000,
        micros % 1_000_000
    );
    Some((source, line))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_are_parsed_and_sorted_by_source() {
        let record = b"6,339,5140900,-;NET: Registered protocol family 10\n SUBSYSTEM=net\n";
        let (source, line) = parse(record).unwrap();
        assert_eq!(source, Source::Kernel);
        assert_eq!(line, "[    5.140900] NET: Registered protocol family 10");

        let (source, line) = parse(b"30,400,61000001,-;nok-init: hello\n").unwrap();
        assert_eq!(source, Source::NokInit);
        assert_eq!(line, "[   61.000001] nok-init: hello");
        // The kernel itself (facility 0) is never nok-init.
        assert_eq!(parse(b"6,1,1,-;nok-init: x").unwrap().0, Source::Kernel);
    }

    #[test]
    fn broken_records_are_skipped() {
        for record in [
            &b""[..],
            b"no separator",
            b"x,1,2,-;t",
            b"6,1;t",
            b"6,1,x,-;t",
        ] {
            assert_eq!(parse(record), None, "{record:?}");
        }
        assert!(parse(b"6,1,2,-;\xff\xfe").is_some());
    }
}
