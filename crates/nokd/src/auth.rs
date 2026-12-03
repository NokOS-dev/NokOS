//! Who is calling and what they may do, from the client certificate.
//!
//! TLS already checked that our CA signed the certificate. The name and the
//! role are URIs in its subject alternative names:
//! `urn:nokos:user:<name>` and `urn:nokos:role:<reader|operator|admin>`.

use tonic::Status;

const USER: &str = "urn:nokos:user:";
const ROLE: &str = "urn:nokos:role:";
const MAX_NAME: usize = 64;

/// Each role may do everything the roles before it may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Role {
    Reader,
    Operator,
    Admin,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caller {
    pub name: String,
    pub role: Role,
}

impl Caller {
    /// `der` is the client certificate that TLS verified.
    pub fn from_certificate(der: &[u8]) -> Result<Self, Status> {
        let der = der.into();
        let cert = webpki::EndEntityCert::try_from(&der)
            .map_err(|_| Status::unauthenticated("unreadable client certificate"))?;
        Self::from_uris(cert.valid_uri_names())
            .ok_or_else(|| Status::unauthenticated("client certificate has no valid name and role"))
    }

    /// Needs exactly one name and one role; anything ambiguous is refused.
    fn from_uris<'a>(uris: impl Iterator<Item = &'a str>) -> Option<Self> {
        let mut name = None;
        let mut role = None;
        for uri in uris {
            if let Some(value) = uri.strip_prefix(USER) {
                if name.replace(parse_name(value)?).is_some() {
                    return None;
                }
            } else if let Some(value) = uri.strip_prefix(ROLE)
                && role.replace(parse_role(value)?).is_some()
            {
                return None;
            }
        }
        Some(Self {
            name: name?,
            role: role?,
        })
    }

    pub fn require(&self, role: Role) -> Result<(), Status> {
        if self.role >= role {
            return Ok(());
        }
        Err(Status::permission_denied(format!(
            "needs role {role:?}, the certificate has {:?}",
            self.role
        )))
    }
}

/// The name appears in audit logs, so only harmless characters are allowed.
fn parse_name(name: &str) -> Option<String> {
    let valid = |b: u8| b.is_ascii_alphanumeric() || b"._@-".contains(&b);
    (!name.is_empty() && name.len() <= MAX_NAME && name.bytes().all(valid)).then(|| name.to_owned())
}

fn parse_role(role: &str) -> Option<Role> {
    match role {
        "reader" => Some(Role::Reader),
        "operator" => Some(Role::Operator),
        "admin" => Some(Role::Admin),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(uris: &[&str]) -> Option<Caller> {
        Caller::from_uris(uris.iter().copied())
    }

    #[test]
    fn name_and_role_are_read_and_other_uris_ignored() {
        let caller = parse(&[
            "https://example.com",
            "urn:nokos:role:operator",
            "urn:nokos:user:kim@example.com",
        ])
        .unwrap();
        assert_eq!(caller.name, "kim@example.com");
        assert_eq!(caller.role, Role::Operator);
    }

    #[test]
    fn missing_unknown_or_ambiguous_values_are_refused() {
        let user = "urn:nokos:user:kim";
        let role = "urn:nokos:role:admin";
        for uris in [
            &[][..],
            &[user],
            &[role],
            &[user, "urn:nokos:role:root"],
            &[user, "urn:nokos:role:Admin"],
            &[user, role, "urn:nokos:role:reader"],
            &[user, user, role],
        ] {
            assert_eq!(parse(uris), None, "{uris:?}");
        }
    }

    #[test]
    fn names_that_could_confuse_a_log_are_refused() {
        let long = "a".repeat(MAX_NAME + 1);
        for name in ["", "a b", "a\nb", "a=b", "a\"b", "가", &long] {
            assert_eq!(parse_name(name), None, "{name:?}");
        }
        assert!(parse_name(&"a".repeat(MAX_NAME)).is_some());
    }

    #[test]
    fn higher_roles_include_lower_ones() {
        use Role::*;
        for (have, need, ok) in [
            (Reader, Reader, true),
            (Reader, Operator, false),
            (Operator, Reader, true),
            (Operator, Admin, false),
            (Admin, Operator, true),
        ] {
            let caller = Caller {
                name: "kim".into(),
                role: have,
            };
            assert_eq!(caller.require(need).is_ok(), ok, "{have:?} {need:?}");
        }
    }

    #[test]
    fn garbage_is_not_a_certificate() {
        assert!(Caller::from_certificate(b"garbage").is_err());
    }
}
