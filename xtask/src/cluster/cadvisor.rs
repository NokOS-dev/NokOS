//! Check the real kubelet's CRI-backed /metrics/cadvisor via the cluster API.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};

use super::{Node, Os, Role};
use crate::util::{self, Pinned};

const KUBECTL: Pinned = Pinned {
    url: "https://dl.k8s.io/release/v1.37.4/bin/linux/amd64/kubectl",
    sha256: "dbb78632a3ce9f64c5dbe98bf4200d3063ef67f806745cdf95caf0e1497f4ca826",
    file: "kubectl-v1.37.4-linux-amd64",
};
const NAMESPACE: &str = "nok-smoke";
const CONTAINER: &str = "agnhost";
const POD_FIELDS: &str = r#"jsonpath={range .items[*]}{.metadata.name}{"\t"}{.spec.nodeName}{"\t"}{.status.containerStatuses[?(@.name=="agnhost")].containerID}{"\n"}{end}"#;
const SCRAPE_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, PartialEq, Eq)]
struct Pod<'a> {
    name: &'a str,
    node: &'a str,
    container_id: &'a str,
}

pub(super) fn check(state: &Path, nodes: &[Node]) -> Result<()> {
    // The managed test cluster already exported a CA-verified admin kubeconfig
    // for its forwarded API port. Keep the kubeconfig and client key in state.
    ensure!(
        cfg!(all(target_os = "linux", target_arch = "x86_64")),
        "the cluster metrics check uses the pinned Linux x86_64 kubectl"
    );
    let cached = util::fetch(&KUBECTL)?;
    let kubectl = state.join("kubectl");
    fs::copy(cached, &kubectl)?;
    fs::set_permissions(&kubectl, fs::Permissions::from_mode(0o700))?;
    let client = Client {
        kubectl,
        kubeconfig: state.join("kubeconfig"),
    };

    let placement = client.smoke_server()?;
    let pod = pod_from_placement(&placement)?;
    ensure!(
        nodes
            .iter()
            .any(|node| node.name == pod.node && node.role == Role::Worker && node.os == Os::Nokos),
        "metrics candidate {} is not on a managed NokOS worker",
        pod.name
    );
    let proxy = format!("/api/v1/nodes/{}/proxy", pod.node);
    let self_metrics = client.get(&["get", "--raw", &format!("{proxy}/metrics")])?;
    let provider = select(
        &self_metrics,
        "kubelet_metrics_provider",
        "gauge",
        &[("provider", "cri")],
        true,
    )?;
    ensure!(
        provider.value == 1.0,
        "kubelet did not select the CRI metrics provider"
    );

    let url = format!("{proxy}/metrics/cadvisor");
    let deadline = Instant::now() + SCRAPE_TIMEOUT;
    let lines = loop {
        match client
            .get(&["get", "--raw", &url])
            .and_then(|scrape| verify(&scrape, &pod))
        {
            Ok(evidence) => break evidence,
            Err(error) if Instant::now() >= deadline => {
                return Err(error.context("kubelet /metrics/cadvisor"));
            }
            Err(error) => {
                eprintln!("waiting for the smoke Pod's cAdvisor metrics: {error:#}");
                thread::sleep(Duration::from_secs(2));
            }
        }
    };
    let placement_after = client.smoke_server()?;
    ensure!(
        pod_from_placement(&placement_after)? == pod,
        "the smoke server changed during the scrape"
    );

    // Record only the selected fixture series. Never upload the cluster state
    // directory or a complete kubelet response.
    let out = util::target_dir().join("xtask/cluster-cadvisor");
    fs::create_dir_all(&out)?;
    let mut evidence = vec![
        format!(
            "node={} namespace={NAMESPACE} pod={} container_id={}",
            pod.node, pod.name, pod.container_id
        ),
        "# TYPE kubelet_metrics_provider gauge".to_owned(),
        "kubelet_metrics_provider{provider=\"cri\"} 1".to_owned(),
    ];
    evidence.extend(lines);
    let evidence = evidence.join("\n") + "\n";
    fs::write(out.join("evidence.txt"), &evidence)?;
    print!("{evidence}");
    println!(
        "PASS: kubelet /metrics/cadvisor exposes the smoke Pod's CRI metrics and machine metrics"
    );
    Ok(())
}

struct Client {
    kubectl: PathBuf,
    kubeconfig: PathBuf,
}

impl Client {
    fn smoke_server(&self) -> Result<String> {
        self.get(&[
            "-n",
            NAMESPACE,
            "get",
            "pods",
            "-l",
            "app=server",
            "-o",
            POD_FIELDS,
        ])
    }

