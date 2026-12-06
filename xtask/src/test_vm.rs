//! `cargo xtask test vm`: boot test for nok-init as PID 1.
//!
//! Packs the static nok-init binary as `/init` in an initramfs, boots the
//! NokOS kernel (`cargo xtask kernel`) in QEMU and checks the serial console for
//! nok-init's startup messages. The `supervised` example of nok-init takes the
//! place of nokd and fails on purpose to test supervision.
//!
//! Boots that must keep running, reboot or power off. QEMU exits for both of the
//! last two, so the reason it reports over QMP tells them apart. A kernel panic
//! also ends in a reset and is checked first. The last boots run the real nokd,
//! with certificates made for the test and without, and then reach it from outside
//! the VM with nokctl.

use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::kernel::Profile;
use crate::vm::{self, Arch, DirectBoot, Forward};
use crate::{e2fsprogs, test_net, test_ntp, util};

/// Messages nok-init prints on startup, in order.
const EXPECTED: &[&str] = &[
    "started as pid 1",
    "logging to /dev/kmsg",
    "early mounts: 9 ok, 0 failed",
];

/// Messages when the `supervised` example runs in place of nokd.
const SUPERVISED: &[&str] = &[
    "nokd exited with code 3, restarting in 200 ms",
    "nokd was killed by signal 6, restarting in 400 ms",
    "supervised: run 3, 0 zombies",
];

/// Messages when the real nokd is asked to stop by a reboot.
const NOKD_STOPS: &[&str] = &[
    "shutdown: Reboot requested",
    "shutdown: stopping nokd",
    "nokd stopping",
    "nokd stopped",
    "shutdown: nokd exited with code 0",
    "shutdown: all processes ended",
    "shutdown: unmounted 8, 0 failed",
    "shutdown: reboot now",
];

/// One boot of the test.
#[derive(Debug)]
struct Case {
    name: &'static str,
    /// Messages after [`EXPECTED`], in order: from the service, then the rest.
    service: &'static [&'static str],
    messages: &'static [&'static str],
    /// Why QEMU must end, or `None` if the machine must keep running.
    end: Option<&'static str>,
    /// Address for [`test_net`], which runs after the messages of the service
    /// and reboots the VM.
    outside: Option<&'static str>,
}

const CASES: &[Case] = &[
    Case {
        name: "supervise",
        service: SUPERVISED,
        messages: &[],
        end: None,
        outside: None,
    },
    Case {
        name: "reboot",
        service: SUPERVISED,
        messages: &[
            "shutdown: Reboot requested",
            "shutdown: stopping nokd",
            "shutdown: nokd ended by signal 15",
            "shutdown: all processes ended",
            "shutdown: unmounted 8, 0 failed",
            "shutdown: reboot now",
        ],
        end: Some("guest-reset"),
        outside: None,
    },
    Case {
        name: "poweroff",
        service: SUPERVISED,
        messages: &[
            "supervised: ignoring SIGTERM, with an orphan",
            "shutdown: PowerOff requested",
            "shutdown: nokd did not stop, killing it",
            "shutdown: nokd ended by signal 9",
            "shutdown: stopping remaining processes",
            "shutdown: killing remaining processes",
            "shutdown: all processes ended",
            "shutdown: unmounted 8, 0 failed",
            "shutdown: power off now",
        ],
        end: Some("guest-shutdown"),
        outside: None,
    },
    Case {
        name: "nokd",
        service: &["nokd started", "management API listening"],
        messages: NOKD_STOPS,
        end: Some("guest-reset"),
        outside: None,
    },
    Case {
        name: "net-dhcp",
        service: &[
            "nokd started",
            "network configured",
            "supervised: address 10.0.2.15, gateway 10.0.2.2, dns 10.0.2.3",
            // As far as the test time server says; not as far as its forged
            // answers say.
            "supervised: clock moved forward 3 h",
            // The second run takes over the address of the first one.
            "nokd was killed by signal 9, restarting in 200 ms",
            "nokd started",
            "network configured",
        ],
        messages: NOKD_STOPS,
        end: Some("guest-reset"),
        outside: Some("10.0.2.15/24"),
    },
    Case {
        name: "net-static",
        service: &[
            "nokd started",
            "network configured",
            "supervised: address 10.0.2.77, gateway 10.0.2.2, dns 10.0.2.3",
            "supervised: clock moved forward 3 h",
        ],
        messages: NOKD_STOPS,
        end: Some("guest-reset"),
        outside: Some("10.0.2.77/24"),
    },
    Case {
        name: "nokd-nocert",
        service: &[
            "nokd started",
            "management API closed: cannot read /nonexistent",
        ],
        messages: NOKD_STOPS,
        end: Some("guest-reset"),
        outside: None,
    },
    Case {
        name: "config",
        service: &[
            "nokd started",
            "machine configuration loaded",
            "--ntp-server ignored",
            "host name set",
            "network configured",
            "supervised: address 10.0.2.88, gateway 10.0.2.2, dns 10.0.2.3",
            "supervised: host name nokos-test-1",
            // Only the time server of the drive gives this.
            "supervised: clock moved forward 3 h",
        ],
        messages: NOKD_STOPS,
        end: Some("guest-reset"),
        outside: Some("10.0.2.88/24"),
    },
    Case {
        name: "config-bad",
        service: &[
            "nokd started",
            "machine configuration not used: hostname",
            // The defaults.
            "network configured",
        ],
        messages: NOKD_STOPS,
        end: Some("guest-reset"),
        outside: None,
    },
];

