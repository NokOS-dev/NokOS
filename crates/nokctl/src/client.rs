//! Connection to a node: mTLS, limits and errors.

use std::error::Error as _;
use std::fs::File;
use std::future::Future;
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use nok_api::v1::management_service_client::ManagementServiceClient;
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Endpoint, Identity};
use tonic::{Code, Status};

use crate::node::Node;

/// Far larger than any real certificate chain.
const MAX_FILE: u64 = 64 * 1024;
/// Every message of this API is far smaller.
const MAX_MESSAGE: usize = 64 * 1024;
const MAX_HEADERS: u32 = 16 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// For one answer, or for one line of past logs.
pub const ANSWER_TIMEOUT: Duration = Duration::from_secs(15);
/// Notices a node that disappears while following its logs.
const KEEPALIVE: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub struct Paths {
    /// CA that signed the node certificate.
    pub ca: PathBuf,
    pub cert: PathBuf,
    pub key: PathBuf,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Usage(String),
    #[error("cannot read {path}: {source}")]
    Read { path: PathBuf, source: io::Error },
    #[error("cannot use the certificate files: {0}")]
    Certificate(String),
    #[error("cannot connect to {node}: {reason}")]
    Connect { node: Node, reason: String },
    #[error("no answer within {} seconds", .0.as_secs())]
    Timeout(Duration),
    #[error("the connection failed: {0}")]
    Connection(String),
    #[error("the node refused the request: {0}")]
    Refused(String),
    #[error("the node reported an error ({code:?}): {message}")]
    Node { code: Code, message: String },
    #[error("the node sent more lines than requested")]
    TooManyLines,
    #[error("cannot write the output: {0}")]
    Output(io::Error),
    #[error("{0}. The node may still carry out the request")]
    Uncertain(Box<Error>),
}

impl Error {
    /// Documented in docs/development.md.
    pub fn exit_code(&self) -> u8 {
        match self {
            Error::Node { .. } | Error::TooManyLines | Error::Output(_) => 1,
            Error::Usage(_) | Error::Read { .. } | Error::Certificate(_) => 2,
            Error::Connect { .. } | Error::Connection(_) => 3,
            Error::Refused(_) => 4,
            Error::Timeout(_) => 5,
            Error::Uncertain(inner) => inner.exit_code(),
        }
    }

    /// For a request that changes the node: after these errors it is unknown
    /// whether the node received it.
    pub fn of_change(self) -> Self {
        match self {
            Error::Timeout(_) | Error::Connection(_) => Error::Uncertain(Box::new(self)),
            other => other,
        }
    }
}

impl From<Status> for Error {
    fn from(status: Status) -> Self {
        // A status with a source was made by this client, not sent by the node.
        if status.source().is_some() {
            return Error::Connection(chain(&status));
        }
        match status.code() {
            Code::Unauthenticated | Code::PermissionDenied => {
                Error::Refused(status.message().to_owned())
            }
            code => Error::Node {
                code,
                message: status.message().to_owned(),
            },
        }
    }
}

/// The error and its causes, without repeating the same text.
fn chain(error: &dyn std::error::Error) -> String {
    let mut out = error.to_string();
    let mut next = error.source();
    while let Some(cause) = next {
        let text = cause.to_string();
        if !out.contains(&text) {
            out = format!("{out}: {text}");
        }
        next = cause.source();
    }
    out
}

/// Explains the most likely cause when rustls cannot read a private key.
fn key_hint(error: &str) -> String {
    if !error.contains("failed to parse private key") {
        return error.to_owned();
    }
    format!(
        "{error}. An EC key made by LibreSSL (the openssl of macOS) is refused \
         about once in 256 keys; make a new key, preferably with OpenSSL 3"
    )
}

/// Connects with mTLS. Only `paths.ca` is trusted, and the node certificate must
/// be valid for the host name or address in `node`.
pub async fn connect(
    node: &Node,
    paths: &Paths,
) -> Result<ManagementServiceClient<Channel>, Error> {
    let ca = read(&paths.ca, false)?;
    let cert = read(&paths.cert, false)?;
    let key = read(&paths.key, true)?;
    let tls = ClientTlsConfig::new()
        .domain_name(&node.host)
        .ca_certificate(Certificate::from_pem(ca))
        .identity(Identity::from_pem(cert, key));
    let endpoint = Endpoint::from_shared(node.url())
        .map_err(|e| Error::Usage(chain(&e)))?
        .connect_timeout(CONNECT_TIMEOUT)
        .http2_keep_alive_interval(KEEPALIVE)
        .keep_alive_timeout(KEEPALIVE)
        .http2_max_header_list_size(MAX_HEADERS)
        .tls_config(tls)
        .map_err(|e| Error::Certificate(key_hint(&chain(&e))))?;
    // `connect_timeout` does not cover the TLS handshake.
    let connecting = tokio::time::timeout(CONNECT_TIMEOUT, endpoint.connect());
    let channel = match connecting.await {
        Ok(Ok(channel)) => channel,
        Ok(Err(e)) => {
            return Err(Error::Connect {
                node: node.clone(),
                reason: chain(&e),
            });
        }
        Err(_) => return Err(Error::Timeout(CONNECT_TIMEOUT)),
    };
    Ok(ManagementServiceClient::new(channel).max_decoding_message_size(MAX_MESSAGE))
}

/// Waits for an answer, at most [`ANSWER_TIMEOUT`].
pub async fn answer<T>(request: impl Future<Output = Result<T, Status>>) -> Result<T, Error> {
    match tokio::time::timeout(ANSWER_TIMEOUT, request).await {
        Ok(result) => Ok(result?),
        Err(_) => Err(Error::Timeout(ANSWER_TIMEOUT)),
    }
}

fn read(path: &Path, private: bool) -> Result<Vec<u8>, Error> {
    let error = |source| Error::Read {
        path: path.to_owned(),
        source,
    };
    let file = File::open(path).map_err(error)?;
    // Checked on the open file, so it cannot be swapped in between.
    if private && file.metadata().map_err(error)?.mode() & 0o077 != 0 {
        return Err(Error::Certificate(format!(
            "{} must be readable by its owner only (chmod 600)",
            path.display()
        )));
    }
    let mut data = Vec::new();
    file.take(MAX_FILE + 1)
        .read_to_end(&mut data)
        .map_err(error)?;
    if data.len() as u64 > MAX_FILE {
        return Err(Error::Certificate(format!(
            "{} is larger than {MAX_FILE} bytes",
            path.display()
        )));
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_from_the_node_and_the_connection_differ() {
        let error = Error::from(Status::permission_denied("no"));
        assert_eq!(error.exit_code(), 4);
        let error = Error::from(Status::unavailable("kernel log"));
        assert_eq!(error.exit_code(), 1);
        let lost = Status::from_error(Box::new(io::Error::other("lost")));
        assert_eq!(Error::from(lost).exit_code(), 3);
    }

    #[test]
    fn hint_is_added_only_for_key_errors() {
        let key = "failed to parse private key as RSA, ECDSA, or EdDSA";
        assert!(key_hint(key).contains("LibreSSL"));
        assert_eq!(key_hint("no certificate"), "no certificate");
    }

    #[test]
    fn only_lost_changes_are_uncertain() {
        let lost = Error::Connection("lost".into()).of_change();
        assert!(matches!(lost, Error::Uncertain(_)));
        assert_eq!(lost.exit_code(), 3);
        assert_eq!(Error::Timeout(ANSWER_TIMEOUT).of_change().exit_code(), 5);
        let refused = Error::Refused("no".into()).of_change();
        assert!(matches!(refused, Error::Refused(_)));
    }
}
