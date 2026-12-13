//! Pulling an image (#69): the manifest (through an index if there is one),
//! the config, then the layers a few at a time, and finally the name.
//!
//! Everything lands in the store only after its digest matched; the name is
//! written last, so a failed pull leaves no name pointing at missing blobs.

use std::sync::Arc;

use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tracing::Instrument;

use super::client::{Client, PullError};
use super::config::Credentials;
use crate::config::parse_config;
use crate::digest::Digest;
use crate::limits;
use crate::manifest::{Parsed, parse_manifest};
use crate::platform::{Wanted, select};
use crate::reference::Reference;
use crate::store::{ImageRecord, Store, read_blob};

/// Layers downloaded at the same time, for one image (as containerd).
pub const CONCURRENT_LAYERS: usize = 3;

impl Client {
    /// Pulls `reference` for `wanted` into `store` and names it there.
    pub async fn pull(
        self: &Arc<Self>,
        reference: &Reference,
        store: &Arc<Store>,
        wanted: &Wanted,
        creds: Option<&Credentials>,
    ) -> Result<ImageRecord, PullError> {
        let span = tracing::info_span!("pull", image = %reference);
        self.pull_inner(reference, store, wanted, creds)
            .instrument(span)
            .await
    }

    async fn pull_inner(
        self: &Arc<Self>,
        reference: &Reference,
        store: &Arc<Store>,
        wanted: &Wanted,
        creds: Option<&Credentials>,
    ) -> Result<ImageRecord, PullError> {
        let target = match (reference.digest(), reference.tag()) {
            (Some(digest), _) => digest.to_string(),
            (None, Some(tag)) => tag.to_owned(),
            (None, None) => crate::reference::DEFAULT_TAG.to_owned(),
        };
        let top = self.fetch_manifest(reference, &target, creds).await?;
        store.put(&top.digest, &top.bytes)?;
        let (manifest_digest, manifest) =
            match parse_manifest(&top.bytes, top.media_type.as_deref())? {
                Parsed::Manifest(manifest) => (top.digest.clone(), manifest),
                Parsed::Index(index) => {
                    let chosen = select(&index, wanted)?;
                    let fetched = self
                        .fetch_manifest(reference, &chosen.digest.to_string(), creds)
                        .await?;
                    store.put(&fetched.digest, &fetched.bytes)?;
                    match parse_manifest(&fetched.bytes, Some(&chosen.media_type))? {
                        Parsed::Manifest(manifest) => (fetched.digest, manifest),
                        Parsed::Index(_) => {
                            return Err(PullError::Shape("image manifest under the index"));
                        }
                    }
                }
            };
        tracing::info!(manifest = %manifest_digest, layers = manifest.layers.len(), "resolved");

        let config = &manifest.config;
        self.fetch_blob(reference, &config.digest, config.size, store, creds)
            .await?;
        let bytes = read_blob(store, &config.digest, limits::MAX_CONFIG as u64)?;
        let image = parse_config(&bytes)?;
        if image.rootfs.diff_ids.len() != manifest.layers.len() {
            return Err(PullError::Shape("one diff_id per layer"));
        }

        let permits = Arc::new(Semaphore::new(CONCURRENT_LAYERS));
        let mut downloads = JoinSet::new();
        for layer in &manifest.layers {
            // The semaphore is never closed.
            let permit = Arc::clone(&permits)
                .acquire_owned()
                .await
                .map_err(|_| PullError::Shape("a download slot"))?;
            let client = Arc::clone(self);
            let store = Arc::clone(store);
            let reference = reference.clone();
            let creds = creds.cloned();
            let (digest, size): (Digest, u64) = (layer.digest.clone(), layer.size);
            downloads.spawn(
                async move {
                    let _permit = permit;
                    client
                        .fetch_blob(&reference, &digest, size, &store, creds.as_ref())
                        .await
                }
                .in_current_span(),
            );
            // A failure already seen stops the pull early.
            while let Some(done) = downloads.try_join_next() {
                finished(done)?;
            }
        }
        while let Some(done) = downloads.join_next().await {
            finished(done)?;
        }

        let record = ImageRecord {
            reference: reference.to_string(),
            top: top.digest,
            top_media_type: top.media_type.unwrap_or_default(),
            manifest: manifest_digest,
            config: config.digest.clone(),
        };
        store.set_ref(reference, record.clone())?;
        tracing::info!("pulled");
        Ok(record)
    }
}

fn finished(done: Result<Result<(), PullError>, tokio::task::JoinError>) -> Result<(), PullError> {
    match done {
        Ok(result) => result,
        Err(e) => Err(PullError::Unavailable {
            what: "a layer".to_owned(),
            reasons: e.to_string(),
        }),
    }
}
