//! Mirrors, retries, time limits and size limits against the fake registry.

mod support;

use std::sync::Arc;
use std::time::Instant;

use nok_image::limits;
use nok_image::platform::Wanted;
use nok_image::reference::Reference;
use nok_image::registry::client::{Client, PullError};
use nok_image::store::Store;
use support::{Registry, Route, TempDir, TestImage, settings};

fn name(registry: &Registry) -> Reference {
    Reference::parse(&format!("{}/lib/app:latest", registry.host)).unwrap()
}

fn store(dir: &TempDir) -> Arc<Store> {
    Arc::new(Store::open(&dir.0).unwrap())
}

#[tokio::test]
async fn mirrors_are_tried_first_and_their_misses_fall_through() {
    let upstream = Registry::start(true).await;
    let empty = Registry::start(true).await;
    let liar = Registry::start(false).await;
    let image = TestImage::new(&[b"one", b"two"]);
    upstream.publish("lib/app", &image);
    // The second mirror has the image, but one layer is wrong.
    liar.publish("lib/app", &image);
    let (layer, _) = image.layers[1].clone();
    liar.route(
        &format!("/v2/lib/app/blobs/{layer}"),
        Route::Ok {
            body: b"tampered".to_vec(),
            content_type: None,
            digest: None,
        },
    );
    let (mut config, roots) = settings(&[&liar]);
    config
        .mirrors
        .insert(upstream.host.clone(), vec![empty.url(), liar.url()]);
    let dir = TempDir::new("mirrors");
    let store = store(&dir);
    let client = Arc::new(Client::new(config, roots).unwrap());
    let record = client
        .pull(&name(&upstream), &store, &Wanted::host(), None)
        .await
        .unwrap();
    assert_eq!(record.manifest, image.manifest_digest);
    assert!(store.contains(&layer), "the good copy came from upstream");
    assert!(!empty.seen().is_empty(), "the first mirror was asked");
    let upstream_blobs: Vec<_> = upstream
        .seen()
        .iter()
        .filter(|s| s.path.contains("/blobs/"))
        .map(|s| s.path.clone())
        .collect();
    assert_eq!(upstream_blobs, [format!("/v2/lib/app/blobs/{layer}")]);
}

#[tokio::test]
async fn plain_http_needs_the_host_listed_as_insecure() {
    let plain = Registry::start(false).await;
    plain.publish("lib/app", &TestImage::new(&[b"x"]));
    let dir = TempDir::new("plain");
    let (config, roots) = settings(&[]);
    let err = Arc::new(Client::new(config, roots).unwrap())
        .pull(&name(&plain), &store(&dir), &Wanted::host(), None)
        .await
        .unwrap_err();
    assert!(
        matches!(err, PullError::Unavailable { .. }),
        "HTTPS to a plain server: {err}"
    );
    let (config, roots) = settings(&[&plain]);
    Arc::new(Client::new(config, roots).unwrap())
        .pull(&name(&plain), &store(&dir), &Wanted::host(), None)
        .await
        .unwrap();
}

#[tokio::test]
async fn server_errors_are_retried() {
    let registry = Registry::start(true).await;
    let image = TestImage::new(&[b"x"]);
    registry.publish("lib/app", &image);
    let path = "/v2/lib/app/manifests/latest".to_owned();
    let index = support::Route::Ok {
        body: image.index.clone(),
        content_type: Some(support::INDEX.to_owned()),
        digest: Some(image.index_digest.to_string()),
    };
    registry.route(&path, Route::FailThen(2, Box::new(index)));
    let dir = TempDir::new("retry");
    let (config, roots) = settings(&[]);
    Arc::new(Client::new(config, roots).unwrap())
        .pull(&name(&registry), &store(&dir), &Wanted::host(), None)
        .await
        .unwrap();
    let tries = registry.seen().iter().filter(|s| s.path == path).count();
    assert_eq!(tries, 3);

    // Three failures in a row are too many.
    registry.route(&path, Route::FailThen(3, Box::new(Route::Status(200))));
    let dir = TempDir::new("retry-out");
    let (config, roots) = settings(&[]);
    let err = Arc::new(Client::new(config, roots).unwrap())
        .pull(&name(&registry), &store(&dir), &Wanted::host(), None)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("503"), "{err}");
}

#[tokio::test]
async fn a_stalled_body_is_cut_off() {
    let registry = Registry::start(true).await;
    let image = TestImage::new(&[b"a layer that never finishes"]);
    registry.publish("lib/app", &image);
    let (layer, _) = image.layers[0].clone();
    registry.route(
        &format!("/v2/lib/app/blobs/{layer}"),
        Route::Stall(b"a layer".to_vec()),
    );
    let dir = TempDir::new("stall");
    let store = store(&dir);
    let (config, roots) = settings(&[]);
    let started = Instant::now();
    let err = Arc::new(Client::new(config, roots).unwrap())
        .pull(&name(&registry), &store, &Wanted::host(), None)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("timed out"), "{err}");
    assert!(started.elapsed().as_secs() < 10, "{:?}", started.elapsed());
    assert!(!store.contains(&layer));
    assert!(store.get_ref(&name(&registry)).unwrap().is_none());
}

#[tokio::test]
async fn oversized_answers_are_refused() {
    let registry = Registry::start(true).await;
    let image = TestImage::new(&[b"small"]);
    registry.publish("lib/app", &image);
    let (layer, _) = image.layers[0].clone();
    // More bytes than the manifest says.
    registry.route(
        &format!("/v2/lib/app/blobs/{layer}"),
        Route::Ok {
            body: b"small but longer".to_vec(),
            content_type: None,
            digest: None,
        },
    );
    let dir = TempDir::new("big-blob");
    let (config, roots) = settings(&[]);
    let client = Arc::new(Client::new(config, roots).unwrap());
    let err = client
        .pull(&name(&registry), &store(&dir), &Wanted::host(), None)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("larger than"), "{err}");

    registry.route(
        "/v2/lib/app/manifests/latest",
        Route::Ok {
            body: vec![b' '; limits::MAX_MANIFEST + 1],
            content_type: Some(support::INDEX.to_owned()),
            digest: None,
        },
    );
    let err = client
        .pull(&name(&registry), &store(&dir), &Wanted::host(), None)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("larger than"), "{err}");
}

#[tokio::test]
async fn a_manifest_that_does_not_match_its_digest_is_refused() {
    let registry = Registry::start(true).await;
    let image = TestImage::new(&[b"x"]);
    registry.publish("lib/app", &image);
    registry.route(
        "/v2/lib/app/manifests/latest",
        Route::Ok {
            body: image.index.clone(),
            content_type: Some(support::INDEX.to_owned()),
            digest: Some(image.manifest_digest.to_string()),
        },
    );
    let dir = TempDir::new("digest-header");
    let (config, roots) = settings(&[]);
    let err = Arc::new(Client::new(config, roots).unwrap())
        .pull(&name(&registry), &store(&dir), &Wanted::host(), None)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("does not match"), "{err}");
}
