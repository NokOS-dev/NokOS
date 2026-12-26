//! Guest test-only policy preparation and the fixed cri-tools sudo invocation.

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::process::{Command, Output};

use nok_image::digest::{Algorithm, Digest};

use super::linux::{AUDIT, DENY, Result};

const TOOLS: &str = "/usr/libexec/nok-test/apparmor";
const WORK: &str = "/run/nok-test-apparmor";
const SOURCE: &str = "/run/nok-test-apparmor/profiles";
const SUITE_SOURCE: &str = "/run/nok-test-apparmor/suite-profiles";
const SUITE_DEFAULT: &str = "nok-critest-runtime-default";
const SUITE_POLICY: &[u8] = include_bytes!("suite-default");
// cri-tools v1.37.0, pkg/validate/apparmor_linux.go, Apache-2.0.
const PROFILES: &[u8] = include_bytes!("profiles");

fn parser() -> Command {
    let mut command = Command::new(format!("{TOOLS}/ld-linux-x86-64.so.2"));
    command
        .env_clear()
        .args(["--library-path", TOOLS])
        .arg(format!("{TOOLS}/apparmor_parser"))
        .arg("--base")
        .arg(format!("{TOOLS}/include"))
        .arg("--Include")
        .arg(format!("{TOOLS}/include"));
    command
}

fn parsed(output: Output) -> Result<Output> {
    if !output.status.success() || !output.stderr.is_empty() {
        return Err(format!(
            "apparmor_parser {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(output)
}

pub fn prepare(suite: bool) -> Result<()> {
    // There is no audit daemon in this guest. The kernel sends audit
    // records to kmsg through printk's rate limiter.
    fs::write("/proc/sys/kernel/printk_ratelimit", b"0\n")?;
    DirBuilder::new().mode(0o700).create(WORK)?;
    fs::create_dir(format!("{WORK}/cache"))?;
    fs::write(SOURCE, PROFILES)?;
    let mut profiles = vec![AUDIT, DENY];
    let (source, default) = if suite {
        // Only the boot bundle includes the suite default. The restricted
        // sudo entry point still replaces profiles from the upstream file.
        fs::write(SUITE_SOURCE, [PROFILES, SUITE_POLICY].concat())?;
        profiles.push(SUITE_DEFAULT);
        (SUITE_SOURCE, SUITE_DEFAULT)
    } else {
        (SOURCE, AUDIT)
    };
    let compiled = parsed(parser().args(["-S", source]).output()?)?.stdout;
    if compiled.is_empty() {
        return Err("apparmor_parser did not emit a binary policy".into());
    }
    let bundle = "/usr/share/nokos/apparmor";
    fs::create_dir_all(bundle)?;
    fs::write(format!("{bundle}/policy.bin"), &compiled)?;
    let kernel_release = fs::read_to_string("/proc/sys/kernel/osrelease")?;
    let manifest = serde_json::json!({
        "version": 1,
        "kernel_release": kernel_release.trim(),
        "policy_abi": 8,
        "sha256": Digest::of(Algorithm::Sha256, &compiled),
        "default": default,
        "profiles": profiles,
    });
    fs::write(
        format!("{bundle}/manifest.json"),
        serde_json::to_vec(&manifest)?,
    )?;
    println!("cri-apparmor: compiled test policy");
    Ok(())
}

fn invoke(args: &[String]) -> Result<Output> {
    let [parser_name, replace, cache, input] = args else {
        return Err("unexpected AppArmor test command".into());
    };
    let suffix = input.strip_prefix("/tmp/apparmor").unwrap_or_default();
    if !rustix::process::geteuid().is_root()
        || parser_name != "apparmor_parser"
        || replace != "-r"
        || cache != "-W"
        || suffix.is_empty()
        || !suffix.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err("unexpected AppArmor test command or caller".into());
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(input)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.uid() != 0 || meta.mode() & 0o077 != 0 {
        return Err("AppArmor input is not a private root-owned regular file".into());
    }
    let mut bytes = Vec::new();
    file.take(PROFILES.len() as u64 + 1)
        .read_to_end(&mut bytes)?;
    if Digest::of(Algorithm::Sha256, &bytes) != Digest::of(Algorithm::Sha256, PROFILES) {
        return Err("AppArmor input differs from the pinned cri-tools policy".into());
    }
    let lock = File::create(format!("{WORK}/load.lock"))?;
    lock.lock()?;
    // The private copy contains the same pinned policy, with no path from the caller.
    Ok(parser()
        .args(["-r", "-W", "-T", "--cache-loc"])
        .arg(format!("{WORK}/cache"))
        .arg(SOURCE)
        .output()?)
}

pub fn sudo(args: &[String]) -> Result<i32> {
    let output = invoke(args)?;
    io::stdout().write_all(&output.stdout)?;
    io::stderr().write_all(&output.stderr)?;
    Ok(output.status.code().unwrap_or(1))
}

pub fn check_suite() -> Result<()> {
    let enabled = fs::read("/sys/module/apparmor/parameters/enabled")?;
    if enabled.len() < 2 || enabled[0] != b'Y' {
        return Err("the guest kernel did not enable AppArmor".into());
    }
    let loaded = fs::read_to_string("/sys/kernel/security/apparmor/profiles")?;
    for name in [AUDIT, DENY, SUITE_DEFAULT] {
        let expected = format!("{name} (enforce)");
        if !loaded.lines().any(|line| line == expected) {
            return Err(format!("nokd did not load the enforced profile {name}").into());
        }
    }
    check_sudo()?;
    println!(
        "critest-test: AppArmor default {SUITE_DEFAULT} and both pinned named profiles enforcing; parser ready"
    );
    Ok(())
}

pub fn check_sudo() -> Result<()> {
    let input = "/tmp/apparmor654321";
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(input)?;
    file.write_all(PROFILES)?;
    let args = ["apparmor_parser", "-r", "-W", input];
    let mut command = Command::new(format!("{TOOLS}/sudo"));
    parsed(command.args(args).output()?)?;
    fs::write(input, b"untrusted")?;
    if command.output()?.status.success() {
        return Err("AppArmor fixture accepted altered input".into());
    }
    fs::remove_file(input)?;
    Ok(())
}

pub fn remove(name: &str) -> Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .open("/sys/kernel/security/apparmor/.remove")?;
    if file.write(name.as_bytes())? != name.len() {
        return Err("partial test policy removal".into());
    }
    Ok(())
}
