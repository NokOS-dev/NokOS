//! Stands in for a service in `cargo xtask test vm`.
//!
//! Run 1 leaves an orphan behind and exits with code 3, run 2 aborts, and run 3
//! keeps running and reports whether PID 1 reaped everything. With `nok.test=` on the
//! kernel command line, run 3 then asks PID 1 to shut down:
//!
//! - `reboot`: with SIGTERM; it ends normally itself
//! - `poweroff`: with SIGUSR2; it ignores SIGTERM and leaves an orphan that does too
//!
//! With `nok.test=nokd` or `nok.test=nokd-nocert` it becomes the real nokd instead,
//! and a helper process asks PID 1 to reboot a few seconds later.
//!
//! With `nok.test=config` it becomes the real nokd, which reads a configuration
//! drive, and a helper prints what was set. `nok.test=config-bad` gives a wrong
//! configuration and reboots a few seconds later.
//!
//! With `nok.test=state-new`, `state-keep`, `state-grow` or `state-foreign` it
//! reports what is mounted on `/var`, writes or checks a file there, and asks
//! PID 1 to reboot, or to power off after `state-grow`.
//!
//! The certificates of the test are in [`TEST_PKI`]: `/var` is mounted over the
//! initramfs.
//!
//! With `nok.test=node-host` it checks the host paths for kubelet and runs
//! `mount` and `umount` (nok-mount), then asks PID 1 to reboot (WBS 3.4).
//!
//! With `nok.test=cni` it becomes `cni-check` (an example of nok-net), which
//! runs the CNI plugins of the root filesystem (WBS 3.6).
//!
//! With `nok.test=runtime` it becomes `runtime-check` (the `vm-check` example of
//! nok-runtime), which creates and runs containers (WBS 2.8).
//!
//! With `nok.test=unpack` it becomes `unpack-check` (an example of
//! nok-image), which unpacks layers and runs a container on overlayfs
//! (WBS 2.6).
//!
//! With `nok.test=recover` it becomes `recover-check` (an example of
//! nok-runtime), which leaves containers behind, kills itself and then
//! becomes the real nokd, which finds them again (WBS 2.11).
//!
//! With `nok.test=ctr` it becomes the real nokd, which runs debug containers
//! that the test asks for from outside (WBS 2.13).
//! With `nok.test=cri-stats` it also starts a client of nokd's CRI socket
//! to check container statistics, resources and log reopening (WBS 3.12).
//!
//! With `nok.test=apps` it becomes the real nokd, which runs public images
//! (WBS 2.14). A helper kills that first nokd when the test outside runs a
//! container named `kill-nokd`; nok-init starts nokd again.
//!
//! With `nok.test=net-dhcp` or `nok.test=net-static` it also becomes the real nokd. A
//! helper then prints the network settings and how far the clock was set, and, for
//! DHCP, kills nokd once to test a restart. The test reboots the machine from
//! outside.

#[cfg(target_os = "linux")]
#[path = "supervised/critest.rs"]
mod critest;

use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, UdpSocket};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio, exit};
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime};
use std::{env, fs, io, process};

const COUNTER: &str = "/run/supervised-runs";
const TEST_PKI: &str = "/etc/nok-test/pki";
/// Made by nokd for a container named `kill-nokd` (`nok.test=apps`).
const KILL_REQUEST: &str = "/run/nok/containers/kill-nokd";
/// Written on the first boot with a STATE partition, read on the next ones.
const STATE_FILE: &str = "/var/lib/nok/state-test";

