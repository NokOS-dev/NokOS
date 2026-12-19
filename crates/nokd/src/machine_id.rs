//! `/etc/machine-id` (#97).
//!
//! kubelet and cAdvisor read the machine ID to name the node's machine. It is
//! made once, kept on STATE and copied to `/run/nok`, where the read-only root
//! links `/etc/machine-id`. The format is systemd's: a random UUID (version 4)
//! as 32 lowercase hexadecimal digits and a newline.

use std::fmt::Write as _;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use nok_common::fs::write_atomic;

/// Kept across boots; lost with `/var` when it is in memory.
pub const KEPT: &str = "/var/lib/nok/machine-id";
/// Where `/etc/machine-id` points.
pub const PUBLISHED: &str = "/run/nok/machine-id";

/// Whether the ID was already there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Created,
    Kept,
}

/// Makes sure both files hold the same valid ID. `random` gives the bytes of
/// a new one.
pub fn ensure(
    kept: &Path,
    published: &Path,
    random: impl FnOnce() -> io::Result<[u8; 16]>,
) -> Result<Origin, String> {
    let old = fs::read_to_string(kept).ok().filter(|text| valid(text));
    let (text, origin) = match old {
        Some(text) => (text, Origin::Kept),
        None => {
            let bytes = random().map_err(|e| format!("cannot get random bytes: {e}"))?;
            let text = format_id(bytes);
            write_atomic(kept, text.as_bytes()).map_err(|e| e.to_string())?;
            (text, Origin::Created)
        }
    };
    if let Some(dir) = published.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("cannot make {}: {e}", dir.display()))?;
    }
    write_atomic(published, text.as_bytes()).map_err(|e| e.to_string())?;
    fs::set_permissions(published, fs::Permissions::from_mode(0o444))
        .map_err(|e| format!("cannot set the mode of {}: {e}", published.display()))?;
    Ok(origin)
}

/// 16 bytes from the kernel.
pub fn urandom() -> io::Result<[u8; 16]> {
    use std::io::Read;
    let mut bytes = [0; 16];
    fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes)
}

/// The ID as a UUID of version 4 and variant 1, as systemd makes it.
fn format_id(mut bytes: [u8; 16]) -> String {
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let mut text = String::with_capacity(33);
    for b in bytes {
        let _ = write!(text, "{b:02x}");
    }
    text.push('\n');
    text
}

/// 32 lowercase hexadecimal digits, not all zero, and a newline.
fn valid(text: &str) -> bool {
    let Some(id) = text.strip_suffix('\n') else {
        return false;
    };
    id.len() == 32
        && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        && id.bytes().any(|b| b != b'0')
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A new, empty folder for one test, with the kept and published paths.
    fn paths(tag: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("nokd-machine-id-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("lib")).unwrap();
        (dir.join("lib/machine-id"), dir.join("run/machine-id"))
    }

    #[test]
    fn formats_a_version_4_uuid() {
        let text = format_id([0xff; 16]);
        assert_eq!(text, "ffffffffffff4fffbfffffffffffffff\n");
        assert!(valid(&text));
        assert!(valid(&format_id([0; 16])), "version bits make it not zero");
    }

    #[test]
    fn rejects_other_contents() {
        for text in [
            "",
            "0123456789abcdef0123456789abcdef",
            "0123456789ABCDEF0123456789abcdef\n",
            "0123456789abcdef0123456789abcde\n",
            "00000000000000000000000000000000\n",
            "uninitialized\n",
        ] {
            assert!(!valid(text), "{text:?}");
        }
    }

    #[test]
    fn creates_once_then_keeps() {
        let (kept, published) = paths("keep");
        let first = ensure(&kept, &published, || Ok([7; 16])).unwrap();
        assert_eq!(first, Origin::Created);
        let id = fs::read_to_string(&kept).unwrap();
        assert_eq!(fs::read_to_string(&published).unwrap(), id);
        let mode = fs::metadata(&published).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o444);

        // A new boot: /run is empty again.
        fs::remove_file(&published).unwrap();
        let again = ensure(&kept, &published, || panic!("must not make a new one")).unwrap();
        assert_eq!(again, Origin::Kept);
        assert_eq!(fs::read_to_string(&published).unwrap(), id);
        // nokd restarted: the published copy is replaced in place.
        assert_eq!(
            ensure(&kept, &published, || panic!("kept")).unwrap(),
            Origin::Kept
        );
    }

    #[test]
    fn replaces_a_broken_file() {
        let (kept, published) = paths("broken");
        fs::write(&kept, "broken").unwrap();
        assert_eq!(
            ensure(&kept, &published, || Ok([1; 16])).unwrap(),
            Origin::Created
        );
        assert!(valid(&fs::read_to_string(&kept).unwrap()));
    }

    #[test]
    fn reports_a_failed_random_source() {
        let (kept, published) = paths("random");
        let error = ensure(&kept, &published, || Err(io::Error::other("none"))).unwrap_err();
        assert!(error.contains("random"), "{error}");
    }
}
