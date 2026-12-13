//! Parsers for the cgroup v2 files nokd reads statistics from.
//!
//! The kernel writes these files, but a parser that never panics costs
//! nothing and keeps them fuzz targets (WBS 2.7): every function takes bytes,
//! returns a `Result`, and bounds the input. There are three formats:
//!
//! - one value: `memory.current`, `pids.max` (`max` or a number)
//! - `key value` lines: `memory.stat`, `memory.events`, `cpu.stat`
//! - pressure (PSI) lines: `memory.pressure`, `cpu.pressure`

/// Longest input accepted; `memory.stat` is about 1.5 KiB.
pub const MAX_INPUT: usize = 64 * 1024;
/// Most lines accepted in a `key value` file.
pub const MAX_LINES: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ParseError {
    #[error("longer than {MAX_INPUT} bytes")]
    TooLong,
    #[error("more than {MAX_LINES} lines")]
    TooManyLines,
    #[error("not UTF-8")]
    Utf8,
    #[error("line {line}: {reason}")]
    Line { line: usize, reason: &'static str },
}

fn text(input: &[u8]) -> Result<&str, ParseError> {
    if input.len() > MAX_INPUT {
        return Err(ParseError::TooLong);
    }
    std::str::from_utf8(input).map_err(|_| ParseError::Utf8)
}

/// Numbered lines (from 1) without the final newline; none if empty.
fn lines(input: &[u8]) -> Result<Vec<(usize, &str)>, ParseError> {
    let text = text(input)?;
    let text = text.strip_suffix('\n').unwrap_or(text);
    if text.is_empty() {
        return Ok(Vec::new());
    }
    let lines: Vec<_> = text
        .split('\n')
        .take(MAX_LINES + 1)
        .enumerate()
        .map(|(i, l)| (i + 1, l))
        .collect();
    if lines.len() > MAX_LINES {
        return Err(ParseError::TooManyLines);
    }
    Ok(lines)
}

/// A decimal number of ASCII digits only (no sign, no spaces).
fn number(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// One value file: `None` for `max`, else the number.
pub fn value(input: &[u8]) -> Result<Option<u64>, ParseError> {
    let text = text(input)?;
    let line = text.strip_suffix('\n').unwrap_or(text);
    if line == "max" {
        return Ok(None);
    }
    number(line).map(Some).ok_or(ParseError::Line {
        line: 1,
        reason: "not a number or max",
    })
}

/// `key value` lines, in file order. Keys are not checked against a list, so
/// a newer kernel's keys pass through and callers pick what they know.
pub fn keyed(input: &[u8]) -> Result<Vec<(&str, u64)>, ParseError> {
    let mut pairs = Vec::new();
    for (line, l) in lines(input)? {
        let fail = |reason| ParseError::Line { line, reason };
        let (key, value) = l.split_once(' ').ok_or(fail("no space"))?;
        if key.is_empty() || !key.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(fail("bad key"));
        }
        let value = number(value).ok_or(fail("value is not a number"))?;
        pairs.push((key, value));
    }
    Ok(pairs)
}

/// One pressure line. Averages are hundredths of a percent (`12.34` → 1234).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PressureLine {
    pub avg10: u32,
    pub avg60: u32,
    pub avg300: u32,
    /// Microseconds stalled since the cgroup was made.
    pub total_usec: u64,
}

/// A `*.pressure` file. `full` is missing on some files of older kernels.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Pressure {
    pub some: PressureLine,
    pub full: Option<PressureLine>,
}

/// `12.34` → 1234. At most 3 digits before the point, exactly 2 after.
fn hundredths(s: &str) -> Option<u32> {
    let (whole, fraction) = s.split_once('.')?;
    if whole.len() > 3 || fraction.len() != 2 {
        return None;
    }
    let whole = u32::try_from(number(whole)?).ok()?;
    let fraction = u32::try_from(number(fraction)?).ok()?;
    Some(whole * 100 + fraction)
}

