//! Where a tar entry lands in the layer directory (#73 decisions 2 and 3):
//! paths cleaned and kept inside the layer, whiteouts recognized, xattrs
//! filtered. Pure functions on bytes; fuzzing entry points (WBS 2.7).
//!
//! These checks are the first line only. The writer also opens every path
//! with `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS`, so a symbolic link made by
//! an earlier entry cannot lead a later one out of the layer.

/// Longest name of one path component (as Linux `NAME_MAX`).
pub const MAX_NAME: usize = 255;
const WHITEOUT: &[u8] = b".wh.";
const OPAQUE: &[u8] = b".wh..wh..opq";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PathError {
    #[error("path {0:?} goes up with '..'")]
    Parent(String),
    #[error("path {0:?} has a NUL byte")]
    Nul(String),
    #[error("path {0:?} has a name longer than {MAX_NAME} bytes")]
    Long(String),
    #[error("path {0:?} is an unknown whiteout")]
    Whiteout(String),
}

/// What an entry does to the layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Create the entry at this path.
    Entry(Vec<u8>),
    /// Hide this path of lower layers (`dir/.wh.name`).
    Whiteout(Vec<u8>),
    /// Hide everything lower layers have in this directory
    /// (`dir/.wh..wh..opq`); empty for the root of the layer.
    Opaque(Vec<u8>),
}

fn shown(path: &[u8]) -> String {
    String::from_utf8_lossy(path).into_owned()
}

/// `path` relative to the layer root: leading `/` and `./` dropped, `.` and
/// empty components dropped, `..` refused. `None` for the root itself.
pub fn clean(path: &[u8]) -> Result<Option<Vec<u8>>, PathError> {
    if path.contains(&0) {
        return Err(PathError::Nul(shown(path)));
    }
    let mut out: Vec<u8> = Vec::with_capacity(path.len());
    for part in path.split(|&b| b == b'/') {
        match part {
            b"" | b"." => continue,
            b".." => return Err(PathError::Parent(shown(path))),
            _ if part.len() > MAX_NAME => return Err(PathError::Long(shown(path))),
            _ => {
                if !out.is_empty() {
                    out.push(b'/');
                }
                out.extend_from_slice(part);
            }
        }
    }
    Ok((!out.is_empty()).then_some(out))
}

/// Splits `dir/name` into the directory (empty for the root) and name.
pub fn split(path: &[u8]) -> (&[u8], &[u8]) {
    match path.iter().rposition(|&b| b == b'/') {
        Some(i) => (&path[..i], &path[i + 1..]),
        None => (&[], path),
    }
}

/// What the entry at `path` does; `None` for the layer root itself.
pub fn classify(path: &[u8]) -> Result<Option<Action>, PathError> {
    let Some(clean) = clean(path)? else {
        return Ok(None);
    };
    let (dir, name) = split(&clean);
    if name == OPAQUE {
        return Ok(Some(Action::Opaque(dir.to_vec())));
    }
    let Some(hidden) = name.strip_prefix(WHITEOUT) else {
        return Ok(Some(Action::Entry(clean)));
    };
    // `.wh.` alone, `.wh..` and the other `.wh..wh.*` names of aufs.
    if hidden.is_empty() || hidden == b"." || hidden == b".." || hidden.starts_with(WHITEOUT) {
        return Err(PathError::Whiteout(shown(path)));
    }
    let mut target = dir.to_vec();
    if !target.is_empty() {
        target.push(b'/');
    }
    target.extend_from_slice(hidden);
    Ok(Some(Action::Whiteout(target)))
}

/// Whether an xattr from the layer is kept: `user.*` and file capabilities.
/// `trusted.*` would let an image forge overlayfs metadata, `security.*`
/// labels belong to the node.
pub fn keep_xattr(name: &str) -> bool {
    name.starts_with("user.") || name == "security.capability"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(p: &str) -> Option<Action> {
        classify(p.as_bytes()).unwrap()
    }

    #[test]
    fn paths_are_relative_and_clean() {
        let c = |p: &str| {
            clean(p.as_bytes())
                .unwrap()
                .map(|v| String::from_utf8(v).unwrap())
        };
        assert_eq!(c("usr/bin/sh").as_deref(), Some("usr/bin/sh"));
        assert_eq!(c("/etc//passwd").as_deref(), Some("etc/passwd"));
        assert_eq!(c("./a/./b/").as_deref(), Some("a/b"));
        assert_eq!(c("./"), None);
        assert_eq!(c("/"), None);
        for bad in ["../etc", "a/../../b", "a/..", "/.."] {
            assert!(
                matches!(clean(bad.as_bytes()), Err(PathError::Parent(_))),
                "{bad}"
            );
        }
        assert!(matches!(clean(b"a\0b"), Err(PathError::Nul(_))));
        let long = "x".repeat(MAX_NAME + 1);
        assert!(matches!(clean(long.as_bytes()), Err(PathError::Long(_))));
        assert!(clean("x".repeat(MAX_NAME).as_bytes()).is_ok());
    }

    #[test]
    fn whiteouts() {
        assert_eq!(
            entry("etc/.wh.hosts"),
            Some(Action::Whiteout(b"etc/hosts".to_vec()))
        );
        assert_eq!(entry(".wh.tmp"), Some(Action::Whiteout(b"tmp".to_vec())));
        assert_eq!(
            entry("var/.wh..wh..opq"),
            Some(Action::Opaque(b"var".to_vec()))
        );
        assert_eq!(entry("./.wh..wh..opq"), Some(Action::Opaque(Vec::new())));
        assert_eq!(entry("a/.whx"), Some(Action::Entry(b"a/.whx".to_vec())));
        for bad in [
            "a/.wh.",
            "a/.wh..wh.plnk",
            "a/.wh..wh..opqx",
            "a/.wh..",
            "a/.wh...",
        ] {
            assert!(classify(bad.as_bytes()).is_err(), "{bad}");
        }
        assert_eq!(entry("./"), None);
    }

    #[test]
    fn only_user_and_capability_xattrs_are_kept() {
        assert!(keep_xattr("user.mime_type"));
        assert!(keep_xattr("security.capability"));
        for name in [
            "trusted.overlay.opaque",
            "trusted.overlay.redirect",
            "security.selinux",
            "system.posix_acl_access",
        ] {
            assert!(!keep_xattr(name), "{name}");
        }
    }
}
