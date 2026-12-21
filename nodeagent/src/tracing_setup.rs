use std::time::Duration;

use opentelemetry::trace::TracerProvider as _;
use opentelemetry::KeyValue;
use opentelemetry_otlp::{SpanExporter, WithExportConfig};
use opentelemetry_sdk::trace::TracerProvider;
use opentelemetry_sdk::Resource;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, EnvFilter, Layer};

/// Tracing owns the OTLP tracer provider so it stays alive for the process
/// lifetime and flushes spans on drop.
pub struct Tracing {
    provider: Option<TracerProvider>,
}

impl Tracing {
    /// Install the global subscriber. An empty endpoint keeps only the local
    /// log formatter.
    pub fn init(endpoint: &str) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
        let fmt_layer = tracing_subscriber::fmt::layer().with_target(false);

        if endpoint.is_empty() {
            tracing_subscriber::registry().with(filter).with(fmt_layer).init();
            return Ok(Self { provider: None });
        }

        let exporter = SpanExporter::builder()
            .with_tonic()
            .with_endpoint(endpoint)
            .with_timeout(Duration::from_secs(5))
            .build()?;
        let provider = TracerProvider::builder()
            .with_batch_exporter(exporter, opentelemetry_sdk::runtime::Tokio)
            .with_resource(Resource::new(vec![KeyValue::new(
                "service.name",
                "orosbox-nodeagent",
            )]))
            .build();
        let tracer = provider.tracer("orosbox-nodeagent");
        let otel_layer = OpenTelemetryLayer::new(tracer).with_filter(
            tracing_subscriber::filter::LevelFilter::INFO,
        );
        tracing_subscriber::registry()
            .with(filter)
            .with(fmt_layer)
            .with(otel_layer)
            .init();
        tracing::info!(endpoint = %endpoint, "otel tracing enabled");
        Ok(Self {
            provider: Some(provider),
        })
    }
}

impl Drop for Tracing {
    fn drop(&mut self) {
        if let Some(provider) = self.provider.take() {
            if let Err(err) = provider.shutdown() {
                eprintln!("otel shutdown failed: {err}");
            }
        }
    }
}

use tracing_opentelemetry::OpenTelemetryLayer;
