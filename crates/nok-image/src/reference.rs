//! Image references: `[registry[:port]/]repository[:tag][@digest]`.
//!
//! Normalized the way Docker and containerd do it: no registry means
//! `docker.io`, a one-part name on `docker.io` gets `library/`, and no tag
//! and no digest means `latest`. `nginx` is `docker.io/library/nginx:latest`.

use std::fmt;

use crate::digest::{Digest, DigestError};

pub const DEFAULT_REGISTRY: &str = "docker.io";
pub const DEFAULT_TAG: &str = "latest";
/// Longest `registry/repository`.
pub const MAX_NAME: usize = 255;
/// Longest tag.
pub const MAX_TAG: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReferenceError {
    #[error("image reference is empty")]
    Empty,
    #[error("image name {0:?} is longer than {MAX_NAME} characters")]
    TooLong(String),
    #[error("registry {0:?} is not a host name with an optional port")]
    Registry(String),
    #[error("repository {0:?}: use lowercase letters, digits and . _ __ - between them")]
    Repository(String),
    #[error("tag {0:?}: use 1 to {MAX_TAG} of A-Z a-z 0-9 _ . -, not starting with . or -")]
    Tag(String),
    #[error(transparent)]
    Digest(#[from] DigestError),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Reference {
    registry: String,
    repository: String,
    tag: Option<String>,
    digest: Option<Digest>,
}

impl Reference {
    pub fn parse(text: &str) -> Result<Self, ReferenceError> {
        if text.is_empty() {
            return Err(ReferenceError::Empty);
        }
        let (rest, digest) = match text.rsplit_once('@') {
            Some((rest, digest)) => (rest, Some(Digest::parse(digest)?)),
            None => (text, None),
        };
        // A tag follows the last ':' after the last '/'; a ':' before that
        // is a registry port.
        let last_slash = rest.rfind('/').map_or(0, |i| i + 1);
        let (name, tag) = match rest.get(last_slash..).and_then(|last| last.rfind(':')) {
            Some(colon) => {
                let at = last_slash + colon;
                (rest.get(..at).unwrap_or(rest), rest.get(at + 1..))
            }
            None => (rest, None),
        };
        if let Some(tag) = tag {
            check_tag(tag)?;
        }
        let (registry, repository) = match name.split_once('/') {
            Some((first, path)) if is_registry(first) => (first.to_owned(), path.to_owned()),
            _ => (DEFAULT_REGISTRY.to_owned(), name.to_owned()),
        };
        let registry = if registry == "index.docker.io" {
            DEFAULT_REGISTRY.to_owned()
        } else {
            registry
        };
        check_registry(&registry)?;
        let repository = if registry == DEFAULT_REGISTRY && !repository.contains('/') {
            format!("library/{repository}")
        } else {
            repository
        };
        check_repository(&repository)?;
        if registry.len() + 1 + repository.len() > MAX_NAME {
            return Err(ReferenceError::TooLong(format!("{registry}/{repository}")));
        }
        let tag = match (tag, &digest) {
            (Some(tag), _) => Some(tag.to_owned()),
            (None, None) => Some(DEFAULT_TAG.to_owned()),
            (None, Some(_)) => None,
        };
        Ok(Self {
            registry,
            repository,
            tag,
            digest,
        })
    }

    pub fn registry(&self) -> &str {
        &self.registry
    }

    pub fn repository(&self) -> &str {
        &self.repository
    }

    pub fn tag(&self) -> Option<&str> {
        self.tag.as_deref()
    }

    pub fn digest(&self) -> Option<&Digest> {
        self.digest.as_ref()
    }

    /// `registry/repository`.
    pub fn name(&self) -> String {
        format!("{}/{}", self.registry, self.repository)
    }
}

impl fmt::Display for Reference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.registry, self.repository)?;
        if let Some(tag) = &self.tag {
            write!(f, ":{tag}")?;
        }
        if let Some(digest) = &self.digest {
            write!(f, "@{digest}")?;
        }
        Ok(())
    }
}

/// The first part of a name is a registry if it looks like a host.
fn is_registry(first: &str) -> bool {
    first.contains('.') || first.contains(':') || first == "localhost"
}

fn check_registry(registry: &str) -> Result<(), ReferenceError> {
    let bad = || ReferenceError::Registry(registry.to_owned());
    let (host, port) = match registry.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (registry, None),
    };
    let host_ok = !host.is_empty()
        && host.split('.').all(|label| {
            !label.is_empty()
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        });
    let port_ok =
        port.is_none_or(|p| !p.is_empty() && p.len() <= 5 && p.bytes().all(|b| b.is_ascii_digit()));
    if host_ok && port_ok {
        Ok(())
    } else {
        Err(bad())
    }
}