    fn get(&self, args: &[&str]) -> Result<String> {
        let mut command = Command::new(&self.kubectl);
        command
            .arg("--kubeconfig")
            .arg(&self.kubeconfig)
            .arg("--request-timeout=10s")
            .args(args);
        util::output(command)
    }
}

fn pod_from_placement(output: &str) -> Result<Pod<'_>> {
    let mut lines = output.trim().lines();
    let fields: Vec<_> = lines.next().unwrap_or_default().split('\t').collect();
    let [name, node, container] = fields.as_slice() else {
        bail!("expected one running smoke server Pod with a container ID");
    };
    let (_, id) = container
        .split_once("://")
        .context("smoke Pod has no CRI ID")?;
    ensure!(
        lines.next().is_none() && !name.is_empty() && !node.is_empty() && valid_cri_id(id),
        "expected one running smoke server Pod with a full CRI ID"
    );
    Ok(Pod {
        name,
        node,
        container_id: id,
    })
}

fn valid_cri_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Require both scopes from the same scrape. The machine collector remains
/// registered when kubelet selects the CRI container collector.
fn verify(scrape: &str, pod: &Pod<'_>) -> Result<Vec<String>> {
    let common = [
        ("container", CONTAINER),
        ("id", pod.container_id),
        ("namespace", NAMESPACE),
        ("pod", pod.name),
    ];
    let cpu = [common[0], ("cpu", "total"), common[1], common[2], common[3]];
    let pod_network = [
        ("container", ""),
        ("interface", "eth0"),
        ("namespace", NAMESPACE),
        ("pod", pod.name),
    ];
    let mut evidence = Vec::new();
    for (name, kind, labels, positive) in [
        ("machine_cpu_cores", "gauge", &[][..], true),
        ("machine_memory_bytes", "gauge", &[][..], true),
        (
            "container_cpu_usage_seconds_total",
            "counter",
            cpu.as_slice(),
            false,
        ),
        (
            "container_memory_working_set_bytes",
            "gauge",
            common.as_slice(),
            true,
        ),
        ("container_processes", "gauge", common.as_slice(), true),
        (
            "container_file_descriptors",
            "gauge",
            common.as_slice(),
            true,
        ),
        ("container_sockets", "gauge", common.as_slice(), true),
    ] {
        let sample = select(scrape, name, kind, labels, !labels.is_empty())?;
        ensure!(
            sample.value >= 0.0 && (!positive || sample.value > 0.0),
            "{name}: unexpected observation {}",
            sample.value
        );
        evidence.push(format!("# TYPE {name} {kind}"));
        if labels.is_empty() {
            // Machine metrics may include machine UUIDs; keep only the value.
            evidence.push(format!("{name} {}", sample.value));
        } else {
            evidence.push(sample.line.to_owned());
        }
    }
    let rx_name = "container_network_receive_bytes_total";
    let tx_name = "container_network_transmit_bytes_total";
    let rx = select(scrape, rx_name, "counter", &pod_network, false)?;
    let id = rx
        .labels
        .get("id")
        .copied()
        .context("Pod network sample has no sandbox ID")?;
    ensure!(
        valid_cri_id(id) && id != pod.container_id && rx.labels.len() == pod_network.len() + 1,
        "Pod network sample has an unexpected sandbox or label set"
    );
    let tx_labels = [
        pod_network[0],
        ("id", id),
        pod_network[1],
        pod_network[2],
        pod_network[3],
    ];
    let tx = select(scrape, tx_name, "counter", &tx_labels, true)?;
    ensure!(
        rx.value > 0.0 && tx.value > 0.0,
        "expected positive Pod network RX and TX bytes"
    );
    evidence.extend([
        format!("# TYPE {rx_name} counter"),
        rx.line.to_owned(),
        format!("# TYPE {tx_name} counter"),
        tx.line.to_owned(),
    ]);
    Ok(evidence)
}

struct Sample<'a> {
    line: &'a str,
    labels: BTreeMap<&'a str, &'a str>,
    value: f64,
}

