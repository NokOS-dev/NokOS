//! Test-only `/init` for the `runtime` boot of `cargo xtask test vm`.
//!
//! `pivot_root` refuses to work when the root is the initramfs (rootfs), but
//! containers need it (ADR-004). This copies the initramfs to a tmpfs, moves
//! the tmpfs over `/` and execs the real nok-init, which stays PID 1. Real
//! machines boot from erofs and never run this.

use std::os::unix::process::CommandExt;
use std::process::Command;

fn main() {
    if let Err(e) = switch() {
        // nok-init then reports the root it got, and the test fails on it.
        eprintln!("tmpfs-root: {e}");
    }
    let e = Command::new("/init").exec();
    eprintln!("tmpfs-root: cannot run /init: {e}");
    // PID 1 must not exit.
    loop {
        std::thread::sleep(std::time::Duration::from_secs(3600));
    }
}

#[cfg(not(target_os = "linux"))]
fn switch() -> std::io::Result<()> {
    Err(std::io::Error::other("Linux only"))
}

#[cfg(target_os = "linux")]
use linux::switch;

#[cfg(target_os = "linux")]
mod linux {
    use std::fs;
    use std::io;
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
    use std::path::Path;

    const NEW_ROOT: &str = "/newroot";

    pub fn switch() -> io::Result<()> {
        use rustix::mount::{MountFlags, mount, mount_move};
        fs::create_dir_all(NEW_ROOT)?;
        mount("tmpfs", NEW_ROOT, "tmpfs", MountFlags::empty(), c"mode=755")?;
        copy(Path::new("/"), Path::new(NEW_ROOT))?;
        rustix::process::chdir(NEW_ROOT)?;
        mount_move(".", "/")?;
        rustix::process::chroot(".")?;
        rustix::process::chdir("/")?;
        Ok(())
    }

    /// Copies directories, files, symlinks and device nodes.
    fn copy(from: &Path, to: &Path) -> io::Result<()> {
        for entry in fs::read_dir(from)? {
            let entry = entry?;
            let source = entry.path();
            if source == Path::new(NEW_ROOT) {
                continue;
            }
            let target = to.join(entry.file_name());
            let meta = fs::symlink_metadata(&source)?;
            let kind = meta.file_type();
            if kind.is_dir() {
                fs::create_dir(&target)?;
                fs::set_permissions(&target, fs::Permissions::from_mode(meta.mode()))?;
                copy(&source, &target)?;
            } else if kind.is_symlink() {
                std::os::unix::fs::symlink(fs::read_link(&source)?, &target)?;
            } else if kind.is_file() {
                fs::copy(&source, &target)?;
            } else if kind.is_char_device() || kind.is_block_device() {
                let file_type = if kind.is_char_device() {
                    rustix::fs::FileType::CharacterDevice
                } else {
                    rustix::fs::FileType::BlockDevice
                };
                rustix::fs::mknodat(
                    rustix::fs::CWD,
                    &target,
                    file_type,
                    rustix::fs::Mode::from_raw_mode(meta.mode() & 0o7777),
                    meta.rdev(),
                )?;
            }
        }
        Ok(())
    }
}
