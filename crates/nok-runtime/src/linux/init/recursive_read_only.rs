//! Prepare only a detached bind tree, then verify what the workload will see.

use std::collections::{HashMap, HashSet};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};

use nix::libc;
use rustix::fs::{AtFlags, CWD, FileType, OFlags, StatxFlags, fstat, statx};
use rustix::mount::{MoveMountFlags, OpenTreeFlags, move_mount, open_tree};

use super::{open_in, target};

pub(super) fn bind(root: &OwnedFd, source: &str, destination: &str) -> Result<OwnedFd, String> {
    let tree = open_tree(
        CWD,
        source,
        OpenTreeFlags::OPEN_TREE_CLONE
            | OpenTreeFlags::OPEN_TREE_CLOEXEC
            | OpenTreeFlags::AT_RECURSIVE,
    )
    .map_err(|error| format!("clone bind {source}: {error}"))?;
    let stat = fstat(&tree).map_err(|error| format!("stat detached bind: {error}"))?;
    let at = target(
        root,
        destination,
        FileType::from_raw_mode(stat.st_mode).is_dir(),
    )
    .map_err(|error| format!("open mount destination: {error}"))?;

    make_private_read_only(tree.as_fd())
        .map_err(|error| format!("make detached bind recursively read-only: {error}"))?;
    move_mount(
        &tree,
        c"",
        &at,
        c"",
        MoveMountFlags::MOVE_MOUNT_F_EMPTY_PATH | MoveMountFlags::MOVE_MOUNT_T_EMPTY_PATH,
    )
    .map_err(|error| format!("attach recursive read-only bind: {error}"))?;
    Ok(tree)
}

fn make_private_read_only(tree: BorrowedFd<'_>) -> std::io::Result<()> {
    let attr = libc::mount_attr {
        attr_set: libc::MOUNT_ATTR_RDONLY,
        attr_clr: 0,
        propagation: libc::MS_PRIVATE,
        userns_fd: 0,
    };
    // SAFETY: tree is a live, borrowed mount FD returned by open_tree.
    // The kernel reads a NUL-terminated empty path and the initialized
    // fixed-layout mount_attr for this call. Both pointers remain valid.
    let result = unsafe {
        libc::syscall(
            libc::SYS_mount_setattr,
            tree.as_raw_fd(),
            c"".as_ptr(),
            (libc::AT_EMPTY_PATH | libc::AT_RECURSIVE) as libc::c_uint,
            &attr as *const libc::mount_attr,
            std::mem::size_of_val(&attr),
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

fn mount_id(fd: &OwnedFd) -> Result<u64, String> {
    let stat = statx(fd, c"", AtFlags::EMPTY_PATH, StatxFlags::MNT_ID)
        .map_err(|error| format!("identify mount: {error}"))?;
    if stat.stx_mask & StatxFlags::MNT_ID.bits() == 0 {
        return Err("kernel did not return a mount ID".to_owned());
    }
    Ok(stat.stx_mnt_id)
}

pub(super) fn verify(root: &OwnedFd, trees: &[(&str, OwnedFd)]) -> Result<(), String> {
    if trees.is_empty() {
        return Ok(());
    }

    let mountinfo = std::fs::read("/proc/self/mountinfo")
        .map_err(|error| format!("read mountinfo: {error}"))?;
    let mounts = Mounts::parse(&String::from_utf8_lossy(&mountinfo))?;
    for (destination, tree) in trees {
        let visible = open_in(root, destination, OFlags::PATH)
            .map_err(|error| format!("reopen recursive read-only mount {destination}: {error}"))?;
        let id = mount_id(tree)?;
        if mount_id(&visible)? != id {
            return Err(format!(
                "recursive read-only mount {destination} was covered"
            ));
        }
        if !mounts.private_read_only_tree(id) {
            return Err(format!(
                "mounts at {destination} must stay private and recursively read-only"
            ));
        }
    }
    Ok(())
}

struct Mounts {
    children: HashMap<u64, Vec<u64>>,
    private_read_only: HashSet<u64>,
}

impl Mounts {
    fn parse(mountinfo: &str) -> Result<Self, String> {
        let mut children = HashMap::<_, Vec<_>>::new();
        let mut private_read_only = HashSet::new();
        for line in mountinfo.lines() {
            let mut fields = line.split_ascii_whitespace();
            let id = fields.next().and_then(|value| value.parse::<u64>().ok());
            let parent = fields.next().and_then(|value| value.parse::<u64>().ok());
            let (Some(id), Some(parent), Some(options)) = (id, parent, fields.nth(3)) else {
                return Err("invalid mountinfo entry".to_owned());
            };
            if id != parent {
                children.entry(parent).or_default().push(id);
            }
            let private = !fields.take_while(|field| *field != "-").any(|field| {
                ["shared:", "master:", "propagate_from:"]
                    .iter()
                    .any(|prefix| field.starts_with(prefix))
            });
            if private && options.split(',').any(|option| option == "ro") {
                private_read_only.insert(id);
            }
        }
        Ok(Self {
            children,
            private_read_only,
        })
    }

    fn private_read_only_tree(&self, root: u64) -> bool {
        let mut pending = vec![root];
        while let Some(id) = pending.pop() {
            if !self.private_read_only.contains(&id) {
                return false;
            }
            if let Some(children) = self.children.get(&id) {
                pending.extend(children);
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_requested_private_tree_must_be_read_only() {
        let table = "1 1 0:1 / / rw shared:1 - tmpfs tmpfs rw\n\
            2 1 0:1 /tree /target ro - tmpfs tmpfs rw\n\
            3 2 0:2 / /target/subtree ro - tmpfs tmpfs rw\n\
            4 1 0:2 / /other rw - tmpfs tmpfs rw";
        assert!(Mounts::parse(table).unwrap().private_read_only_tree(2));
        for flags in ["rw -", "ro master:7 -"] {
            let changed =
                table.replace("/target/subtree ro -", &format!("/target/subtree {flags}"));
            assert!(!Mounts::parse(&changed).unwrap().private_read_only_tree(2));
        }
        assert!(!Mounts::parse(table).unwrap().private_read_only_tree(99));
    }
}
