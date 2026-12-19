//! Runs the CNI plugins of the root filesystem in `cargo xtask test vm`
//! (`nok.test=cni`, WBS 3.6): VERSION of each, then ADD, CHECK and DEL of a
//! bridge network on a new network namespace. Prints one line per step and
//! stays up like nokd.

#[cfg(target_os = "linux")]
fn main() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    match runtime.block_on(linux::check()) {
        Ok(()) => println!("cni-check: all passed"),
        Err(why) => println!("cni-check: FAILED {why}"),
    }
    loop {
        std::thread::sleep(std::time::Duration::from_secs(3600));
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("cni-check runs only on Linux");
}

#[cfg(target_os = "linux")]
mod linux {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use nok_net::cni::Cni;
    use nok_net::cni::config::SUPPORTED;
    use nok_net::cni::exec::Exec;
    use nok_net::cni::invoke::Attachment;

    const WORK: &str = "/run/cni-test";
    /// No masquerading: this kernel has no legacy iptables, and nothing
    /// leaves the VM.
    const CONFIG: &str = r#"{"name":"nok-test","cniVersion":"1.0.0","plugins":[
        {"type":"bridge","bridge":"cni0","isGateway":true,"ipMasq":false,
         "ipam":{"type":"host-local","ranges":[[{"subnet":"10.88.0.0/16"}]],
                 "routes":[{"dst":"0.0.0.0/0"}]}},
        {"type":"portmap","capabilities":{"portMappings":true}}]}"#;

    pub async fn check() -> Result<(), String> {
        let work = Path::new(WORK);
        fs::create_dir_all(work.join("net.d")).map_err(|e| e.to_string())?;
        fs::write(work.join("net.d/10-test.conflist"), CONFIG).map_err(|e| e.to_string())?;
        let cni = Cni {
            conf_dir: work.join("net.d"),
            cache_dir: work.join("cache"),
            exec: Exec {
                dirs: vec![PathBuf::from("/usr/libexec/cni")],
                timeout: Duration::from_secs(30),
            },
        };
        for plugin in ["bridge", "host-local", "portmap"] {
            let versions = cni.versions(plugin).await.map_err(|e| e.to_string())?;
            if !SUPPORTED.iter().any(|v| versions.iter().any(|w| w == v)) {
                return Err(format!("{plugin} speaks {versions:?}"));
            }
        }
        println!("cni-check: plugins run");

        let netns = work.join("netns");
        new_netns(&netns)?;
        let attachment = Attachment {
            container_id: "cnicheck".into(),
            netns: netns.to_string_lossy().into_owned(),
            ifname: "eth0".into(),
            args: vec![("K8S_POD_NAME".into(), "check".into())],
            ..Attachment::default()
        };
        let result = cni
            .add(&attachment)
            .await
            .map_err(|e| format!("ADD: {e}"))?;
        let ips = result.pod_ips();
        let ok = ips
            .first()
            .is_some_and(|ip| ip.to_string().starts_with("10.88."));
        if !ok || !Path::new("/sys/class/net/cni0").exists() {
            return Err(format!("ADD gave {ips:?}"));
        }
        println!("cni-check: ADD ok");
        cni.status().await.map_err(|e| format!("STATUS: {e}"))?;
        cni.check(&attachment)
            .await
            .map_err(|e| format!("CHECK: {e}"))?;
        println!("cni-check: CHECK ok");
        cni.del(&attachment)
            .await
            .map_err(|e| format!("DEL: {e}"))?;
        let left = fs::read_dir(work.join("cache")).map_or(0, |d| d.count());
        if left != 0 {
            return Err(format!("{left} cache files left after DEL"));
        }
        // host-local gave the address back.
        let leased = fs::read_dir("/var/lib/cni/networks/nok-test")
            .map(|d| {
                d.flatten()
                    .filter(|e| e.file_name().to_string_lossy().starts_with("10.88."))
                    .count()
            })
            .unwrap_or(0);
        if leased != 0 {
            return Err(format!("{leased} addresses still leased after DEL"));
        }
        println!("cni-check: DEL ok");
        Ok(())
    }

    /// A network namespace kept by a bind mount on `path`. The thread that
    /// makes it ends; the mount keeps the namespace.
    fn new_netns(path: &Path) -> Result<(), String> {
        fs::write(path, "").map_err(|e| e.to_string())?;
        let target = path.to_owned();
        std::thread::spawn(move || {
            nix::sched::unshare(nix::sched::CloneFlags::CLONE_NEWNET)
                .map_err(|e| format!("unshare: {e}"))?;
            rustix::mount::mount_bind("/proc/thread-self/ns/net", &target)
                .map_err(|e| format!("bind the namespace: {e}"))
        })
        .join()
        .map_err(|_| "namespace thread panicked".to_owned())?
    }
}
