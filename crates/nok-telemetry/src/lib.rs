//! Logging, metrics and tracing for NokOS components.
//!
//! Phase 0 skeleton: structured logging via `tracing` and a Prometheus metrics
//! registry. OTLP export, the in-memory ring buffer and the boot timeline
//! (WBS 1.12) are added later.

use std::fmt;
use std::io::IsTerminal;
use std::sync::Mutex;

use prometheus_client::encoding::text::encode;
use prometheus_client::registry::Registry;
use tracing_subscriber::EnvFilter;

pub use prometheus_client::metrics;

/// Default log filter when `NOK_LOG` is unset.
pub const DEFAULT_FILTER: &str = "info";

/// Errors returned by this crate.
#[derive(Debug, thiserror::Error)]
pub enum TelemetryError {
    #[error("invalid log filter: {0}")]
    Filter(String),
    #[error("global logger already installed")]
    AlreadyInitialized,
    #[error("failed to encode metrics: {0}")]
    Encode(#[from] fmt::Error),
}

/// Installs the global `tracing` subscriber.
///
/// The filter comes from the `NOK_LOG` environment variable (same syntax as
/// `RUST_LOG`), falling back to [`DEFAULT_FILTER`]. Logs go to stderr, which
/// nok-init forwards to the serial console and `/dev/kmsg`.
pub fn init_logging(component: &'static str) -> Result<(), TelemetryError> {
    let filter = match std::env::var("NOK_LOG") {
        Ok(spec) => EnvFilter::try_new(spec).map_err(|e| TelemetryError::Filter(e.to_string()))?,
        Err(_) => EnvFilter::new(DEFAULT_FILTER),
    };
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal())
        .with_target(true)
        .try_init()
        .map_err(|_| TelemetryError::AlreadyInitialized)?;
    tracing::debug!(component, "logging initialized");
    Ok(())
}

/// Process-wide metrics registry, encoded in the Prometheus text format.
#[derive(Debug)]
pub struct Metrics {
    registry: Mutex<Registry>,
}

impl Metrics {
    /// Creates a registry whose metric names are prefixed with `nok_`.
    pub fn new() -> Self {
        Self {
            registry: Mutex::new(Registry::with_prefix("nok")),
        }
    }

    /// Registers a metric under `name` with a help string.
    pub fn register<M>(&self, name: &str, help: &str, metric: M)
    where
        M: prometheus_client::registry::Metric,
    {
        self.lock().register(name, help, metric);
    }

    /// Encodes all registered metrics in the Prometheus text exposition format.
    pub fn encode(&self) -> Result<String, TelemetryError> {
        let mut out = String::new();
        encode(&mut out, &self.lock())?;
        Ok(out)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Registry> {
        // A poisoned lock only means another thread panicked mid-registration;
        // the registry itself is still usable.
        self.registry.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prometheus_client::metrics::counter::Counter;

    #[test]
    fn encodes_registered_counter() {
        let metrics = Metrics::new();
        let counter: Counter = Counter::default();
        metrics.register("boot_attempts", "Number of boot attempts", counter.clone());
        counter.inc();
        let text = metrics.encode().unwrap();
        assert!(text.contains("nok_boot_attempts_total 1"), "{text}");
    }

    #[test]
    fn rejects_bad_filter() {
        let err = EnvFilter::try_new("[[bad").map_err(|e| TelemetryError::Filter(e.to_string()));
        assert!(err.is_err());
    }
}
