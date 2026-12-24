//! Sandboxes in the VM (WBS 3.5): namespaces made and pinned by the helper's
//! sandbox mode, checked from a thread that joins them.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use nok_runtime::sandbox::{NsKind, SandboxSpec};
use nok_runtime::{Helper, Sandboxes};
use rustix::thread::LinkNameSpaceType;

const ROOT: &str = "/run/runtime-check/sandboxes";
const ID: &str = "check";
const HOSTNAME: &str = "sandbox-check";

/// A sandbox with its own namespaces, host name, sysctls and `lo`.
pub fn own_namespaces(helper: Helper) -> Result<(), String> {
    let sandboxes = Sandboxes::new(ROOT, helper);
    sandboxes.prepare().map_err(|e| format!("prepare: {e}"))?;
    sandboxes
        .prepare()
        .map_err(|e| format!("prepare again: {e}"))?;
    private_root()?;
    let spec = SandboxSpec {
        network: true,
        ipc: true,
        uts: true,
        hostname: Some(HOSTNAME.to_owned()),
        sysctls: BTreeMap::from([
            (
                "net/ipv4/ip_unprivileged_port_start".to_owned(),
                "123".to_owned(),
            ),
            ("kernel/shm_rmid_forced".to_owned(), "1".to_owned()),
        ]),
    };
    sandboxes
        .create(ID, &spec)
        .map_err(|e| format!("create: {e}"))?;
    let inspected = inspect(&sandboxes);
    let removed = sandboxes.remove(ID).map_err(|e| format!("remove: {e}"));
    inspected?;
    removed?;
    if Path::new(ROOT).join(ID).exists() {
        return Err("the sandbox directory is left after remove".to_owned());
    }
    sandboxes
        .remove(ID)
        .map_err(|e| format!("remove again: {e}"))
}

/// A host-network, host-IPC sandbox pins nothing; a failing sysctl leaves
/// nothing behind.
pub fn host_and_failure(helper: Helper) -> Result<(), String> {
    let sandboxes = Sandboxes::new(ROOT, helper);
    sandboxes.prepare().map_err(|e| format!("prepare: {e}"))?;
    sandboxes
        .create("host", &SandboxSpec::default())
        .map_err(|e| format!("create host: {e}"))?;
    let pinned = NsKind::ALL
        .into_iter()
        .filter(|kind| sandboxes.ns_path("host", *kind).exists())
        .count();
    sandboxes
        .remove("host")
        .map_err(|e| format!("remove host: {e}"))?;
    if pinned != 0 {
        return Err(format!("host sandbox pinned {pinned} namespaces"));
    }

    let mut bad = SandboxSpec {
        network: true,
        ..Default::default()
    };
    bad.sysctls
        .insert("net/ipv4/no_such_sysctl".to_owned(), "1".to_owned());
    match sandboxes.create("bad", &bad) {
        Ok(()) => Err("a missing sysctl was accepted".to_owned()),
        Err(e) if !e.to_string().contains("no_such_sysctl") => {
            Err(format!("unexpected error: {e}"))
        }
        Err(_) if Path::new(ROOT).join("bad").exists() => {
            Err("a failed create left its directory".to_owned())
        }
        Err(_) => Ok(()),
    }
}

/// The root must not share mount events with other namespaces.
fn private_root() -> Result<(), String> {
    let mountinfo =
        fs::read_to_string("/proc/self/mountinfo").map_err(|e| format!("mountinfo: {e}"))?;
    let line = mountinfo
        .lines()
        .find(|line| line.split(' ').nth(4) == Some(ROOT))
        .ok_or("the sandbox root is not a mount point")?;
    match line.split(" - ").next() {
        Some(fields) if fields.contains("shared:") => Err(format!("not private: {line}")),
        _ => Ok(()),
    }
}

fn inspect(sandboxes: &Sandboxes) -> Result<(), String> {
    for path in [
        Path::new(ROOT).join(ID),
        Path::new(ROOT).join(ID).join("ns"),
    ] {
        let permissions = fs::metadata(&path).map_err(|e| e.to_string())?.mode() & 0o777;
        if permissions != 0o700 {
            return Err(format!(
                "sandbox path {} has mode {permissions:o}",
                path.display()
            ));
        }
    }
    for kind in NsKind::ALL {
        let pinned = fs::metadata(sandboxes.ns_path(ID, kind))
            .map_err(|e| format!("pinned {}: {e}", kind.name()))?
            .ino();
        let ours = fs::metadata(format!("/proc/self/ns/{}", kind.name()))
            .map_err(|e| format!("own {}: {e}", kind.name()))?
            .ino();
        if pinned == ours {
            return Err(format!("the {} namespace is the host's", kind.name()));
        }
    }
    let paths: Vec<(NsKind, std::path::PathBuf)> = NsKind::ALL
        .into_iter()
        .map(|kind| (kind, sandboxes.ns_path(ID, kind)))
        .collect();
    // Joining namespaces changes only this thread, which then ends.
    std::thread::spawn(move || inside(&paths))
        .join()
        .map_err(|_| "the checking thread panicked".to_owned())?
}

fn inside(paths: &[(NsKind, std::path::PathBuf)]) -> Result<(), String> {
    for (kind, path) in paths {
        let file = fs::File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
        let typ = match kind {
            NsKind::Net => LinkNameSpaceType::Network,
            NsKind::Ipc => LinkNameSpaceType::InterProcessCommunication,
            NsKind::Uts => LinkNameSpaceType::HostNameAndNISDomainName,
        };
        rustix::thread::move_into_link_name_space(file.as_fd(), Some(typ))
            .map_err(|e| format!("join {}: {e}", kind.name()))?;
    }
    let uname = rustix::system::uname();
    let name = uname.nodename().to_string_lossy();
    if name != HOSTNAME {
        return Err(format!("host name {name:?}"));
    }
    for (path, want) in [
        ("/proc/sys/net/ipv4/ip_unprivileged_port_start", "123"),
        ("/proc/sys/kernel/shm_rmid_forced", "1"),
    ] {
        let got = fs::read_to_string(path).map_err(|e| format!("read {path}: {e}"))?;
        if got.trim() != want {
            return Err(format!("{path} is {:?}, not {want}", got.trim()));
        }
    }
    // 127.0.0.1 exists only once lo is up.
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| format!("lo: bind: {e}"))?;
    let address = listener.local_addr().map_err(|e| format!("lo: {e}"))?;
    let mut client = TcpStream::connect(address).map_err(|e| format!("lo: connect: {e}"))?;
    client
        .write_all(b"x")
        .map_err(|e| format!("lo: write: {e}"))?;
    let (mut server, _) = listener.accept().map_err(|e| format!("lo: accept: {e}"))?;
    let mut byte = [0u8; 1];
    server
        .read_exact(&mut byte)
        .map_err(|e| format!("lo: read: {e}"))
}
