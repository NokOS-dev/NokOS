//! What CNI plugins print (WBS 3.6, #99): results and errors. Parsed
//! results keep their addresses consistent with their interfaces.

#![no_main]

use std::collections::BTreeSet;

use libfuzzer_sys::fuzz_target;
use nok_net::cni::result::{parse_error, parse_result};

fuzz_target!(|data: &[u8]| {
    let _ = parse_error(data);
    let Ok(result) = parse_result(data) else {
        return;
    };
    for ip in &result.ips {
        assert!(ip.prefix <= if ip.address.is_ipv4() { 32 } else { 128 });
        if let Some(i) = ip.interface {
            assert!(i < result.interfaces.len());
        }
    }
    for route in &result.routes {
        assert!(route.prefix <= if route.dst.is_ipv4() { 32 } else { 128 });
    }
    let roundtrip = serde_json::to_vec(&result.raw).expect("result JSON serializes");
    let again = parse_result(&roundtrip).expect("result JSON parses");
    assert_eq!(again.interfaces, result.interfaces);
    assert_eq!(again.ips, result.ips);
    assert_eq!(again.routes, result.routes);
    assert_eq!(again.dns, result.dns);
    assert_eq!(again.cni_version, result.cni_version);
    let pod = result.pod_ips();
    assert_eq!(pod.iter().collect::<BTreeSet<_>>().len(), pod.len());
    assert!(
        pod.windows(2)
            .all(|ips| ips[0].is_ipv4() || ips[1].is_ipv6())
    );
    assert!(pod.len() <= result.ips.len());
    assert!(
        pod.iter()
            .all(|a| result.ips.iter().any(|ip| ip.address == *a))
    );
});