fn main() {
    match env::args().nth(1).as_deref() {
        Some("orphan") => {
            sleep(Duration::from_millis(100));
            return;
        }
        // Becomes an orphan when the process in the middle exits.
        Some("stubborn-parent") => {
            let me = env::current_exe().expect("own path");
            #[expect(clippy::zombie_processes, reason = "PID 1 has to reap it")]
            let mut child = Command::new(me)
                .arg("stubborn")
                .stdout(Stdio::piped())
                .spawn()
                .expect("stubborn process");
            // Wait until it ignores SIGTERM.
            let mut ready = [0];
            let out = child.stdout.as_mut().expect("pipe");
            out.read_exact(&mut ready).expect("ready byte");
            return;
        }
        Some("stubborn") => {
            signals::ignore_term();
            print!("x");
            io::stdout().flush().expect("report ready");
            forever();
        }
        Some("reboot-later") => {
            sleep(Duration::from_secs(5));
            signals::ask_reboot();
            forever();
        }
        Some("show-network") => {
            let clock = Clock::now();
            show_network();
            clock.show_jump();
            return;
        }
        Some("show-config") => {
            let clock = Clock::now();
            show_network();
            let hostname = fs::read_to_string("/proc/sys/kernel/hostname").expect("host name");
            println!("supervised: host name {}", hostname.trim());
            clock.show_jump();
            return;
        }
        #[cfg(target_os = "linux")]
        Some("critest") => {
            critest::run();
            return;
        }
        Some(helper @ ("cri-apparmor-check" | "cri-stats-check" | "nri-check")) => {
            let error = Command::new(format!("/usr/bin/{helper}")).exec();
            panic!("cannot run {helper}: {error}");
        }
        Some("show-network-and-kill") => {
            let clock = Clock::now();
            show_network();
            clock.show_jump();
            signals::kill_parent();
            return;
        }
        // The test outside picks the moment: it runs a container of this
        // name, whose directory nokd makes.
        Some("kill-nokd-on-request") => {
            while fs::metadata(KILL_REQUEST).is_err() {
                sleep(Duration::from_millis(100));
            }
            println!("supervised: killing nokd as asked");
            signals::kill_parent();
            return;
        }
        _ => {}
    }
    let cmdline = fs::read_to_string("/proc/cmdline").expect("read command line");
    let words: Vec<_> = cmdline.split_whitespace().collect();
    if let Some(test) = words.iter().find_map(|w| w.strip_prefix("nok.test=state-")) {
        state(test);
    }
    if words.contains(&"nok.test=node-host") {
        node_host();
    }
    if words.contains(&"nok.test=cni") {
        let error = Command::new("/usr/bin/cni-check").exec();
        panic!("cannot run cni-check: {error}");
    }
    if words.contains(&"nok.test=runtime") {
        // Keeps the PID, so it runs as the supervised service.
        let error = Command::new("/usr/bin/runtime-check").exec();
        panic!("cannot run runtime-check: {error}");
    }
    if words.contains(&"nok.test=unpack") {
        let error = Command::new("/usr/bin/unpack-check").exec();
        panic!("cannot run unpack-check: {error}");
    }
    if words.contains(&"nok.test=recover") {
        let error = Command::new("/usr/bin/recover-check").exec();
        panic!("cannot run recover-check: {error}");
    }
    if words.contains(&"nok.test=nokd") {
        become_nokd(Some("reboot-later"), &[]);
    } else if words.contains(&"nok.test=nokd-nocert") {
        become_nokd(Some("reboot-later"), &["--cert", "/nonexistent"]);
    } else if words.contains(&"nok.test=config") {
        // The configuration drive names the right time server; this wrong one
        // must be ignored.
        become_nokd(Some("show-config"), &["--ntp-server=10.0.2.2:9"]);
    } else if words.contains(&"nok.test=config-bad") {
        become_nokd(Some("reboot-later"), &[]);
    } else if words.contains(&"nok.test=ctr") {
        become_nokd(None, &[]);
    }
    let run = fs::read_to_string(COUNTER)
        .ok()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0)
        + 1;
    fs::write(COUNTER, run.to_string()).expect("write run counter");
    // The time server of the test, on the machine that runs QEMU.
    let ntp = words
        .iter()
        .find_map(|w| w.strip_prefix("nok.test.ntp="))
        .map(|port| format!("--ntp-server=10.0.2.2:{port}"))
        .unwrap_or_default();
    if words.contains(&"nok.test=critest") {
        if run == 1 {
            let prepared = Command::new("/usr/bin/cri-apparmor-check")
                .arg("prepare-suite")
                .status();
            match prepared {
                Ok(status) if status.success() => {}
                Ok(status) => {
                    println!("critest-test: environment failure: AppArmor preparation: {status}");
                    return;
                }
                Err(error) => {
                    println!("critest-test: environment failure: AppArmor preparation: {error}");
                    return;
                }
            }
        }
        // Keep the same isolated network even if the configuration drive
        // could not be read. There must never be a DHCP default route here.
        become_nokd(
            (run == 1).then_some("critest"),
            &["--net-address=10.0.2.15/24", "--net-dns=127.0.0.1", &ntp],
        );
    } else if words.contains(&"nok.test=cri-apparmor") {
        if run == 1 {
            let status = Command::new("/usr/bin/cri-apparmor-check")
                .arg("prepare")
                .status()
                .expect("prepare AppArmor test policy");
            assert!(status.success(), "AppArmor policy preparation failed");
        }
        become_nokd_with_env(
            (run == 1).then_some("cri-apparmor-check"),
            &[],
            &[("NOK_TEST_MANAGED_EXECSYNC", "1")],
        );
    } else if words.contains(&"nok.test=cri-stats") {
        become_nokd_with_env(
            (run == 1).then_some("cri-stats-check"),
            &[],
            &[("NOK_TEST_MANAGED_EXECSYNC", "1")],
        );
    } else if words.contains(&"nok.test=nri") {
        become_nokd((run == 1).then_some("nri-check"), &[]);
    } else if words.contains(&"nok.test=net-dhcp") {
        become_nokd((run == 1).then_some("show-network-and-kill"), &[&ntp]);
    } else if words.contains(&"nok.test=apps") {
        // Only the first nokd is killed; the one nok-init starts next stays.
        become_nokd((run == 1).then_some("kill-nokd-on-request"), &[]);
    } else if words.contains(&"nok.test=net-static") {
        let args = [
            "--net-address=10.0.2.77/24",
            "--net-gateway=10.0.2.2",
            "--net-dns=10.0.2.3",
            &ntp,
        ];
        become_nokd(Some("show-network"), &args);
    }
    match run {
        1 => {
            let me = env::current_exe().expect("own path");
            let orphan = Command::new(me).arg("orphan").spawn().expect("orphan");
            println!("supervised: run 1, orphan pid {}", orphan.id());
            exit(3);
        }
        2 => process::abort(),
        _ => {
            sleep(Duration::from_secs(1));
            println!("supervised: run {run}, {} zombies", zombies());
            if words.contains(&"nok.test=reboot") {
                // Long enough for the test to see PID 1 running normally.
                sleep(Duration::from_secs(1));
                signals::ask_reboot();
            } else if words.contains(&"nok.test=poweroff") {
                signals::ignore_term();
                stubborn_orphan();
                signals::ask_power_off();
            }
            forever()
        }
    }
}

