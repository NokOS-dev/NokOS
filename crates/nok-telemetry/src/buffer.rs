//! In-memory ring buffer for log lines (docs/plan.md §5.11).

use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard};

use tracing_subscriber::fmt::MakeWriter;

/// Total size of the kept lines. The oldest lines are dropped first.
const MAX_BYTES: usize = 1024 * 1024;
/// Longer lines are cut.
const MAX_LINE: usize = 4096;

/// Keeps the most recent log lines. Clones share the same buffer.
#[derive(Debug, Clone, Default)]
pub struct LogBuffer {
    inner: Arc<Mutex<Inner>>,
}

#[derive(Debug, Default)]
struct Inner {
    lines: VecDeque<String>,
    bytes: usize,
    /// Number of the line after the newest one; counts dropped lines too.
    next: u64,
}

impl LogBuffer {
    pub fn push(&self, line: &str) {
        let line = &line[..line.floor_char_boundary(MAX_LINE)];
        let mut inner = self.lock();
        inner.bytes += line.len();
        inner.lines.push_back(line.to_owned());
        inner.next += 1;
        while inner.bytes > MAX_BYTES {
            let Some(old) = inner.lines.pop_front() else {
                break;
            };
            inner.bytes -= old.len();
        }
    }

    /// The last `count` lines, and the position to pass to [`Self::since`].
    pub fn tail(&self, count: usize) -> (Vec<String>, u64) {
        let inner = self.lock();
        let skip = inner.lines.len().saturating_sub(count);
        let lines = inner.lines.iter().skip(skip).cloned().collect();
        (lines, inner.next)
    }

    /// Lines written since `position`, and the new position. Lines that were
    /// already dropped are missing.
    pub fn since(&self, position: u64) -> (Vec<String>, u64) {
        let inner = self.lock();
        let new = usize::try_from(inner.next.saturating_sub(position)).unwrap_or(usize::MAX);
        let skip = inner.lines.len().saturating_sub(new);
        let lines = inner.lines.iter().skip(skip).cloned().collect();
        (lines, inner.next)
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // The buffer stays usable if another thread panicked.
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Collects one log event and stores it when dropped.
#[derive(Debug)]
pub struct EventWriter {
    buffer: LogBuffer,
    data: Vec<u8>,
}

impl io::Write for EventWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.data.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for EventWriter {
    fn drop(&mut self) {
        let text = String::from_utf8_lossy(&self.data);
        // One event is one line, so a message cannot fake another event.
        let line = text.trim_end().replace(['\n', '\r'], " ");
        if !line.is_empty() {
            self.buffer.push(&line);
        }
    }
}

impl<'a> MakeWriter<'a> for LogBuffer {
    type Writer = EventWriter;

    fn make_writer(&'a self) -> Self::Writer {
        EventWriter {
            buffer: self.clone(),
            data: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn tail_returns_the_newest_lines_in_order() {
        let buffer = LogBuffer::default();
        for line in ["a", "b", "c"] {
            buffer.push(line);
        }
        assert_eq!(buffer.tail(2).0, ["b", "c"]);
        assert_eq!(buffer.tail(10).0, ["a", "b", "c"]);
        assert!(buffer.tail(0).0.is_empty());
    }

    #[test]
    fn since_returns_only_new_lines() {
        let buffer = LogBuffer::default();
        buffer.push("old");
        let (_, position) = buffer.tail(0);
        assert!(buffer.since(position).0.is_empty());
        buffer.push("new");
        let (lines, position) = buffer.since(position);
        assert_eq!(lines, ["new"]);
        assert!(buffer.since(position).0.is_empty());
    }

    #[test]
    fn size_is_limited_and_positions_survive_dropped_lines() {
        let buffer = LogBuffer::default();
        let long = "x".repeat(MAX_LINE * 2);
        let count = MAX_BYTES / MAX_LINE + 10;
        for _ in 0..count {
            buffer.push(&long);
        }
        let (lines, _) = buffer.since(0);
        assert_eq!(lines.len(), MAX_BYTES / MAX_LINE);
        assert!(lines.iter().all(|l| l.len() == MAX_LINE));
        assert_eq!(buffer.tail(0).1, count as u64);
    }

    #[test]
    fn long_lines_are_cut_on_a_char_boundary() {
        let buffer = LogBuffer::default();
        buffer.push(&"가".repeat(MAX_LINE));
        let (lines, _) = buffer.tail(1);
        assert!(lines[0].len() <= MAX_LINE && lines[0].ends_with('가'));
    }

    #[test]
    fn one_event_is_one_line() {
        let buffer = LogBuffer::default();
        let mut writer = buffer.make_writer();
        writer.write_all(b"first ").unwrap();
        writer.write_all(b"half\nfake\n").unwrap();
        drop(writer);
        assert_eq!(buffer.tail(10).0, ["first half fake"]);
    }
}
