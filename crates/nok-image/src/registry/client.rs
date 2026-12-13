//! Talking to registries (#69): retries and mirrors, and fetching manifests
//! and blobs, checked against their digests.

use std::collections::HashMap;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use http::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, RETRY_AFTER};
use http::{HeaderMap, HeaderValue, Response, StatusCode, Uri};
use hyper::body::Incoming;
use nok_config::Secret;
use rustls::RootCertStore;

use super::auth;
use super::config::{ConfigError, Credentials, Endpoint, RegistryConfig};
use super::http::{HttpError, Transport, read_body, stream_body};
use crate::digest::{Algorithm, Digest};
use crate::limits;
use crate::reference::Reference;
use crate::store::{Store, StoreError};

/// Every manifest and index type NokOS reads, for `Accept`.
pub const MANIFEST_ACCEPT: &str = "application/vnd.oci.image.index.v1+json, \
    application/vnd.oci.image.manifest.v1+json, \
    application/vnd.docker.distribution.manifest.list.v2+json, \
    application/vnd.docker.distribution.manifest.v2+json";
/// Tries per endpoint for errors that may pass (network, 5xx, 429).
pub const ATTEMPTS: u32 = 3;
const FIRST_BACKOFF: Duration = Duration::from_secs(1);

#[derive(Debug, thiserror::Error)]
pub enum PullError {
    #[error(transparent)]
    Config(#[from] ConfigError),
    #[error(transparent)]
    Http(#[from] HttpError),
    #[error("{0} not found")]
    NotFound(String),
    #[error("could not get {what}: {reasons}")]
    Unavailable { what: String, reasons: String },
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Manifest(#[from] crate::manifest::ManifestError),
    #[error(transparent)]
    ImageConfig(#[from] crate::config::ConfigError),
    #[error(transparent)]
    Platform(#[from] crate::platform::NoMatch),
    #[error("the image's manifest gives no {0}")]
    Shape(&'static str),
}

/// Why one endpoint did not give what was asked.
enum Miss {
    NotFound,
    /// May pass: retry after the delay, or the backoff.
    Retry(Option<Duration>, String),
    /// Will not pass here; try the next endpoint.
    Fail(String),
}

/// A manifest or index as the registry gave it.
#[derive(Debug, Clone)]
pub struct Fetched {
    pub digest: Digest,
    pub media_type: Option<String>,
    pub bytes: Vec<u8>,
}

#[derive(Debug)]
pub struct Client {
    pub(super) config: RegistryConfig,
    transport: Transport,
    /// One download at a time per blob.
    pub(super) in_flight: Mutex<HashMap<Digest, Arc<tokio::sync::Mutex<()>>>>,
}

impl Client {
    pub fn new(config: RegistryConfig, roots: RootCertStore) -> Result<Self, PullError> {
        Ok(Self {
            config,
            transport: Transport::new(roots)?,
            in_flight: Mutex::new(HashMap::new()),
        })
    }

    /// Fetches a manifest or index by tag or digest, trying mirrors first.
    pub async fn fetch_manifest(
        &self,
        reference: &Reference,
        target: &str,
        creds: Option<&Credentials>,
    ) -> Result<Fetched, PullError> {
        let expected = Digest::parse(target).ok();
        let path = format!("manifests/{target}");
        let mut reasons = Vec::new();
        for endpoint in self.config.endpoints(reference.registry())? {
            let response = match self
                .get(reference, &endpoint, &path, Some(MANIFEST_ACCEPT), creds)
                .await
            {
                Ok(response) => response,
                Err(Miss::NotFound) if !endpoint.mirror => {
                    return Err(PullError::NotFound(format!(
                        "{}:{target}",
                        reference.name()
                    )));
                }
                Err(miss) => {
                    reasons.push(describe(&endpoint, miss));
                    continue;
                }
            };
            let header = |name: &str| {
                response
                    .headers()
                    .get(name)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned)
            };
            let media_type = header(CONTENT_TYPE.as_str());
            let announced = header("docker-content-digest").and_then(|d| Digest::parse(&d).ok());
            let bytes = match read_body(response.into_body(), limits::MAX_MANIFEST).await {
                Ok(bytes) => bytes,
                Err(e) => {
                    reasons.push(format!("{endpoint}: {e}"));
                    continue;
                }
            };
            let algorithm = expected
                .as_ref()
                .map_or(Algorithm::Sha256, Digest::algorithm);
            let digest = Digest::of(algorithm, &bytes);
            let wrong = match (&expected, &announced) {
                (Some(want), _) => want != &digest,
                (None, Some(said)) if said.algorithm() == digest.algorithm() => said != &digest,
                _ => false,
            };
            if wrong {
                reasons.push(format!(
                    "{endpoint}: manifest content does not match its digest"
                ));
                continue;
            }
            return Ok(Fetched {
                digest,
                media_type,
                bytes,
            });
        }
        Err(PullError::Unavailable {
            what: format!("{}:{target}", reference.name()),
            reasons: reasons.join("; "),
        })
    }

    /// Stores the blob `digest` of `size` bytes unless it is there already.
    pub async fn fetch_blob(
        &self,
        reference: &Reference,
        digest: &Digest,
        size: u64,
        store: &Store,
        creds: Option<&Credentials>,
    ) -> Result<(), PullError> {
        let lock = {
            let mut in_flight = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
            in_flight.entry(digest.clone()).or_default().clone()
        };
        let _guard = lock.lock().await;
        if store.contains(digest) {
            return Ok(());
        }
        let path = format!("blobs/{digest}");
        let mut reasons = Vec::new();
        for endpoint in self.config.endpoints(reference.registry())? {
            let response = match self.get(reference, &endpoint, &path, None, creds).await {
                Ok(response) => response,
                Err(miss) => {
                    reasons.push(describe(&endpoint, miss));
                    continue;
                }
            };
            let mut ingest = store.ingest(digest, size)?;
            let streamed = stream_body(response.into_body(), |chunk| ingest.write_all(chunk)).await;
            let result = match streamed {
                Ok(_) => ingest.commit().map_err(|e| e.to_string()),
                Err(e) => Err(e.to_string()),
            };
            match result {
                Ok(()) => return Ok(()),
                Err(why) => {
                    tracing::warn!(%digest, %endpoint, "blob refused: {why}");
                    reasons.push(format!("{endpoint}: {why}"));
                }
            }
        }
        Err(PullError::Unavailable {
            what: digest.to_string(),
            reasons: reasons.join("; "),
        })
    }

    /// `GET /v2/<repository>/<path>` on one endpoint, with retries.
    async fn get(
        &self,
        reference: &Reference,
        endpoint: &Endpoint,
        path: &str,
        accept: Option<&str>,
        creds: Option<&Credentials>,
    ) -> Result<Response<Incoming>, Miss> {
        let creds = if endpoint.mirror {
            self.config.credentials(reference.registry(), endpoint)
        } else {
            creds.or_else(|| self.config.credentials(reference.registry(), endpoint))
        };
        let mut backoff = FIRST_BACKOFF;
        let mut last = String::new();
        for attempt in 1..=ATTEMPTS {
            match self
                .get_once(reference, endpoint, path, accept, creds)
                .await
            {
                Err(Miss::Retry(delay, why)) if attempt < ATTEMPTS => {
                    tracing::debug!(%endpoint, attempt, "retrying: {why}");
                    tokio::time::sleep(delay.unwrap_or(backoff)).await;
                    backoff = backoff.saturating_mul(2);
                    last = why;
                }
                Err(Miss::Retry(_, why)) => return Err(Miss::Fail(why)),
                other => return other,
            }
        }
        Err(Miss::Fail(last))
    }

    /// One request; on 401, once more with the user name and password.
    async fn get_once(
        &self,
        reference: &Reference,
        endpoint: &Endpoint,
        path: &str,
        accept: Option<&str>,
        creds: Option<&Credentials>,
    ) -> Result<Response<Incoming>, Miss> {
        let url: Uri = format!("{endpoint}/v2/{}/{path}", reference.repository())
            .parse()
            .map_err(|e| Miss::Fail(format!("URL: {e}")))?;
        let mut authorization: Option<Secret> = None;
        loop {
            let mut headers = HeaderMap::new();
            if let Some(accept) = accept {
                headers.insert(
                    ACCEPT,
                    HeaderValue::from_str(accept).map_err(|e| Miss::Fail(e.to_string()))?,
                );
            }
            if let Some(value) = &authorization {
                let mut value = HeaderValue::from_str(value.expose())
                    .map_err(|_| Miss::Fail("bad credentials".to_owned()))?;
                value.set_sensitive(true);
                headers.insert(AUTHORIZATION, value);
            }
            let response = self
                .transport
                .get(&url, &headers)
                .await
                .map_err(|e| Miss::Retry(None, e.to_string()))?;
            let status = response.status();
            if status.is_success() {
                return Ok(response);
            }
            match status {
                StatusCode::UNAUTHORIZED if authorization.is_none() => match creds {
                    Some(c) => authorization = Some(auth::basic(&c.username, &c.password)),
                    None => return Err(Miss::Fail("401 unauthorized".to_owned())),
                },
                StatusCode::NOT_FOUND => return Err(Miss::NotFound),
                StatusCode::TOO_MANY_REQUESTS => {
                    let delay = response
                        .headers()
                        .get(RETRY_AFTER)
                        .and_then(|v| v.to_str().ok())
                        .and_then(auth::parse_retry_after);
                    return Err(Miss::Retry(delay, "429 too many requests".to_owned()));
                }
                s if s.is_server_error() => return Err(Miss::Retry(None, s.to_string())),
                s => return Err(Miss::Fail(s.to_string())),
            }
        }
    }
}

fn describe(endpoint: &Endpoint, miss: Miss) -> String {
    match miss {
        Miss::NotFound => format!("{endpoint}: not found"),
        Miss::Retry(_, why) | Miss::Fail(why) => format!("{endpoint}: {why}"),
    }
}
