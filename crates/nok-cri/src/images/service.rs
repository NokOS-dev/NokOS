//! The image service: pulls into nok-image's store and unpacks, lists and
//! removes names, collects what nothing uses and reports disk use.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use nok_image::config::parse_config;
use nok_image::digest::Digest;
use nok_image::gc;
use nok_image::limits;
use nok_image::manifest::{Parsed, parse_manifest};
use nok_image::platform::Wanted;
use nok_image::reference::Reference;
use nok_image::registry::client::{Client, PullError};
use nok_image::store::{ImageRecord, Store, read_blob};
use nok_image::unpack::layers::Layers;
use tokio::sync::Semaphore;
use tonic::{Request, Response, Status};

use super::convert::{self, ConvertError};
use super::usage::{self, Usage};
use crate::v1::image_service_server::ImageService;
use crate::v1::{
    FilesystemIdentifier, FilesystemUsage, Image, ImageFsInfoRequest, ImageFsInfoResponse,
    ImageStatusRequest, ImageStatusResponse, ListImagesRequest, ListImagesResponse,
    PullImageRequest, PullImageResponse, RemoveImageRequest, RemoveImageResponse, UInt64Value,
};

/// Pulls at once; kubelet pulls one at a time by default.
const MAX_PULLS: usize = 2;
/// How long a disk use measurement is reused; kubelet asks every 10 seconds.
const USAGE_FOR: Duration = Duration::from_secs(30);

/// The CRI image service of nokd.
#[derive(Debug, Clone)]
pub struct Images {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    store: Arc<Store>,
    layers: Arc<Layers>,
    client: Arc<Client>,
    /// Container root filesystems: their layers stay, and their writes count
    /// as image file system use.
    containers: PathBuf,
    pulls: Semaphore,
    usage: Mutex<Option<(Instant, Usage)>>,
}

impl Images {
    /// `store`, `layers` and `client` are shared with everything else in
    /// nokd that pulls or unpacks, so that the GC lock covers them all.
    pub fn new(
        store: Arc<Store>,
        layers: Arc<Layers>,
        client: Arc<Client>,
        containers: impl Into<PathBuf>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                store,
                layers,
                client,
                containers: containers.into(),
                pulls: Semaphore::new(MAX_PULLS),
                usage: Mutex::new(None),
            }),
        }
    }
}

fn invalid(e: ConvertError) -> Status {
    Status::invalid_argument(e.to_string())
}

fn internal(context: &str) -> impl FnOnce(String) -> Status + '_ {
    move |e| Status::internal(format!("{context}: {e}"))
}

fn pull_status(image: &Reference, e: PullError) -> Status {
    let message = format!("pull {image}: {e}");
    match e {
        PullError::NotFound(_) => Status::not_found(message),
        PullError::Platform(_) | PullError::Config(_) => Status::failed_precondition(message),
        _ => Status::unavailable(message),
    }
}

/// Runs blocking work on the store in a blocking thread.
async fn blocking<T: Send + 'static>(
    inner: &Arc<Inner>,
    work: impl FnOnce(&Inner) -> Result<T, Status> + Send + 'static,
) -> Result<T, Status> {
    let inner = Arc::clone(inner);
    tokio::task::spawn_blocking(move || work(&inner))
        .await
        .map_err(|e| Status::internal(format!("image task: {e}")))?
}

impl Inner {
    fn records(&self) -> Result<Vec<ImageRecord>, Status> {
        self.store
            .refs()
            .map_err(|e| internal("image store")(e.to_string()))
    }

    /// The CRI image of `id` from its names.
    fn describe(&self, id: &Digest, records: &[ImageRecord]) -> Result<Image, Status> {
        let first = records
            .first()
            .ok_or_else(|| Status::not_found(format!("image {id} not found")))?;
        let manifest = read_blob(&self.store, &first.manifest, limits::MAX_MANIFEST as u64)
            .map_err(|e| internal("image manifest")(e.to_string()))?;
        let Ok(Parsed::Manifest(manifest)) = parse_manifest(&manifest, None) else {
            return Err(Status::internal(format!(
                "image {id}: its manifest is not an image manifest"
            )));
        };
        let config = read_blob(&self.store, id, limits::MAX_CONFIG as u64)
            .map_err(|e| internal("image config")(e.to_string()))?;
        let config = parse_config(&config).map_err(|e| internal("image config")(e.to_string()))?;
        Ok(convert::describe(id, records, &config, &manifest))
    }

    /// The image and names `query` finds; `None` when it finds none.
    fn find(&self, query: &str) -> Result<Option<(Image, Vec<ImageRecord>)>, Status> {
        let records = self.records()?;
        let Some(id) = convert::resolve(query, &records).map_err(invalid)? else {
            return Ok(None);
        };
        let names: Vec<ImageRecord> = records.into_iter().filter(|r| r.config == id).collect();
        Ok(Some((self.describe(&id, &names)?, names)))
    }

    fn list(&self, filter: Option<&str>) -> Result<Vec<Image>, Status> {
        if let Some(query) = filter {
            return Ok(self
                .find(query)?
                .map(|(image, _)| image)
                .into_iter()
                .collect());
        }
        let mut images = Vec::new();
        for (id, names) in convert::group(self.records()?) {
            match self.describe(&id, &names) {
                Ok(image) => images.push(image),
                // One broken image must not hide the others from kubelet.
                Err(e) => tracing::warn!("image {id}: {}", e.message()),
            }
        }
        Ok(images)
    }

