//! Limit managed ExecSync to the approved VM test launchers and containers.

use std::ffi::OsStr;

#[cfg(target_os = "linux")]
pub(super) fn enabled() -> bool {
    use std::sync::OnceLock;

    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        let opt_in = std::env::var_os("NOK_TEST_MANAGED_EXECSYNC");
        std::fs::read_to_string("/proc/cmdline")
            .is_ok_and(|cmdline| opted_in(opt_in.as_deref(), &cmdline))
    })
}

fn opted_in(opt_in: Option<&OsStr>, cmdline: &str) -> bool {
    let mut cases = cmdline
        .split_ascii_whitespace()
        .filter_map(|word| word.strip_prefix("nok.test="));
    opt_in == Some(OsStr::new("1"))
        && matches!(cases.next(), Some("cri-stats" | "cri-apparmor"))
        && cases.next().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_an_exact_test_boot_and_explicit_opt_in() {
        let yes = Some(OsStr::new("1"));
        for boot in ["quiet nok.test=cri-stats", "nok.test=cri-apparmor\n"] {
            assert!(opted_in(yes, boot));
            assert!(!opted_in(None, boot));
            assert!(!opted_in(Some(OsStr::new("0")), boot));
        }
        for boot in [
            "quiet",
            "nok.test=cri-stats-extra",
            "nok.test=critest",
            "nok.test=cri-stats nok.test=cri-apparmor",
            "nok.test=cri-stats nok.test=runtime",
        ] {
            assert!(!opted_in(yes, boot), "{boot}");
        }
    }
}
