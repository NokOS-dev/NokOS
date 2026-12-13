//! Manifests, indexes, configs and platform choice on the fixtures in
//! `tests/fixtures` (written for these tests, see its README).

use nok_image::config::{ConfigError, parse_config};
use nok_image::limits::{self, LimitError};
use nok_image::manifest::{
    Compression, ImageIndex, ManifestError, Parsed, layer_compression, media, parse_manifest,
};
use nok_image::platform::{Wanted, select};

const OCI_INDEX: &[u8] = include_bytes!("fixtures/oci-index.json");
const OCI_MANIFEST: &[u8] = include_bytes!("fixtures/oci-manifest.json");
const DOCKER_MANIFEST: &[u8] = include_bytes!("fixtures/docker-manifest.json");
const DOCKER_LIST: &[u8] = include_bytes!("fixtures/docker-list.json");
const DOCKER_CONFIG: &[u8] = include_bytes!("fixtures/docker-config.json");
const SCHEMA1: &[u8] = include_bytes!("fixtures/schema1.json");

fn index(bytes: &[u8]) -> ImageIndex {
    match parse_manifest(bytes, None) {
        Ok(Parsed::Index(index)) => index,
        other => panic!("not an index: {other:?}"),
    }
}

fn wanted(architecture: &str) -> Wanted {
    Wanted {
        architecture: architecture.to_owned(),
    }
}

fn hex(c: char) -> String {
    c.to_string().repeat(64)
}

#[test]
fn oci_manifest_with_extensions() {
    let Ok(Parsed::Manifest(m)) = parse_manifest(OCI_MANIFEST, Some(media::OCI_MANIFEST)) else {
        panic!("not a manifest");
    };
    assert_eq!(m.config.media_type, media::OCI_CONFIG);
    let kinds: Vec<_> = m
        .layers
        .iter()
        .map(|l| layer_compression(&l.media_type))
        .collect();
    assert_eq!(
        kinds,
        [
            Some(Compression::Gzip),
            Some(Compression::Zstd),
            Some(Compression::None)
        ]
    );
    assert!(m.layers[2].digest.to_string().starts_with("sha512:"));
}

#[test]
fn docker_manifest_and_content_type_parameters() {
    let content_type = format!("{}; charset=utf-8", media::DOCKER_MANIFEST);
    let Ok(Parsed::Manifest(m)) = parse_manifest(DOCKER_MANIFEST, Some(&content_type)) else {
        panic!("not a manifest");
    };
    assert_eq!(m.media_type, media::DOCKER_MANIFEST);
    assert_eq!(m.layers.len(), 2);
    let mismatch = parse_manifest(DOCKER_MANIFEST, Some(media::OCI_MANIFEST));
    assert!(matches!(
        mismatch,
        Err(ManifestError::MediaTypeMismatch { .. })
    ));
}

#[test]
fn the_index_gives_each_node_its_manifest() {
    let oci = index(OCI_INDEX);
    assert_eq!(
        select(&oci, &wanted("amd64")).map(|d| d.digest.encoded()),
        Ok(hex('1').as_str())
    );
    assert_eq!(
        select(&oci, &wanted("arm64")).map(|d| d.digest.encoded()),
        Ok(hex('2').as_str())
    );
    let none = select(&oci, &wanted("riscv64")).unwrap_err();
    assert!(none.available.contains("linux/arm/v7"), "{none}");

    // amd64 without a variant wins over v3.
    let list = index(DOCKER_LIST);
    assert_eq!(
        select(&list, &wanted("amd64")).map(|d| d.digest.encoded()),
        Ok("b2".repeat(32).as_str())
    );
    assert_eq!(
        select(&list, &wanted("arm64"))
            .map(|d| d.platform.as_ref().and_then(|p| p.variant.clone())),
        Ok(Some("v8".to_owned()))
    );
}

#[test]
fn only_v3_amd64_is_no_match_but_v1_is() {
    let mut list = index(DOCKER_LIST);
    list.manifests.retain(|d| {
        d.platform
            .as_ref()
            .is_some_and(|p| p.variant.as_deref() == Some("v3"))
    });
    assert!(select(&list, &wanted("amd64")).is_err());
    if let Some(p) = list.manifests[0].platform.as_mut() {
        p.variant = Some("v1".to_owned());
    }
    assert!(select(&list, &wanted("amd64")).is_ok());
}

#[test]
fn the_host_is_named_like_oci() {
    let host = Wanted::host();
    assert!(
        ["amd64", "arm64"].contains(&host.architecture.as_str()),
        "{host:?}"
    );
}

#[test]
fn schema1_is_refused_by_body_and_by_header() {
    assert_eq!(parse_manifest(SCHEMA1, None), Err(ManifestError::Schema1));
    assert_eq!(
        parse_manifest(DOCKER_MANIFEST, Some(media::SCHEMA1_SIGNED)),
        Err(ManifestError::Schema1)
    );
}

