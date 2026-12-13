//! Tokens, basic authentication and redirects against the fake registry.

mod support;

use std::sync::Arc;

use nok_config::Secret;
use nok_image::platform::Wanted;
use nok_image::reference::Reference;
use nok_image::registry::client::Client;
use nok_image::registry::config::Credentials;
use nok_image::store::Store;
use support::{Auth, Registry, Route, TOKEN, TempDir, TestImage, settings};

fn creds(user: &str, password: &str) -> Credentials {
    Credentials {
        username: user.to_owned(),
        password: Secret::new(password.to_owned()),
    }
}

fn name(registry: &Registry) -> Reference {
    Reference::parse(&format!("{}/team/app:latest", registry.host)).unwrap()
}

#[tokio::test]
async fn bearer_tokens_are_fetched_with_the_scope_and_reused() {
    let registry = Registry::start(true).await;
    registry.publish("team/app", &TestImage::new(&[b"a", b"b"]));
    registry.auth(Auth::Bearer {
        user: Some(("robot".to_owned(), "s3cret".to_owned())),
    });
    let dir = TempDir::new("bearer");
    let store = Arc::new(Store::open(&dir.0).unwrap());
    let (config, roots) = settings(&[]);
    let client = Arc::new(Client::new(config, roots).unwrap());

    // Without credentials the token endpoint refuses.
    let err = client
        .pull(&name(&registry), &store, &Wanted::host(), None)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("token endpoint answered 401"),
        "{err}"
    );

    let robot = creds("robot", "s3cret");
    client
        .pull(&name(&registry), &store, &Wanted::host(), Some(&robot))
        .await
        .unwrap();
    let seen = registry.seen();
    let tokens: Vec<_> = seen.iter().filter(|s| s.path == "/token").collect();
    let granted = tokens.iter().filter(|s| s.authorization.is_some()).count();
    assert_eq!(granted, 1, "one token for the whole pull: {tokens:?}");
    let asked = tokens.last().unwrap();
    assert!(asked.query.contains("service=fake"), "{}", asked.query);
    assert!(
        asked.query.contains("scope=repository%3Ateam%2Fapp%3Apull"),
        "{}",
        asked.query
    );
    let with_token = seen
        .iter()
        .filter(|s| s.authorization.as_deref() == Some(&format!("Bearer {TOKEN}")))
        .count();
    assert!(with_token >= 4, "manifests and blobs carry the token");
}

#[tokio::test]
async fn basic_authentication() {
    let registry = Registry::start(true).await;
    registry.publish("team/app", &TestImage::new(&[b"a"]));
    registry.auth(Auth::Basic {
        user: "u".to_owned(),
        password: "p".to_owned(),
    });
    let dir = TempDir::new("basic");
    let store = Arc::new(Store::open(&dir.0).unwrap());
    let (mut config, roots) = settings(&[]);
    let err = Arc::new(Client::new(config.clone(), roots.clone()).unwrap())
        .pull(&name(&registry), &store, &Wanted::host(), None)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("user name and password"), "{err}");

    // From the settings, by host.
    config.auth.insert(registry.host.clone(), creds("u", "p"));
    let client = Arc::new(Client::new(config, roots).unwrap());
    client
        .pull(&name(&registry), &store, &Wanted::host(), None)
        .await
        .unwrap();
}

#[tokio::test]
async fn redirects_to_another_host_carry_no_authorization() {
    let registry = Registry::start(true).await;
    let cdn = Registry::start(true).await;
    let image = TestImage::new(&[b"redirected layer"]);
    registry.publish("team/app", &image);
    registry.auth(Auth::Bearer { user: None });
    let (layer, bytes) = image.layers[0].clone();
    registry.route(
        &format!("/v2/team/app/blobs/{layer}"),
        Route::Redirect(format!(
            "{}/cdn/{}?signature=abc",
            cdn.url(),
            layer.encoded()
        )),
    );
    cdn.route(
        &format!("/cdn/{}", layer.encoded()),
        Route::Ok {
            body: bytes,
            content_type: None,
            digest: None,
        },
    );
    let dir = TempDir::new("redirect");
    let store = Arc::new(Store::open(&dir.0).unwrap());
    let (config, roots) = settings(&[]);
    let client = Arc::new(Client::new(config, roots).unwrap());
    client
        .pull(&name(&registry), &store, &Wanted::host(), None)
        .await
        .unwrap();
    assert!(store.contains(&layer));
    let at_cdn = cdn.seen();
    assert_eq!(at_cdn.len(), 1);
    assert_eq!(
        at_cdn[0].authorization, None,
        "the token stays with the registry"
    );
    assert_eq!(at_cdn[0].query, "signature=abc");
}

#[tokio::test]
async fn redirects_down_to_plain_http_are_refused() {
    let registry = Registry::start(true).await;
    let plain = Registry::start(false).await;
    let image = TestImage::new(&[b"x"]);
    registry.publish("team/app", &image);
    let (layer, _) = image.layers[0].clone();
    registry.route(
        &format!("/v2/team/app/blobs/{layer}"),
        Route::Redirect(format!("{}/cdn/x", plain.url())),
    );
    let dir = TempDir::new("downgrade");
    let store = Arc::new(Store::open(&dir.0).unwrap());
    let (config, roots) = settings(&[]);
    let client = Arc::new(Client::new(config, roots).unwrap());
    let err = client
        .pull(&name(&registry), &store, &Wanted::host(), None)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("non-HTTPS"), "{err}");
    assert!(plain.seen().is_empty());
    assert!(store.get_ref(&name(&registry)).unwrap().is_none());
}
