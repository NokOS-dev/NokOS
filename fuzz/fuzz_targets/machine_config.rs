//! `config.yaml` from the configuration drive (WBS 1.5): YAML read with
//! budgets, then checked. Whatever is accepted holds only valid values.

#![no_main]

use libfuzzer_sys::fuzz_target;
use nok_config::schema::{Hostname, MAX_SIZE, parse};

fuzz_target!(|data: &[u8]| {
    let Ok(config) = parse(data) else {
        return;
    };
    assert!(data.len() <= MAX_SIZE);
    if let Some(name) = &config.hostname {
        assert!(Hostname::new(name.as_str()).is_ok());
    }
    if let Some(servers) = &config.time_servers {
        assert!(servers.len() <= 3);
    }
    // kubelet gets these as files and arguments, one per line (ADR-021).
    if let Some(cluster) = &config.cluster {
        assert!(config.hostname.is_some());
        assert!(cluster.server.starts_with("https://"));
        assert!(!cluster.bootstrap_token.expose().contains(['\n', '"', '\\']));
        for (key, value) in &cluster.labels {
            assert!(!key.contains([',', '=', '\n']) && !value.contains([',', '=', '\n']));
        }
    }
});
