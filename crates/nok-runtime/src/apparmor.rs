//! The profile selected from the node's approved AppArmor policy bundle.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "camelCase", deny_unknown_fields)]
pub enum AppArmor {
    /// The runtime adds no confinement. Any inherited LSM label remains.
    Unconfined,
    Profile {
        name: String,
        generation: String,
    },
}

/// An administrator-controlled name in the root policy namespace.
pub fn valid_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    (1..=128).contains(&bytes.len())
        && bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(b))
        && name != "unconfined"
}

pub fn valid_generation(generation: &str) -> bool {
    generation.len() == 64
        && generation
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl AppArmor {
    pub(crate) fn valid(&self) -> bool {
        match self {
            Self::Unconfined => true,
            Self::Profile { name, generation } => valid_name(name) && valid_generation(generation),
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn name(&self) -> Option<&str> {
        match self {
            Self::Unconfined => None,
            Self::Profile { name, .. } => Some(name),
        }
    }
}
