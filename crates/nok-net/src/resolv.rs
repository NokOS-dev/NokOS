//! The resolv.conf file.

use std::net::Ipv4Addr;
use std::path::Path;

use nok_common::fs::{AtomicWriteError, write_atomic};

/// Replaces the file, unless it already has this content.
pub fn write(path: &Path, dns: &[Ipv4Addr]) -> Result<(), AtomicWriteError> {
    let text = content(dns);
    if std::fs::read_to_string(path).is_ok_and(|old| old == text) {
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|source| AtomicWriteError::Io {
            op: "create directory",
            path: dir.to_owned(),
            source,
        })?;
    }
    write_atomic(path, text.as_bytes())
}

fn content(dns: &[Ipv4Addr]) -> String {
    let mut text = "# Written by nokd.\n".to_owned();
    for server in dns {
        text += &format!("nameserver {server}\n");
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_is_created_and_replaced() {
        let dir = std::env::temp_dir().join(format!("nok-net-resolv-{}", std::process::id()));
        let path = dir.join("run").join("resolv.conf");
        let dns = [Ipv4Addr::new(10, 0, 2, 3), Ipv4Addr::new(8, 8, 8, 8)];
        write(&path, &dns).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            text,
            "# Written by nokd.\nnameserver 10.0.2.3\nnameserver 8.8.8.8\n"
        );
        write(&path, &[]).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, "# Written by nokd.\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
