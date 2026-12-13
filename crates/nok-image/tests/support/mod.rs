//! A fake registry for the client tests: hyper on 127.0.0.1, plain or TLS
//! with the test certificates in `fixtures/tls`. No test reaches the network.

#![allow(dead_code)]

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use http::{Request, Response, StatusCode};
use hyper::body::{Body, Frame, Incoming};
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use nok_image::digest::{Algorithm, Digest};
use nok_image::platform::Wanted;
use nok_image::registry::config::RegistryConfig;
use nok_image::registry::http::{Timeouts, roots_from};
use rustls::RootCertStore;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

pub const CA: &[u8] = include_bytes!("../fixtures/tls/ca.crt");
const CERT: &[u8] = include_bytes!("../fixtures/tls/server.crt");
const KEY: &[u8] = include_bytes!("../fixtures/tls/server.key");

/// What a path answers.
#[derive(Debug, Clone)]
pub enum Route {
    Ok {
        body: Vec<u8>,
        content_type: Option<String>,
        digest: Option<String>,
    },
    Redirect(String),
    Status(u16),
    /// Sends these bytes, then nothing more.
    Stall(Vec<u8>),
    /// Answers 503 this many times, then the route.
    FailThen(u32, Box<Route>),
}

/// What the registry asks for.
#[derive(Debug, Clone)]
pub enum Auth {
    None,
    /// Tokens from its own `/token`, given to anyone or only for this
    /// user name and password.
    Bearer {
        user: Option<(String, String)>,
    },
    Basic {
        user: String,
        password: String,
    },
}

pub const TOKEN: &str = "test-token-7d1f";

/// A request as the registry saw it.
#[derive(Debug, Clone)]
pub struct Seen {
    pub path: String,
    pub query: String,
    pub authorization: Option<String>,
}

#[derive(Debug)]
struct State {
    routes: HashMap<String, Route>,
    auth: Auth,
    seen: Vec<Seen>,
    tls: bool,
    host: String,
}

#[derive(Debug, Clone)]
pub struct Registry {
    pub host: String,
    state: Arc<Mutex<State>>,
}

impl Registry {
    pub async fn start(tls: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr: SocketAddr = listener.local_addr().unwrap();
        let host = format!("127.0.0.1:{}", addr.port());
        let state = Arc::new(Mutex::new(State {
            routes: HashMap::new(),
            auth: Auth::None,
            seen: Vec::new(),
            tls,
            host: host.clone(),
        }));
        let acceptor = tls.then(acceptor);
        let serving = Arc::clone(&state);
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let state = Arc::clone(&serving);
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let service = service_fn(move |request| {
                        let state = Arc::clone(&state);
                        async move { Ok::<_, Infallible>(answer(&state, request)) }
                    });
                    let builder = hyper::server::conn::http1::Builder::new();
                    match acceptor {
                        Some(acceptor) => {
                            if let Ok(stream) = acceptor.accept(stream).await {
                                let _ = builder
                                    .serve_connection(TokioIo::new(stream), service)
                                    .await;
                            }
                        }
                        None => {
                            let _ = builder
                                .serve_connection(TokioIo::new(stream), service)
                                .await;
                        }
                    }
                });
            }
        });
        Self { host, state }
    }

    pub fn url(&self) -> String {
        let scheme = if self.state.lock().unwrap().tls {
            "https"
        } else {
            "http"
        };
        format!("{scheme}://{}", self.host)
    }

    pub fn route(&self, path: &str, route: Route) {
        self.state
            .lock()
            .unwrap()
            .routes
            .insert(path.to_owned(), route);
    }

    pub fn auth(&self, auth: Auth) {
        self.state.lock().unwrap().auth = auth;
    }

    pub fn seen(&self) -> Vec<Seen> {
        self.state.lock().unwrap().seen.clone()
    }

    /// Serves `image` as `<repo>:latest`.
    pub fn publish(&self, repo: &str, image: &TestImage) {
        let ok = |body: &[u8], media: &str, digest: &Digest| Route::Ok {
            body: body.to_vec(),
            content_type: Some(media.to_owned()),
            digest: Some(digest.to_string()),
        };
        let index = ok(&image.index, INDEX, &image.index_digest);
        self.route(&format!("/v2/{repo}/manifests/latest"), index.clone());
        self.route(
            &format!("/v2/{repo}/manifests/{}", image.index_digest),
            index,
        );
        self.route(
            &format!("/v2/{repo}/manifests/{}", image.manifest_digest),
            ok(&image.manifest, MANIFEST, &image.manifest_digest),
        );
        for (digest, bytes) in image.blobs() {
            self.route(
                &format!("/v2/{repo}/blobs/{digest}"),
                Route::Ok {
                    body: bytes.clone(),
                    content_type: None,
                    digest: None,
                },
            );
        }
    }
}

