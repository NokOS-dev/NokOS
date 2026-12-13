//! HTTP for the registry client: one HTTP/1.1 connection per request, over
//! TLS unless the host is configured as insecure (#69).
//!
//! Every step has a time limit: connecting, the response head, and each
//! piece of the body (a server that stops sending is cut off). Body reads
//! have a size limit.

use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::{HeaderMap, Request, Response, Uri};
use http_body_util::{BodyExt, Empty};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use rustls::{ClientConfig, RootCertStore};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, ServerName};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;

/// The system CA bundle in the root file system (#69 decision 2).
pub const CA_BUNDLE: &str = "/etc/ssl/certs/ca-certificates.crt";
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub const HEADER_TIMEOUT: Duration = Duration::from_secs(30);
/// Longest wait for the next piece of a body.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// Largest CA bundle read.
const MAX_BUNDLE: u64 = 4 << 20;
/// HTTP/1 read buffer, which also bounds the response head.
const MAX_HEAD: usize = 64 << 10;

#[derive(Debug, thiserror::Error)]
pub enum HttpError {
    #[error("bad URL: {0}")]
    Url(String),
    #[error("connect to {host}: {source}")]
    Connect {
        host: String,
        #[source]
        source: io::Error,
    },
    #[error("{0} timed out")]
    Timeout(&'static str),
    #[error("TLS with {host}: {reason}")]
    Tls { host: String, reason: String },
    #[error("HTTP: {0}")]
    Http(String),
    #[error("response body larger than {0} bytes")]
    TooLarge(usize),
    #[error("writing the body: {0}")]
    Sink(io::Error),
    #[error("CA certificates: {0}")]
    Roots(String),
}

/// The certificates in a PEM bundle, plus `extra`.
pub fn load_roots(
    path: &Path,
    extra: &[CertificateDer<'static>],
) -> Result<RootCertStore, HttpError> {
    use std::io::Read;
    let file = std::fs::File::open(path)
        .map_err(|e| HttpError::Roots(format!("{}: {e}", path.display())))?;
    let mut bytes = Vec::new();
    file.take(MAX_BUNDLE)
        .read_to_end(&mut bytes)
        .map_err(|e| HttpError::Roots(format!("{}: {e}", path.display())))?;
    let found = CertificateDer::pem_slice_iter(&bytes).filter_map(Result::ok);
    let roots = roots_from(found.chain(extra.iter().cloned()));
    if roots.is_empty() {
        return Err(HttpError::Roots(format!(
            "no certificate in {}",
            path.display()
        )));
    }
    Ok(roots)
}

/// A trust store of `certs`; ones that cannot be used are skipped.
pub fn roots_from(certs: impl IntoIterator<Item = CertificateDer<'static>>) -> RootCertStore {
    let mut roots = RootCertStore::empty();
    roots.add_parsable_certificates(certs);
    roots
}

#[derive(Clone)]
pub struct Transport {
    tls: TlsConnector,
}

impl std::fmt::Debug for Transport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Transport").finish_non_exhaustive()
    }
}

impl Transport {
    pub fn new(roots: RootCertStore) -> Result<Self, HttpError> {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| HttpError::Roots(e.to_string()))?
            .with_root_certificates(roots)
            .with_no_client_auth();
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Self {
            tls: TlsConnector::from(Arc::new(config)),
        })
    }

    /// Sends `GET url` and waits for the response head.
    pub async fn get(
        &self,
        url: &Uri,
        headers: &HeaderMap,
    ) -> Result<Response<Incoming>, HttpError> {
        let authority = url
            .authority()
            .ok_or_else(|| HttpError::Url("no host".to_owned()))?
            .clone();
        let host = authority
            .host()
            .trim_start_matches('[')
            .trim_end_matches(']');
        let https = match url.scheme_str() {
            Some("https") => true,
            Some("http") => false,
            other => return Err(HttpError::Url(format!("scheme {other:?}"))),
        };
        let port = authority.port_u16().unwrap_or(if https { 443 } else { 80 });
        let path = url.path_and_query().map_or("/", |p| p.as_str());
        let mut request = Request::get(path)
            .header(http::header::HOST, authority.as_str())
            .header(
                http::header::USER_AGENT,
                concat!("nokos/", env!("CARGO_PKG_VERSION")),
            )
            .body(Empty::<Bytes>::new())
            .map_err(|e| HttpError::Url(e.to_string()))?;
        request.headers_mut().extend(headers.clone());

        let tcp = timeout(CONNECT_TIMEOUT, TcpStream::connect((host, port)))
            .await
            .map_err(|_| HttpError::Timeout("connecting"))?
            .map_err(|source| HttpError::Connect {
                host: authority.to_string(),
                source,
            })?;
        if !https {
            return send(TokioIo::new(tcp), request).await;
        }
        let name = ServerName::try_from(host.to_owned()).map_err(|e| HttpError::Tls {
            host: host.to_owned(),
            reason: e.to_string(),
        })?;
        let tls = timeout(CONNECT_TIMEOUT, self.tls.connect(name, tcp))
            .await
            .map_err(|_| HttpError::Timeout("TLS handshake"))?
            .map_err(|e| HttpError::Tls {
                host: host.to_owned(),
                reason: e.to_string(),
            })?;
        send(TokioIo::new(tls), request).await
    }
}

async fn send<T>(io: T, request: Request<Empty<Bytes>>) -> Result<Response<Incoming>, HttpError>
where
    T: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static,
{
    let (mut sender, connection) = hyper::client::conn::http1::Builder::new()
        .max_buf_size(MAX_HEAD)
        .handshake(io)
        .await
        .map_err(|e| HttpError::Http(e.to_string()))?;
    // Drives the connection; ends with it.
    tokio::spawn(async move {
        let _ = connection.await;
    });
    timeout(HEADER_TIMEOUT, sender.send_request(request))
        .await
        .map_err(|_| HttpError::Timeout("waiting for the response"))?
        .map_err(|e| HttpError::Http(e.to_string()))
}

/// The next piece of `body`, or `None` at its end.
async fn next_chunk(body: &mut Incoming) -> Result<Option<Bytes>, HttpError> {
    loop {
        let frame = timeout(IDLE_TIMEOUT, body.frame())
            .await
            .map_err(|_| HttpError::Timeout("reading the body"))?;
        match frame {
            None => return Ok(None),
            Some(Err(e)) => return Err(HttpError::Http(e.to_string())),
            Some(Ok(frame)) => {
                if let Ok(data) = frame.into_data() {
                    return Ok(Some(data));
                }
                // Trailers: skip.
            }
        }
    }
}

/// The whole body, if it is at most `max` bytes.
pub async fn read_body(mut body: Incoming, max: usize) -> Result<Vec<u8>, HttpError> {
    let mut bytes = Vec::new();
    while let Some(chunk) = next_chunk(&mut body).await? {
        if bytes.len().saturating_add(chunk.len()) > max {
            return Err(HttpError::TooLarge(max));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// Hands each piece of `body` to `sink`; returns the bytes passed on.
pub async fn stream_body(
    mut body: Incoming,
    mut sink: impl FnMut(&[u8]) -> io::Result<()>,
) -> Result<u64, HttpError> {
    let mut total = 0u64;
    while let Some(chunk) = next_chunk(&mut body).await? {
        sink(&chunk).map_err(HttpError::Sink)?;
        total = total.saturating_add(u64::try_from(chunk.len()).unwrap_or(u64::MAX));
    }
    Ok(total)
}
