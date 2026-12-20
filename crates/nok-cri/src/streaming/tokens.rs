//! One-time tokens of the streaming URLs (ADR-018): random, short-lived,
//! removed on first use. A token is a capability to run a command in a
//! container, so it is never logged.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// How long a token may wait for its connection. Kubelet connects at once.
pub const LIFETIME: Duration = Duration::from_secs(60);
/// Tokens waiting at once; more are refused.
pub const MAX_PENDING: usize = 256;
/// Random bytes in a token (hex in the URL).
const TOKEN_BYTES: usize = 16;

/// What `Exec` asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecRequest {
    pub container_id: String,
    pub cmd: Vec<String>,
    pub tty: bool,
    pub stdin: bool,
    pub stdout: bool,
    pub stderr: bool,
}

/// What `Attach` asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachRequest {
    pub container_id: String,
    pub tty: bool,
    pub stdin: bool,
    pub stdout: bool,
    pub stderr: bool,
}

/// What a token stands for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    Exec(ExecRequest),
    Attach(AttachRequest),
    PortForward { sandbox_id: String, ports: Vec<u16> },
}

impl Request {
    /// The URL path segment of this kind of request.
    pub fn kind(&self) -> &'static str {
        match self {
            Request::Exec(_) => "exec",
            Request::Attach(_) => "attach",
            Request::PortForward { .. } => "portforward",
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum TokenError {
    #[error("{MAX_PENDING} streaming requests are already waiting")]
    Full,
    #[error("random token: {0}")]
    Random(#[from] io::Error),
}

/// The tokens not used yet.
#[derive(Debug, Default)]
pub struct Tokens {
    pending: Mutex<HashMap<String, (Instant, Request)>>,
}

impl Tokens {
    pub fn new() -> Self {
        Self::default()
    }

    /// Keeps `request` under a new token and returns the token.
    pub fn insert(&self, request: Request) -> Result<String, TokenError> {
        self.insert_at(request, Instant::now(), random_token()?)
    }

    fn insert_at(
        &self,
        request: Request,
        now: Instant,
        token: String,
    ) -> Result<String, TokenError> {
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        pending.retain(|_, (made, _)| now.duration_since(*made) < LIFETIME);
        if pending.len() >= MAX_PENDING {
            return Err(TokenError::Full);
        }
        pending.insert(token.clone(), (now, request));
        Ok(token)
    }

    /// Takes the request of `token`: `None` if it is unknown, used or
    /// expired.
    pub fn take(&self, token: &str) -> Option<Request> {
        self.take_at(token, Instant::now())
    }

    fn take_at(&self, token: &str, now: Instant) -> Option<Request> {
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        let (made, request) = pending.remove(token)?;
        (now.duration_since(made) < LIFETIME).then_some(request)
    }
}

/// [`TOKEN_BYTES`] from the kernel's random source, in hex.
fn random_token() -> io::Result<String> {
    let mut raw = [0u8; TOKEN_BYTES];
    File::open("/dev/urandom")?.read_exact(&mut raw)?;
    Ok(raw.iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn forward() -> Request {
        Request::PortForward {
            sandbox_id: "pod".to_owned(),
            ports: vec![80],
        }
    }

    #[test]
    fn a_token_works_once() {
        let tokens = Tokens::new();
        let token = tokens.insert(forward()).unwrap();
        assert_eq!(token.len(), 2 * TOKEN_BYTES);
        assert!(token.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(tokens.take(&token), Some(forward()));
        assert_eq!(tokens.take(&token), None);
        assert_eq!(tokens.take("unknown"), None);
    }

    #[test]
    fn tokens_differ() {
        let tokens = Tokens::new();
        let a = tokens.insert(forward()).unwrap();
        let b = tokens.insert(forward()).unwrap();
        assert_ne!(a, b);
    }

    #[test]
    fn tokens_expire() {
        let tokens = Tokens::new();
        let start = Instant::now();
        let token = tokens.insert_at(forward(), start, "t".into()).unwrap();
        assert_eq!(tokens.take_at(&token, start + LIFETIME), None);
    }

    #[test]
    fn waiting_tokens_are_limited_until_they_expire() {
        let tokens = Tokens::new();
        let start = Instant::now();
        for n in 0..MAX_PENDING {
            tokens.insert_at(forward(), start, n.to_string()).unwrap();
        }
        assert!(matches!(
            tokens.insert_at(forward(), start, "one more".into()),
            Err(TokenError::Full)
        ));
        let later = start + LIFETIME;
        assert!(tokens.insert_at(forward(), later, "later".into()).is_ok());
        assert_eq!(tokens.take_at("later", later), Some(forward()));
    }
}
