//! Why a container configuration is refused.

use std::path::{Component, Path};

use super::user::UserError;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConvertError {
    #[error("no command: neither the request nor the image gives one")]
    NoCommand,
    #[error("environment variable {0:?} is not UTF-8 or has an empty name")]
    Env(String),
    #[error(transparent)]
    User(#[from] UserError),
    #[error("capability {0:?} is not known")]
    Capability(String),
    #[error("{0} is not supported")]
    Unsupported(String),
    #[error("mount {path}: {reason}")]
    Mount { path: String, reason: String },
    #[error("stop signal {0:?} is not known")]
    Signal(String),
    #[error("{0}")]
    Invalid(String),
}

/// A clean absolute path: no `.` or `..`.
pub fn clean_absolute(path: &str) -> bool {
    let p = Path::new(path);
    p.is_absolute()
        && p.components()
            .all(|c| matches!(c, Component::RootDir | Component::Normal(_)))
}