/// Path components of lowercase letters and digits, joined inside by `.`,
/// `_`, `__` or one or more `-`.
fn check_repository(repository: &str) -> Result<(), ReferenceError> {
    let component_ok = |c: &str| {
        let bytes = c.as_bytes();
        let alnum = |b: &u8| b.is_ascii_lowercase() || b.is_ascii_digit();
        if !bytes.first().is_some_and(alnum) || !bytes.last().is_some_and(alnum) {
            return false;
        }
        // Between alphanumerics: one '.', one or two '_', or any number of '-'.
        let mut run: Vec<u8> = Vec::new();
        for b in bytes {
            if alnum(b) {
                let ok = matches!(run.as_slice(), [] | [b'.'] | [b'_'] | [b'_', b'_'])
                    || (!run.is_empty() && run.iter().all(|r| *r == b'-'));
                if !ok {
                    return false;
                }
                run.clear();
            } else if matches!(b, b'.' | b'_' | b'-') {
                run.push(*b);
            } else {
                return false;
            }
        }
        true
    };
    if repository.split('/').all(component_ok) {
        Ok(())
    } else {
        Err(ReferenceError::Repository(repository.to_owned()))
    }
}

fn check_tag(tag: &str) -> Result<(), ReferenceError> {
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let ok = tag.len() <= MAX_TAG
        && tag.bytes().next().is_some_and(word)
        && tag.bytes().all(|b| word(b) || b == b'.' || b == b'-');
    if ok {
        Ok(())
    } else {
        Err(ReferenceError::Tag(tag.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEX: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    fn normal(text: &str) -> String {
        Reference::parse(text)
            .map(|r| r.to_string())
            .unwrap_or_else(|e| format!("error: {e}"))
    }

    #[test]
    fn names_are_normalized_like_docker() {
        let table = [
            ("nginx", "docker.io/library/nginx:latest"),
            ("nginx:1.27", "docker.io/library/nginx:1.27"),
            ("library/nginx", "docker.io/library/nginx:latest"),
            ("bitnami/redis:7", "docker.io/bitnami/redis:7"),
            ("docker.io/nginx", "docker.io/library/nginx:latest"),
            ("index.docker.io/nginx", "docker.io/library/nginx:latest"),
            ("ghcr.io/org/app:v1", "ghcr.io/org/app:v1"),
            ("localhost/app", "localhost/app:latest"),
            ("localhost:5000/a/b:t", "localhost:5000/a/b:t"),
            ("registry.k8s.io/pause:3.10", "registry.k8s.io/pause:3.10"),
            ("my-org/my_app__x.y", "docker.io/my-org/my_app__x.y:latest"),
        ];
        for (input, want) in table {
            assert_eq!(normal(input), want, "{input}");
        }
    }

    #[test]
    fn digests_keep_or_drop_the_tag() {
        let r = Reference::parse(&format!("nginx@sha256:{HEX}")).unwrap();
        assert_eq!(r.tag(), None);
        assert_eq!(
            r.digest().map(Digest::to_string),
            Some(format!("sha256:{HEX}"))
        );
        let r = Reference::parse(&format!("ghcr.io/a/b:v1@sha256:{HEX}")).unwrap();
        assert_eq!(
            (r.registry(), r.repository(), r.tag()),
            ("ghcr.io", "a/b", Some("v1"))
        );
        assert_eq!(r.name(), "ghcr.io/a/b");
    }

    #[test]
    fn bad_names_are_refused() {
        for bad in [
            "",
            "Nginx",
            "nginx:",
            "nginx:.tag",
            "nginx:-tag",
            "a..b",
            "a___b",
            "a-.b",
            "-a",
            "a-",
            "a//b",
            "/a",
            "a/",
            "bad_host.io:port/a",
            "-bad.io/a",
            "host.io:123456/a",
            "nginx@sha256:short",
            "nginx@md5:abc",
            "ngi nx",
            "ngïnx",
        ] {
            assert!(Reference::parse(bad).is_err(), "{bad:?}");
        }
        let long_tag = format!("a:{}", "t".repeat(MAX_TAG + 1));
        assert!(matches!(
            Reference::parse(&long_tag),
            Err(ReferenceError::Tag(_))
        ));
        let long_name = format!("ghcr.io/{}", "a".repeat(MAX_NAME));
        assert!(matches!(
            Reference::parse(&long_name),
            Err(ReferenceError::TooLong(_))
        ));
    }
}
