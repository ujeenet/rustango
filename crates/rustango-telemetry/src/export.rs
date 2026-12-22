//! The exporters, wrapped: private data comes out of a span, and the first
//! failure is said once.

use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use opentelemetry::trace::Status;
use opentelemetry::Context;
use opentelemetry_otlp::{WithExportConfig, WithHttpConfig};
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::logs::{LogBatch, LogExporter};
use opentelemetry_sdk::metrics::data::ResourceMetrics;
use opentelemetry_sdk::metrics::exporter::PushMetricExporter;
use opentelemetry_sdk::metrics::Temporality;
use opentelemetry_sdk::trace::{BatchSpanProcessor, Span, SpanData, SpanExporter, SpanProcessor};
use opentelemetry_sdk::Resource;

use crate::target::Target;
use crate::Error;

/// An official exporter plus what this crate adds to it.
#[derive(Debug)]
pub(crate) struct Watched<E> {
    inner: E,
    url: String,
    failing: Arc<AtomicBool>,
    /// Spans keep their events and error text.
    events: bool,
}

impl<E> Watched<E> {
    fn new(inner: E, target: &Target) -> Self {
        Self {
            inner,
            url: target.url.clone(),
            failing: Arc::default(),
            events: false,
        }
    }

    /// Log the first failure and the first success after it, nothing between.
    fn note(&self, result: OTelSdkResult) -> OTelSdkResult {
        match &result {
            Ok(()) if self.failing.swap(false, Ordering::Relaxed) => {
                tracing::info!(target: "rustango_telemetry", to = %self.url, "telemetry export works again");
            }
            Err(e) if !self.failing.swap(true, Ordering::Relaxed) => {
                tracing::warn!(
                    target: "rustango_telemetry", to = %self.url, error = %e,
                    "telemetry export failed; the app keeps working, the data is lost until the collector answers"
                );
            }
            _ => {}
        }
        result
    }
}

impl SpanExporter for Watched<opentelemetry_otlp::SpanExporter> {
    async fn export(&self, mut batch: Vec<SpanData>) -> OTelSdkResult {
        for span in &mut batch {
            scrub(span, self.events);
        }
        self.note(self.inner.export(batch).await)
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        self.inner.shutdown_with_timeout(timeout)
    }

    fn force_flush(&self) -> OTelSdkResult {
        self.inner.force_flush()
    }

    fn set_resource(&mut self, resource: &Resource) {
        self.inner.set_resource(resource);
    }
}

impl PushMetricExporter for Watched<opentelemetry_otlp::MetricExporter> {
    async fn export(&self, metrics: &ResourceMetrics) -> OTelSdkResult {
        self.note(self.inner.export(metrics).await)
    }

    fn force_flush(&self) -> OTelSdkResult {
        self.inner.force_flush()
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        self.inner.shutdown_with_timeout(timeout)
    }

    fn temporality(&self) -> Temporality {
        self.inner.temporality()
    }
}

impl LogExporter for Watched<opentelemetry_otlp::LogExporter> {
    async fn export(&self, batch: LogBatch<'_>) -> OTelSdkResult {
        self.note(self.inner.export(batch).await)
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        self.inner.shutdown_with_timeout(timeout)
    }

    fn set_resource(&mut self, resource: &Resource) {
        self.inner.set_resource(resource);
    }
}

/// `opentelemetry_otlp::*Exporter::builder()` with our address, time limit and client.
macro_rules! exporter {
    ($kind:ident, $target:expr) => {
        opentelemetry_otlp::$kind::builder()
            .with_http()
            .with_protocol(opentelemetry_otlp::Protocol::HttpBinary)
            .with_endpoint($target.url.as_str())
            .with_timeout($target.timeout)
            .with_http_client(client($target)?)
            .build()
            .map(|inner| Watched::new(inner, $target))
            .map_err(|e| Error::Export(e.to_string()))
    };
}

/// The name of the tracer whose spans are queries.
pub(crate) const QUERIES: &str = "rustango_telemetry.sql";

/// A full queue drops the newest span, and a request's comes last. So the many
/// queries wait in a queue of their own and cannot push a request out.
#[derive(Debug)]
pub(crate) struct Queues {
    queries: BatchSpanProcessor,
    rest: BatchSpanProcessor,
}

pub(crate) fn spans(target: &Target, events: bool) -> Result<Queues, Error> {
    let rest = Watched {
        events,
        ..exporter!(SpanExporter, target)?
    };
    // One collector, so one line when it is down.
    let queries = Watched {
        failing: Arc::clone(&rest.failing),
        ..exporter!(SpanExporter, target)?
    };
    Ok(Queues {
        queries: BatchSpanProcessor::builder(queries).build(),
        rest: BatchSpanProcessor::builder(rest).build(),
    })
}

impl SpanProcessor for Queues {
    fn on_start(&self, _: &mut Span, _: &Context) {}

    fn on_end(&self, span: SpanData) {
        if span.instrumentation_scope.name() == QUERIES {
            self.queries.on_end(span);
        } else {
            self.rest.on_end(span);
        }
    }

    fn force_flush(&self) -> OTelSdkResult {
        self.rest.force_flush().and(self.queries.force_flush())
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        let start = Instant::now();
        let rest = self.rest.shutdown_with_timeout(timeout);
        let left = timeout.saturating_sub(start.elapsed());
        rest.and(self.queries.shutdown_with_timeout(left))
    }

    fn set_resource(&mut self, resource: &Resource) {
        self.rest.set_resource(resource);
        self.queries.set_resource(resource);
    }
}

pub(crate) fn metrics(
    target: &Target,
) -> Result<Watched<opentelemetry_otlp::MetricExporter>, Error> {
    exporter!(MetricExporter, target)
}

pub(crate) fn logs(target: &Target) -> Result<Watched<opentelemetry_otlp::LogExporter>, Error> {
    exporter!(LogExporter, target)
}

/// rustango's TLS in a blocking client, because the SDK exports from its own
/// plain threads. It is built on a plain thread too: reqwest refuses that inside
/// an async runtime. No redirects, so a key goes to the named address only.
fn client(target: &Target) -> Result<reqwest::blocking::Client, Error> {
    let (timeout, certificates) = (target.timeout, target.certificates.clone());
    let build = move || {
        let builder = rustango::http::reqwest::client_builder().tls_certs_merge(certificates);
        reqwest::blocking::ClientBuilder::from(builder)
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()
    };
    std::thread::spawn(build)
        .join()
        .map_err(|_| Error::Export("the HTTP client could not be built".to_owned()))?
        .map_err(|e| Error::Export(e.to_string()))
}

/// What comes out of the app's own span before it leaves. The request's span is
/// built from a list, see `request.rs`.
fn scrub(span: &mut SpanData, events: bool) {
    if !events {
        span.events.events.clear();
        span.attributes.retain(|a| !is_error_text(a.key.as_str()));
        if let Status::Error { description } = &mut span.status {
            *description = Cow::Borrowed("");
        }
    }
}

fn is_error_text(key: &str) -> bool {
    matches!(key, "error" | "err") || key.starts_with("exception.")
}
