//! The cgroup v2 statistics files nokd reads: one value, `key value` lines
//! and pressure (PSI) lines. Every input goes through all three parsers.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nok_runtime::cgroup::parse::{MAX_INPUT, MAX_LINES, keyed, pressure, value};

fuzz_target!(|data: &[u8]| {
    let fits = data.len() <= MAX_INPUT;
    if value(data).is_ok() || pressure(data).is_ok() {
        assert!(fits);
    }
    if let Ok(pairs) = keyed(data) {
        assert!(fits);
        assert!(pairs.len() <= MAX_LINES);
    }
});
