//! NokOS node daemon.
//!
//! Hosts the CRI server, container runtime, image store, networking, management
//! API and update modules in one process. nokd may be restarted at any time;
//! running containers must survive that (see docs/plan.md §4).

fn main() -> anyhow::Result<()> {
    nok_telemetry::init_logging("nokd")?;
    tracing::info!(version = env!("CARGO_PKG_VERSION"), "nokd skeleton started");
    // Phase 1 (WBS 1.10): management API with mTLS.
    Ok(())
}