/// Configuration drives for some boots; `@NTP@` is the port of [`test_ntp`].
const DRIVES: &[(&str, &str)] = &[
    (
        "config",
        "version: 1\n\
         hostname: nokos-test-1\n\
         network:\n  ipv4:\n    address: 10.0.2.88/24\n    gateway: 10.0.2.2\n    dns: [10.0.2.3]\n\
         time:\n  servers: [\"10.0.2.2:@NTP@\"]\n",
    ),
    ("config-bad", "version: 1\nhostname: Not_A_Host_Name\n"),
];

/// Never allowed on the console.
const FORBIDDEN: &[&str] = &["Kernel panic", "panicked at", "shutdown: still running"];

/// How long nok-init must keep running after the last message.
const SETTLE: Duration = Duration::from_secs(1);

pub fn run(kernel: Option<PathBuf>, timeout: Duration) -> Result<()> {
    if !vm::kvm_available() {
        eprintln!("warning: /dev/kvm not available, using TCG emulation (slow)");
    }
    crate::build(Arch::X86_64, false)?;
    let init = util::target_dir()
        .join(Arch::X86_64.musl_target())
        .join("release")
        .join("nok-init");

    let mut cargo = Command::new(util::env_or("CARGO", "cargo"));
    cargo.current_dir(util::workspace_root()).args([
        "build",
        "--release",
        "--package",
        "nok-init",
        "--example",
        "supervised",
        "--target",
        Arch::X86_64.musl_target(),
    ]);
    util::run(cargo)?;
    let service = init.with_file_name("examples").join("supervised");

    let work = util::target_dir().join("xtask").join("test-vm");
    fs::create_dir_all(&work)?;
    let initrd = work.join("initramfs.cpio");
    let nokctl = test_net::build_nokctl()?;
    let pki = std::path::absolute(work.join("pki"))?;
    test_net::make_certificates(&pki)?;
    let read = |path: &Path| fs::read(path).with_context(|| format!("read {}", path.display()));
    let mut files = vec![
        ("init", 0o755, read(&init)?),
        (
            "usr/bin/nok-state",
            0o755,
            read(&init.with_file_name("nok-state"))?,
        ),
        ("usr/bin/nokd", 0o755, read(&service)?),
        (
            "usr/bin/nokd-real",
            0o755,
            read(&init.with_file_name("nokd"))?,
        ),
        ("var/lib/nok/pki/ca.crt", 0o644, read(&pki.join("ca.crt"))?),
        (
            "var/lib/nok/pki/node.crt",
            0o644,
            read(&pki.join("node.crt"))?,
        ),
        (
            "var/lib/nok/pki/node.key",
            0o600,
            read(&pki.join("node.key"))?,
        ),
    ];
    let sbin: Vec<_> = e2fsprogs::programs("x86_64")?
        .into_iter()
        .map(|(name, data)| (format!("usr/sbin/{name}"), data))
        .collect();
    for (path, data) in &sbin {
        files.push((path, 0o755, data.clone()));
    }
    fs::write(&initrd, initramfs(&files)?)?;

    let kernel = match kernel {
        Some(k) => k,
        None => built_kernel(&util::target_dir())?,
    };

    let files = Files {
        kernel: &kernel,
        initrd: &initrd,
        work: &work,
        nokctl: &nokctl,
        pki: &pki,
        ntp_port: test_ntp::start()?,
    };
    let logs = CASES
        .iter()
        .map(|case| boot(case, &files, timeout))
        .collect::<Result<Vec<_>>>();
    // One file with all boots for the CI artifact, also after a failure.
    let all: Vec<String> = CASES
        .iter()
        .map(|c| {
            let log = read_lossy(&work.join(format!("console-{}.log", c.name)));
            format!("==== {} ====\n{log}", c.name)
        })
        .collect();
    let combined = work.join("console.log");
    fs::write(&combined, all.join("\n"))?;
    logs?;
    println!("console log: {}", combined.display());
    Ok(())
}

