//! AppArmor attributes on the trusted host procfs. Call before pivot or setns.

use std::fs::File;
use std::io::{Read, Write};

use rustix::fs::{Mode, OFlags, PROC_SUPER_MAGIC};

use crate::apparmor::valid_name;

fn attr(path: &str, flags: OFlags) -> Result<File, String> {
    let fd = rustix::fs::open(
        path,
        flags | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
    )
    .map_err(|e| format!("AppArmor {path}: {e}"))?;
    let stat = rustix::fs::fstatfs(&fd).map_err(|e| format!("AppArmor fstatfs {path}: {e}"))?;
    if stat.f_type != PROC_SUPER_MAGIC {
        return Err(format!("AppArmor {path} is not on procfs"));
    }
    Ok(File::from(fd))
}

pub(super) struct Transition<'a> {
    attribute: File,
    name: &'a str,
}

impl<'a> Transition<'a> {
    /// The kernel resolves the target when this attribute is written, before
    /// the init's Create handshake or exec helper enters the container.
    pub(super) fn reserve(name: &'a str) -> Result<Self, String> {
        const ATTR: &str = "/proc/self/attr/apparmor/exec";
        if !valid_name(name) {
            return Err(format!("invalid AppArmor profile {name:?}"));
        }
        let mut writer = attr(ATTR, OFlags::WRONLY)?;
        let request = format!("exec {name}");
        let count = writer
            .write(request.as_bytes())
            .map_err(|e| format!("reserve AppArmor profile {name:?}: {e}"))?;
        if count != request.len() {
            return Err(format!("partial AppArmor reservation for {name:?}"));
        }
        verify_label(&read_label(attr(ATTR, OFlags::RDONLY)?, name)?, name)?;
        let attribute = attr(ATTR, OFlags::RDONLY)?;
        Ok(Self { attribute, name })
    }

    pub(super) fn verify(self) -> Result<(), String> {
        verify_label(&read_label(self.attribute, self.name)?, self.name)
    }
}

fn read_label(file: File, name: &str) -> Result<String, String> {
    let mut label = String::new();
    file.take(512)
        .read_to_string(&mut label)
        .map_err(|e| format!("read AppArmor label for {name:?}: {e}"))?;
    Ok(label)
}

pub(super) fn verify_label(label: &str, name: &str) -> Result<(), String> {
    if label.trim_end() == format!("{name} (enforce)") {
        Ok(())
    } else {
        Err(format!(
            "expected enforced AppArmor profile {name:?}, kernel returned {label:?}"
        ))
    }
}

pub(super) fn verify_current(pid: u32, name: &str) -> Result<(), String> {
    verify_label(&current_label(pid, name)?, name)
}

pub(super) fn current_label(pid: u32, name: &str) -> Result<String, String> {
    let file = attr(
        &format!("/proc/{pid}/attr/apparmor/current"),
        OFlags::RDONLY,
    )?;
    read_label(file, name)
}
