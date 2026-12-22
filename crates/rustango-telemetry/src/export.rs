//! The exporters, wrapped: private data comes out of a span, and the first
//! failure is said once.

use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::http::Method;
use opentelemetry::trace::{SpanKind, Status};
use opentelemetry::{KeyValue, Value};
use opentelemetry_otlp::{WithExportConfig, WithHttpConfig};
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::logs::{LogBatch, LogExporter};
use opentelemetry_sdk::metrics::data::ResourceMetrics;
use opentelemetry_sdk::metrics::exporter::PushMetricExporter;
use opentelemetry_sdk::metrics::Temporality;
use opentelemetry_sdk::trace::{SpanData, SpanExporter};
use opentelemetry_sdk::Resource;

use crate::target::Target;
use crate::Error;

/// An official exporter plus what this crate adds to it.
#[derive(Debug)]
pub(crate) struct Watched<E> {
    inner: E,
    url: String,
    failing: AtomicBool,
    /// Spans keep their events and error text.
    events: bool,
}

impl<E> Watched<E> {
    fn new(inner: E, target: &Target) -> Self {
        Self {
            inner,
            url: target.url.clone(),
            failing: AtomicBool::new(false),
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

pub(crate) fn spans(
    target: &Target,
    events: bool,
) -> Result<Watched<opentelemetry_otlp::SpanExporter>, Error> {
    exporter!(SpanExporter, target).map(|e| Watched { events, ..e })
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

/// What comes out of a span before it leaves.
fn scrub(span: &mut SpanData, events: bool) {
    if !events {
        span.events.events.clear();
        span.attributes.retain(|a| !is_error_text(a.key.as_str()));
        if let Status::Error { description } = &mut span.status {
            *description = Cow::Borrowed("");
        }
    }
    if span.span_kind != SpanKind::Server {
        return;
    }
    // The visitor typed both: the route stands for the path, the query stays home.
    let route = value(&span.attributes, "http.route").cloned();
    span.attributes.retain_mut(|a| match a.key.as_str() {
        "url.path" => match &route {
            Some(route) => {
                a.value = route.clone();
                true
            }
            None => false,
        },
        "url.query" => false,
        _ => true,
    });
    // A method is free text too; a made-up one must not become a span name.
    let method = value(&span.attributes, "http.request.method").map(ToString::to_string);
    if method.is_some_and(|m| !is_known_method(&m)) {
        span.name = route.map_or(Cow::Borrowed("HTTP"), |r| format!("HTTP {r}").into());
        for a in &mut span.attributes {
            if a.key.as_str() == "http.request.method" {
                a.value = Value::from("_OTHER");
            }
        }
    }
}

fn value<'a>(attributes: &'a [KeyValue], key: &str) -> Option<&'a Value> {
    attributes
        .iter()
        .find(|a| a.key.as_str() == key)
        .map(|a| &a.value)
}

fn is_error_text(key: &str) -> bool {
    matches!(key, "error" | "err") || key.starts_with("exception.")
}

fn is_known_method(method: &str) -> bool {
    [
        Method::GET,
        Method::HEAD,
        Method::POST,
        Method::PUT,
        Method::PATCH,
        Method::DELETE,
        Method::OPTIONS,
        Method::CONNECT,
        Method::TRACE,
    ]
    .iter()
    .any(|m| m.as_str() == method)
        || method == "QUERY"
}
