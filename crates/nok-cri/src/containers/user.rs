//! Who a container runs as: kubelet's `run_as_*`, else the image's `User`,
//! with names looked up in the image's `/etc/passwd` and `/etc/group`.
//!
//! The files come from the image, so the parsers take any bytes, skip lines
//! they cannot read and never panic (fuzzed in WBS 3.13).

use crate::v1::SupplementalGroupsPolicy;

/// Longest `/etc/passwd` or `/etc/group` read from an image.
pub const MAX_FILE: u64 = 1 << 20;

/// The user a container runs as.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Resolved {
    pub uid: u32,
    pub gid: u32,
    /// Initial supplementary groups, including `gid` once.
    pub groups: Vec<u32>,
    /// The name, when the user is in the image's `/etc/passwd`.
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UserError {
    #[error("user {0:?} is not in the image's /etc/passwd")]
    NoUser(String),
    #[error("group {0:?} is not in the image's /etc/group")]
    NoGroup(String),
    #[error("run_as_group requires run_as_user or run_as_username")]
    GroupWithoutUser,
    #[error("{0} is not a valid user or group ID")]
    Id(i64),
    #[error("unknown supplemental groups policy {0}")]
    GroupsPolicy(i32),
}

/// One line of `/etc/passwd`: name, UID, primary GID.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Passwd<'a> {
    name: &'a str,
    uid: u32,
    gid: u32,
}

/// One line of `/etc/group`: name, GID, members.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Group<'a> {
    name: &'a str,
    gid: u32,
    members: Vec<&'a str>,
}

fn lines(file: &[u8]) -> impl Iterator<Item = Vec<&str>> {
    file.split(|b| *b == b'\n')
        .filter_map(|line| std::str::from_utf8(line).ok())
        .map(|line| line.trim_end_matches('\r'))
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| line.split(':').collect())
}

fn passwd(file: &[u8]) -> impl Iterator<Item = Passwd<'_>> {
    lines(file).filter_map(|fields| {
        let [name, _, uid, gid, ..] = fields.as_slice() else {
            return None;
        };
        Some(Passwd {
            name,
            uid: uid.parse().ok()?,
            gid: gid.parse().ok()?,
        })
    })
}

fn group(file: &[u8]) -> impl Iterator<Item = Group<'_>> {
    lines(file).filter_map(|fields| {
        let [name, _, gid, rest @ ..] = fields.as_slice() else {
            return None;
        };
        let members = rest
            .first()
            .map(|m| m.split(',').filter(|m| !m.is_empty()).collect())
            .unwrap_or_default();
        Some(Group {
            name,
            gid: gid.parse().ok()?,
            members,
        })
    })
}

fn id(value: i64) -> Result<u32, UserError> {
    u32::try_from(value).map_err(|_| UserError::Id(value))
}

/// What kubelet asked for (`run_as_user`, `run_as_group`,
/// `run_as_username`, and the supplemental groups and policy).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Wanted<'a> {
    pub uid: Option<i64>,
    pub gid: Option<i64>,
    pub username: &'a str,
    pub supplemental: &'a [i64],
    pub policy: SupplementalGroupsPolicy,
}

impl Wanted<'_> {
    pub(super) fn validate_ids(&self) -> Result<(), UserError> {
        for value in self
            .uid
            .into_iter()
            .chain(self.gid)
            .chain(self.supplemental.iter().copied())
        {
            id(value)?;
        }
        Ok(())
    }
}

