//! CNI network configurations (WBS 3.6, #99), which DaemonSets write to
//! `/etc/cni/net.d`. Whatever parses must give a list the executor can use,
//! and a plugin's stdin that is JSON again.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nok_net::cni::config::{SUPPORTED, parse_list, parse_single};
use nok_net::cni::invoke::{Attachment, stdin};
use serde_json::json;

fuzz_target!(|data: &[u8]| {
    for parsed in [parse_list(data), parse_single(data)] {
        let Ok(list) = parsed else { continue };
        assert!(!list.plugins.is_empty());
        assert!(SUPPORTED.contains(&list.cni_version.as_str()));
        assert!((1..=128).contains(&list.name.len()));
        assert!(list.name.as_bytes()[0].is_ascii_alphanumeric());
        assert!(
            list.name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
        );
        let port_mappings = json!([{"hostPort": 8080, "containerPort": 80}]);
        let attachment = Attachment {
            capability_args: [("portMappings".into(), port_mappings.clone())]
                .into_iter()
                .collect(),
            ..Default::default()
        };
        let prev = json!({"cniVersion": list.cni_version, "ips": []});
        for plugin in &list.plugins {
            assert!(!plugin.kind.is_empty() && plugin.kind != "." && plugin.kind != "..");
            assert!(!plugin.kind.contains(['/', '\0']));
            let config = stdin(&list, plugin, Some(&prev), Some(&attachment));
            let value: serde_json::Value =
                serde_json::from_slice(&config).expect("plugin stdin is JSON");
            assert_eq!(value["name"], list.name.as_str());
            assert_eq!(value["type"], plugin.kind.as_str());
            assert_eq!(value["cniVersion"], list.cni_version.as_str());
            assert_eq!(value["prevResult"], prev);
            if plugin.capabilities.iter().any(|c| c == "portMappings") {
                assert_eq!(
                    value["runtimeConfig"],
                    json!({"portMappings": port_mappings})
                );
            }
        }
    }
});
