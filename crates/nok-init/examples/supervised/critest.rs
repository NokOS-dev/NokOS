//! Test-only guest service. The executable and reports use the test drive;
//! the CRI endpoint belongs to the real nokd supervised by nok-init.

use std::fs;
use std::io;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use nok_common::boot::{self, Timeline, stage};
use rustix::mount::{MountFlags, UnmountFlags, mount, unmount};

const DRIVE: &str = "/run/critest-drive";
const BIN: &str = "/run/critest-bin";
const SOCKET: &str = "/run/nok/cri.sock";
const CNI: &str = r#"{"name":"critest","cniVersion":"1.0.0","plugins":[
    {"type":"bridge","bridge":"cni0","isGateway":true,"hairpinMode":true,"ipMasq":false,
     "ipam":{"type":"host-local","ranges":[[{"subnet":"10.88.0.0/16"}]],
             "routes":[{"dst":"0.0.0.0/0"}]}},
    {"type":"portmap","backend":"nftables","capabilities":{"portMappings":true}}]}"#;

pub fn run() {
    match run_suite() {
        Ok(code) => println!("critest-test: complete exit={code}"),
        Err(error) => println!("critest-test: environment failure: {error}"),
    }
}

fn run_suite() -> io::Result<i32> {
    fs::create_dir_all(DRIVE)?;
    mount(
        "/dev/vdc",
        DRIVE,
        "vfat",
        MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC,
        c"umask=0077",
    )?;
    let result = run_mounted();
    unmount(DRIVE, UnmountFlags::empty())?;
    result
}

fn run_mounted() -> io::Result<i32> {
    fs::create_dir_all(BIN)?;
    fs::set_permissions(BIN, fs::Permissions::from_mode(0o700))?;
    for name in ["critest", "ginkgo"] {
        let path = Path::new(BIN).join(name);
        fs::copy(Path::new(DRIVE).join(name), &path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
    }
    fs::write("/etc/cni/net.d/10-critest.conflist", CNI)?;

    // Match the production rootfs's host files in this test-only tmpfs root.
    for name in ["resolv.conf", "hosts", "machine-id"] {
        let path = format!("/etc/{name}");
        if fs::symlink_metadata(&path).is_err() {
            symlink(format!("../run/nok/{name}"), path)?;
        }
    }
    let start = Instant::now();
    let timeline = Path::new(boot::DIR).join(boot::NOKD_FILE);
    while UnixStream::connect(SOCKET).is_err()
        || !Timeline::load(&timeline).is_ok_and(|stages| stages.get(stage::TIME_SYNC).is_some())
    {
        if start.elapsed() > Duration::from_secs(120) {
            return Err(io::Error::other(
                "CRI socket, network or time synchronization not ready",
            ));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    if !Path::new("/var/lib/nok/config.yaml").is_file()
        || Path::new("/run/nok/var-in-memory").exists()
    {
        return Err(io::Error::other(
            "test configuration or STATE disk not loaded",
        ));
    }
    println!("critest-test: starting full validation on {SOCKET}");
    let status = invoke("results.json")?;
    let code = status
        .code()
        .ok_or_else(|| io::Error::other(format!("critest: {status}")))?;
    Ok(code)
}

fn invoke(report: &str) -> io::Result<std::process::ExitStatus> {
    let mut command = Command::new(Path::new(BIN).join("critest"));
    command.env("PATH", format!("{BIN}:/usr/bin:/usr/sbin"));
    command.args([
        "--runtime-endpoint=unix:///run/nok/cri.sock",
        "--image-endpoint=unix:///run/nok/cri.sock",
        "--parallel=2",
        "--ginkgo.no-color",
        "--ginkgo.timeout=50m",
        "--test.timeout=52m",
        &format!("--ginkgo.json-report={DRIVE}/{report}"),
    ]);
    let status = command.status()?;
    // The host extracts the report after this filesystem is unmounted.
    fs::File::open(Path::new(DRIVE).join(report))?.sync_all()?;
    Ok(status)
}