/// What every boot uses.
struct Files<'a> {
    kernel: &'a Path,
    initrd: &'a Path,
    work: &'a Path,
    nokctl: &'a Path,
    pki: &'a Path,
    /// Of [`test_ntp`], which every boot may use.
    ntp_port: u16,
}

fn boot(case: &Case, files: &Files<'_>, timeout: Duration) -> Result<()> {
    let log = files.work.join(format!("console-{}.log", case.name));
    let qmp = files.work.join(format!("qmp-{}.log", case.name));
    let _ = fs::remove_file(&log);
    let outside = test_net::Outside {
        nokctl: files.nokctl,
        pki: files.pki,
        port: test_net::free_port()?,
    };
    let guest = case.outside.map(|address| {
        let address = address.split('/').next().unwrap_or_default();
        format!("{address}:50443")
    });
    // `quiet` keeps informational kernel messages from interleaving with
    // nok-init's line on the shared console (seen on nokos-ci with KVM).
    // Warnings and panics are still printed.
    let append = format!(
        "rdinit=/init quiet nok.test={} nok.test.ntp={}",
        case.name, files.ntp_port
    );
    let drive = match DRIVES.iter().find(|(name, _)| *name == case.name) {
        Some((_, config)) => {
            let config = config.replace("@NTP@", &files.ntp_port.to_string());
            Some(config_drive(files.work, case.name, &config)?)
        }
        None => None,
    };
    let mut cmd = vm::direct_boot_command(&DirectBoot {
        arch: Arch::X86_64,
        kernel: files.kernel,
        initrd: Some(files.initrd),
        disk: drive.as_deref(),
        append: &append,
        memory_mb: 512,
        serial_log: Some(log.clone()),
        forward: guest.as_deref().map(|guest| Forward {
            host_port: outside.port,
            guest,
        }),
        reboot: false,
    });
    cmd.args(["-qmp", "stdio"])
        .stdin(Stdio::piped())
        .stdout(fs::File::create(&qmp)?);
    eprintln!("+ {}", util::render(&cmd));
    let mut child = cmd.spawn().context("failed to start QEMU")?;
    // QMP sends events only after this. The pipe stays open in `child`. If QEMU
    // already exited, the loop below reports it.
    if let Some(stdin) = &mut child.stdin {
        let _ = stdin.write_all(b"{\"execute\":\"qmp_capabilities\"}\n");
    }

    let start = Instant::now();
    let mut to_check = case.outside;
    let mut checked = Ok(());
    let exited = loop {
        if child.try_wait()?.is_some() {
            break true;
        }
        if let Some(address) = to_check
            && missing_of(&[EXPECTED, case.service], &read_lossy(&log)).is_none()
        {
            to_check = None;
            checked = outside.check(address);
            if checked.is_err() {
                let _ = child.kill();
            }
        }
        let up = case.end.is_none() && missing(case, &read_lossy(&log)).is_none();
        if up || start.elapsed() > timeout {
            if up {
                std::thread::sleep(SETTLE);
            }
            let exited = child.try_wait()?.is_some();
            let _ = child.kill();
            let _ = child.wait();
            break exited;
        }
        std::thread::sleep(Duration::from_millis(200));
    };

    let console = read_lossy(&log);
    let reason = exited.then(|| shutdown_reason(&read_lossy(&qmp)));
    let judged = judge(case, &console, reason.as_ref().map(|r| r.as_deref()));
    if let Err(e) = checked.and(judged) {
        eprintln!("---- console (last 40 lines) ----");
        let lines: Vec<&str> = console.lines().collect();
        for l in &lines[lines.len().saturating_sub(40)..] {
            eprintln!("{l}");
        }
        return Err(e.context(format!("boot test {:?}", case.name)));
    }
    println!(
        "PASS {}: {} messages, {} ({:.1}s)",
        case.name,
        EXPECTED.len() + case.service.len() + case.messages.len(),
        case.end.unwrap_or("pid 1 still running"),
        start.elapsed().as_secs_f64()
    );
    Ok(())
}

