//! VM test of layer unpacking and overlayfs snapshots: the `unpack` boot of
//! `cargo xtask test vm` (WBS 2.6). Never part of a disk image.
//!
//! nok-init runs it in place of nokd, as root, on a tmpfs root. It builds a
//! three-layer image on the ext4 STATE partition ([`image`]), unpacks it with
//! owners, mounts it with overlayfs and runs a container of nok-runtime on it. It is also
//! the container helper (`runtime-init`) and the program in the container
//! (`payload`): a copy of it is in the bottom layer. Each check prints
//! `unpack-check: <name> ok` or `unpack-check: FAILED <name>: <why>`, then
//! `unpack-check: all passed` if none failed.

#[cfg(target_os = "linux")]
mod image;

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("unpack-check runs only on Linux");
}

#[cfg(target_os = "linux")]
fn main() {
    linux::main();
}

#[cfg(target_os = "linux")]
mod linux {
    use std::fs;
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use nok_image::snapshot::{Overlay, Snapshotter};
    use nok_image::unpack::apply::{OPAQUE_XATTR, Options};
    use nok_image::unpack::layers::Layers;
    use nok_runtime::config::{
        Config, Linux, Namespace, NamespaceType, OCI_VERSION, Process, Root, User,
    };
    use nok_runtime::{Exit, Helper, Runtime, Stdio};

    use super::image::{CAPABILITY_FIXTURE, CAPABILITY_XATTR, FILE_CAPABILITY, image};

    const WORK: &str = "/run/unpack-check";
    const STATE: &str = "/var/lib/nok/unpack-check";
    const ID: &str = "unpacked";
    /// What the container checks, in order; its exit code is 10 + the
    /// first that fails.
    const SEEN: &[(&str, Option<&str>)] = &[
        ("/etc/os", Some("top")),
        ("/etc/link", Some("top")),
        ("/etc/gone", None),
        ("/var/cache/old", None),
        ("/var/cache/new", Some("n")),
        ("/etc/written", Some("upper")),
    ];

    pub fn main() {
        let args: Vec<String> = std::env::args().collect();
        match args.get(1).map(String::as_str) {
            Some("runtime-init") => std::process::exit(nok_runtime::helper_main(&args[2..])),
            Some("payload") => std::process::exit(payload()),
            _ => {}
        }
        let failed = scenario();
        if failed == 0 {
            println!("unpack-check: all passed");
        } else {
            println!("unpack-check: FAILED {failed} checks");
        }
        // Supervised as nokd: exiting would start it again.
        loop {
            std::thread::sleep(Duration::from_secs(3600));
        }
    }

    fn report(name: &str, result: Result<(), String>) -> usize {
        match result {
            Ok(()) => {
                println!("unpack-check: {name} ok");
                0
            }
            Err(why) => {
                println!("unpack-check: FAILED {name}: {why}");
                1
            }
        }
    }

    fn payload() -> i32 {
        for (i, (path, want)) in SEEN.iter().enumerate() {
            let got = fs::read_to_string(path).ok();
            if got.as_deref() != *want {
                return 10 + i as i32;
            }
        }
        0
    }

    fn scenario() -> usize {
        if let Err(e) = rustix::process::set_child_subreaper(Some(rustix::process::getpid())) {
            return report("subreaper", Err(e.to_string()));
        }
        let work = Path::new(WORK);
        let (store, record) = match image(Path::new(STATE)) {
            Ok(x) => x,
            Err(e) => return report("image", Err(e)),
        };
        let layers = match Layers::open(&store, Options { owners: true }) {
            Ok(l) => l,
            Err(e) => return report("unpack", Err(e.to_string())),
        };
        let lowers = match layers.unpack_image(&store, &record) {
            Ok(l) if l.len() == 3 => l,
            other => return report("unpack", Err(format!("{other:?}"))),
        };
        let mut failed = report("unpack", Ok(()));
        failed += report("owners and modes", owners(&lowers[0]));
        failed += report("ext4 file capability", file_capability(&lowers[0]));
        failed += report("whiteouts", whiteouts(&lowers[1]));
        let overlay = Overlay::new(work.join("containers"));
        let rootfs = match overlay.prepare(ID, &lowers) {
            Ok(r) => r,
            Err(e) => return failed + report("overlay mount", Err(e.to_string())),
        };
        failed += report("overlay mount", Ok(()));
        failed += report("merged view", merged(&rootfs, &lowers));
        failed += report("container", container(work, &rootfs));
        failed + report("remove", remove(&overlay, &rootfs, &lowers))
    }

    fn owners(bottom: &Path) -> Result<(), String> {
        let data = fs::metadata(bottom.join("usr/share/data")).map_err(|e| e.to_string())?;
        let su = fs::metadata(bottom.join("bin/su")).map_err(|e| e.to_string())?;
        let got = (
            data.uid(),
            data.gid(),
            data.mode() & 0o7777,
            su.mode() & 0o7777,
        );
        if got != (123, 456, 0o640, 0o4755) {
            return Err(format!("uid, gid, modes: {got:?}"));
        }
        Ok(())
    }

