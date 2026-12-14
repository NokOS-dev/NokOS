//! Uncompressed layer tar streams read entry by entry, without touching the
//! disk: headers, pax records, GNU long names and the path checks. Whatever
//! is accepted keeps the limits and stays inside the layer.

#![no_main]

use std::io;

use libfuzzer_sys::fuzz_target;
use nok_image::unpack::archive::Archive;
use nok_image::unpack::path::{Action, classify};
use nok_image::unpack::tar::{Kind, MAX_PATH};

/// A layer path after cleaning: relative, no `.`, `..` or empty parts.
fn inside(path: &[u8]) -> bool {
    !path.is_empty()
        && !path.contains(&0)
        && path
            .split(|&b| b == b'/')
            .all(|part| !matches!(part, b"" | b"." | b".."))
}

fuzz_target!(|data: &[u8]| {
    let mut archive = Archive::new(data);
    while let Ok(Some(header)) = archive.next_entry() {
        assert!(header.path.len() <= MAX_PATH);
        assert!(header.link.len() <= MAX_PATH);
        if header.kind != Kind::File {
            assert_eq!(header.size, 0);
        }
        match classify(&header.path) {
            Ok(Some(Action::Entry(path) | Action::Whiteout(path))) => assert!(inside(&path)),
            Ok(Some(Action::Opaque(dir))) => assert!(dir.is_empty() || inside(&dir)),
            Ok(None) | Err(_) => {}
        }
        if io::copy(&mut archive.data(), &mut io::sink()).is_err() {
            break;
        }
    }
});