fn select<'a>(
    scrape: &'a str,
    name: &str,
    kind: &str,
    expected: &[(&str, &str)],
    exact: bool,
) -> Result<Sample<'a>> {
    let mut types = scrape
        .lines()
        .filter_map(|line| line.strip_prefix("# TYPE "))
        .filter_map(|line| line.split_once(' '))
        .filter(|(family, _)| *family == name);
    ensure!(
        types.next().is_some_and(|(_, actual)| actual == kind) && types.next().is_none(),
        "{name}: expected one {kind} type declaration"
    );

    let mut found = None;
    for line in scrape.lines() {
        let Some(rest) = line.strip_prefix(name) else {
            continue;
        };
        let (labels, rest) = if let Some(rest) = rest.strip_prefix('{') {
            let (text, value) = rest.rsplit_once('}').context("unclosed metric labels")?;
            (parse_labels(text)?, value)
        } else if rest.starts_with(' ') {
            (BTreeMap::new(), rest)
        } else {
            continue;
        };
        if (exact && labels.len() != expected.len())
            || !expected
                .iter()
                .all(|(key, value)| labels.get(key) == Some(value))
        {
            continue;
        }
        ensure!(found.is_none(), "{name}: duplicate sample for {expected:?}");
        let value = rest
            .split_ascii_whitespace()
            .next()
            .context("missing metric value")?
            .parse::<f64>()?;
        ensure!(value.is_finite(), "{name}: metric value is not finite");
        found = Some(Sample {
            line,
            labels,
            value,
        });
    }
    found.with_context(|| format!("{name}: no sample for {expected:?}"))
}

/// Reads the label tokens of the selected families. Keep their escaped text
/// verbatim. The fixture's names and IDs are already unescaped ASCII.
fn parse_labels(mut text: &str) -> Result<BTreeMap<&str, &str>> {
    let mut result = BTreeMap::new();
    while !text.is_empty() {
        let (key, value) = text.split_once("=\"").context("invalid metric label")?;
        let mut escaped = false;
        let end = value
            .char_indices()
            .find_map(|(index, ch)| {
                if escaped {
                    escaped = false;
                    None
                } else if ch == '\\' {
                    escaped = true;
                    None
                } else {
                    (ch == '"').then_some(index)
                }
            })
            .context("unclosed metric label value")?;
        ensure!(
            result.insert(key, &value[..end]).is_none(),
            "duplicate label {key}"
        );
        let tail = &value[end + 1..];
        text = if tail.is_empty() {
            tail
        } else {
            tail.strip_prefix(',')
                .context("missing metric label separator")?
        };
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_wrong_kind_label_scope_and_duplicates() {
        let sample = "# TYPE test_metric counter\ntest_metric{container=\"\",pod=\"p\"} 12\n";
        let labels = [("pod", "p"), ("container", "")];
        assert_eq!(
            select(sample, "test_metric", "counter", &labels, true)
                .unwrap()
                .value,
            12.0
        );
        assert!(select(sample, "test_metric", "gauge", &labels, true).is_err());
        assert!(select(sample, "test_metric", "counter", &labels[..1], true).is_err());
        let duplicate = format!("{sample}test_metric{{pod=\"p\",container=\"\"}} 13\n");
        assert!(select(&duplicate, "test_metric", "counter", &labels, true).is_err());
    }

    #[test]
    fn requires_live_containers_and_machine_families_from_the_same_scrape() {
        use std::fmt::Write as _;

        let id = "a".repeat(64);
        let sandbox = "b".repeat(64);
        let placement = format!("server-test\tnok-w1\tnokos://{id}\n");
        let pod = pod_from_placement(&placement).unwrap();
        let mut scrape = String::from(
            "# TYPE machine_cpu_cores gauge\nmachine_cpu_cores 2\n\
             # TYPE machine_memory_bytes gauge\nmachine_memory_bytes 2048\n",
        );
        let common =
            format!(r#"container="agnhost",id="{id}",namespace="nok-smoke",pod="server-test""#);
        for name in [
            "container_memory_working_set_bytes",
            "container_processes",
            "container_file_descriptors",
            "container_sockets",
        ] {
            writeln!(scrape, "# TYPE {name} gauge\n{name}{{{common}}} 1").unwrap();
        }
        writeln!(scrape, "# TYPE container_cpu_usage_seconds_total counter\ncontainer_cpu_usage_seconds_total{{cpu=\"total\",{common}}} 0").unwrap();
        for name in [
            "container_network_receive_bytes_total",
            "container_network_transmit_bytes_total",
        ] {
            writeln!(scrape, "# TYPE {name} counter\n{name}{{container=\"\",id=\"{sandbox}\",interface=\"eth0\",namespace=\"nok-smoke\",pod=\"server-test\"}} 24").unwrap();
        }
        assert!(verify(&scrape, &pod).is_ok());
        assert!(verify(&scrape.replace(&sandbox, &id), &pod).is_err());
        assert!(
            verify(
                &scrape.replace("machine_cpu_cores 2", "machine_cpu_cores 0"),
                &pod
            )
            .is_err()
        );
    }

    #[test]
    fn parses_quoted_labels_without_losing_empty_pod_container() {
        let labels = parse_labels(r#"container="",id="a\"b,c",namespace="nok-smoke""#).unwrap();
        assert_eq!(labels["container"], "");
        assert_eq!(labels["id"], r#"a\"b,c"#);
        assert_eq!(labels["namespace"], "nok-smoke");
    }
}