/// The user from kubelet's settings, or else the image's `User` (`name`,
/// `uid`, `name:group`, `uid:gid`). Both policies include the primary GID
/// and the requested groups. Merge also includes memberships from the image.
pub fn resolve(
    wanted: &Wanted<'_>,
    image_user: Option<&str>,
    passwd_file: &[u8],
    group_file: &[u8],
) -> Result<Resolved, UserError> {
    if wanted.gid.is_some() && wanted.uid.is_none() && wanted.username.is_empty() {
        return Err(UserError::GroupWithoutUser);
    }
    let image_user = image_user.unwrap_or_default();
    let (user_part, group_part) = match image_user.split_once(':') {
        Some((user, group)) => (user, Some(group)),
        None => (image_user, None),
    };
    let by_uid = |uid: u32| passwd(passwd_file).find(|p| p.uid == uid);
    let by_name = |name: &str| {
        passwd(passwd_file)
            .find(|p| p.name == name)
            .ok_or_else(|| UserError::NoUser(name.to_owned()))
    };

    // The user, and its primary group unless one is given.
    let (uid, mut gid, name) = if let Some(uid) = wanted.uid {
        let uid = id(uid)?;
        let entry = by_uid(uid);
        (uid, entry.as_ref().map(|p| p.gid), entry.map(|p| p.name))
    } else if !wanted.username.is_empty() {
        let entry = by_name(wanted.username)?;
        (entry.uid, Some(entry.gid), Some(entry.name))
    } else if user_part.is_empty() {
        let entry = by_uid(0);
        (0, entry.as_ref().map(|p| p.gid), entry.map(|p| p.name))
    } else if let Ok(uid) = user_part.parse::<u32>() {
        let entry = by_uid(uid);
        (uid, entry.as_ref().map(|p| p.gid), entry.map(|p| p.name))
    } else {
        let entry = by_name(user_part)?;
        (entry.uid, Some(entry.gid), Some(entry.name))
    };
    if let Some(gid_wanted) = wanted.gid {
        gid = Some(id(gid_wanted)?);
    } else if wanted.uid.is_none() && wanted.username.is_empty() {
        // The image's group applies only to the image's user.
        if let Some(group_part) = group_part.filter(|g| !g.is_empty()) {
            gid = Some(match group_part.parse::<u32>() {
                Ok(gid) => gid,
                Err(_) => {
                    group(group_file)
                        .find(|g| g.name == group_part)
                        .ok_or_else(|| UserError::NoGroup(group_part.to_owned()))?
                        .gid
                }
            });
        }
    }
    let gid = gid.unwrap_or(0);

    let mut groups = vec![gid];
    let mut add = |g: u32| {
        if !groups.contains(&g) {
            groups.push(g);
        }
    };
    if wanted.policy == SupplementalGroupsPolicy::Merge
        && let Some(name) = name
    {
        for g in group(group_file).filter(|g| g.members.contains(&name)) {
            add(g.gid);
        }
    }
    for &g in wanted.supplemental {
        add(id(g)?);
    }
    Ok(Resolved {
        uid,
        gid,
        groups,
        name: name.map(str::to_owned),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASSWD: &[u8] = b"root:x:0:0:root:/root:/bin/sh\n\
        # a comment\n\
        nginx:x:101:101:nginx:/var/cache/nginx:/sbin/nologin\n\
        broken line\n\
        app:x:1000:1000::/home/app:/bin/sh\r\n";
    const GROUP: &[u8] = b"root:x:0:\nnginx:x:101:\nwww:x:33:nginx,app\naudio:x:29:app\n";

    fn resolve_image(user: &str) -> Result<Resolved, UserError> {
        resolve(&Wanted::default(), Some(user), PASSWD, GROUP)
    }

    #[test]
    fn image_users_by_name_and_number() {
        let root = resolve_image("").unwrap();
        assert_eq!((root.uid, root.gid), (0, 0));
        assert_eq!(root.name.as_deref(), Some("root"));
        let nginx = resolve_image("nginx").unwrap();
        assert_eq!(
            (nginx.uid, nginx.gid, nginx.groups.as_slice()),
            (101, 101, &[101, 33][..])
        );
        let app = resolve_image("app:www").unwrap();
        assert_eq!(
            (app.uid, app.gid, app.groups.as_slice()),
            (1000, 33, &[33, 29][..])
        );
        let numeric = resolve_image("1000:5").unwrap();
        assert_eq!((numeric.uid, numeric.gid), (1000, 5));
        // A number not in /etc/passwd runs with group 0.
        let unknown = resolve_image("4242").unwrap();
        assert_eq!((unknown.uid, unknown.gid, unknown.name), (4242, 0, None));
        assert_eq!(
            resolve_image("ghost"),
            Err(UserError::NoUser("ghost".to_owned()))
        );
        assert_eq!(
            resolve_image("app:ghosts"),
            Err(UserError::NoGroup("ghosts".to_owned()))
        );
    }

    #[test]
    fn kubelet_settings_win() {
        let wanted = Wanted {
            uid: Some(101),
            gid: None,
            username: "",
            supplemental: &[2000, 33, 101],
            policy: SupplementalGroupsPolicy::Merge,
        };
        let user = resolve(&wanted, Some("app"), PASSWD, GROUP).unwrap();
        assert_eq!((user.uid, user.gid), (101, 101));
        assert_eq!(user.groups, [101, 33, 2000]);

        let wanted = Wanted {
            uid: Some(5000),
            gid: Some(6000),
            ..Wanted::default()
        };
        let user = resolve(&wanted, Some("app:www"), PASSWD, GROUP).unwrap();
        assert_eq!((user.uid, user.gid), (5000, 6000));
        assert_eq!(user.groups, [6000]);

        let wanted = Wanted {
            username: "app",
            ..Wanted::default()
        };
        assert_eq!(resolve(&wanted, None, PASSWD, GROUP).unwrap().uid, 1000);

        let wanted = Wanted {
            uid: Some(-1),
            ..Wanted::default()
        };
        assert_eq!(
            resolve(&wanted, None, PASSWD, GROUP),
            Err(UserError::Id(-1))
        );
    }

    #[test]
    fn run_as_group_requires_an_explicit_user() {
        let wanted = Wanted {
            gid: Some(2000),
            ..Wanted::default()
        };
        assert_eq!(
            resolve(&wanted, Some("app"), PASSWD, GROUP),
            Err(UserError::GroupWithoutUser)
        );
        let wanted = Wanted {
            username: "app",
            ..wanted
        };
        let user = resolve(&wanted, None, PASSWD, GROUP).unwrap();
        assert_eq!((user.uid, user.gid), (1000, 2000));
    }

    #[test]
    fn strict_keeps_primary_name_lookup_and_requested_groups() {
        let wanted = Wanted {
            policy: SupplementalGroupsPolicy::Strict,
            supplemental: &[33, 1234, 33],
            ..Wanted::default()
        };
        let user = resolve(&wanted, Some("app:www"), PASSWD, GROUP).unwrap();
        assert_eq!((user.uid, user.gid), (1000, 33));
        assert_eq!(user.groups, [33, 1234]);

        let invalid = Wanted {
            supplemental: &[i64::from(u32::MAX) + 1],
            ..wanted
        };
        assert_eq!(
            resolve(&invalid, Some("app:www"), PASSWD, GROUP),
            Err(UserError::Id(i64::from(u32::MAX) + 1))
        );
    }

    #[test]
    fn any_bytes_are_read_without_panic() {
        for file in [
            &b""[..],
            b":::",
            b"\xff\xfe:x:1:1",
            b"a:x:99999999999:0",
            b"\n\n:",
        ] {
            let _ = resolve_image_with(file);
        }
    }

    fn resolve_image_with(file: &[u8]) -> Result<Resolved, UserError> {
        resolve(&Wanted::default(), Some("a"), file, file)
    }
}
