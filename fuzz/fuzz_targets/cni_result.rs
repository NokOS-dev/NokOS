//! What CNI plugins print (WBS 3.6, #99): results and errors. Parsed
//! results keep their addresses consistent with their interfaces.

#![no_main]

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
    let pod = result.pod_ips();
    assert!(pod.len() <= result.ips.len());
    assert!(
        pod.iter()
            .all(|a| result.ips.iter().any(|ip| ip.address == *a))
    );
});