/// `ended`: `None` if QEMU was still running, else the reason it reported.
fn judge(case: &Case, console: &str, ended: Option<Option<&str>>) -> Result<()> {
    if let Some(text) = FORBIDDEN.iter().find(|t| console.contains(**t)) {
        bail!("console contains {text:?}");
    }
    if let Some(message) = missing(case, console) {
        bail!("missing or out of order: {message:?} (QEMU ended: {ended:?})");
    }
    if ended != case.end.map(Some) {
        bail!("QEMU ended: {ended:?}, expected {:?}", case.end);
    }
    Ok(())
}

/// Reason in the QMP SHUTDOWN event, such as `guest-reset`.
fn shutdown_reason(qmp: &str) -> Option<String> {
    let event = qmp.lines().find(|l| l.contains("\"SHUTDOWN\""))?;
    let value = event.split_once("\"reason\":")?.1;
    Some(value.split('"').nth(1)?.to_owned())
}

/// Makes a 1 MiB FAT disk labelled NOKCONFIG with `config.yaml`, using
/// mkfs.fat and mtools.
fn config_drive(work: &Path, name: &str, config: &str) -> Result<PathBuf> {
    let image = work.join(format!("drive-{name}.img"));
    let text = work.join(format!("drive-{name}.yaml"));
    let _ = fs::remove_file(&image);
    fs::write(&text, config)?;
    let mut mkfs = Command::new("mkfs.fat");
    mkfs.args(["-C", "-n", "NOKCONFIG"]).arg(&image).arg("1024");
    util::run(mkfs)?;
    let mut copy = Command::new("mcopy");
    copy.arg("-i").arg(&image).arg(&text).arg("::config.yaml");
    util::run(copy)?;
    Ok(image)
}

/// Most recently built NokOS kernel: built directly, or in the builder
/// container, which has its own target directory.
fn built_kernel(target: &Path) -> Result<PathBuf> {
    [target.to_path_buf(), target.join("builder")]
        .iter()
        .map(|dir| Profile::VirtX86_64.built_image(dir))
        .filter_map(|image| Some((fs::metadata(&image).ok()?.modified().ok()?, image)))
        .max()
        .map(|(_, image)| image)
        .context(
            "no NokOS kernel found. Build it with \
             `cargo xtask builder run cargo xtask kernel`, or pass --kernel",
        )
}

/// File contents so far; tolerates bytes that are not UTF-8.
fn read_lossy(path: &Path) -> String {
    fs::read(path)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default()
}

/// First expected message that is not on the console after the ones before it.
fn missing(case: &Case, console: &str) -> Option<&'static str> {
    missing_of(&[EXPECTED, case.service, case.messages], console)
}