    fn file_capability(bottom: &Path) -> Result<(), String> {
        // The boot checks confirm the STATE device is mounted on /var by
        // nok-state as ext4. Check the actual lowerdir file for a tmpfs fallback.
        const EXT_SUPER_MAGIC: rustix::fs::FsWord = 0xef53;
        let file = fs::File::open(bottom.join(CAPABILITY_FIXTURE)).map_err(|e| e.to_string())?;
        let stat = rustix::fs::fstatfs(&file).map_err(|e| e.to_string())?;
        if stat.f_type != EXT_SUPER_MAGIC {
            return Err(format!(
                "unpacked file is not on STATE ext4: magic {:#x}",
                stat.f_type
            ));
        }
        let mut value = [0u8; FILE_CAPABILITY.len()];
        let n = rustix::fs::fgetxattr(&file, CAPABILITY_XATTR, &mut value)
            .map_err(|e| format!("{CAPABILITY_XATTR}: {e}"))?;
        if n != FILE_CAPABILITY.len() || value != FILE_CAPABILITY {
            return Err(format!(
                "{CAPABILITY_XATTR}: {n} bytes, {:02x?}",
                &value[..n]
            ));
        }
        Ok(())
    }

    fn whiteouts(middle: &Path) -> Result<(), String> {
        let gone = fs::symlink_metadata(middle.join("etc/gone")).map_err(|e| e.to_string())?;
        if !gone.file_type().is_char_device() || gone.rdev() != 0 {
            return Err(format!(
                "etc/gone: {:?} rdev {}",
                gone.file_type(),
                gone.rdev()
            ));
        }
        let mut value = [0u8; 8];
        let n = rustix::fs::getxattr(middle.join("var/cache"), OPAQUE_XATTR, &mut value)
            .map_err(|e| format!("{OPAQUE_XATTR}: {e}"))?;
        if &value[..n] != b"y" {
            return Err(format!("{OPAQUE_XATTR} = {:?}", &value[..n]));
        }
        Ok(())
    }

    fn merged(rootfs: &Path, lowers: &[PathBuf]) -> Result<(), String> {
        fs::write(rootfs.join("etc/written"), "upper").map_err(|e| e.to_string())?;
        for (path, want) in SEEN {
            let got = fs::read_to_string(rootfs.join(&path[1..])).ok();
            if got.as_deref() != *want {
                return Err(format!("{path}: {got:?}, expected {want:?}"));
            }
        }
        if lowers.iter().any(|l| l.join("etc/written").exists()) {
            return Err("a write reached a lower layer".to_owned());
        }
        Ok(())
    }

    fn container(work: &Path, rootfs: &Path) -> Result<(), String> {
        let runtime = Runtime::new(
            work.join("state"),
            "/sys/fs/cgroup",
            Helper {
                program: std::env::current_exe().map_err(|e| e.to_string())?,
                args: vec!["runtime-init".to_owned()],
            },
        );
        let config = Config {
            oci_version: OCI_VERSION.to_owned(),
            process: Process {
                args: vec!["/bin/check".to_owned(), "payload".to_owned()],
                env: vec!["PATH=/bin".to_owned()],
                cwd: "/home".to_owned(),
                user: User {
                    uid: 1000,
                    gid: 1000,
                    additional_gids: Vec::new(),
                },
                capabilities: None,
                no_new_privileges: true,
                apparmor: None,
            },
            root: Root {
                path: rootfs.display().to_string(),
                readonly: true,
            },
            hostname: Some(ID.to_owned()),
            mounts: Vec::new(),
            linux: Linux {
                namespaces: [
                    NamespaceType::Pid,
                    NamespaceType::Network,
                    NamespaceType::Mount,
                    NamespaceType::Ipc,
                    NamespaceType::Uts,
                ]
                .into_iter()
                .map(Namespace::new)
                .collect(),
                cgroups_path: None,
                resources: None,
                seccomp: None,
                masked_paths: Vec::new(),
                readonly_paths: Vec::new(),
            },
        };
        let mut c = runtime
            .create(ID, &config, Stdio::default())
            .map_err(|e| format!("create: {e}"))?;
        runtime.start(&mut c).map_err(|e| format!("start: {e}"))?;
        let exit = runtime.wait(&mut c).map_err(|e| format!("wait: {e}"))?;
        runtime.delete(c).map_err(|e| format!("delete: {e}"))?;
        match exit {
            Exit::Code(0) => Ok(()),
            Exit::Code(n) => {
                let path = usize::try_from(n - 10).ok().and_then(|i| SEEN.get(i));
                Err(format!("exit code {n}: {path:?} looked wrong inside"))
            }
            other => Err(format!("{other:?}")),
        }
    }

    fn remove(overlay: &Overlay, rootfs: &Path, lowers: &[PathBuf]) -> Result<(), String> {
        overlay.remove(ID).map_err(|e| e.to_string())?;
        overlay.remove(ID).map_err(|e| format!("again: {e}"))?;
        if rootfs.exists() {
            return Err(format!("{} is still there", rootfs.display()));
        }
        if !lowers[2].join("etc/os").is_file() {
            return Err("the layers went with the container".to_owned());
        }
        Ok(())
    }
}
