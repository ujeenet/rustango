//! The exporters, wrapped: private data comes out of a span, and the first
//! failure is said once.

use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use opentelemetry::trace::{SpanId, SpanKind, Status};
use opentelemetry::Context;
use opentelemetry_otlp::{WithExportConfig, WithHttpConfig};
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::logs::{LogBatch, LogExporter};
use opentelemetry_sdk::metrics::data::ResourceMetrics;
use opentelemetry_sdk::metrics::exporter::PushMetricExporter;
use opentelemetry_sdk::metrics::Temporality;
use opentelemetry_sdk::trace::{
    BatchConfigBuilder, BatchSpanProcessor, Span, SpanData, SpanExporter, SpanProcessor,
    OTEL_BSP_MAX_QUEUE_SIZE, OTEL_BSP_MAX_QUEUE_SIZE_DEFAULT,
};
use opentelemetry_sdk::Resource;

use crate::queries::{self, holds_sql};
use crate::request::UNSERVED;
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
    /// Queries are among these spans: one may be marked as failed.
    queries: bool,
    waiting: Arc<Waiting>,
}

/// The spans in one queue. The SDK logs when its queue is full, and a line logged
/// inside another line makes the filters forget what they refused, so the SDK
/// never gets a span it has no room for.
#[derive(Debug, Default)]
struct Waiting {
    now: AtomicUsize,
    dropped: AtomicBool,
}

impl Waiting {
    /// Room for one more; `false` when `most` wait already.
    fn one_more(&self, most: usize) -> bool {
        let has_room = self.now.fetch_add(1, Ordering::AcqRel) < most;
        if !has_room {
            self.now.fetch_sub(1, Ordering::AcqRel);
            self.dropped.store(true, Ordering::Relaxed);
        }
        has_room
    }

    /// The sending thread took so many out. It can log: no line is open there.
    fn left(&self, spans: usize) {
        static SAID: AtomicBool = AtomicBool::new(false);
        self.now.fetch_sub(spans, Ordering::AcqRel);
        if self.dropped.load(Ordering::Relaxed) && !SAID.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                target: "rustango_telemetry",
                "some spans are not sent: more were made than the collector took; raise `OTEL_BSP_MAX_QUEUE_SIZE` or send only a part"
            );
        }
    }
}

impl<E> Watched<E> {
    fn new(inner: E, target: &Target) -> Self {
        Self {
            inner,
            url: target.url.clone(),
            failing: Arc::default(),
            events: false,
            queries: false,
            waiting: Arc::default(),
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
        self.waiting.left(batch.len());
        if self.queries {
            queries::mark_failed(&mut batch);
        }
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
        let may_leave = batch
            .iter()
            .filter(|(r, _)| !r.target().is_some_and(|t| holds_sql(t)));
        let batch: Vec<_> = may_leave.collect();
        self.note(self.inner.export(LogBatch::new(&batch)).await)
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

/// A full queue drops the newest span, and a request's comes last. So what is
/// inside a request waits in a queue of its own and cannot push a request out.
#[derive(Debug)]
pub(crate) struct Queues {
    /// Requests, jobs, and whatever else starts a trace here.
    whole: Queue,
    /// Queries and the app's own spans.
    parts: Queue,
}

#[derive(Debug)]
struct Queue {
    sdk: BatchSpanProcessor,
    waiting: Arc<Waiting>,
    most: usize,
}

impl Queue {
    fn new(exporter: Watched<opentelemetry_otlp::SpanExporter>) -> Self {
        // As the SDK reads it, which does not tell.
        let most = std::env::var(OTEL_BSP_MAX_QUEUE_SIZE).ok();
        let most = most
            .and_then(|m| m.parse().ok())
            .unwrap_or(OTEL_BSP_MAX_QUEUE_SIZE_DEFAULT);
        let config = BatchConfigBuilder::default().with_max_queue_size(most);
        Self {
            waiting: Arc::clone(&exporter.waiting),
            sdk: BatchSpanProcessor::builder(exporter)
                .with_batch_config(config.build())
                .build(),
            most,
        }
    }
}

pub(crate) fn spans(target: &Target, events: bool) -> Result<Queues, Error> {
    let whole = Watched {
        events,
        ..exporter!(SpanExporter, target)?
    };
    // One collector, so one line when it is down.
    let parts = Watched {
        failing: Arc::clone(&whole.failing),
        events,
        queries: true,
        ..exporter!(SpanExporter, target)?
    };
    Ok(Queues {
        whole: Queue::new(whole),
        parts: Queue::new(parts),
    })
}

impl SpanProcessor for Queues {
    fn on_start(&self, _: &mut Span, _: &Context) {}

    fn on_end(&self, span: SpanData) {
        if span.attributes.iter().any(|a| a.key.as_str() == UNSERVED) {
            return;
        }
        let is_whole = span.parent_span_id == SpanId::INVALID
            || matches!(span.span_kind, SpanKind::Server | SpanKind::Consumer);
        let queue = if is_whole { &self.whole } else { &self.parts };
        // The SDK leaves out one that is not sampled, so it takes no room.
        if span.span_context.is_sampled() && queue.waiting.one_more(queue.most) {
            queue.sdk.on_end(span);
        }
    }

    fn force_flush(&self) -> OTelSdkResult {
        let whole = self.whole.sdk.force_flush();
        whole.and(self.parts.sdk.force_flush())
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        let start = Instant::now();
        let whole = self.whole.sdk.shutdown_with_timeout(timeout);
        let left = timeout.saturating_sub(start.elapsed());
        whole.and(self.parts.sdk.shutdown_with_timeout(left))
    }

    fn set_resource(&mut self, resource: &Resource) {
        self.whole.sdk.set_resource(resource);
        self.parts.sdk.set_resource(resource);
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
    // The filters keep SQL out already; this is the last door.
    span.events.events.retain(|e| {
        !e.attributes
            .iter()
            .any(|a| a.key.as_str() == "target" && holds_sql(&a.value.as_str()))
    });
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