fn acceptor() -> TlsAcceptor {
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(CERT)
        .map(Result::unwrap)
        .collect();
    let key = PrivateKeyDer::from_pem_slice(KEY).unwrap();
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .unwrap();
    TlsAcceptor::from(Arc::new(config))
}

/// The body of an answer: all at once, or some bytes and then a stall.
pub enum TestBody {
    Full(Option<Bytes>),
    Stall(Option<Bytes>),
}

impl Body for TestBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        match self.get_mut() {
            TestBody::Full(data) => Poll::Ready(data.take().map(|d| Ok(Frame::data(d)))),
            TestBody::Stall(data) => match data.take() {
                Some(d) => Poll::Ready(Some(Ok(Frame::data(d)))),
                None => Poll::Pending,
            },
        }
    }
}

fn reply(status: StatusCode, body: &[u8]) -> Response<TestBody> {
    let mut response = Response::new(TestBody::Full(Some(Bytes::copy_from_slice(body))));
    *response.status_mut() = status;
    response
}

fn answer(state: &Mutex<State>, request: Request<Incoming>) -> Response<TestBody> {
    let mut state = state.lock().unwrap();
    let path = request.uri().path().to_owned();
    let query = request.uri().query().unwrap_or_default().to_owned();
    let authorization = request
        .headers()
        .get(http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    state.seen.push(Seen {
        path: path.clone(),
        query: query.clone(),
        authorization: authorization.clone(),
    });
    let scheme = if state.tls { "https" } else { "http" };

    if path == "/token" {
        let allowed = match &state.auth {
            Auth::Bearer { user: Some((u, p)) } => {
                let pair = base64_basic(u, p);
                authorization.as_deref() == Some(pair.as_str())
            }
            _ => true,
        };
        return if allowed {
            reply(
                StatusCode::OK,
                format!("{{\"token\": \"{TOKEN}\", \"expires_in\": 300}}").as_bytes(),
            )
        } else {
            reply(StatusCode::UNAUTHORIZED, b"")
        };
    }
    if path.starts_with("/v2/") {
        let repo = path
            .trim_start_matches("/v2/")
            .split("/manifests/")
            .next()
            .and_then(|p| p.split("/blobs/").next())
            .unwrap_or_default()
            .to_owned();
        let challenge = match &state.auth {
            Auth::None => None,
            Auth::Bearer { .. } => (authorization.as_deref() != Some(&format!("Bearer {TOKEN}"))).then(|| {
                format!(
                    "Bearer realm=\"{scheme}://{}/token\",service=\"fake\",scope=\"repository:{repo}:pull\"",
                    state.host
                )
            }),
            Auth::Basic { user, password } => (authorization.as_deref()
                != Some(base64_basic(user, password).as_str()))
            .then(|| "Basic realm=\"fake\"".to_owned()),
        };
        if let Some(challenge) = challenge {
            let mut response = reply(StatusCode::UNAUTHORIZED, b"");
            response
                .headers_mut()
                .insert(http::header::WWW_AUTHENTICATE, challenge.parse().unwrap());
            return response;
        }
    }
    let Some(route) = state.routes.get_mut(&path) else {
        return reply(StatusCode::NOT_FOUND, b"");
    };
    if let Route::FailThen(left, then) = route {
        if *left > 0 {
            *left -= 1;
            return reply(StatusCode::SERVICE_UNAVAILABLE, b"");
        }
        *route = (**then).clone();
    }
    match route.clone() {
        Route::Ok {
            body,
            content_type,
            digest,
        } => {
            let mut response = reply(StatusCode::OK, &body);
            if let Some(t) = content_type {
                response
                    .headers_mut()
                    .insert(http::header::CONTENT_TYPE, t.parse().unwrap());
            }
            if let Some(d) = digest {
                response
                    .headers_mut()
                    .insert("docker-content-digest", d.parse().unwrap());
            }
            response
        }
        Route::Redirect(to) => {
            let mut response = reply(StatusCode::TEMPORARY_REDIRECT, b"");
            response
                .headers_mut()
                .insert(http::header::LOCATION, to.parse().unwrap());
            response
        }
        Route::Status(code) => reply(StatusCode::from_u16(code).unwrap(), b""),
        Route::Stall(first) => Response::new(TestBody::Stall(Some(Bytes::from(first)))),
        Route::FailThen(..) => reply(StatusCode::SERVICE_UNAVAILABLE, b""),
    }
}

fn base64_basic(user: &str, password: &str) -> String {
    use base64::Engine;
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"))
    )
}

