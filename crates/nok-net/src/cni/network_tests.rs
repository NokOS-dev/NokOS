//! The executor with shell scripts as plugins: they log each call and print
//! a fixed result.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::Duration;

use super::exec::Exec;
use super::invoke::Attachment;
use super::network::Cni;

const RESULT: &str = r#"{"cniVersion":"1.0.0","interfaces":[{"name":"eth0","sandbox":"/ns"}],"ips":[{"address":"10.0.0.5/24","interface":0}]}"#;

struct Setup {
    cni: Cni,
    dir: PathBuf,
}

impl Setup {
    /// Plugins `a`, `b` and `bad` (fails DEL), and a list of `plugins`.
    fn new(tag: &str, version: &str, plugins: &[&str]) -> Self {
        let dir = std::env::temp_dir().join(format!("nok-cni-net-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for sub in ["bin", "conf", "cache"] {
            fs::create_dir_all(dir.join(sub)).unwrap();
        }
        let log = dir.join("log");
        for name in ["a", "b", "bad"] {
            let fail = if name == "bad" {
                r#"[ "$CNI_COMMAND" = DEL ] && { echo '{"code":11,"msg":"busy"}'; exit 1; }"#
            } else {
                ""
            };
            let script = format!(
                "#!/bin/sh\ninput=$(cat)\nprev=no\ncase \"$input\" in *prevResult*) prev=yes;; esac\n\
                 echo \"$CNI_COMMAND {name} $prev $CNI_IFNAME\" >> {log}\n{fail}\n\
                 [ \"$CNI_COMMAND\" = ADD ] && echo '{RESULT}'\nexit 0\n",
                log = log.display()
            );
            let path = dir.join("bin").join(name);
            fs::write(&path, script).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let setup = Self {
            cni: Cni {
                conf_dir: dir.join("conf"),
                cache_dir: dir.join("cache"),
                exec: Exec {
                    dirs: vec![dir.join("bin")],
                    timeout: Duration::from_secs(5),
                },
            },
            dir,
        };
        setup.write_list("10-test.conflist", version, plugins);
        setup
    }

    fn write_list(&self, file: &str, version: &str, plugins: &[&str]) {
        let plugins: Vec<String> = plugins
            .iter()
            .map(|p| format!(r#"{{"type":"{p}"}}"#))
            .collect();
        let text = format!(
            r#"{{"name":"testnet","cniVersion":"{version}","plugins":[{}]}}"#,
            plugins.join(",")
        );
        fs::write(self.dir.join("conf").join(file), text).unwrap();
    }

    fn log(&self) -> Vec<String> {
        fs::read_to_string(self.dir.join("log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn cache_files(&self) -> usize {
        fs::read_dir(self.dir.join("cache")).unwrap().count()
    }
}

fn attachment() -> Attachment {
    Attachment {
        container_id: "c1".into(),
        netns: "/ns".into(),
        ifname: "eth0".into(),
        ..Attachment::default()
    }
}

#[tokio::test]
async fn add_check_del_run_in_the_right_order() {
    let s = Setup::new("order", "1.0.0", &["a", "b"]);
    let a = attachment();
    let result = s.cni.add(&a).await.unwrap();
    assert_eq!(
        result.pod_ips(),
        ["10.0.0.5".parse::<std::net::IpAddr>().unwrap()]
    );
    assert_eq!(s.cache_files(), 1);
    s.cni.check(&a).await.unwrap();
    s.cni.del(&a).await.unwrap();
    assert_eq!(
        s.log(),
        [
            "ADD a no eth0",
            "ADD b yes eth0",
            "CHECK a yes eth0",
            "CHECK b yes eth0",
            "DEL b yes eth0",
            "DEL a yes eth0",
        ]
    );
    assert_eq!(s.cache_files(), 0);
}

#[tokio::test]
async fn del_uses_the_cached_list_after_the_file_changes_or_goes() {
    let s = Setup::new("changed", "1.0.0", &["a", "b"]);
    let a = attachment();
    s.cni.add(&a).await.unwrap();
    fs::remove_file(s.dir.join("conf/10-test.conflist")).unwrap();
    s.cni.del(&a).await.unwrap();
    assert_eq!(&s.log()[2..], ["DEL b yes eth0", "DEL a yes eth0"]);
    // Nothing cached and nothing configured: nothing to do.
    s.cni.del(&a).await.unwrap();
    assert_eq!(s.log().len(), 4);
}

#[tokio::test]
async fn del_without_a_cache_uses_the_current_list() {
    let s = Setup::new("uncached", "1.0.0", &["a"]);
    s.cni.del(&attachment()).await.unwrap();
    assert_eq!(s.log(), ["DEL a no eth0"]);
}

#[tokio::test]
async fn failed_del_goes_on_and_keeps_the_cache() {
    let s = Setup::new("faildel", "1.0.0", &["a", "bad"]);
    let a = attachment();
    s.cni.add(&a).await.unwrap();
    let error = s.cni.del(&a).await.unwrap_err();
    assert!(error.to_string().contains("busy"), "{error}");
    assert_eq!(&s.log()[2..], ["DEL bad yes eth0", "DEL a yes eth0"]);
    assert_eq!(s.cache_files(), 1, "kept for a retry");
}

#[tokio::test]
async fn old_versions_skip_check_and_status() {
    let s = Setup::new("old", "0.3.1", &["a"]);
    let a = attachment();
    s.cni.add(&a).await.unwrap();
    s.cni.check(&a).await.unwrap();
    s.cni.status().await.unwrap();
    assert_eq!(s.log(), ["ADD a no eth0"]);
}

#[tokio::test]
async fn status_runs_on_1_1() {
    let s = Setup::new("status", "1.1.0", &["a", "b"]);
    s.cni.status().await.unwrap();
    assert_eq!(s.log(), ["STATUS a no ", "STATUS b no "]);
    let empty = Setup::new("noconf", "1.1.0", &["a"]);
    fs::remove_file(empty.dir.join("conf/10-test.conflist")).unwrap();
    assert!(
        empty.cni.status().await.is_err(),
        "not ready without a configuration"
    );
}

#[tokio::test]
async fn check_needs_a_cached_add() {
    let s = Setup::new("nocache", "1.0.0", &["a"]);
    assert!(s.cni.check(&attachment()).await.is_err());
}
