//! A guest-only check of the Pod network metrics provider. It needs the
//! normal sandbox capabilities in a test VM, and sends only loopback UDP.

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("pod-network-metrics-check runs only on Linux");
}

#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if let [command, rest @ ..] = args.as_slice()
        && command == "runtime-init"
    {
        std::process::exit(nok_runtime::helper_main(rest));
    }
    linux::check()?;
    println!("pod-network-metrics-check: all passed");
    Ok(())
}

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::BTreeMap;
    use std::fs;
    use std::io;
    use std::net::UdpSocket;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    use std::path::Path;
    use std::time::Duration;

    use anyhow::{Context, Result, ensure};
    use nok_cri::sandbox::record::{Mode, Record, SandboxState};
    use nok_net::interface_stats::InterfaceStats;
    use nok_runtime::sandbox::SandboxSpec;
    use nok_runtime::{Helper, Sandboxes};
    use nokd::pod_network::metrics;
    use rustix::mount::{UnmountFlags, unmount};

    const PRIVATE: &str = "private-metrics";
    const HOST: &str = "host-metrics";

    pub(super) fn check() -> Result<()> {
        let path = std::env::temp_dir().join(format!("nok-network-metrics-{}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        let sandboxes = Sandboxes::new(
            &path,
            Helper {
                program: std::env::current_exe()?,
                args: vec!["runtime-init".into()],
            },
        );
        if let Err(error) = sandboxes.prepare() {
            // prepare can fail after creating the bind mount.
            let _ = cleanup(&sandboxes, &path);
            return Err(error.into());
        }

        let checked = exercise(&sandboxes);
        let cleaned = cleanup(&sandboxes, &path);
        checked?;
        cleaned
    }

    fn exercise(sandboxes: &Sandboxes) -> Result<()> {
        let caller = namespace_identity()?;
        sandboxes.create(
            PRIVATE,
            &SandboxSpec {
                network: true,
                ..Default::default()
            },
        )?;
        sandboxes.create(HOST, &SandboxSpec::default())?;
        let private = record(PRIVATE, Mode::Pod);
        let host = record(HOST, Mode::Node);
        ensure!(
            metrics::sample(sandboxes, &host)?.is_none(),
            "host network was attributed to a Pod"
        );

        let first = loopback(sandboxes, &private)?;
        let before = first.counters.context("loopback has no IFLA_STATS64")?;
        let worker = sandboxes.with_pod_network(PRIVATE, || {
            let identity = namespace_identity()?;
            let receiver = UdpSocket::bind(("127.0.0.1", 0))?;
            receiver.set_read_timeout(Some(Duration::from_secs(1)))?;
            let sender = UdpSocket::bind(("127.0.0.1", 0))?;
            let payload = b"nok-network-metrics";
            sender.send_to(payload, receiver.local_addr()?)?;
            let mut buffer = [0; 64];
            let received = receiver.recv(&mut buffer)?;
            if &buffer[..received] != payload {
                return Err(io::Error::other("unexpected loopback payload"));
            }
            Ok(identity)
        })?;
        let second = loopback(sandboxes, &private)?;
        let after = second.counters.context("loopback lost IFLA_STATS64")?;
        ensure!(
            caller != worker && namespace_identity()? == caller,
            "query escaped its sandbox namespace"
        );
        ensure!(
            (first.ifindex, &first.name) == (second.ifindex, &second.name),
            "loopback identity changed"
        );
        ensure!(
            after.rx_packets > before.rx_packets
                && after.tx_packets > before.tx_packets
                && after.rx_bytes > before.rx_bytes
                && after.tx_bytes > before.tx_bytes,
            "loopback counters did not grow"
        );
        let exported = metrics::samples(sandboxes, &private)?
            .context("private network metrics were omitted")?;
        let expected_labels = ["", PRIVATE, "lo", "default", PRIVATE];
        for (name, expected) in [
            ("container_network_receive_packets_total", after.rx_packets),
            ("container_network_transmit_packets_total", after.tx_packets),
        ] {
            let metric = exported.iter().find(|metric| metric.name == name);
            ensure!(
                metric.is_some_and(|metric| {
                    metric
                        .label_values
                        .iter()
                        .map(String::as_str)
                        .eq(expected_labels)
                        && metric.value.is_some_and(|value| value.value >= expected)
                }),
                "unexpected loopback metric {name}: {metric:?}"
            );
        }
        ensure!(
            metrics::samples(sandboxes, &host)?.is_none(),
            "host network metrics were emitted"
        );
        println!(
            "pod-network-metrics-check: private lo ifindex={} rx_packets={}->{} tx_packets={}->{}; host network omitted",
            first.ifindex, before.rx_packets, after.rx_packets, before.tx_packets, after.tx_packets
        );
        Ok(())
    }

    fn loopback(sandboxes: &Sandboxes, private: &Record) -> Result<InterfaceStats> {
        metrics::sample(sandboxes, private)?
            .context("private network was omitted")?
            .into_iter()
            .find(|link| link.name == "lo")
            .context("private loopback was not found")
    }

    fn namespace_identity() -> io::Result<(u64, u64)> {
        let metadata = fs::metadata("/proc/thread-self/ns/net")?;
        Ok((metadata.dev(), metadata.ino()))
    }

    fn record(id: &str, network: Mode) -> Record {
        Record {
            id: id.into(),
            name: id.into(),
            namespace: "default".into(),
            uid: id.into(),
            attempt: 0,
            state: SandboxState::Ready,
            created_at: 1,
            network,
            ipc: Mode::Node,
            pid: Mode::Node,
            hostname: None,
            log_directory: String::new(),
            cgroup_parent: String::new(),
            runtime_handler: String::new(),
            labels: BTreeMap::new(),
            annotations: BTreeMap::new(),
            port_mappings: Vec::new(),
            ips: Vec::new(),
        }
    }

    fn cleanup(sandboxes: &Sandboxes, path: &Path) -> Result<()> {
        let private = sandboxes.remove(PRIVATE);
        let host = sandboxes.remove(HOST);
        let unmounted = unmount(path, UnmountFlags::empty());
        private?;
        host?;
        match unmounted {
            Ok(()) | Err(rustix::io::Errno::INVAL) => {}
            Err(error) => return Err(error.into()),
        }
        fs::remove_dir(path)?;
        Ok(())
    }
}