/// `some avg10=0.00 avg60=0.00 avg300=0.00 total=0`, then the same for `full`.
pub fn pressure(input: &[u8]) -> Result<Pressure, ParseError> {
    let mut some = None;
    let mut full = None;
    for (line, l) in lines(input)? {
        let fail = |reason| ParseError::Line { line, reason };
        let mut words = l.split(' ');
        let slot = match words.next() {
            Some("some") => &mut some,
            Some("full") => &mut full,
            _ => return Err(fail("not some or full")),
        };
        if slot.is_some() {
            return Err(fail("repeated"));
        }
        let mut fields = [None, None, None];
        let mut total = None;
        for word in words {
            let (key, value) = word.split_once('=').ok_or(fail("no ="))?;
            let target = match key {
                "avg10" => &mut fields[0],
                "avg60" => &mut fields[1],
                "avg300" => &mut fields[2],
                "total" => {
                    if total
                        .replace(number(value).ok_or(fail("bad total"))?)
                        .is_some()
                    {
                        return Err(fail("repeated field"));
                    }
                    continue;
                }
                _ => return Err(fail("unknown field")),
            };
            if target
                .replace(hundredths(value).ok_or(fail("bad average"))?)
                .is_some()
            {
                return Err(fail("repeated field"));
            }
        }
        let ([Some(avg10), Some(avg60), Some(avg300)], Some(total_usec)) = (fields, total) else {
            return Err(fail("missing field"));
        };
        *slot = Some(PressureLine {
            avg10,
            avg60,
            avg300,
            total_usec,
        });
    }
    let some = some.ok_or(ParseError::Line {
        line: 1,
        reason: "no some line",
    })?;
    Ok(Pressure { some, full })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_values() {
        assert_eq!(value(b"max\n"), Ok(None));
        assert_eq!(value(b"8192\n"), Ok(Some(8192)));
        assert_eq!(value(b"0"), Ok(Some(0)));
        assert_eq!(value(b"18446744073709551615\n"), Ok(Some(u64::MAX)));
        for bad in [
            &b""[..],
            b"\n",
            b"+5\n",
            b"-1\n",
            b" 5\n",
            b"5 \n",
            b"5\n\n",
            b"18446744073709551616\n",
            b"MAX\n",
            b"\xff\n",
        ] {
            assert!(value(bad).is_err(), "{bad:?}");
        }
        assert_eq!(value(&vec![b'1'; MAX_INPUT + 1]), Err(ParseError::TooLong));
    }

    #[test]
    fn cpu_stat_from_a_kernel() {
        let input = b"usage_usec 1052\nuser_usec 312\nsystem_usec 740\n\
                      core_sched.force_idle_usec 0\nnr_periods 10\nnr_throttled 4\n\
                      throttled_usec 80123\nnr_bursts 0\nburst_usec 0\n";
        let pairs = keyed(input).unwrap();
        assert_eq!(pairs.len(), 9);
        assert_eq!(pairs[0], ("usage_usec", 1052));
        assert!(pairs.contains(&("throttled_usec", 80123)));
    }

    #[test]
    fn keyed_rejects_what_the_kernel_never_writes() {
        assert_eq!(keyed(b""), Ok(vec![]));
        assert_eq!(
            keyed(b"anon\n"),
            Err(ParseError::Line {
                line: 1,
                reason: "no space",
            })
        );
        for bad in [
            &b"anon\n"[..],
            b"anon 1 2\n",
            b"anon -1\n",
            b" 1\n",
            b"an\x01on 1\n",
            b"anon 1\n\nfile 2\n",
        ] {
            assert!(keyed(bad).is_err(), "{bad:?}");
        }
        let many = "k 1\n".repeat(MAX_LINES + 1);
        assert_eq!(keyed(many.as_bytes()), Err(ParseError::TooManyLines));
        let enough = "k 1\n".repeat(MAX_LINES);
        assert_eq!(keyed(enough.as_bytes()).map(|p| p.len()), Ok(MAX_LINES));
    }

    #[test]
    fn pressure_from_a_kernel() {
        let input = b"some avg10=1.50 avg60=0.25 avg300=100.00 total=123456\n\
                      full avg10=0.00 avg60=0.00 avg300=0.00 total=7\n";
        let p = pressure(input).unwrap();
        assert_eq!(
            p.some,
            PressureLine {
                avg10: 150,
                avg60: 25,
                avg300: 10000,
                total_usec: 123_456
            }
        );
        assert_eq!(p.full.map(|f| f.total_usec), Some(7));
        let only_some = pressure(b"some avg10=0.00 avg60=0.00 avg300=0.00 total=0\n").unwrap();
        assert_eq!(only_some.full, None);
    }

    #[test]
    fn pressure_rejects_broken_lines() {
        for bad in [
            &b""[..],
            b"full avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
            b"some avg10=0.00 avg60=0.00 total=0\n",
            b"some avg10=0.0 avg60=0.00 avg300=0.00 total=0\n",
            b"some avg10=1000.00 avg60=0.00 avg300=0.00 total=0\n",
            b"some avg10=0.00 avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
            b"some avg10=0.00 avg60=0.00 avg300=0.00 total=0 total=1\n",
            b"some avg10=0.00 avg60=0.00 avg300=0.00 total=-1\n",
            b"some avg10=0.00 avg60=0.00 avg300=0.00 total=0 x=1\n",
            b"some avg10=0.00 avg60=0.00 avg300=0.00 total=0\n\
              some avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
            b"half avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
        ] {
            assert!(pressure(bad).is_err(), "{}", String::from_utf8_lossy(bad));
        }
    }
}
