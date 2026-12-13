//! Pulling from a fake registry over TLS (no network, see `support`).

mod support;

use std::sync::Arc;

use nok_image::platform::Wanted;
use nok_image::reference::Reference;
use nok_image::registry::client::{Client, PullError};
use nok_image::registry::http::roots_from;
use nok_image::store::Store;
use support::{Registry, TempDir, TestImage, settings};

fn reference(registry: &Registry, repo: &str) -> Reference {
    Reference::parse(&format!("{}/{repo}:latest", registry.host)).unwrap()
}

#[tokio::test]
async fn an_anonymous_pull_stores_everything_and_names_it() {
    let registry = Registry::start(true).await;
    let image = TestImage::new(&[b"layer one", b"layer two", b"layer three"]);
    registry.publish("lib/app", &image);
    let dir = TempDir::new("anonymous");
    let store = Arc::new(Store::open(&dir.0).unwrap());
    let (config, roots) = settings(&[]);
    let client = Arc::new(Client::new(config, roots).unwrap());

    let name = reference(&registry, "lib/app");
    let record = client
        .pull(&name, &store, &Wanted::host(), None)
        .await
        .unwrap();
    assert_eq!(record.top, image.index_digest);
    assert_eq!(record.manifest, image.manifest_digest);
    assert_eq!(record.config, image.config_digest);
    for (digest, _) in image.blobs() {
        assert!(store.contains(&digest), "{digest}");
    }
    assert!(store.contains(&image.index_digest));
    assert!(store.contains(&image.manifest_digest));
    assert_eq!(
        store.get_ref(&name).unwrap().unwrap().top,
        image.index_digest
    );

    // Pulling again fetches no blob: they are in the store.
    let before = registry.seen().len();
    client
        .pull(&name, &store, &Wanted::host(), None)
        .await
        .unwrap();
    let again: Vec<_> = registry.seen()[before..]
        .iter()
        .filter(|s| s.path.contains("/blobs/"))
        .cloned()
        .collect();
    assert!(again.is_empty(), "{again:?}");
}

#[tokio::test]
async fn an_unknown_certificate_authority_is_refused() {
    let registry = Registry::start(true).await;
    registry.publish("lib/app", &TestImage::new(&[b"x"]));
    let dir = TempDir::new("untrusted");
    let store = Arc::new(Store::open(&dir.0).unwrap());
    let (config, _) = settings(&[]);
    let client = Arc::new(Client::new(config, roots_from([])).unwrap());
    let err = client
        .pull(
            &reference(&registry, "lib/app"),
            &store,
            &Wanted::host(),
            None,
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("TLS"), "{err}");
    assert!(store.refs().unwrap().is_empty());
}

#[tokio::test]
async fn a_missing_image_is_not_found() {
    let registry = Registry::start(true).await;
    let dir = TempDir::new("missing");
    let store = Arc::new(Store::open(&dir.0).unwrap());
    let (config, roots) = settings(&[]);
    let client = Arc::new(Client::new(config, roots).unwrap());
    let err = client
        .pull(
            &reference(&registry, "lib/none"),
            &store,
            &Wanted::host(),
            None,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, PullError::NotFound(_)), "{err}");
}
