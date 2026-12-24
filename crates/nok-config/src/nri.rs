//! Opt-in NRI settings from the trusted machine configuration (ADR-024).

use std::collections::BTreeMap;

use serde::Deserialize;

use crate::schema::{ConfigError, value};

pub const MAX_PLUGINS: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Nri {
    plugins: BTreeMap<String, Plugin>,
}

impl Nri {
    pub fn plugins(&self) -> &BTreeMap<String, Plugin> {
        &self.plugins
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plugin {
    pub name: String,
    pub index: String,
    #[serde(default)]
    pub required: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RawNri {
    plugins: Vec<Plugin>,
}

impl RawNri {
    pub(crate) fn check(self) -> Result<Nri, ConfigError> {
        let invalid = |problem| value("nri.plugins", problem);
        if !(1..=MAX_PLUGINS).contains(&self.plugins.len()) {
            return Err(invalid("must contain one to eight plugins"));
        }
        let mut plugins = BTreeMap::new();
        for plugin in self.plugins {
            if plugin.name.is_empty()
                || plugin.name.len() > 64
                || !plugin
                    .name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
            {
                return Err(invalid("invalid plugin name"));
            }
            if plugin.index.len() != 2 || !plugin.index.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(invalid("index must be a quoted two-digit string"));
            }
            if plugins.insert(plugin.index.clone(), plugin).is_some() {
                return Err(invalid("duplicate plugin index"));
            }
        }
        Ok(Nri { plugins })
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn checks_the_opt_in_allow_list() {
        let config = crate::parse(b"version: 1\nnri:\n  plugins:\n    - {name: audit, index: '04'}\n    - {name: gate, index: '10', required: true}\n").unwrap();
        let nri = config.nri.unwrap();
        assert!(!nri.plugins()["04"].required);
        assert!(nri.plugins()["10"].required);
        for plugins in [
            "[]",
            "[{name: audit, index: '4'}]",
            "[{name: a, index: '04'}, {name: b, index: '04'}]",
            "[{name: '../test', index: '04'}]",
        ] {
            assert!(
                crate::parse(format!("version: 1\nnri: {{plugins: {plugins}}}\n").as_bytes())
                    .is_err()
            );
        }
    }
}
