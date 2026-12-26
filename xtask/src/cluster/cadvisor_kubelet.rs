//! Test image entry point. Keep the stock kubelet and append one feature gate.

use std::os::unix::process::CommandExt;
use std::process::Command;

fn main() -> std::io::Result<()> {
    Err(Command::new("/usr/bin/kubelet-cadvisor-real")
        .arg0("/usr/bin/kubelet")
        .args(std::env::args_os().skip(1))
        .arg("--feature-gates=PodAndContainerStatsFromCRI=true")
        .exec())
}