pub const INDEX: &str = "application/vnd.oci.image.index.v1+json";
pub const MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";

/// A small image for this machine: an index, a manifest, a config, layers.
#[derive(Debug, Clone)]
pub struct TestImage {
    pub index: Vec<u8>,
    pub index_digest: Digest,
    pub manifest: Vec<u8>,
    pub manifest_digest: Digest,
    pub config: Vec<u8>,
    pub config_digest: Digest,
    pub layers: Vec<(Digest, Vec<u8>)>,
}

impl TestImage {
    pub fn new(layers: &[&[u8]]) -> Self {
        let sha = |b: &[u8]| Digest::of(Algorithm::Sha256, b);
        let layers: Vec<(Digest, Vec<u8>)> = layers.iter().map(|l| (sha(l), l.to_vec())).collect();
        let arch = Wanted::host().architecture;
        let diff_ids: Vec<String> = layers.iter().map(|(d, _)| format!("\"{d}\"")).collect();
        let config = format!(
            r#"{{"architecture":"{arch}","os":"linux","config":{{"Cmd":["/app"]}},"rootfs":{{"type":"layers","diff_ids":[{}]}}}}"#,
            diff_ids.join(",")
        )
        .into_bytes();
        let config_digest = sha(&config);
        let descriptors: Vec<String> = layers
            .iter()
            .map(|(d, b)| {
                format!(
                    r#"{{"mediaType":"application/vnd.oci.image.layer.v1.tar","digest":"{d}","size":{}}}"#,
                    b.len()
                )
            })
            .collect();
        let manifest = format!(
            r#"{{"schemaVersion":2,"mediaType":"{MANIFEST}","config":{{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"{config_digest}","size":{}}},"layers":[{}]}}"#,
            config.len(),
            descriptors.join(",")
        )
        .into_bytes();
        let manifest_digest = sha(&manifest);
        let index = format!(
            r#"{{"schemaVersion":2,"mediaType":"{INDEX}","manifests":[{{"mediaType":"{MANIFEST}","digest":"{manifest_digest}","size":{},"platform":{{"architecture":"{arch}","os":"linux"}}}}]}}"#,
            manifest.len()
        )
        .into_bytes();
        let index_digest = sha(&index);
        Self {
            index,
            index_digest,
            manifest,
            manifest_digest,
            config,
            config_digest,
            layers,
        }
    }

    pub fn blobs(&self) -> Vec<(Digest, Vec<u8>)> {
        let mut blobs = vec![(self.config_digest.clone(), self.config.clone())];
        blobs.extend(self.layers.iter().cloned());
        blobs
    }
}

/// Settings for tests: short time limits, the test CA, and `insecure`.
pub fn settings(insecure: &[&Registry]) -> (RegistryConfig, RootCertStore) {
    let mut config = RegistryConfig {
        timeouts: Timeouts {
            connect: Duration::from_secs(2),
            header: Duration::from_secs(2),
            idle: Duration::from_millis(500),
            first_backoff: Duration::from_millis(10),
        },
        ..RegistryConfig::default()
    };
    for r in insecure {
        config.insecure.insert(r.host.clone());
    }
    let roots = roots_from(CertificateDer::pem_slice_iter(CA).map(Result::unwrap));
    (config, roots)
}

/// A fresh directory for a store, removed when dropped.
pub struct TempDir(pub std::path::PathBuf);

impl TempDir {
    pub fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("nok-registry-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
