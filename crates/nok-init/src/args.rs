//! Arguments of a service from a file (ADR-021): nokd writes kubelet's, one
//! per line, and nok-init reads them at every start.

/// More than kubelet's file ever holds.
pub const MAX_SIZE: usize = 4096;
pub const MAX_ARGS: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArgsError {
    TooLarge,
    TooMany,
    /// Not UTF-8, or a NUL byte, which no argument can hold.
    Invalid,
}

impl std::fmt::Display for ArgsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLarge => write!(f, "larger than {MAX_SIZE} bytes"),
            Self::TooMany => write!(f, "more than {MAX_ARGS} arguments"),
            Self::Invalid => f.write_str("not text, or holds a NUL byte"),
        }
    }
}

/// One argument per line, as written; empty lines are skipped.
pub fn parse(data: &[u8]) -> Result<Vec<String>, ArgsError> {
    if data.len() > MAX_SIZE {
        return Err(ArgsError::TooLarge);
    }
    if data.contains(&0) {
        return Err(ArgsError::Invalid);
    }
    let text = std::str::from_utf8(data).map_err(|_| ArgsError::Invalid)?;
    let args: Vec<String> = text
        .lines()
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    if args.len() > MAX_ARGS {
        return Err(ArgsError::TooMany);
    }
    Ok(args)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_are_arguments() {
        let expected = ["--config=/a", "--node-labels=a=1,b=2", "--x y"].map(String::from);
        assert_eq!(
            parse(b"--config=/a\n\n--node-labels=a=1,b=2\r\n--x y"),
            Ok(expected.to_vec())
        );
        assert_eq!(parse(b""), Ok(Vec::new()));
    }

    #[test]
    fn limits_and_bad_bytes_are_refused() {
        assert_eq!(parse(&[b'a'; MAX_SIZE + 1]), Err(ArgsError::TooLarge));
        let many = "-a\n".repeat(MAX_ARGS + 1);
        assert_eq!(parse(many.as_bytes()), Err(ArgsError::TooMany));
        assert_eq!(parse(b"-a\0b\n"), Err(ArgsError::Invalid));
        assert_eq!(parse(b"\xff\n"), Err(ArgsError::Invalid));
    }
}
