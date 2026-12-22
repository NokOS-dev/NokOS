use super::config::*;

/// The configuration kube-flannel writes.
const FLANNEL: &str = r#"{
  "name": "cbr0",
  "cniVersion": "0.3.1",
  "plugins": [
    {"type": "flannel", "delegate": {"hairpinMode": true, "isDefaultGateway": true}},
    {"type": "portmap", "capabilities": {"portMappings": true}}
  ]
}"#;

#[test]
fn reads_the_flannel_list() {
    let list = parse_list(FLANNEL.as_bytes()).unwrap();
    assert_eq!(list.name, "cbr0");
    assert_eq!(list.cni_version, "0.3.1");
    assert!(!list.disable_check);
    let kinds: Vec<_> = list.plugins.iter().map(|p| p.kind.as_str()).collect();
    assert_eq!(kinds, ["flannel", "portmap"]);
    assert!(list.plugins[0].capabilities.is_empty());
    assert_eq!(list.plugins[1].capabilities, ["portMappings"]);
    assert!(list.plugins[0].raw.contains_key("delegate"));
    assert!(!list.has_check(), "0.3.1 has no CHECK");
    assert!(!list.has_status());
}

#[test]
fn picks_the_highest_supported_version_of_cni_versions() {
    let text = r#"{"name":"n","cniVersion":"1.0.0","cniVersions":["0.4.0","1.1.0","9.0.0"],
        "plugins":[{"type":"bridge"}]}"#;
    let list = parse_list(text.as_bytes()).unwrap();
    assert_eq!(list.cni_version, "1.1.0");
    assert!(list.has_check() && list.has_status());
    // Nothing known in the list: cniVersion decides.
    let text = r#"{"name":"n","cniVersion":"1.0.0","cniVersions":["9.0.0"],
        "plugins":[{"type":"bridge"}]}"#;
    assert_eq!(parse_list(text.as_bytes()).unwrap().cni_version, "1.0.0");
    let text = r#"{"name":"n","cniVersion":"0.2.0","plugins":[{"type":"bridge"}]}"#;
    assert_eq!(
        parse_list(text.as_bytes()),
        Err(ConfigError::Version("0.2.0".into()))
    );
}

#[test]
fn disable_check_takes_booleans_and_their_strings() {
    for (value, expected) in [("true", true), ("\"true\"", true), ("\"false\"", false)] {
        let text = format!(
            r#"{{"name":"n","cniVersion":"1.0.0","disableCheck":{value},"plugins":[{{"type":"b"}}]}}"#
        );
        assert_eq!(parse_list(text.as_bytes()).unwrap().disable_check, expected);
    }
    let text = r#"{"name":"n","cniVersion":"1.0.0","disableCheck":1,"plugins":[{"type":"b"}]}"#;
    assert!(parse_list(text.as_bytes()).is_err());
}

#[test]
fn single_plugin_file_is_a_list_of_one() {
    let text = r#"{"name":"mynet","cniVersion":"1.0.0","type":"bridge","bridge":"cni0"}"#;
    let list = parse_single(text.as_bytes()).unwrap();
    assert_eq!(list.plugins.len(), 1);
    assert_eq!(list.plugins[0].kind, "bridge");
    assert_eq!(list.plugins[0].raw["bridge"], "cni0");
}

#[test]
fn rejects_names_and_types_that_escape() {
    for name in ["", "../x", "a/b", "-a", "a b", &"a".repeat(129)] {
        let text =
            format!(r#"{{"name":"{name}","cniVersion":"1.0.0","plugins":[{{"type":"b"}}]}}"#);
        assert!(
            matches!(parse_list(text.as_bytes()), Err(ConfigError::Name(_))),
            "{name:?}"
        );
    }
    for kind in ["", ".", "..", "../../bin/sh", "/bin/sh", "a\\u0000b"] {
        let text =
            format!(r#"{{"name":"n","cniVersion":"1.0.0","plugins":[{{"type":"{kind}"}}]}}"#);
        assert!(
            matches!(parse_list(text.as_bytes()), Err(ConfigError::Kind(_))),
            "{kind:?}"
        );
    }
}

#[test]
fn rejects_broken_lists() {
    for text in [
        "",
        "[]",
        "{",
        r#"{"cniVersion":"1.0.0","plugins":[{"type":"b"}]}"#,
        r#"{"name":"n","plugins":[{"type":"b"}]}"#,
        r#"{"name":"n","cniVersion":"1.0.0"}"#,
        r#"{"name":"n","cniVersion":"1.0.0","plugins":[]}"#,
        r#"{"name":"n","cniVersion":"1.0.0","plugins":[1]}"#,
        r#"{"name":"n","cniVersion":"1.0.0","plugins":[{"kind":"b"}]}"#,
        r#"{"name":"n","cniVersion":"1.0.0","plugins":[{"type":"b","capabilities":[]}]}"#,
    ] {
        assert!(parse_list(text.as_bytes()).is_err(), "{text:?}");
    }
}

#[test]
fn chooses_the_first_valid_file_by_name() {
    let files = vec![
        (
            "20-other.conflist".to_owned(),
            FLANNEL.replace("cbr0", "other").into_bytes(),
        ),
        (
            "10-flannel.conflist".to_owned(),
            FLANNEL.as_bytes().to_vec(),
        ),
        ("05-broken.conflist".to_owned(), b"{".to_vec()),
        ("00-readme.txt".to_owned(), b"not a configuration".to_vec()),
    ];
    let choice = choose(&files);
    let (file, list) = choice.chosen.unwrap();
    assert_eq!(file, "10-flannel.conflist");
    assert_eq!(list.name, "cbr0");
    assert_eq!(choice.skipped.len(), 1);
    assert_eq!(choice.skipped[0].0, "05-broken.conflist");
    assert!(choose(&files[2..]).chosen.is_none());
}

#[test]
fn single_and_list_configs_enforce_name_and_plugin_path_boundaries() {
    for (name, valid) in [("a".repeat(128), true), ("a".repeat(129), false)] {
        let single = serde_json::json!({"name": name, "cniVersion": "1.1.0", "type": "bridge"});
        let list = serde_json::json!({"name": name, "cniVersion": "1.1.0", "plugins": [{"type": "bridge"}]});
        assert_eq!(
            parse_single(&serde_json::to_vec(&single).unwrap()).is_ok(),
            valid
        );
        assert_eq!(
            parse_list(&serde_json::to_vec(&list).unwrap()).is_ok(),
            valid
        );
    }
    for kind in [".", "..", "/bin/sh", "a\0b"] {
        let single = serde_json::json!({"name": "n", "cniVersion": "1.1.0", "type": kind});
        assert!(matches!(
            parse_single(&serde_json::to_vec(&single).unwrap()),
            Err(ConfigError::Kind(_))
        ));
    }
}
