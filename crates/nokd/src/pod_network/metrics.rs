//! Network observations for a ready sandbox with its own namespace.

use nok_cri::sandbox::record::{Mode, Record, SandboxState};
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
