use std::{
    fmt,
    sync::{Arc, OnceLock},
};

use prometheus_client::{
    encoding::text::encode,
    metrics::{
        counter::Counter,
        family::Family,
        histogram::{Histogram, exponential_buckets},
    },
    registry::Registry,
};
use thiserror::Error;
use tracing::subscriber::SetGlobalDefaultError;

type Labels = Vec<(&'static str, &'static str)>;
type Counters = Family<Labels, Counter>;
type Histograms = Family<Labels, Histogram, fn() -> Histogram>;

static PUBLICATION_METRICS: OnceLock<PublicationMetrics> = OnceLock::new();

/// Installed process-wide structured logging and Prometheus metrics.
#[derive(Clone)]
pub struct Telemetry {
    registry: Arc<Registry>,
}

impl Telemetry {
    /// Installs Forge's process-wide JSON logger and metrics registry.
    ///
    /// # Errors
    ///
    /// Returns an error when another global logger or Forge metrics registry
    /// is already installed.
    pub fn install() -> Result<Self, TelemetryError> {
        let subscriber = tracing_subscriber::fmt().json().finish();
        tracing::subscriber::set_global_default(subscriber)?;
        Self::install_metrics()
    }

    #[cfg(test)]
    pub(crate) fn install_metrics_for_test() -> Result<Self, TelemetryError> {
        Self::install_metrics()
    }

    #[cfg(test)]
    pub(crate) fn isolated_for_test() -> Self {
        Self {
            registry: Arc::new(Registry::default()),
        }
    }

    pub(crate) fn render_metrics(&self) -> Result<String, fmt::Error> {
        let mut rendered = String::new();
        encode(&mut rendered, &self.registry)?;
        Ok(rendered)
    }

    fn install_metrics() -> Result<Self, TelemetryError> {
        let publication = PublicationMetrics::default();
        let mut registry = Registry::default();
        registry.register(
            "forge_publication_stage",
            "Completed publication stages by outcome.",
            publication.stages.clone(),
        );
        registry.register(
            "forge_publication_stage_duration_seconds",
            "Publication stage duration in seconds.",
            publication.stage_durations.clone(),
        );
        registry.register(
            "forge_publication_maintenance",
            "Rows changed by publication maintenance action.",
            publication.maintenance.clone(),
        );
        PUBLICATION_METRICS
            .set(publication)
            .map_err(|_| TelemetryError::MetricsAlreadyInstalled)?;
        Ok(Self {
            registry: Arc::new(registry),
        })
    }
}

struct PublicationMetrics {
    stages: Counters,
    stage_durations: Histograms,
    maintenance: Counters,
}

impl Default for PublicationMetrics {
    fn default() -> Self {
        Self {
            stages: Counters::default(),
            stage_durations: Histograms::new_with_constructor(new_stage_histogram),
            maintenance: Counters::default(),
        }
    }
}

fn new_stage_histogram() -> Histogram {
    Histogram::new(exponential_buckets(0.001, 2.0, 17))
}

pub(crate) fn record_publication_stage(
    stage: &'static str,
    outcome: &'static str,
    elapsed_seconds: f64,
) {
    let Some(metrics) = PUBLICATION_METRICS.get() else {
        return;
    };
    let labels = vec![("stage", stage), ("outcome", outcome)];
    metrics.stages.get_or_create(&labels).inc();
    metrics
        .stage_durations
        .get_or_create(&labels)
        .observe(elapsed_seconds);
}

pub(crate) fn record_publication_maintenance(action: &'static str, count: u64) {
    let Some(metrics) = PUBLICATION_METRICS.get() else {
        return;
    };
    metrics
        .maintenance
        .get_or_create(&vec![("action", action)])
        .inc_by(count);
}

/// Failure to install process-wide telemetry.
#[derive(Debug, Error)]
pub enum TelemetryError {
    /// Another tracing subscriber was already installed.
    #[error("structured logging is already installed: {0}")]
    Tracing(#[from] SetGlobalDefaultError),
    /// Another Forge metrics registry was already installed.
    #[error("metrics registry is already installed")]
    MetricsAlreadyInstalled,
}