    /// Forgets every name of the image `query` finds, then removes what
    /// nothing uses any more.
    fn remove(&self, query: &str) -> Result<(), Status> {
        let _collecting = self.store.gc_lock().blocking_write();
        let records = self.records()?;
        let Some(id) = convert::resolve(query, &records).map_err(invalid)? else {
            return Ok(());
        };
        for record in records.iter().filter(|r| r.config == id) {
            let reference = Reference::parse(&record.reference)
                .map_err(|e| internal("image name")(e.to_string()))?;
            self.store
                .remove_ref(&reference)
                .map_err(|e| internal("image store")(e.to_string()))?;
        }
        tracing::info!(image = %id, "image removed");
        *self.usage.lock().unwrap_or_else(PoisonError::into_inner) = None;
        match gc::collect(&self.store, &self.layers, &self.containers) {
            Ok(collected) => tracing::info!(
                blobs = collected.blobs.count,
                bytes = collected.blobs.bytes,
                layers = collected.layers.count,
                layers_kept = collected.layers_kept,
                "image garbage collected"
            ),
            // The image is gone; its blobs wait for the next collection.
            Err(e) => tracing::warn!("image garbage collection: {e}"),
        }
        Ok(())
    }

    fn usage(&self) -> Result<Usage, Status> {
        if let Some((at, usage)) = *self.usage.lock().unwrap_or_else(PoisonError::into_inner)
            && at.elapsed() < USAGE_FOR
        {
            return Ok(usage);
        }
        let mut total = Usage::default();
        for root in [self.store.root(), self.containers.as_path()] {
            let part = usage::measure(root)
                .map_err(|e| internal(&root.display().to_string())(e.to_string()))?;
            total.bytes = total.bytes.saturating_add(part.bytes);
            total.inodes = total.inodes.saturating_add(part.inodes);
        }
        *self.usage.lock().unwrap_or_else(PoisonError::into_inner) = Some((Instant::now(), total));
        Ok(total)
    }
}

fn query(spec: Option<&crate::v1::ImageSpec>) -> Result<&str, Status> {
    spec.map(|s| s.image.as_str())
        .filter(|image| !image.is_empty())
        .ok_or_else(|| Status::invalid_argument("no image given"))
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
        .unwrap_or_default()
}

#[tonic::async_trait]
impl ImageService for Images {
    async fn list_images(
        &self,
        request: Request<ListImagesRequest>,
    ) -> Result<Response<ListImagesResponse>, Status> {
        let filter = request
            .into_inner()
            .filter
            .and_then(|f| f.image)
            .map(|spec| spec.image)
            .filter(|image| !image.is_empty());
        let images = blocking(&self.inner, move |inner| inner.list(filter.as_deref())).await?;
        Ok(Response::new(ListImagesResponse { images }))
    }

    async fn image_status(
        &self,
        request: Request<ImageStatusRequest>,
    ) -> Result<Response<ImageStatusResponse>, Status> {
        let request = request.into_inner();
        let query = query(request.image.as_ref())?.to_owned();
        let found = blocking(&self.inner, move |inner| inner.find(&query)).await?;
        let mut info = HashMap::new();
        let image = found.map(|(image, names)| {
            if request.verbose
                && let Ok(json) = serde_json::to_string(&names)
            {
                info.insert("info".to_owned(), json);
            }
            image
        });
        Ok(Response::new(ImageStatusResponse { image, info }))
    }

    async fn pull_image(
        &self,
        request: Request<PullImageRequest>,
    ) -> Result<Response<PullImageResponse>, Status> {
        let request = request.into_inner();
        let text = query(request.image.as_ref())?;
        let image = Reference::parse(text)
            .map_err(|e| Status::invalid_argument(format!("image {text}: {e}")))?;
        let creds = convert::credentials(request.auth.as_ref()).map_err(invalid)?;
        let inner = Arc::clone(&self.inner);
        let _permit = inner
            .pulls
            .acquire()
            .await
            .map_err(|e| Status::internal(e.to_string()))?;
        // Until the layers are unpacked: nothing pulled may be collected.
        let _pulling = inner.store.gc_lock().read().await;
        let record = inner
            .client
            .pull(&image, &inner.store, &Wanted::host(), creds.as_ref())
            .await
            .map_err(|e| pull_status(&image, e))?;
        let image_ref = record.config.to_string();
        blocking(&inner, move |inner| {
            inner
                .layers
                .unpack_image(&inner.store, &record)
                .map(drop)
                .map_err(|e| internal(&format!("unpack {}", record.reference))(e.to_string()))
        })
        .await?;
        *inner.usage.lock().unwrap_or_else(PoisonError::into_inner) = None;
        Ok(Response::new(PullImageResponse { image_ref }))
    }

    async fn remove_image(
        &self,
        request: Request<RemoveImageRequest>,
    ) -> Result<Response<RemoveImageResponse>, Status> {
        let query = query(request.into_inner().image.as_ref())?.to_owned();
        blocking(&self.inner, move |inner| inner.remove(&query)).await?;
        Ok(Response::new(RemoveImageResponse {}))
    }

    async fn image_fs_info(
        &self,
        _request: Request<ImageFsInfoRequest>,
    ) -> Result<Response<ImageFsInfoResponse>, Status> {
        let usage = blocking(&self.inner, Inner::usage).await?;
        // One file system: the STATE partition holds the images and the
        // containers' writes, as containerd reports its snapshot root.
        let filesystem = FilesystemUsage {
            timestamp: now(),
            fs_id: Some(FilesystemIdentifier {
                mountpoint: self.inner.store.root().display().to_string(),
            }),
            used_bytes: Some(UInt64Value { value: usage.bytes }),
            inodes_used: Some(UInt64Value {
                value: usage.inodes,
            }),
        };
        Ok(Response::new(ImageFsInfoResponse {
            image_filesystems: vec![filesystem],
            container_filesystems: Vec::new(),
        }))
    }
}

#[cfg(test)]
#[path = "service_tests.rs"]
mod tests;
