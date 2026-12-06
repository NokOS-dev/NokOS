//! Values that must never appear in logs, such as bootstrap tokens (Phase 3).

use std::fmt;

use serde::Deserialize;

/// A secret string. Printing it shows only a placeholder; [`Secret::expose`] is
/// the only way to read it.
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: String) -> Self {
        Self(value)
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<secret>")
    }
}

impl fmt::Display for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<secret>")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_are_never_printed() {
        let secret = Secret::new("t0ken".into());
        assert_eq!(
            format!("{secret} {secret:?} {secret:#?}"),
            "<secret> <secret> <secret>"
        );
        assert_eq!(secret.expose(), "t0ken");
        #[derive(Debug, Deserialize)]
        #[allow(dead_code)]
        struct Holder {
            token: Secret,
        }
        let holder: Holder = serde_saphyr::from_str("token: t0ken\n").unwrap();
        assert!(!format!("{holder:?}").contains("t0ken"));
    }
}