fn missing_of(groups: &[&[&'static str]], console: &str) -> Option<&'static str> {
    let mut rest = console;
    for message in groups.iter().copied().flatten() {
        match rest.split_once(message) {
            Some((_, after)) => rest = after,
            None => return Some(message),
        }
    }
    None
}

/// Builds an uncompressed newc cpio archive with `/dev/console` and `files`
/// (path, mode, contents).
///
/// `/dev/console` must exist in the initramfs: the kernel opens it to give
/// init its stdin/stdout/stderr, and devtmpfs is not mounted yet.
pub fn initramfs(files: &[(&str, u32, Vec<u8>)]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut ino = 1;
    let mut entry = |name: &str, mode: u32, rdev: (u32, u32), data: &[u8]| -> Result<()> {
        let namesize = name.len() + 1;
        let filesize = u32::try_from(data.len()).context("file too large for cpio")?;
        let header = format!(
            "070701{ino:08x}{mode:08x}{:08x}{:08x}{:08x}{:08x}{filesize:08x}{:08x}{:08x}{:08x}{:08x}{namesize:08x}{:08x}",
            0, 0, 1, 0, 0, 0, rdev.0, rdev.1, 0
        );
        ino += 1;
        out.write_all(header.as_bytes())?;
        out.write_all(name.as_bytes())?;
        out.push(0);
        pad4(&mut out);
        out.write_all(data)?;
        pad4(&mut out);
        Ok(())
    };
    entry("dev", 0o040755, (0, 0), &[])?;
    entry("dev/console", 0o020600, (5, 1), &[])?;
    let mut dirs = BTreeSet::new();
    for (path, mode, data) in files {
        // The kernel needs every parent directory before the file.
        for (end, _) in path.match_indices('/') {
            if dirs.insert(&path[..end]) {
                entry(&path[..end], 0o040755, (0, 0), &[])?;
            }
        }
        entry(path, 0o100000 | mode, (0, 0), data)?;
    }
    entry("TRAILER!!!", 0, (0, 0), &[])?;
    Ok(out)
}

fn pad4(buf: &mut Vec<u8>) {
    while !buf.len().is_multiple_of(4) {
        buf.push(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_kernel_picks_the_newest_image() {
        let dir = std::env::temp_dir().join(format!("xtask-kernel-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        assert!(built_kernel(&dir).is_err());

        let host = Profile::VirtX86_64.built_image(&dir);
        let builder = Profile::VirtX86_64.built_image(&dir.join("builder"));
        for (image, secs) in [(&host, 2), (&builder, 1)] {
            fs::create_dir_all(image.parent().unwrap()).unwrap();
            let time = std::time::UNIX_EPOCH + Duration::from_secs(secs);
            fs::File::create(image).unwrap().set_modified(time).unwrap();
        }
        assert_eq!(built_kernel(&dir).unwrap(), host);
        fs::remove_file(&host).unwrap();
        assert_eq!(built_kernel(&dir).unwrap(), builder);
        fs::remove_dir_all(&dir).unwrap();
    }

    fn case(name: &str) -> &'static Case {
        CASES.iter().find(|c| c.name == name).unwrap()
    }

    fn good_console(case: &Case) -> String {
        [EXPECTED, case.service, case.messages].concat().join("\n")
    }

    #[test]
    fn missing_reports_the_first_absent_message() {
        let case = case("supervise");
        assert_eq!(missing(case, ""), Some(EXPECTED[0]));
        assert_eq!(missing(case, EXPECTED[0]), Some(EXPECTED[1]));
        assert_eq!(missing(case, &EXPECTED.join("\n")), Some(SUPERVISED[0]));
        let good = good_console(case);
        assert_eq!(missing(case, &good), None);
        let reversed: Vec<_> = good.lines().rev().collect();
        assert!(missing(case, &reversed.join("\n")).is_some());
    }

    #[test]
    fn every_drive_belongs_to_a_boot() {
        for (name, _) in DRIVES {
            assert!(CASES.iter().any(|c| c.name == *name), "{name}");
        }
    }

    #[test]
    fn each_case_accepts_only_its_own_ending() {
        let endings = [
            None,
            Some(Some("guest-reset")),
            Some(Some("guest-shutdown")),
        ];
        for case in CASES {
            let console = good_console(case);
            for ended in endings {
                let ok = judge(case, &console, ended).is_ok();
                assert_eq!(ok, ended == case.end.map(Some), "{} {ended:?}", case.name);
            }
            // QEMU ended without reporting why.
            assert!(judge(case, &console, Some(None)).is_err());
        }
    }

    #[test]
    fn kernel_panic_is_never_a_reboot() {
        let case = case("reboot");
        let console = good_console(case) + "\nKernel panic - not syncing";
        assert!(judge(case, &console, Some(Some("guest-reset"))).is_err());
    }

    #[test]
    fn shutdown_reason_comes_from_the_shutdown_event() {
        let qmp = "{\"QMP\": {}}\n{\"return\": {}}\n{\"timestamp\": {}, \"event\": \"SHUTDOWN\", \
                   \"data\": {\"guest\": true, \"reason\": \"guest-reset\"}}\n";
        assert_eq!(shutdown_reason(qmp).as_deref(), Some("guest-reset"));
        assert_eq!(shutdown_reason("{\"return\": {}}\n"), None);
    }

    #[test]
    fn initramfs_has_newc_entries_and_alignment() {
        let files = [
            ("init", 0o755, b"#!fake".to_vec()),
            ("usr/bin/nokd", 0o755, b"#!service".to_vec()),
            ("usr/bin/key", 0o600, b"key".to_vec()),
        ];
        let archive = initramfs(&files).unwrap();
        assert!(archive.starts_with(b"070701"));
        assert_eq!(archive.len() % 4, 0);
        let text = String::from_utf8_lossy(&archive);
        for name in [
            "dev\0",
            "dev/console\0",
            "init\0",
            "usr\0",
            "usr/bin\0",
            "usr/bin/nokd\0",
            "TRAILER!!!\0",
        ] {
            assert_eq!(text.matches(name).count(), 1, "{name:?}");
        }
        let pos = text.find("usr/bin/key").unwrap();
        assert_eq!(&text[pos - 110..pos][14..22], "00008180"); // mode 100600
        // dev/console is a character device 5:1.
        let pos = text.find("dev/console").unwrap();
        let header = &text[pos - 110..pos];
        assert_eq!(&header[14..22], "00002180"); // mode 020600
        assert_eq!(&header[78..86], "00000005"); // rdevmajor
        assert_eq!(&header[86..94], "00000001"); // rdevminor
    }
}
