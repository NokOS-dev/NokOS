//! CNI network configurations (WBS 3.6, #99), which DaemonSets write to
//! `/etc/cni/net.d`. Whatever parses must give a list the executor can use,
//! and a plugin's stdin that is JSON again.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nok_net::cni::config::{SUPPORTED, parse_list, parse_single};
use nok_net::cni::invoke::{Attachment, stdin};

fuzz_target!(|data: &[u8]| {
    for parsed in [parse_list(data), parse_single(data)] {
        let Ok(list) = parsed else { continue };
        assert!(!list.plugins.is_empty());
        assert!(SUPPORTED.contains(&list.cni_version.as_str()));
        assert!(!list.name.contains('/'));
        let attachment = Attachment::default();
        for plugin in &list.plugins {
            assert!(!plugin.kind.contains('/') && plugin.kind != "..");
            let config = stdin(&list, plugin, None, Some(&attachment));
            let value: serde_json::Value =
                serde_json::from_slice(&config).expect("plugin stdin is JSON");
            assert_eq!(value["name"], list.name.as_str());
        }
    }
});
