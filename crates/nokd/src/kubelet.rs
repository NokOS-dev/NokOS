//! kubelet's files from the machine configuration (ADR-021, WBS 3.9).
//!
//! nok-init starts kubelet once [`ARGS`] exists and gives it the lines of that
//! file as arguments, so it is written last. Without `cluster:` nothing is
//! written and kubelet does not run. The bootstrap token goes only into a
//! file only root may read, under `/run`.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use nok_common::fs::{write_atomic, write_atomic_private};
use nok_config::{Cluster, Hostname};
use serde_json::json;

/// Read by nok-init: one argument per line.
pub const ARGS: &str = "/run/nok/kubelet/args";
const DIR: &str = "/run/nok/kubelet";
const CONFIG: &str = "/run/nok/kubelet/config.json";
const BOOTSTRAP: &str = "/run/nok/kubelet/bootstrap-kubeconfig";
/// Where kubeadm keeps it; `/etc/kubernetes` is on STATE (ADR-020).
const CA: &str = "/etc/kubernetes/pki/ca.crt";
/// Written by kubelet after the TLS bootstrap, and kept on STATE.
const KUBECONFIG: &str = "/etc/kubernetes/kubelet.conf";
/// FlexVolume drivers: kubelet makes it, so it must be writable (ADR-020).
const VOLUME_PLUGINS: &str = "/var/lib/kubelet/volumeplugins";
/// Written by nokd's network task (WBS 1.6).
const RESOLV_CONF: &str = "/run/nok/resolv.conf";

/// The contents of kubelet's files.
#[derive(Debug)]
pub struct Files {
    ca: String,
    /// Holds the bootstrap token.
    bootstrap: Private,
    config: String,
    args: String,
}

/// Text that is never printed.
struct Private(String);

impl std::fmt::Debug for Private {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<secret>")
    }
}

impl Files {
    pub fn new(cluster: &Cluster, hostname: &Hostname) -> Self {
        Self {
            ca: cluster.ca.clone(),
            bootstrap: Private(bootstrap_kubeconfig(cluster)),
            config: kubelet_config(cluster),
            args: args(cluster, hostname),
        }
    }

    /// Writes every file under `root` (`/` on a node), the arguments last.
    pub fn write(&self, root: &Path) -> Result<(), String> {
        let dir = under(root, DIR);
        fs::create_dir_all(&dir).map_err(|e| format!("cannot make {}: {e}", dir.display()))?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("cannot set the mode of {}: {e}", dir.display()))?;
        let ca = under(root, CA);
        if let Some(parent) = ca.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("cannot make {}: {e}", parent.display()))?;
        }
        write_atomic(&ca, self.ca.as_bytes()).map_err(|e| e.to_string())?;
        write_atomic_private(&under(root, BOOTSTRAP), self.bootstrap.0.as_bytes())
            .map_err(|e| e.to_string())?;
        write_atomic(&under(root, CONFIG), self.config.as_bytes()).map_err(|e| e.to_string())?;
        write_atomic(&under(root, ARGS), self.args.as_bytes()).map_err(|e| e.to_string())
    }
}

fn under(root: &Path, path: &str) -> PathBuf {
    root.join(path.trim_start_matches('/'))
}

/// KubeletConfiguration as JSON, which kubelet reads like YAML. The cgroup
/// driver comes from the CRI `RuntimeConfig` (ADR-019).
fn kubelet_config(cluster: &Cluster) -> String {
    let taints: Vec<_> = cluster
        .taints
        .iter()
        .map(|t| {
            let mut taint = json!({ "key": t.key, "effect": t.effect.as_str() });
            if let Some(value) = &t.value {
                taint["value"] = json!(value);
            }
            taint
        })
        .collect();
    let dns: Vec<String> = cluster.dns.iter().map(ToString::to_string).collect();
    let config = json!({
        "apiVersion": "kubelet.config.k8s.io/v1beta1",
        "kind": "KubeletConfiguration",
        "containerRuntimeEndpoint": format!("unix://{}", nok_cri::SOCKET),
        "resolvConf": RESOLV_CONF,
        "rotateCertificates": true,
        // Serving certificates through CSRs come in Phase 4.
        "serverTLSBootstrap": false,
        "readOnlyPort": 0,
        // The default under /usr/libexec is on the read-only root.
        "volumePluginDir": VOLUME_PLUGINS,
        "authentication": {
            "anonymous": { "enabled": false },
            "webhook": { "enabled": true },
            "x509": { "clientCAFile": CA },
        },
        "authorization": { "mode": "Webhook" },
        "clusterDomain": cluster.domain,
        "clusterDNS": dns,
        "registerWithTaints": taints,
    });
    format!("{config:#}\n")
}

/// The kubeconfig kubelet asks for its client certificate with.
fn bootstrap_kubeconfig(cluster: &Cluster) -> String {
    let config = json!({
        "apiVersion": "v1",
        "kind": "Config",
        "clusters": [{
            "name": "default",
            "cluster": { "server": cluster.server, "certificate-authority": CA },
        }],
        "users": [{
            "name": "kubelet-bootstrap",
            "user": { "token": cluster.bootstrap_token.expose() },
        }],
        "contexts": [{
            "name": "default",
            "context": { "cluster": "default", "user": "kubelet-bootstrap" },
        }],
        "current-context": "default",
    });
    format!("{config:#}\n")
}

