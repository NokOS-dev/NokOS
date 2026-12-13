//! What registries say about authentication (#69): `WWW-Authenticate`
//! challenges, token responses and `Retry-After`. All come from the network,
//! so these parsers never panic and are fuzzing entry points (WBS 2.7).

use std::time::Duration;

use base64::Engine;
use nok_config::Secret;
use serde::Deserialize;

/// Longest `WWW-Authenticate` value read.
pub const MAX_CHALLENGE: usize = 8 << 10;
/// Largest token response read.
pub const MAX_TOKEN_RESPONSE: usize = 64 << 10;
/// Token lifetime when the registry gives none, and the shortest one used
/// (distribution token spec).
pub const MIN_TOKEN_LIFE: Duration = Duration::from_secs(60);
/// Longest token lifetime trusted.
pub const MAX_TOKEN_LIFE: Duration = Duration::from_secs(24 * 3600);
/// Longest `Retry-After` honoured.
pub const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Challenge {
    /// Get a token from `realm`, then ask again with it.
    Bearer {
        realm: String,
        service: Option<String>,
        scope: Option<String>,
    },
    /// Ask again with a user name and password.
    Basic,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AuthError {
    #[error("WWW-Authenticate is longer than {MAX_CHALLENGE} bytes")]
    TooLong,
    #[error("WWW-Authenticate scheme {0:?} is not supported (Bearer, Basic)")]
    Scheme(String),
    #[error("WWW-Authenticate is malformed: {0}")]
    Malformed(&'static str),
    #[error("a Bearer challenge needs a realm")]
    NoRealm,
    #[error("token response: {0}")]
    Token(String),
}

/// Parses one challenge: `Bearer realm="…",service="…",scope="…"` or
/// `Basic realm="…"`. Scheme and parameter names ignore case; values may be
/// quoted, with `\` escapes.
pub fn parse_challenge(header: &str) -> Result<Challenge, AuthError> {
    if header.len() > MAX_CHALLENGE {
        return Err(AuthError::TooLong);
    }
    let header = header.trim();
    let (scheme, rest) = header.split_once(' ').unwrap_or((header, ""));
    let known = scheme.eq_ignore_ascii_case("bearer") || scheme.eq_ignore_ascii_case("basic");
    if !known {
        return Err(AuthError::Scheme(scheme.chars().take(32).collect()));
    }
    let params = parse_params(rest)?;
    let get = |name: &str| {
        params
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
    };
    if scheme.eq_ignore_ascii_case("bearer") {
        let realm = get("realm")
            .filter(|r| !r.is_empty())
            .ok_or(AuthError::NoRealm)?;
        Ok(Challenge::Bearer {
            realm,
            service: get("service"),
            scope: get("scope"),
        })
    } else if scheme.eq_ignore_ascii_case("basic") {
        Ok(Challenge::Basic)
    } else {
        Err(AuthError::Scheme(scheme.chars().take(32).collect()))
    }
}

/// `name=value` pairs separated by commas.
fn parse_params(text: &str) -> Result<Vec<(String, String)>, AuthError> {
    let mut params = Vec::new();
    let mut chars = text.chars().peekable();
    loop {
        while chars.peek().is_some_and(|c| *c == ',' || c.is_whitespace()) {
            chars.next();
        }
        if chars.peek().is_none() {
            return Ok(params);
        }
        let mut name = String::new();
        while let Some(c) = chars.next_if(|c| *c != '=' && *c != ',' && !c.is_whitespace()) {
            name.push(c);
        }
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        if chars.next() != Some('=') || name.is_empty() {
            return Err(AuthError::Malformed("expected name=value"));
        }
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        let mut value = String::new();
        if chars.next_if_eq(&'"').is_some() {
            loop {
                match chars.next() {
                    Some('"') => break,
                    Some('\\') => {
                        value.push(chars.next().ok_or(AuthError::Malformed("open escape"))?)
                    }
                    Some(c) => value.push(c),
                    None => return Err(AuthError::Malformed("open quote")),
                }
            }
        } else {
            while let Some(c) = chars.next_if(|c| *c != ',' && !c.is_whitespace()) {
                value.push(c);
            }
        }
        params.push((name, value));
    }
}

/// A token from a token endpoint.
#[derive(Debug, Clone)]
pub struct Token {
    pub value: Secret,
    pub lifetime: Duration,
}

#[derive(Deserialize)]
struct RawToken {
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    access_token: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
}

/// Parses `{"token": "…", "expires_in": 300}` (`access_token` also read).
pub fn parse_token(bytes: &[u8]) -> Result<Token, AuthError> {
    if bytes.len() > MAX_TOKEN_RESPONSE {
        return Err(AuthError::Token(format!(
            "larger than {MAX_TOKEN_RESPONSE} bytes"
        )));
    }
    crate::limits::check_depth(bytes).map_err(|e| AuthError::Token(e.to_string()))?;
    let raw: RawToken =
        serde_json::from_slice(bytes).map_err(|e| AuthError::Token(e.to_string()))?;
    let value = raw
        .token
        .filter(|t| !t.is_empty())
        .or(raw.access_token.filter(|t| !t.is_empty()))
        .ok_or_else(|| AuthError::Token("no token".to_owned()))?;
    let lifetime = raw
        .expires_in
        .map_or(MIN_TOKEN_LIFE, Duration::from_secs)
        .clamp(MIN_TOKEN_LIFE, MAX_TOKEN_LIFE);
    Ok(Token {
        value: Secret::new(value),
        lifetime,
    })
}

/// `Retry-After` in seconds, at most [`MAX_RETRY_AFTER`]. Dates are ignored.
pub fn parse_retry_after(value: &str) -> Option<Duration> {
    let seconds: u64 = value.trim().parse().ok()?;
    Some(Duration::from_secs(seconds).min(MAX_RETRY_AFTER))
}

/// The `Authorization` value for a user name and password.
pub fn basic(username: &str, password: &Secret) -> Secret {
    let pair = format!("{username}:{}", password.expose());
    Secret::new(format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(pair)
    ))
}
