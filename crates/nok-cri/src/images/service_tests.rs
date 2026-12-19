use std::fs;

use nok_image::digest::Algorithm;
use nok_image::registry::config::RegistryConfig;
use nok_image::registry::http::roots_from;
use nok_image::unpack::apply::Options;

use super::*;
use crate::v1::{AuthConfig, ImageFilter, ImageSpec};

struct Setup {
    dir: PathBuf,
    images: Images,
}

impl Drop for Setup {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn setup(name: &str) -> Setup {
    let dir = std::env::temp_dir().join(format!("nok-cri-images-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let store = Store::open(dir.join("images")).unwrap();
    let layers = Layers::open(&store, Options { owners: false }).unwrap();
    let client = Client::new(RegistryConfig::default(), roots_from(Vec::new())).unwrap();
    let images = Images::new(
        Arc::new(store),
        Arc::new(layers),
        Arc::new(client),
        dir.join("containers"),
    );
    Setup { dir, images }
}

/// Stores an image without layers whose config says `user`, under `names`.
fn put_image(images: &Images, user: &str, names: &[&str]) -> Digest {
    let store = &images.inner.store;
    let config = format!(
        r#"{{"architecture":"amd64","os":"linux","config":{{"User":"{user}"}},"rootfs":{{"type":"layers","diff_ids":[]}}}}"#
    );
    let config_digest = Digest::of(Algorithm::Sha256, config.as_bytes());
    let manifest = format!(
        r#"{{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"{config_digest}","size":{}}},"layers":[]}}"#,
        config.len()
    );
    let manifest_digest = Digest::of(Algorithm::Sha256, manifest.as_bytes());
    store.put(&config_digest, config.as_bytes()).unwrap();
    store.put(&manifest_digest, manifest.as_bytes()).unwrap();
    for name in names {
        let record = ImageRecord {
            reference: String::new(),
            top: manifest_digest.clone(),
            top_media_type: "application/vnd.oci.image.manifest.v1+json".to_owned(),
            manifest: manifest_digest.clone(),
            config: config_digest.clone(),
        };
        store
            .set_ref(&Reference::parse(name).unwrap(), record)
            .unwrap();
    }
    config_digest
}

fn spec(image: &str) -> Option<ImageSpec> {
    Some(ImageSpec {
        image: image.to_owned(),
        ..ImageSpec::default()
    })
}

async fn list(images: &Images, filter: Option<&str>) -> Vec<Image> {
    let filter = filter.map(|f| ImageFilter { image: spec(f) });
    images
        .list_images(Request::new(ListImagesRequest { filter }))
        .await
        .unwrap()
        .into_inner()
        .images
}

async fn status(images: &Images, image: &str) -> ImageStatusResponse {
    images
        .image_status(Request::new(ImageStatusRequest {
            image: spec(image),
            verbose: true,
        }))
        .await
        .unwrap()
        .into_inner()
}

#[tokio::test]
async fn list_and_status_show_stored_images() {
    let s = setup("list");
    assert!(list(&s.images, None).await.is_empty());
    let app = put_image(
        &s.images,
        "1000",
        &["example.test/app:1", "example.test/app:2"],
    );
    let web = put_image(&s.images, "www", &["nginx"]);

    let all = list(&s.images, None).await;
    assert_eq!(all.len(), 2);
    let filtered = list(&s.images, Some("nginx")).await;
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].id, web.to_string());
    assert_eq!(filtered[0].username, "www");
    assert!(list(&s.images, Some("redis")).await.is_empty());

    let found = status(&s.images, "example.test/app:2").await;
    let image = found.image.unwrap();
    assert_eq!(image.id, app.to_string());
    assert_eq!(
        image.repo_tags,
        ["example.test/app:1", "example.test/app:2"]
    );
    assert_eq!(image.uid.unwrap().value, 1000);
    assert!(found.info["info"].contains("example.test/app:1"));
    // An image that is not there is no error.
    assert!(status(&s.images, "redis").await.image.is_none());
}

#[tokio::test]
async fn remove_forgets_every_name_and_collects() {
    let s = setup("remove");
    let app = put_image(&s.images, "", &["example.test/app:1", "example.test/app:2"]);
    let kept = put_image(&s.images, "0", &["nginx"]);
    s.images
        .remove_image(Request::new(RemoveImageRequest {
            image: spec(&app.encoded()[..12]),
        }))
        .await
        .unwrap();
    let left = list(&s.images, None).await;
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].id, kept.to_string());
    assert!(!s.images.inner.store.contains(&app));
    assert!(s.images.inner.store.contains(&kept));
    // Removing it again, or something never there, is fine.
    for image in [app.to_string(), "redis".to_owned()] {
        s.images
            .remove_image(Request::new(RemoveImageRequest {
                image: spec(&image),
            }))
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn image_fs_info_reports_the_store() {
    let s = setup("fsinfo");
    put_image(&s.images, "", &["nginx"]);
    let info = s
        .images
        .image_fs_info(Request::new(ImageFsInfoRequest {}))
        .await
        .unwrap()
        .into_inner();
    assert!(info.container_filesystems.is_empty());
    let [fs] = info.image_filesystems.as_slice() else {
        panic!("one image file system");
    };
    assert_eq!(
        fs.fs_id.as_ref().unwrap().mountpoint,
        s.dir.join("images").display().to_string()
    );
    assert!(fs.used_bytes.as_ref().unwrap().value > 0);
    assert!(fs.inodes_used.as_ref().unwrap().value > 5);
    assert!(fs.timestamp > 0);
}

#[tokio::test]
async fn pull_refuses_bad_requests_before_the_network() {
    let s = setup("pull");
    let pull = |image: &str, auth: Option<AuthConfig>| PullImageRequest {
        image: spec(image),
        auth,
        sandbox_config: None,
    };
    for request in [
        pull("", None),
        pull("Bad Name", None),
        pull(
            "example.test/app:1",
            Some(AuthConfig {
                registry_token: "token".to_owned(),
                ..AuthConfig::default()
            }),
        ),
    ] {
        let error = s
            .images
            .pull_image(Request::new(request))
            .await
            .expect_err("refused");
        assert_eq!(error.code(), tonic::Code::InvalidArgument, "{error}");
    }
}