/// Keeps the PID, so nok-init supervises the real nokd.
fn become_nokd(helper: Option<&str>, args: &[&str]) -> ! {
    become_nokd_with_env(helper, args, &[])
}

#[expect(clippy::zombie_processes, reason = "the machine reboots first")]
fn become_nokd_with_env(helper: Option<&str>, args: &[&str], env: &[(&str, &str)]) -> ! {
    let me = env::current_exe().expect("own path");
    if let Some(helper) = helper {
        Command::new(me)
            .arg(helper)
            .spawn()
            .expect("helper process");
    }
    let mut command = Command::new("/usr/bin/nokd-real");
    command
        .env_remove("NOK_TEST_MANAGED_EXECSYNC")
        .envs(env.iter().copied());
    if helper == Some("cri-stats-check") {
        command.env("NOK_LOG", "info,nokd::containers::cri::stop_start=debug");
    }
    for (flag, file) in [
        ("--ca", "ca.crt"),
        ("--cert", "node.crt"),
        ("--key", "node.key"),
    ] {
        if !args.contains(&flag) {
            command.arg(flag).arg(format!("{TEST_PKI}/{file}"));
        }
    }
    let error = command.args(args).exec();
    panic!("cannot run nokd: {error}");
}

/// Checks `/var` for the boots with a STATE partition.
fn state(test: &str) -> ! {
    let (fstype, options) = var_mount().expect("/var is mounted");
    println!("supervised: /var is {fstype} ({options})");
    match test {
        "new" => {
            fs::write(STATE_FILE, "kept").expect("write in /var");
            println!("supervised: wrote a file in /var");
        }
        "keep" | "grow" => {
            let kept = fs::read_to_string(STATE_FILE).unwrap_or_default();
            assert_eq!(kept, "kept", "the file in /var");
            println!("supervised: the file in /var is still there");
        }
        _ => {}
    }
    if test == "grow" {
        let mib = signals::var_mib();
        assert!(mib > 100, "/var holds {mib} MiB");
        println!("supervised: /var holds more than 100 MiB");
        signals::ask_power_off();
    } else {
        signals::ask_reboot();
    }
    forever()
}

