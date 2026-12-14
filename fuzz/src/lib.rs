//! Helpers shared by the fuzz targets (WBS 2.7, #77).

/// Splits off the first byte, which picks a variant of the target (which
/// parser, which media type, which compression). Empty input picks 0.
pub fn choice(data: &[u8]) -> (u8, &[u8]) {
    match data.split_first() {
        Some((&first, rest)) => (first, rest),
        None => (0, data),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_byte_picks() {
        assert_eq!(choice(b""), (0, &b""[..]));
        assert_eq!(choice(b"\x03ab"), (3, &b"ab"[..]));
    }
}
