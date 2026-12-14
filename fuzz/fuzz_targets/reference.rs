//! Image references and digests as users and registries write them.
//! Whatever parses must print back to itself.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nok_image::digest::Digest;
use nok_image::reference::Reference;

fuzz_target!(|data: &[u8]| {
    let text = String::from_utf8_lossy(data);
    if let Ok(reference) = Reference::parse(&text) {
        let printed = reference.to_string();
        assert_eq!(
            Reference::parse(&printed).as_ref(),
            Ok(&reference),
            "{printed}"
        );
    }
    if let Ok(digest) = Digest::parse(&text) {
        let printed = digest.to_string();
        assert_eq!(Digest::parse(&printed).as_ref(), Ok(&digest), "{printed}");
    }
});
