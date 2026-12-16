//! Registry settings from the machine configuration (#69 decisions 3 and 6).

use nok_config::Registries;
use nok_image::registry::config::{Credentials, RegistryConfig};

/// The registry client's settings; the defaults without a `registries:` part.
/// Mirror addresses are checked again by the client's own rules, so a wrong
/// one is refused here rather than at the first pull.
pub fn settings(registries: Option<&Registries>) -> Result<RegistryConfig, String> {
    let mut config = RegistryConfig::default();
    let Some(registries) = registries else {
        return Ok(config);
    };
    config.mirrors = registries.mirrors.clone();
    config.insecure = registries.insecure.clone();
    config.auth = registries
        .auth
        .iter()
        .map(|(host, login)| {
            let creds = Credentials {
                username: login.username.clone(),
                password: login.password.clone(),
            };
            (host.clone(), creds)
        })
        .collect();
    for registry in config.mirrors.keys() {
        config
            .endpoints(registry)
            .map_err(|e| format!("registries.mirrors.{registry}: {e}"))?;
    }
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registries(body: &str) -> Registries {
        let text = format!("version: 1\nregistries:\n{body}");
        nok_config::parse(text.as_bytes())
            .unwrap()
            .registries
            .unwrap()
    }

    #[test]
    fn mirrors_and_logins_reach_the_client() {
        let r = registries(
            "  mirrors: {test.local: [\"http://10.0.2.2:5000\"]}\n\
             \x20 insecure: [\"10.0.2.2:5000\"]\n\
             \x20 auth: {10.0.2.2:5000: {username: u, password: p}}\n",
        );
        let config = settings(Some(&r)).unwrap();
        let endpoints: Vec<String> = config
            .endpoints("test.local")
            .unwrap()
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(endpoints, ["http://10.0.2.2:5000", "https://test.local"]);
        let creds = config.credentials("test.local", &config.endpoints("test.local").unwrap()[0]);
        assert_eq!(creds.map(|c| c.username.as_str()), Some("u"));
        assert!(settings(None).unwrap().mirrors.is_empty());
    }
}
