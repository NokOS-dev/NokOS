use nok_image::config::parse_config;
use nok_image::digest::Algorithm;
use nok_image::manifest::{Parsed, parse_manifest};

use super::*;

fn sha(text: &str) -> Digest {
    Digest::of(Algorithm::Sha256, text.as_bytes())
}

fn record(reference: &str, top: &str, config: &str) -> ImageRecord {
    ImageRecord {
        reference: Reference::parse(reference).unwrap().to_string(),
        top: sha(top),
        top_media_type: String::new(),
        manifest: sha(top),
        config: sha(config),
    }
}

fn auth(username: &str, password: &str, auth: &str, token: &str) -> AuthConfig {
    AuthConfig {
        username: username.to_owned(),
        password: password.to_owned(),
        auth: auth.to_owned(),
        identity_token: token.to_owned(),
        ..AuthConfig::default()
    }
}

#[test]
fn credentials_from_each_field() {
    assert!(credentials(None).unwrap().is_none());
    assert!(credentials(Some(&AuthConfig::default())).unwrap().is_none());
    let plain = credentials(Some(&auth("u", "p", "", ""))).unwrap().unwrap();
    assert_eq!(
        (plain.username.as_str(), plain.password.expose()),
        ("u", "p")
    );
    // "user:pa:ss" in base64: the password may hold a colon.
    let encoded = credentials(Some(&auth("", "", "dXNlcjpwYTpzcw==", "")))
        .unwrap()
        .unwrap();
    assert_eq!(encoded.username, "user");
    assert_eq!(encoded.password.expose(), "pa:ss");
    for bad in ["not base64!", "bm9jb2xvbg==", "OnBhc3M="] {
        assert_eq!(
            credentials(Some(&auth("", "", bad, ""))).unwrap_err(),
            ConvertError::Auth,
            "{bad}"
        );
    }
    assert_eq!(
        credentials(Some(&auth("", "", "", "refresh"))).unwrap_err(),
        ConvertError::Token
    );
}

#[test]
fn resolve_by_id_name_digest_and_prefix() {
    let records = vec![
        record("nginx:1", "top-a", "config-a"),
        record("nginx:latest", "top-a", "config-a"),
        record(
            "example.test/app@sha256:4355a46b19d348dc2f57c046f8ef63d4538ebb936000f3c9ee954a27460dd865",
            "top-b",
            "config-b",
        ),
    ];
    let a = sha("config-a");
    let b = sha("config-b");
    assert_eq!(resolve(&a.to_string(), &records).unwrap(), Some(a.clone()));
    assert_eq!(resolve("nginx", &records).unwrap(), Some(a.clone()));
    assert_eq!(
        resolve("docker.io/library/nginx:1", &records).unwrap(),
        Some(a.clone())
    );
    // A name by the digest the registry gave for it.
    let by_top = format!("nginx@{}", sha("top-a"));
    assert_eq!(resolve(&by_top, &records).unwrap(), Some(a.clone()));
    assert_eq!(resolve(&a.encoded()[..12], &records).unwrap(), Some(a));
    assert_eq!(
        resolve(&format!("sha256:{}", &b.encoded()[..8]), &records).unwrap(),
        Some(b)
    );
    assert_eq!(resolve("redis", &records).unwrap(), None);
    assert_eq!(resolve("", &records).unwrap_err(), ConvertError::Empty);
}

#[test]
fn an_ambiguous_prefix_is_an_error() {
    // Find two configs whose IDs share their first hex digit.
    let first = sha("config-0");
    let other = (1..100)
        .map(|n| format!("config-{n}"))
        .find(|c| sha(c).encoded()[..1] == first.encoded()[..1])
        .unwrap();
    let records = vec![record("a:1", "t", "config-0"), record("b:1", "t", &other)];
    let prefix = &first.encoded()[..1];
    assert_eq!(
        resolve(prefix, &records).unwrap_err(),
        ConvertError::Ambiguous(prefix.to_owned())
    );
}

#[test]
fn describe_merges_names_of_one_image() {
    let config = parse_config(
        br#"{"architecture":"amd64","os":"linux","config":{"User":"1000:1000"},"rootfs":{"type":"layers","diff_ids":["sha256:4355a46b19d348dc2f57c046f8ef63d4538ebb936000f3c9ee954a27460dd865"]}}"#,
    )
    .unwrap();
    let manifest = br#"{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json",
        "config":{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"sha256:4355a46b19d348dc2f57c046f8ef63d4538ebb936000f3c9ee954a27460dd865","size":100},
        "layers":[{"mediaType":"application/vnd.oci.image.layer.v1.tar+gzip","digest":"sha256:4355a46b19d348dc2f57c046f8ef63d4538ebb936000f3c9ee954a27460dd865","size":23}]}"#;
    let Parsed::Manifest(manifest) = parse_manifest(manifest, None).unwrap() else {
        panic!("an image manifest");
    };
    let records = vec![
        record("nginx:1", "top", "config"),
        record("nginx:latest", "top", "config"),
    ];
    let id = sha("config");
    let images = group(records.clone());
    assert_eq!(images.len(), 1);
    let image = describe(&id, &images[&id], &config, &manifest);
    assert_eq!(image.id, id.to_string());
    assert_eq!(
        image.repo_tags,
        [
            "docker.io/library/nginx:1",
            "docker.io/library/nginx:latest"
        ]
    );
    assert_eq!(
        image.repo_digests,
        [format!("docker.io/library/nginx@{}", sha("top"))]
    );
    assert_eq!(image.size, 123);
    assert_eq!(image.uid, Some(Int64Value { value: 1000 }));
    assert!(image.username.is_empty());
}

#[test]
fn users_are_uids_or_names() {
    assert_eq!(user(None), (None, String::new()));
    assert_eq!(user(Some("")), (None, String::new()));
    assert_eq!(
        user(Some("0")),
        (Some(Int64Value { value: 0 }), String::new())
    );
    assert_eq!(user(Some("nginx:nginx")), (None, "nginx".to_owned()));
    assert_eq!(user(Some(":100")), (None, String::new()));
}