#[test]
fn foreign_layers_and_unknown_configs_are_refused() {
    let text = String::from_utf8_lossy(DOCKER_MANIFEST).replace(
        media::DOCKER_LAYER_GZIP,
        "application/vnd.docker.image.rootfs.foreign.diff.tar.gzip",
    );
    assert!(matches!(
        parse_manifest(text.as_bytes(), None),
        Err(ManifestError::LayerType(_))
    ));
    let text =
        String::from_utf8_lossy(OCI_MANIFEST).replace(media::OCI_CONFIG, "application/x-unknown");
    assert!(matches!(
        parse_manifest(text.as_bytes(), None),
        Err(ManifestError::ConfigType(_))
    ));
    let unknown = r#"{"schemaVersion": 2, "mediaType": "application/x-other", "manifests": []}"#;
    assert!(matches!(
        parse_manifest(unknown.as_bytes(), None),
        Err(ManifestError::MediaType(_))
    ));
}

fn manifest_with_layers(n: usize, size: u64) -> String {
    let layer = format!(
        r#"{{"mediaType": "{}", "digest": "sha256:{}", "size": {size}}}"#,
        media::OCI_LAYER_GZIP,
        hex('a')
    );
    format!(
        r#"{{"schemaVersion": 2, "config": {{"mediaType": "{}", "digest": "sha256:{}", "size": 10}}, "layers": [{}]}}"#,
        media::OCI_CONFIG,
        hex('b'),
        vec![layer; n].join(",")
    )
}

#[test]
fn limits_are_kept() {
    assert!(parse_manifest(manifest_with_layers(limits::MAX_LAYERS, 1).as_bytes(), None).is_ok());
    assert!(matches!(
        parse_manifest(
            manifest_with_layers(limits::MAX_LAYERS + 1, 1).as_bytes(),
            None
        ),
        Err(ManifestError::Limit(LimitError::Count { .. }))
    ));
    assert!(matches!(
        parse_manifest(
            manifest_with_layers(1, limits::MAX_LAYER + 1).as_bytes(),
            None
        ),
        Err(ManifestError::TooBig { .. })
    ));
    let entry = format!(
        r#"{{"mediaType": "{}", "digest": "sha256:{}", "size": 1}}"#,
        media::OCI_MANIFEST,
        hex('c')
    );
    let big_index = format!(
        r#"{{"schemaVersion": 2, "manifests": [{}]}}"#,
        vec![entry; limits::MAX_INDEX + 1].join(",")
    );
    assert!(matches!(
        parse_manifest(big_index.as_bytes(), None),
        Err(ManifestError::Limit(LimitError::Count { .. }))
    ));
    let mut huge = OCI_MANIFEST.to_vec();
    huge.resize(limits::MAX_MANIFEST + 1, b' ');
    assert!(matches!(
        parse_manifest(&huge, None),
        Err(ManifestError::Limit(LimitError::Size { .. }))
    ));
    let deep = format!(r#"{{"schemaVersion": 2, "x": {}}}"#, "[".repeat(100));
    assert_eq!(
        parse_manifest(deep.as_bytes(), None),
        Err(ManifestError::Limit(LimitError::Depth))
    );
    let negative = manifest_with_layers(1, 1).replace("\"size\": 1}", "\"size\": -1}");
    assert!(matches!(
        parse_manifest(negative.as_bytes(), None),
        Err(ManifestError::Json(_))
    ));
}

#[test]
fn docker_config_with_nulls() {
    let config = parse_config(DOCKER_CONFIG).unwrap();
    assert_eq!(
        (config.os.as_str(), config.architecture.as_str()),
        ("linux", "amd64")
    );
    let run = &config.config;
    assert_eq!(run.user.as_deref(), Some("101"));
    assert_eq!(run.env.len(), 2);
    assert_eq!(
        run.entrypoint.as_deref(),
        Some(&["/docker-entrypoint.sh".to_owned()][..])
    );
    assert_eq!(run.cmd.as_ref().map(Vec::len), Some(3));
    assert!(run.labels.is_empty(), "null labels read as empty");
    assert_eq!(run.stop_signal.as_deref(), Some("SIGQUIT"));
    assert_eq!(config.rootfs.diff_ids.len(), 2);
}

#[test]
fn bad_configs_are_refused() {
    let text = String::from_utf8_lossy(DOCKER_CONFIG).replace("\"layers\"", "\"other\"");
    assert!(matches!(
        parse_config(text.as_bytes()),
        Err(ConfigError::RootFsType(_))
    ));
    let many = vec!["\"A=1\""; limits::MAX_ITEMS + 1].join(",");
    let text = String::from_utf8_lossy(DOCKER_CONFIG).replace("\"APP_VERSION=1.0\"", &many);
    assert!(matches!(
        parse_config(text.as_bytes()),
        Err(ConfigError::Limit(_))
    ));
    let long = format!("\"A={}\"", "x".repeat(limits::MAX_ITEM));
    let text = String::from_utf8_lossy(DOCKER_CONFIG).replace("\"APP_VERSION=1.0\"", &long);
    assert!(matches!(
        parse_config(text.as_bytes()),
        Err(ConfigError::Item { .. })
    ));
    let text = String::from_utf8_lossy(DOCKER_CONFIG).replace("sha256:0101", "sha256:XX01");
    assert!(matches!(
        parse_config(text.as_bytes()),
        Err(ConfigError::Json(_))
    ));
}
