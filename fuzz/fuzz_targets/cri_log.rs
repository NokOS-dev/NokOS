//! Container log entries (WBS 2.12, #81). Every line of the input goes
//! through the parser of log files, which may be damaged; the whole input,
//! as container output, is cut into entries that must parse back to it.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nok_runtime::log::Stream;
use nok_runtime::log::entry::{self, MAX_LINE, MAX_TIME};

const TIME: &str = "2026-12-16T01:02:03.000000004Z";

fuzz_target!(|data: &[u8]| {
    for raw in data.split(|&b| b == b'\n') {
        if let Ok(e) = entry::parse(raw) {
            assert!(!e.time.is_empty() && e.time.len() <= MAX_TIME);
            assert!(raw.ends_with(e.content));
        }
    }

    // Written and read back, the entries give the output again.
    let mut again = Vec::new();
    for (partial, content) in entry::split(data) {
        assert!(content.len() <= MAX_LINE);
        let mut line = Vec::new();
        entry::write(&mut line, TIME, Stream::Stderr, partial, content);
        assert_eq!(line.len(), entry::len(TIME, Stream::Stderr, content));
        let raw = line.strip_suffix(b"\n").unwrap_or(&line);
        let parsed = entry::parse(raw).expect("a written entry parses");
        assert_eq!(parsed.partial, partial);
        assert_eq!(parsed.content, content);
        again.extend_from_slice(content);
        if !partial {
            again.push(b'\n');
        }
    }
    assert_eq!(again, data);
});
