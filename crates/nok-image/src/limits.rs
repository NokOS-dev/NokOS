//! Limits on what registries send (#66 decision 7), checked before parsing.

/// Largest manifest or index, in bytes (as containerd).
pub const MAX_MANIFEST: usize = 4 << 20;
/// Largest image config, in bytes.
pub const MAX_CONFIG: usize = 8 << 20;
/// Most layers in one image.
pub const MAX_LAYERS: usize = 128;
/// Most manifests in one index.
pub const MAX_INDEX: usize = 1000;
/// Deepest nesting of JSON arrays and objects.
pub const MAX_DEPTH: usize = 64;
/// Largest layer blob, in bytes.
pub const MAX_LAYER: u64 = 10 << 30;
/// Largest size any descriptor may claim: JSON numbers above 2^53 are not
/// exact in other implementations.
pub const MAX_SIZE: u64 = 1 << 53;
/// Most items in a list of strings in the config (Env, Cmd, ...).
pub const MAX_ITEMS: usize = 4096;
/// Longest single string in such a list.
pub const MAX_ITEM: usize = 64 << 10;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LimitError {
    #[error("{what} is {size} bytes, more than {max}")]
    Size {
        what: &'static str,
        size: usize,
        max: usize,
    },
    #[error("JSON nested deeper than {MAX_DEPTH}")]
    Depth,
    #[error("{what}: {count} entries, more than {max}")]
    Count {
        what: &'static str,
        count: usize,
        max: usize,
    },
}

/// Refuses `bytes` larger than `max`.
pub fn check_size(what: &'static str, bytes: &[u8], max: usize) -> Result<(), LimitError> {
    if bytes.len() > max {
        return Err(LimitError::Size {
            what,
            size: bytes.len(),
            max,
        });
    }
    Ok(())
}

/// Refuses JSON nested deeper than [`MAX_DEPTH`], without parsing it: a
/// cheap pass that skips strings. Malformed JSON is left to the parser.
pub fn check_depth(bytes: &[u8]) -> Result<(), LimitError> {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for b in bytes {
        if in_string {
            match (escaped, b) {
                (true, _) => escaped = false,
                (false, b'\\') => escaped = true,
                (false, b'"') => in_string = false,
                _ => {}
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'[' | b'{' => {
                depth += 1;
                if depth > MAX_DEPTH {
                    return Err(LimitError::Depth);
                }
            }
            b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    Ok(())
}

/// Refuses more than `max` entries.
pub fn check_count(what: &'static str, count: usize, max: usize) -> Result<(), LimitError> {
    if count > max {
        return Err(LimitError::Count { what, count, max });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn depth_counts_only_outside_strings() {
        let deep = "[".repeat(MAX_DEPTH) + &"]".repeat(MAX_DEPTH);
        assert_eq!(check_depth(deep.as_bytes()), Ok(()));
        let deeper = "[".repeat(MAX_DEPTH + 1);
        assert_eq!(check_depth(deeper.as_bytes()), Err(LimitError::Depth));
        let in_string = format!("{{\"a\": \"{}\\\"{}\"}}", "[".repeat(500), "{".repeat(500));
        assert_eq!(check_depth(in_string.as_bytes()), Ok(()));
        let siblings = "[[]]".repeat(10_000);
        assert_eq!(check_depth(siblings.as_bytes()), Ok(()));
    }

    #[test]
    fn sizes_and_counts() {
        assert!(check_size("x", &[0; 10], 10).is_ok());
        assert!(check_size("x", &[0; 11], 10).is_err());
        assert!(check_count("x", 3, 3).is_ok());
        assert!(check_count("x", 4, 3).is_err());
    }
}