/// Checks the host paths and the mount helper for kubelet, then asks PID 1 to
/// reboot (#97).
fn node_host() -> ! {
    let info = fs::read_to_string("/proc/self/mountinfo").expect("read mountinfo");
    assert!(shared(&info, "/"), "/ is not shared");
    println!("supervised: / is shared");
    let (mount, fstype) = mount_line(&info, "/sys/kernel/security").expect("securityfs mount");
    assert_eq!(fstype, "securityfs");
    assert!(mount.split_whitespace().any(|field| field == "unbindable"));
    let lsm = fs::read_to_string("/sys/kernel/security/lsm").expect("active LSMs");
    let active: Vec<_> = lsm.trim().split(',').collect();
    let expected = ["landlock", "lockdown", "apparmor", "bpf"];
    let selected: Vec<_> = active
        .into_iter()
        .filter(|name| expected.contains(name))
        .collect();
    assert_eq!(selected, expected);
    let enabled = fs::read("/sys/module/apparmor/parameters/enabled").expect("AppArmor enabled");
    assert!(enabled.starts_with(b"Y\n"));
    println!(
        "supervised: host securityfs is unbindable, LSMs {}",
        lsm.trim()
    );
    for path in [
        "/etc/cni/net.d",
        "/opt/cni/bin",
        "/etc/kubernetes",
        "/var/lib/kubelet",
    ] {
        assert!(shared(&info, path), "{path} is not a shared mount");
        let file = format!("{path}/.nok-test");
        fs::write(&file, "x").unwrap_or_else(|e| panic!("write in {path}: {e}"));
        fs::remove_file(&file).expect("remove the test file");
    }
    println!("supervised: host paths are shared mounts and writable");

    let tmpfs = "/var/lib/kubelet/nok-tmpfs";
    fs::create_dir_all(tmpfs).expect("make the tmpfs mount point");
    helper(
        "mount",
        &["-t", "tmpfs", "-o", "size=1m,nosuid,nodev", "tmpfs", tmpfs],
    );
    let info = fs::read_to_string("/proc/self/mountinfo").expect("read mountinfo");
    assert_eq!(mount_line(&info, tmpfs).map(|l| l.1), Some("tmpfs"));
    println!("supervised: mount -t tmpfs ok");

    let (source, target) = ("/var/lib/kubelet/nok-source", "/var/lib/kubelet/nok-ro");
    for dir in [source, target] {
        fs::create_dir_all(dir).expect("make a bind folder");
    }
    fs::write(format!("{source}/file"), "kept").expect("write the bind source");
    helper("mount", &["-o", "bind,ro", source, target]);
    let read = fs::read_to_string(format!("{target}/file")).expect("read through the bind");
    assert_eq!(read, "kept");
    let error = fs::write(format!("{target}/new"), "x").expect_err("the bind is read-only");
    assert_eq!(error.raw_os_error(), Some(30), "EROFS: {error}");
    println!("supervised: read-only bind ok");

    helper("umount", &[target]);
    helper("umount", &[tmpfs]);
    let again = Command::new("/usr/bin/umount")
        .arg(tmpfs)
        .output()
        .expect("run umount");
    let stderr = String::from_utf8_lossy(&again.stderr);
    assert_eq!(again.status.code(), Some(32), "{stderr}");
    assert!(stderr.contains("not mounted"), "{stderr}");
    println!("supervised: umount says not mounted");
    signals::ask_reboot();
    forever()
}

/// Runs `/usr/bin/<name>` with `args`; it must succeed.
fn helper(name: &str, args: &[&str]) {
    let out = Command::new(format!("/usr/bin/{name}"))
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("run {name}: {e}"));
    assert!(
        out.status.success(),
        "{name} {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Whether the mount on `path` takes part in shared propagation.
fn shared(info: &str, path: &str) -> bool {
    mount_line(info, path).is_some_and(|(optional, _)| optional.contains("shared:"))
}

/// The optional fields and the filesystem type of the last mount on `path`.
fn mount_line<'a>(info: &'a str, path: &str) -> Option<(&'a str, &'a str)> {
    // "id parent major:minor root mount-point options optional... - type ...".
    info.lines().rev().find_map(|line| {
        let (left, right) = line.split_once(" - ")?;
        let mut fields = left.splitn(7, ' ').skip(4);
        if fields.next()? != path {
            return None;
        }
        let optional = fields.nth(1).unwrap_or("");
        Some((optional, right.split(' ').next()?))
    })
}

/// Filesystem type and options of `/var`.
fn var_mount() -> Option<(String, String)> {
    // "id parent major:minor root mount-point options ... - type source ...".
    let info = fs::read_to_string("/proc/self/mountinfo").ok()?;
    info.lines().rev().find_map(|line| {
        let (left, right) = line.split_once(" - ")?;
        let mut left = left.split(' ').skip(4);
        if left.next()? != "/var" {
            return None;
        }
        let options = left.next()?.to_owned();
        Some((right.split(' ').next()?.to_owned(), options))
    })
}

