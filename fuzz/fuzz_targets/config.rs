//! Image configs as a registry sends them. Whatever parses keeps the limits.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nok_image::config::parse_config;
use nok_image::limits::{MAX_ITEM, MAX_ITEMS, MAX_LAYERS};

fuzz_target!(|data: &[u8]| {
    let Ok(config) = parse_config(data) else {
        return;
    };
    assert_eq!(config.rootfs.typ, "layers");
    assert!(config.rootfs.diff_ids.len() <= MAX_LAYERS);
    let run = &config.config;
    for list in [
        &run.env,
        run.entrypoint.as_ref().unwrap_or(&Vec::new()),
        run.cmd.as_ref().unwrap_or(&Vec::new()),
    ] {
        assert!(list.len() <= MAX_ITEMS);
        assert!(list.iter().all(|item| item.len() <= MAX_ITEM));
    }
    assert!(run.labels.len() <= MAX_ITEMS);
});
