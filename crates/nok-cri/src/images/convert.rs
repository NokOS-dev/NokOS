//! Pure parts of the image RPCs: kubelet's credentials, finding an image by
//! what a client typed, and the CRI `Image` of stored names. No I/O, so that
//! WBS 3.13 can fuzz them.

use std::collections::BTreeMap;

use base64::Engine;
use nok_config::Secret;
use nok_image::config::ImageConfig;
use nok_image::digest::Digest;
use nok_image::manifest::ImageManifest;
use nok_image::reference::Reference;
use nok_image::registry::config::Credentials;
use nok_image::store::ImageRecord;

use crate::v1::{AuthConfig, Image, ImageSpec, Int64Value};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConvertError {
    #[error("credentials: the auth field is not base64 of user:password")]
    Auth,
    #[error("credentials: only a user name and password are supported, not tokens")]
    Token,
    #[error("no image given")]
    Empty,
    #[error("image ID prefix {0} is ambiguous")]
    Ambiguous(String),
}

/// kubelet's credentials for the image's registry: a user name and password,
/// or `auth` (base64 of `user:password`). Tokens alone are refused rather
/// than dropped, so that a private pull never goes out without them.
pub fn credentials(auth: Option<&AuthConfig>) -> Result<Option<Credentials>, ConvertError> {
    let Some(auth) = auth else {
        return Ok(None);
    };
    if !auth.username.is_empty() {
        return Ok(Some(Credentials {
            username: auth.username.clone(),
            password: Secret::new(auth.password.clone()),
        }));
    }
    if !auth.auth.is_empty() {
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(auth.auth.trim())
            .map_err(|_| ConvertError::Auth)?;
        let text = String::from_utf8(decoded).map_err(|_| ConvertError::Auth)?;
        let (username, password) = text.split_once(':').ok_or(ConvertError::Auth)?;
        if username.is_empty() {
            return Err(ConvertError::Auth);
        }
        return Ok(Some(Credentials {
            username: username.to_owned(),
            password: Secret::new(password.to_owned()),
        }));
    }
    if !auth.identity_token.is_empty() || !auth.registry_token.is_empty() {
        return Err(ConvertError::Token);
    }
    Ok(None)
}

/// The image ID (its config digest) that `query` names among `records`:
/// a full ID, a name (`nginx`, `nginx@sha256:…` by the digest the registry
/// gave), or a unique prefix of the hexadecimal ID.
pub fn resolve(query: &str, records: &[ImageRecord]) -> Result<Option<Digest>, ConvertError> {
    let query = query.trim();
    if query.is_empty() {
        return Err(ConvertError::Empty);
    }
    if let Ok(id) = Digest::parse(query)
        && let Some(record) = records.iter().find(|r| r.config == id)
    {
        return Ok(Some(record.config.clone()));
    }
    if let Ok(reference) = Reference::parse(query) {
        let full = reference.to_string();
        if let Some(record) = records.iter().find(|r| r.reference == full) {
            return Ok(Some(record.config.clone()));
        }
        if let Some(digest) = reference.digest() {
            let name = reference.name();
            let by_digest = records.iter().find(|r| {
                &r.top == digest && Reference::parse(&r.reference).is_ok_and(|r| r.name() == name)
            });
            if let Some(record) = by_digest {
                return Ok(Some(record.config.clone()));
            }
        }
    }
    let hex = query.strip_prefix("sha256:").unwrap_or(query);
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(None);
    }
    let mut found: Vec<&Digest> = records
        .iter()
        .map(|r| &r.config)
        .filter(|id| id.encoded().starts_with(hex))
        .collect();
    found.sort();
    found.dedup();
    match found.as_slice() {
        [] => Ok(None),
        [id] => Ok(Some((*id).clone())),
        _ => Err(ConvertError::Ambiguous(query.to_owned())),
    }
}

/// The names of `records` by the image ID they point at.
pub fn group(records: Vec<ImageRecord>) -> BTreeMap<Digest, Vec<ImageRecord>> {
    let mut images: BTreeMap<Digest, Vec<ImageRecord>> = BTreeMap::new();
    for record in records {
        images
            .entry(record.config.clone())
            .or_default()
            .push(record);
    }
    images
}

/// The CRI image of one ID: its names, the registry digests, the size of
/// its config and compressed layers, and the user it runs as.
pub fn describe(
    id: &Digest,
    records: &[ImageRecord],
    config: &ImageConfig,
    manifest: &ImageManifest,
) -> Image {
    let mut repo_tags = Vec::new();
    let mut repo_digests = Vec::new();
    for record in records {
        let Ok(reference) = Reference::parse(&record.reference) else {
            continue;
        };
        if let Some(tag) = reference.tag() {
            repo_tags.push(format!("{}:{tag}", reference.name()));
        }
        repo_digests.push(format!("{}@{}", reference.name(), record.top));
    }
    repo_tags.sort();
    repo_tags.dedup();
    repo_digests.sort();
    repo_digests.dedup();
    let size = manifest
        .layers
        .iter()
        .fold(manifest.config.size, |sum, layer| {
            sum.saturating_add(layer.size)
        });
    let (uid, username) = user(config.config.user.as_deref());
    Image {
        id: id.to_string(),
        repo_tags,
        repo_digests,
        size,
        uid,
        username,
        spec: Some(ImageSpec {
            image: id.to_string(),
            ..ImageSpec::default()
        }),
        pinned: false,
    }
}

/// The image's `User` as kubelet wants it: a number is a UID, anything else
/// a user name. The group after `:` does not matter here.
pub fn user(user: Option<&str>) -> (Option<Int64Value>, String) {
    let name = user.unwrap_or_default();
    let name = name.split_once(':').map_or(name, |(user, _)| user);
    if name.is_empty() {
        return (None, String::new());
    }
    match name.parse::<i64>() {
        Ok(value) => (Some(Int64Value { value }), String::new()),
        Err(_) => (None, name.to_owned()),
    }
}

#[cfg(test)]
#[path = "convert_tests.rs"]
mod tests;
