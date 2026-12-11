//! Reading `/proc/<pid>/stat`.
//!
//! nok-init and nokd both tell processes apart by (pid, start time), so they
//! must read the start time the same way (ADR-016).

/// Field 22 of a `/proc/<pid>/stat` line: when the process started, in clock
/// ticks since boot. The command name (field 2) is in parentheses and may
/// itself hold spaces and `)`, so the fields are counted after the last `)`.
pub fn start_time(stat: &[u8]) -> Option<u64> {
    let close = stat.iter().rposition(|b| *b == b')')?;
    let after = stat.get(close + 1..)?;
    let text = std::str::from_utf8(after).ok()?;
    // Fields 3, 4, ... follow; field 22 is the 20th of them.
    text.split_ascii_whitespace().nth(19)?.parse().ok()
}

/// The start time of `pid`, or `None` if it cannot be read.
pub fn read_start_time(pid: u32) -> Option<u64> {
    std::fs::read(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| start_time(&stat))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A real line (Linux 6.x), with the start time 4321 in field 22.
    fn line(comm: &str) -> String {
        format!(
            "1234 ({comm}) S 1 1234 1234 0 -1 4194560 100 0 0 0 1 2 0 0 20 0 1 0 4321 \
             12345678 300 18446744073709551615 1 1 0 0 0 0 0 0 0 0 0 0 17 1 0 0 0 0 0"
        )
    }

    #[test]
    fn the_start_time_is_field_22() {
        assert_eq!(start_time(line("nokd").as_bytes()), Some(4321));
    }

    #[test]
    fn names_with_spaces_and_parentheses_do_not_shift_fields() {
        for comm in ["a b c", "x) (y", ")", "((", ") S 1 2 3 4 5 6"] {
            assert_eq!(start_time(line(comm).as_bytes()), Some(4321), "{comm}");
        }
    }

    #[test]
    fn broken_lines_give_nothing() {
        for bad in [
            "",
            "1234 nokd S 1",
            "1234 (nokd) S 1 2",
            "1234 (n) S x x x x x x x x x x x x x x x x x x x",
        ] {
            assert_eq!(start_time(bad.as_bytes()), None, "{bad}");
        }
        assert_eq!(start_time(&[b')', 0xff, 0xfe]), None);
    }
}
