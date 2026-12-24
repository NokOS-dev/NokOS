use nok_runtime::apparmor::valid_name;

use super::error::ConvertError;
use crate::v1::security_profile::ProfileType;
use crate::v1::{LinuxContainerSecurityContext, SecurityProfile};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Profile {
    Unspecified,
    Unconfined,
    RuntimeDefault,
    Localhost(String),
}

impl Profile {
    fn localhost(name: &str) -> Result<Self, ConvertError> {
        if valid_name(name) {
            Ok(Self::Localhost(name.to_owned()))
        } else {
            Err(invalid())
        }
    }

    pub(crate) fn structured(profile: &SecurityProfile) -> Result<Self, ConvertError> {
        match ProfileType::try_from(profile.profile_type) {
            Ok(ProfileType::Localhost) => {
                let name = profile.localhost_ref.as_str();
                Self::localhost(name.strip_prefix("localhost/").unwrap_or(name))
            }
            Ok(ProfileType::RuntimeDefault) if profile.localhost_ref.is_empty() => {
                Ok(Self::RuntimeDefault)
            }
            Ok(ProfileType::Unconfined) if profile.localhost_ref.is_empty() => Ok(Self::Unconfined),
            _ => Err(invalid()),
        }
    }

    #[allow(deprecated)]
    pub(crate) fn container(
        security: Option<&LinuxContainerSecurityContext>,
    ) -> Result<Self, ConvertError> {
        let Some(security) = security else {
            return Ok(Self::Unspecified);
        };
        let profile = if let Some(profile) = &security.apparmor {
            Self::structured(profile)?
        } else {
            match security.apparmor_profile.as_str() {
                "" => Self::Unspecified,
                "unconfined" => Self::Unconfined,
                "runtime/default" => Self::RuntimeDefault,
                legacy => Self::localhost(legacy.strip_prefix("localhost/").ok_or_else(invalid)?)?,
            }
        };
        Ok(if security.privileged {
            Self::Unconfined
        } else {
            profile
        })
    }
}

fn invalid() -> ConvertError {
    ConvertError::Invalid("invalid AppArmor profile type or reference".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(deprecated)]
    fn structured_profile_wins_and_must_be_valid() {
        let mut security = LinuxContainerSecurityContext {
            apparmor_profile: "localhost/absent".to_owned(),
            apparmor: Some(SecurityProfile {
                localhost_ref: "localhost/restricted-v1".to_owned(),
                profile_type: ProfileType::Localhost as i32,
            }),
            ..Default::default()
        };
        assert_eq!(
            Profile::container(Some(&security)),
            Ok(Profile::Localhost("restricted-v1".to_owned()))
        );
        if let Some(profile) = &mut security.apparmor {
            profile.profile_type = i32::MAX;
        }
        assert!(Profile::container(Some(&security)).is_err());
        security.apparmor = None;
        assert_eq!(
            Profile::container(Some(&security)),
            Ok(Profile::Localhost("absent".to_owned()))
        );
        security.privileged = true;
        assert_eq!(Profile::container(Some(&security)), Ok(Profile::Unconfined));
    }

    #[test]
    fn paths_namespaces_and_stacks_are_refused() {
        for name in [
            "",
            "localhost/localhost/profile",
            "/some/profile",
            ":other://foo",
            "foo//&bar",
            "bad profile",
            "unconfined",
        ] {
            let profile = SecurityProfile {
                profile_type: ProfileType::Localhost as i32,
                localhost_ref: name.to_owned(),
            };
            assert!(Profile::structured(&profile).is_err(), "{name:?}");
        }
    }
}
