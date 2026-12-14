//! Whole layers unpacked into a new directory, as nokd does it: decoding
//! (first byte: none, gzip or zstd), the tar stream and the writes. Nothing
//! may land outside the layer directory. Linux only.

#![no_main]

use libfuzzer_sys::fuzz_target;

#[cfg(target_os = "linux")]
mod linux {
    use std::fs::{self, File};
    use std::io;
    use std::os::fd::AsFd;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use nok_fuzz::choice;
    use nok_image::manifest::Compression;
    use nok_image::unpack::apply::{Options, apply};
    use nok_image::unpack::stream::{Measured, decode};

    /// Most bytes one input may unpack to; the layer limit itself is far
    /// larger and only slows fuzzing down.
    const MAX_UNPACKED: u64 = 4 << 20;

    static NEXT: AtomicU64 = AtomicU64::new(0);

    fn scratch() -> PathBuf {
        let base = std::env::var_os("NOK_FUZZ_SCRATCH")
            .map_or_else(std::env::temp_dir, PathBuf::from)
            .join(format!("nok-fuzz-unpack-{}", std::process::id()));
        base.join(NEXT.fetch_add(1, Ordering::Relaxed).to_string())
    }

    /// Removes `path` even when the layer left directories without write
    /// permission. Never follows symbolic links.
    fn remove(path: &Path) -> io::Result<()> {
        let meta = fs::symlink_metadata(path)?;
        if meta.is_dir() {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
            for entry in fs::read_dir(path)? {
                remove(&entry?.path())?;
            }
            fs::remove_dir(path)
        } else {
            fs::remove_file(path)
        }
    }

    pub fn run(data: &[u8]) {
        let (pick, blob) = choice(data);
        let compression = match pick % 3 {
            0 => Compression::None,
            1 => Compression::Gzip,
            _ => Compression::Zstd,
        };
        let work = scratch();
        let layer = work.join("layer");
        if let Err(e) = fs::create_dir_all(&layer) {
            panic!("{}: {e}", layer.display());
        }
        let root = match File::open(&layer) {
            Ok(root) => root,
            Err(e) => panic!("{}: {e}", layer.display()),
        };
        let mut tar = Measured::new(decode(compression, blob), MAX_UNPACKED);
        if apply(root.as_fd(), &mut tar, Options::for_this_process()).is_ok() {
            let _ = tar.finish();
        }
        drop(root);
        // Nothing next to the layer: an entry that got out lands here first.
        let names: Vec<_> = match fs::read_dir(&work) {
            Ok(entries) => entries
                .filter_map(|e| e.ok())
                .map(|e| e.file_name())
                .collect(),
            Err(e) => panic!("{}: {e}", work.display()),
        };
        assert_eq!(names, ["layer"], "an entry escaped the layer");
        if let Err(e) = remove(&work) {
            panic!("cleaning {}: {e}", work.display());
        }
    }
}

fuzz_target!(|data: &[u8]| {
    #[cfg(target_os = "linux")]
    linux::run(data);
    #[cfg(not(target_os = "linux"))]
    let _ = data;
});