/// The wall clock and a clock that never jumps, read together.
struct Clock {
    wall: SystemTime,
    steady: Instant,
}

impl Clock {
    fn now() -> Self {
        Self {
            wall: SystemTime::now(),
            steady: Instant::now(),
        }
    }

    /// How far the wall clock was set forward since `self`, in seconds.
    fn jump(&self) -> i64 {
        let wall = SystemTime::now()
            .duration_since(self.wall)
            .map_or(0, |d| d.as_secs() as i64);
        wall - self.steady.elapsed().as_secs() as i64
    }

    /// Waits until the clock was set forward by an hour or more, then prints
    /// by how many hours.
    fn show_jump(&self) {
        for _ in 0..600 {
            let jump = self.jump();
            if jump >= 3600 {
                // Lets nokd log its own message first.
                sleep(Duration::from_secs(1));
                let hours = (jump + 1800) / 3600;
                println!("supervised: clock moved forward {hours} h");
                return;
            }
            sleep(Duration::from_millis(100));
        }
        panic!("the clock was not set");
    }
}

/// Waits until the network is set up and prints it in one line.
fn show_network() {
    for _ in 0..600 {
        if let Some((address, gateway, dns)) = network() {
            // Lets nokd log its own message first.
            sleep(Duration::from_secs(1));
            println!("supervised: address {address}, gateway {gateway}, dns {dns}");
            return;
        }
        sleep(Duration::from_millis(100));
    }
    panic!("no network");
}

fn network() -> Option<(IpAddr, Ipv4Addr, String)> {
    let resolv = fs::read_to_string("/run/nok/resolv.conf").ok()?;
    let dns = resolv.lines().find_map(|l| l.strip_prefix("nameserver "))?;
    // Interface, destination, gateway and more; the default route has
    // destination 0. Numbers are in the byte order of the machine.
    let routes = fs::read_to_string("/proc/net/route").ok()?;
    let gateway = routes.lines().find_map(|line| {
        let mut words = line.split_whitespace().skip(1);
        let destination = words.next()?;
        let gateway = u32::from_str_radix(words.next()?, 16).ok()?;
        (destination == "00000000").then(|| Ipv4Addr::from(gateway.to_ne_bytes()))
    })?;
    // Nothing is sent; the kernel only picks the route and the source address.
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("192.0.2.1:9").ok()?;
    let address = socket.local_addr().ok()?.ip();
    Some((address, gateway, dns.to_owned()))
}

fn forever() -> ! {
    loop {
        sleep(Duration::from_secs(3600));
    }
}

fn stubborn_orphan() {
    let me = env::current_exe().expect("own path");
    let status = Command::new(me)
        .arg("stubborn-parent")
        .status()
        .expect("stubborn parent");
    assert!(status.success());
    println!("supervised: ignoring SIGTERM, with an orphan");
}

#[cfg(target_os = "linux")]
mod signals {
    use nix::sys::signal::{SigSet, Signal, kill};
    use nix::unistd::Pid;

    /// A blocked signal is never delivered.
    pub fn ignore_term() {
        let mut mask = SigSet::empty();
        mask.add(Signal::SIGTERM);
        mask.thread_block().expect("block SIGTERM");
    }

    pub fn ask_reboot() {
        kill(Pid::from_raw(1), Signal::SIGTERM).expect("signal PID 1");
    }

    pub fn ask_power_off() {
        kill(Pid::from_raw(1), Signal::SIGUSR2).expect("signal PID 1");
    }

    pub fn kill_parent() {
        kill(Pid::parent(), Signal::SIGKILL).expect("kill nokd");
    }

    /// Size of the filesystem on `/var`.
    pub fn var_mib() -> u64 {
        let stat = rustix::fs::statvfs("/var").expect("statvfs /var");
        (stat.f_blocks * stat.f_frsize) >> 20
    }
}

/// Runs only as a service on Linux; this lets it compile elsewhere.
#[cfg(not(target_os = "linux"))]
mod signals {
    pub fn ignore_term() {}
    pub fn ask_reboot() {}
    pub fn ask_power_off() {}
    pub fn kill_parent() {}
    pub fn var_mib() -> u64 {
        0
    }
}

fn zombies() -> usize {
    fs::read_dir("/proc")
        .expect("read /proc")
        .flatten()
        .filter_map(|e| fs::read_to_string(e.path().join("stat")).ok())
        // "pid (name) state ..."; the name can contain spaces.
        .filter(|stat| {
            stat.rsplit_once(") ")
                .is_some_and(|(_, rest)| rest.starts_with('Z'))
        })
        .count()
}
