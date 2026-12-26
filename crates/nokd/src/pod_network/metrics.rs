//! Network observations for a ready sandbox with its own namespace.

use nok_cri::metrics::{InterfaceCounters, PodLabels, network_samples};
use nok_cri::sandbox::record::{Mode, Record, SandboxState};
use nok_cri::v1::Metric;
use nok_net::interface_stats::{InterfaceStats, read};
use nok_runtime::{Error, Sandboxes};

/// Takes one snapshot in the recorded sandbox namespace. None means the
/// sandbox is not eligible for Pod network accounting. The caller must run
/// off the async executor and recheck the record before publishing a result.
pub fn sample(
    sandboxes: &Sandboxes,
    sandbox: &Record,
) -> Result<Option<Vec<InterfaceStats>>, Error> {
    if sandbox.state != SandboxState::Ready || sandbox.network != Mode::Pod {
        return Ok(None);
    }
    sandboxes.with_pod_network(&sandbox.id, read).map(Some)
}

/// Reads metrics in a verified private namespace and gives them Pod labels.
pub fn samples(sandboxes: &Sandboxes, sandbox: &Record) -> Result<Option<Vec<Metric>>, Error> {
    let Some(links) = sample(sandboxes, sandbox)? else {
        return Ok(None);
    };
    let pod = PodLabels {
        id: &sandbox.id,
        namespace: &sandbox.namespace,
        pod: &sandbox.name,
    };
    let metrics = links
        .into_iter()
        .filter_map(|link| {
            let counters = link.counters?;
            Some(network_samples(
                pod,
                &link.name,
                InterfaceCounters {
                    bytes: counters.rx_bytes,
                    errors: counters.rx_errors,
                    dropped: counters.rx_dropped,
                    packets: counters.rx_packets,
                },
                InterfaceCounters {
                    bytes: counters.tx_bytes,
                    errors: counters.tx_errors,
                    dropped: counters.tx_dropped,
                    packets: counters.tx_packets,
                },
            ))
        })
        .flatten()
        .collect();
    Ok(Some(metrics))
}
