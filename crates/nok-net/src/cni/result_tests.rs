use std::net::IpAddr;

use super::result::*;

/// What bridge with host-local prints (1.0.0).
const BRIDGE: &str = r#"{
  "cniVersion": "1.0.0",
  "interfaces": [
    {"name": "cni0", "mac": "aa:bb:cc:00:00:01"},
    {"name": "veth1234", "mac": "aa:bb:cc:00:00:02"},
    {"name": "eth0", "mac": "aa:bb:cc:00:00:03", "sandbox": "/run/netns/p1"}
  ],
  "ips": [{"address": "10.244.0.5/24", "gateway": "10.244.0.1", "interface": 2}],
  "routes": [{"dst": "0.0.0.0/0", "gw": "10.244.0.1"}],
  "dns": {"nameservers": ["10.96.0.10"], "search": ["svc.cluster.local"]},
  "extra": "kept"
}"#;

fn ip(text: &str) -> IpAddr {
    text.parse().unwrap()
}

#[test]
fn reads_a_bridge_result() {
    let result = parse_result(BRIDGE.as_bytes()).unwrap();
    assert_eq!(result.cni_version, "1.0.0");
    assert_eq!(result.interfaces.len(), 3);
    assert_eq!(
        result.interfaces[2].sandbox.as_deref(),
        Some("/run/netns/p1")
    );
    assert_eq!(
        result.ips,
        [IpConfig {
            address: ip("10.244.0.5"),
            prefix: 24,
            gateway: Some(ip("10.244.0.1")),
            interface: Some(2),
        }]
    );
    assert_eq!(result.routes[0].prefix, 0);
    assert_eq!(result.dns.nameservers, ["10.96.0.10"]);
    assert_eq!(
        result.raw["extra"], "kept",
        "unknown fields stay for prevResult"
    );
    assert_eq!(result.pod_ips(), [ip("10.244.0.5")]);
}

#[test]
fn reads_a_0_3_1_result_with_ip_versions() {
    let text = r#"{"cniVersion":"0.3.1","interfaces":[{"name":"eth0","sandbox":"/p"}],
        "ips":[{"version":"6","address":"fd00::5/64","interface":0},
               {"version":"4","address":"10.0.0.5/24","interface":0}],
        "dns":{}}"#;
    let result = parse_result(text.as_bytes()).unwrap();
    assert_eq!(
        result.pod_ips(),
        [ip("10.0.0.5"), ip("fd00::5")],
        "IPv4 first"
    );
}

#[test]
fn pod_ips_without_interfaces_are_all_addresses() {
    let text =
        r#"{"cniVersion":"1.0.0","ips":[{"address":"10.0.0.5/24"},{"address":"10.0.0.5/24"}]}"#;
    let result = parse_result(text.as_bytes()).unwrap();
    assert_eq!(result.pod_ips(), [ip("10.0.0.5")]);
    // Host-side addresses are left out once one is in the sandbox.
    let text = r#"{"cniVersion":"1.0.0","interfaces":[{"name":"cni0"},{"name":"eth0","sandbox":"/p"}],
        "ips":[{"address":"10.0.0.1/24","interface":0},{"address":"10.0.0.5/24","interface":1}]}"#;
    let result = parse_result(text.as_bytes()).unwrap();
    assert_eq!(result.pod_ips(), [ip("10.0.0.5")]);
}

#[test]
fn rejects_broken_results() {
    for text in [
        "",
        "null",
        "[]",
        r#"{"ips":[]}"#,
        r#"{"cniVersion":"1.0.0","ips":{}}"#,
        r#"{"cniVersion":"1.0.0","ips":[{"address":"10.0.0.5"}]}"#,
        r#"{"cniVersion":"1.0.0","ips":[{"address":"10.0.0.5/33"}]}"#,
        r#"{"cniVersion":"1.0.0","ips":[{"address":"fd00::1/129"}]}"#,
        r#"{"cniVersion":"1.0.0","ips":[{"address":"10.0.0.5/24","gateway":"x"}]}"#,
        r#"{"cniVersion":"1.0.0","ips":[{"address":"10.0.0.5/24","interface":0}]}"#,
        r#"{"cniVersion":"1.0.0","ips":[{"address":"10.0.0.5/24","interface":-1}]}"#,
        r#"{"cniVersion":"1.0.0","interfaces":[{"mac":"x"}]}"#,
        r#"{"cniVersion":"1.0.0","routes":[{"gw":"10.0.0.1"}]}"#,
        r#"{"cniVersion":"1.0.0","dns":{"nameservers":[1]}}"#,
        r#"{"cniVersion":"1.0.0","dns":[]}"#,
    ] {
        assert!(parse_result(text.as_bytes()).is_err(), "{text:?}");
    }
}

#[test]
fn reads_plugin_errors() {
    let text =
        r#"{"cniVersion":"1.0.0","code":7,"msg":"invalid network config","details":"no bridge"}"#;
    let error = parse_error(text.as_bytes()).unwrap();
    assert_eq!(error.code, 7);
    assert_eq!(
        error.to_string(),
        "CNI error 7: invalid network config (no bridge)"
    );
    let bare = parse_error(br#"{"code":11,"msg":"try again"}"#).unwrap();
    assert_eq!(bare.to_string(), "CNI error 11: try again");
    assert!(parse_error(b"panic: runtime error").is_none());
    assert!(parse_error(br#"{"msg":"no code"}"#).is_none());
}

#[test]
fn repeated_nonadjacent_pod_ips_keep_first_occurrence_per_family() {
    let text = br#"{"cniVersion":"1.1.0","ips":[
        {"address":"fd00::1/128"}, {"address":"10.0.0.1/32"},
        {"address":"fd00::2/128"}, {"address":"10.0.0.2/32"},
        {"address":"fd00::1/128"}, {"address":"10.0.0.1/32"}]}"#;
    let result = parse_result(text).unwrap();
    assert_eq!(
        result.pod_ips(),
        [ip("10.0.0.1"), ip("10.0.0.2"), ip("fd00::1"), ip("fd00::2")]
    );
}

#[test]
fn route_prefixes_and_interface_indices_at_boundaries() {
    let text = br#"{"cniVersion":"1.1.0","interfaces":[{"name":"eth0"}],
        "ips":[{"address":"10.0.0.5/32","interface":0},{"address":"fd00::5/128","interface":null}],
        "routes":[{"dst":"0.0.0.0/0"},{"dst":"::/0"},{"dst":"fd00::1/128"}]}"#;
    let result = parse_result(text).unwrap();
    assert_eq!(result.ips[0].interface, Some(0));
    assert_eq!(result.ips[1].interface, None);
    assert_eq!(
        result.routes.iter().map(|r| r.prefix).collect::<Vec<_>>(),
        [0, 0, 128]
    );
    for index in ["1", "0.5", "18446744073709551615"] {
        let text = format!(
            r#"{{"cniVersion":"1.1.0","interfaces":[{{"name":"eth0"}}],
            "ips":[{{"address":"10.0.0.5/32","interface":{index}}}]}}"#
        );
        assert!(matches!(
            parse_result(text.as_bytes()),
            Err(ResultError::Field("ip interface"))
        ));
    }
    for dst in ["0.0.0.0/33", "::/129"] {
        let text = format!(r#"{{"cniVersion":"1.1.0","routes":[{{"dst":"{dst}"}}]}}"#);
        assert!(matches!(
            parse_result(text.as_bytes()),
            Err(ResultError::Field("route dst"))
        ));
    }
}
