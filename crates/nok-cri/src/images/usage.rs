//! Disk use for `ImageFsInfo`: what `du` would say, without leaving the
//! file system it starts on, so that mounted container roots are not
//! counted twice.

use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// Bytes on disk and inodes under some directories.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    pub bytes: u64,
    pub inodes: u64,
}

/// The use of `root` and everything under it on the same device. A missing
/// `root` uses nothing; entries that vanish meanwhile are skipped.
pub fn measure(root: &Path) -> io::Result<Usage> {
    let top = match fs::symlink_metadata(root) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Usage::default()),
        Err(e) => return Err(e),
    };
    let device = top.dev();
    let mut usage = Usage::default();
    add(&mut usage, &top);
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            if meta.dev() != device {
                continue;
            }
            add(&mut usage, &meta);
            if meta.is_dir() {
                pending.push(entry.path());
            }
        }
    }
    Ok(usage)
}

fn add(usage: &mut Usage, meta: &fs::Metadata) {
    // st_blocks is in 512-byte units whatever the block size.
    usage.bytes = usage
        .bytes
        .saturating_add(meta.blocks().saturating_mul(512));
    usage.inodes = usage.inodes.saturating_add(1);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_files_and_directories() {
        let dir = std::env::temp_dir().join(format!("nok-cri-usage-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("a/b")).unwrap();
        fs::write(dir.join("a/b/file"), vec![7u8; 10_000]).unwrap();
        std::os::unix::fs::symlink("file", dir.join("a/b/link")).unwrap();
        let usage = measure(&dir).unwrap();
        // The root, a, b, the file and the link.
        assert_eq!(usage.inodes, 5);
        assert!(usage.bytes >= 10_000, "{usage:?}");
        assert_eq!(measure(&dir.join("missing")).unwrap(), Usage::default());
        let _ = fs::remove_dir_all(&dir);
    }
}
