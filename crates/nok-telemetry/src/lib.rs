//! Logging, metrics and tracing for NokOS components.
//!
//! Structured logging via `tracing` to the console and an in-memory ring
//! buffer, and a Prometheus metrics registry. OTLP export is added later. The
//! boot timeline (WBS 1.12) is in `nok_common::boot`, which nok-init can use
//! without `tracing`.

mod buffer;

use std::fmt;
use std::io::IsTerminal;
use std::sync::Mutex;

use prometheus_client::encoding::text::encode;
use prometheus_client::registry::Registry;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

pub use buffer::LogBuffer;
pub use prometheus_client::metrics;

/// Target of audit events. `NOK_LOG` cannot turn them off.
pub const AUDIT: &str = "audit";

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
/// nok-init connects to the serial console, and to the returned buffer. Events
/// with the target [`AUDIT`] are always logged.
pub fn init_logging(component: &'static str) -> Result<LogBuffer, TelemetryError> {
    let filter = filter(std::env::var("NOK_LOG").ok().as_deref())?;
    let buffer = LogBuffer::default();
    tracing_subscriber::registry()
        .with(filter)
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(std::io::stderr)
                .with_ansi(std::io::stderr().is_terminal()),
        )
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(buffer.clone())
                .with_ansi(false),
        )
        .try_init()
        .map_err(|_| TelemetryError::AlreadyInitialized)?;
    tracing::debug!(component, "logging initialized");
    Ok(buffer)
}

fn filter(spec: Option<&str>) -> Result<EnvFilter, TelemetryError> {
    let error = |e: &dyn fmt::Display| TelemetryError::Filter(e.to_string());
    let filter = EnvFilter::try_new(spec.unwrap_or(DEFAULT_FILTER)).map_err(|e| error(&e))?;
    let audit = format!("{AUDIT}=info").parse().map_err(|e| error(&e))?;
    Ok(filter.add_directive(audit))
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
        assert!(filter(Some("[[bad")).is_err());
    }

    #[test]
    fn audit_events_cannot_be_filtered_out() {
        for spec in [None, Some("off"), Some("error")] {
            let buffer = LogBuffer::default();
            let subscriber = tracing_subscriber::registry()
                .with(filter(spec).unwrap())
                .with(tracing_subscriber::fmt::layer().with_writer(buffer.clone()));
            tracing::subscriber::with_default(subscriber, || {
                tracing::info!(target: AUDIT, "reboot");
                tracing::debug!("noise");
            });
            assert_eq!(buffer.tail(10).0.len(), 1, "{spec:?}");
        }
    }
}