/// One argument per line. The node labels have no field in the
/// configuration file. The checked configuration has no line breaks, `,` or
/// `=` in labels.
fn args(cluster: &Cluster, hostname: &Hostname) -> String {
    let mut args = vec![
        format!("--config={CONFIG}"),
        format!("--bootstrap-kubeconfig={BOOTSTRAP}"),
        format!("--kubeconfig={KUBECONFIG}"),
        format!("--hostname-override={hostname}"),
    ];
    if !cluster.labels.is_empty() {
        let labels: Vec<String> = cluster
            .labels
            .iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect();
        args.push(format!("--node-labels={}", labels.join(",")));
    }
    let mut text = args.join("\n");
    text.push('\n');
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN_SECRET: &str = "0123456789abcdef";

    fn cluster(extra: &str) -> (Cluster, Hostname) {
        let text = format!(
            "version: 1\nhostname: worker-1\ncluster:\n  server: https://10.0.2.2:6443\n  ca: |\n    -----BEGIN CERTIFICATE-----\n    AAAA\n    -----END CERTIFICATE-----\n  bootstrap_token: abcdef.{TOKEN_SECRET}\n{extra}"
        );
        let config = nok_config::parse(text.as_bytes()).unwrap();
        (config.cluster.unwrap(), config.hostname.unwrap())
    }

    fn json(text: &str) -> serde_json::Value {
        serde_json::from_str(text).unwrap()
    }

    #[test]
    fn configuration_points_at_the_cri_socket_and_keeps_defaults_out() {
        let (c, _) = cluster("");
        let config = json(&kubelet_config(&c));
        assert_eq!(config["kind"], "KubeletConfiguration");
        assert_eq!(
            config["containerRuntimeEndpoint"],
            "unix:///run/nok/cri.sock"
        );
        assert_eq!(config["rotateCertificates"], true);
        assert_eq!(config["authentication"]["anonymous"]["enabled"], false);
        assert_eq!(config["authentication"]["x509"]["clientCAFile"], CA);
        assert_eq!(config["clusterDomain"], "cluster.local");
        assert_eq!(config["volumePluginDir"], VOLUME_PLUGINS);
        assert_eq!(config["clusterDNS"], json!([]));
        assert_eq!(config["registerWithTaints"], json!([]));
        // From RuntimeConfig, never the file.
        assert!(config.get("cgroupDriver").is_none());
        assert!(config.get("staticPodPath").is_none());
    }

    #[test]
    fn dns_and_taints_go_into_the_configuration() {
        let (c, _) = cluster(
            "  dns: [10.96.0.10]\n  taints:\n    - {key: a, value: b, effect: NoSchedule}\n    - {key: c, effect: NoExecute}\n",
        );
        let config = json(&kubelet_config(&c));
        assert_eq!(config["clusterDNS"], json!(["10.96.0.10"]));
        assert_eq!(
            config["registerWithTaints"],
            json!([
                { "key": "a", "value": "b", "effect": "NoSchedule" },
                { "key": "c", "effect": "NoExecute" },
            ])
        );
    }

    #[test]
    fn bootstrap_kubeconfig_has_the_token_and_the_ca_file() {
        let (c, _) = cluster("");
        let config = json(&bootstrap_kubeconfig(&c));
        assert_eq!(config["clusters"][0]["cluster"]["server"], c.server);
        assert_eq!(
            config["clusters"][0]["cluster"]["certificate-authority"],
            CA
        );
        assert_eq!(
            config["users"][0]["user"]["token"],
            format!("abcdef.{TOKEN_SECRET}")
        );
        assert_eq!(config["current-context"], "default");
    }

    #[test]
    fn arguments_name_the_files_the_node_and_its_labels() {
        let (c, host) = cluster("");
        assert_eq!(
            args(&c, &host),
            "--config=/run/nok/kubelet/config.json\n\
             --bootstrap-kubeconfig=/run/nok/kubelet/bootstrap-kubeconfig\n\
             --kubeconfig=/etc/kubernetes/kubelet.conf\n\
             --hostname-override=worker-1\n"
        );
        let (c, host) = cluster("  labels: {b: '2', a: '1', nokos.dev/pool: ''}\n");
        assert!(
            args(&c, &host).ends_with("\n--node-labels=a=1,b=2,nokos.dev/pool=\n"),
            "{}",
            args(&c, &host)
        );
    }

    #[test]
    fn files_are_written_with_the_token_private_and_never_printed() {
        let root = std::env::temp_dir().join(format!("nokd-kubelet-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (c, host) = cluster("");
        let files = Files::new(&c, &host);
        assert!(!format!("{files:?}").contains(TOKEN_SECRET));
        files.write(&root).unwrap();
        // Again, over the first files, as after a restart of nokd.
        files.write(&root).unwrap();
        let mode = |path: &str| {
            fs::metadata(under(&root, path))
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!(mode(BOOTSTRAP), 0o600);
        assert_eq!(mode(DIR), 0o700);
        let read = |path: &str| fs::read_to_string(under(&root, path)).unwrap();
        assert_eq!(read(CA), c.ca);
        assert!(read(BOOTSTRAP).contains(TOKEN_SECRET));
        for path in [CA, CONFIG, ARGS] {
            assert!(!read(path).contains(TOKEN_SECRET), "{path}");
        }
        assert!(read(ARGS).starts_with("--config="));
        fs::remove_dir_all(&root).unwrap();
    }
}
