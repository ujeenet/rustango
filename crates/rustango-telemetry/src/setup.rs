use std::sync::Arc;
use std::time::{Duration, Instant};

use ipnet::IpNet;
use opentelemetry::trace::TracerProvider as _;
use opentelemetry::KeyValue;
use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use opentelemetry_sdk::logs::SdkLoggerProvider;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::SdkTracerProvider;
use opentelemetry_sdk::Resource;
use rustango::config::Settings;
use rustango::middleware::access_log::{AccessLogLayer, TenantField};
use tracing::Metadata;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::filter::{filter_fn, FilterExt as _};
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;
use tracing_subscriber::{EnvFilter, Layer as _};

use crate::console;
use crate::export::{self, Scrub};
use crate::layer::{self, Rules};
use crate::target::{self, Plan, Signal};
use crate::Error;

/// How long the end of the process waits for the last data.
const LAST_SEND: Duration = Duration::from_secs(3);

/// The options of the export. [`init`](crate::init) is `Setup::new().init()`.
#[derive(Debug, Default)]
#[must_use = "nothing happens until `.init()`"]
pub struct Setup {
    settings: Option<Settings>,
    service_name: Option<String>,
    tenant: TenantField,
    trusted: Vec<String>,
    spans: Option<String>,
    raw_path: bool,
    span_events: bool,
    logs: bool,
}

impl Setup {
    /// The defaults: traces and metrics, no logs, no events, nobody trusted.
    pub fn new() -> Self {
        Self::default()
    }

    /// Use settings you loaded already, instead of loading them again.
    pub fn settings(mut self, settings: &Settings) -> Self {
        self.settings = Some(settings.clone());
        self
    }

    /// The app's name in the traces. `OTEL_SERVICE_NAME` wins over it.
    pub fn service_name(mut self, name: impl Into<String>) -> Self {
        self.service_name = Some(name.into());
        self
    }

    /// How a request's span names its tenant: the slug (the default), the id,
    /// both, or [`TenantField::Off`]. A metric never names one.
    pub fn tenant(mut self, field: TenantField) -> Self {
        self.tenant = field;
        self
    }

    /// Callers whose trace a request joins, by address or network. Everyone
    /// else's request starts its own trace, with a link to theirs.
    pub fn trust_callers<I, S>(mut self, networks: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.trusted.extend(networks.into_iter().map(Into::into));
        self
    }

    /// Which of your own spans leave, as a log filter. The default is `info`.
    /// It does not touch the log level.
    pub fn spans(mut self, filter: impl Into<String>) -> Self {
        self.spans = Some(filter.into());
        self
    }

    /// Send the real path (`/posts/7`) and not only its route (`/posts/{id}`).
    pub fn raw_path(mut self, on: bool) -> Self {
        self.raw_path = on;
        self
    }

    /// Send your log lines and error texts inside the spans. They can hold
    /// personal data: a database error quotes the value it refused.
    pub fn span_events(mut self, on: bool) -> Self {
        self.span_events = on;
        self
    }

    /// Send the logs too, at the level of `[logging]`. The same warning as for
    /// [`span_events`](Self::span_events). `OTEL_LOGS_EXPORTER=otlp` does it as well.
    pub fn logs(mut self, on: bool) -> Self {
        self.logs = on;
        self
    }

    /// Set up the logs and the export. Call it once, first in `main`.
    ///
    /// # Errors
    /// See [`Error`]. With no collector address it is not an error: the logs
    /// work and nothing is sent.
    pub fn init(self) -> Result<Telemetry, Error> {
        if layer::was_set_up() {
            return Err(Error::CalledTwice);
        }
        if tracing::dispatcher::has_been_set() {
            return Err(Error::LogsAlreadySetUp);
        }
        let settings = match self.settings {
            Some(s) => s,
            None => match Settings::load_from_env() {
                Ok(s) => s,
                // `Cli::with_settings_from_env` warns about it.
                Err(e) if e.is_missing_config() => Settings::default(),
                Err(e) => return Err(Error::Settings(e.location())),
            },
        };
        let plans = Plans {
            traces: target::plan(Signal::Traces, true)?,
            metrics: target::plan(Signal::Metrics, true)?,
            logs: target::plan(Signal::Logs, self.logs)?,
        };
        target::check_sampler()?;
        let trusted = self.trusted.iter().map(|n| network(n));
        let rules = Rules {
            traces: matches!(plans.traces, Plan::On(_)),
            metrics: matches!(plans.metrics, Plan::On(_)),
            trusted: trusted.collect::<Result<_, _>>()?,
            tenant: self.tenant,
        };
        let filter = self.spans.unwrap_or_else(|| "info".to_owned());
        let filter = EnvFilter::try_new(&filter).map_err(|e| Error::SpanFilter {
            filter,
            reason: e.to_string(),
        })?;
        let events = self.span_events;
        let scrub = Arc::new(Scrub {
            secret_words: AccessLogLayer::new()
                .with_audit_settings(&settings.audit)
                .redact_query_params
                .iter()
                .map(|w| w.to_lowercase().replace('-', "_"))
                .collect(),
            raw_path: self.raw_path,
            events,
        });
        let resource = resource(self.service_name);
        let senders = Senders::build(&plans, &scrub, &resource)?;

        let mut console = console::layers(&settings.logging);
        if let Some(traces) = &senders.traces {
            // Whatever the filter says: rustango's own spans name operators and
            // double the request span.
            let ours = filter_fn(move |m| (m.is_span() || events) && !is_rustangos(m));
            console.layers.push(
                tracing_opentelemetry::layer()
                    .with_threads(false)
                    .with_error_events_to_exceptions(events)
                    .with_error_fields_to_exceptions(events)
                    .with_error_records_to_exceptions(events)
                    .with_tracer(traces.tracer("rustango_telemetry"))
                    .with_filter(filter.and(ours))
                    .boxed(),
            );
        }
        if let Some(logs) = &senders.logs {
            let level = console::level(&settings.logging);
            console.layers.push(
                OpenTelemetryTracingBridge::new(logs)
                    .with_filter(level.and(filter_fn(|m| !is_the_exports(m))))
                    .boxed(),
            );
        }
        tracing_subscriber::registry()
            .with(console.layers)
            .try_init()
            .map_err(|_| Error::LogsAlreadySetUp)?;

        opentelemetry::global::set_text_map_propagator(TraceContextPropagator::new());
        if let Some(traces) = &senders.traces {
            opentelemetry::global::set_tracer_provider(traces.clone());
        }
        if let Some(metrics) = &senders.metrics {
            opentelemetry::global::set_meter_provider(metrics.clone());
        }
        layer::set_up(rules);
        for warning in &console.warnings {
            tracing::warn!(target: "rustango_telemetry", "{warning}");
        }
        plans.announce(&resource);
        Ok(Telemetry {
            senders,
            _file: console.file,
        })
    }
}

/// Where each signal goes.
struct Plans {
    traces: Plan,
    metrics: Plan,
    logs: Plan,
}

impl Plans {
    /// The one line that says what is sent, where to, and why not.
    fn announce(&self, resource: &Resource) {
        let service = resource
            .get(&"service.name".into())
            .map_or_else(String::new, |v| v.to_string());
        tracing::info!(
            target: "rustango_telemetry",
            service, traces = %self.traces, metrics = %self.metrics, logs = %self.logs,
            "telemetry export"
        );
        let grpc = [&self.traces, &self.metrics, &self.logs]
            .into_iter()
            .any(|p| matches!(p, Plan::On(t) if t.url.contains(":4317/")));
        if grpc {
            tracing::warn!(
                target: "rustango_telemetry",
                "the collector's port 4317 speaks gRPC, and this crate speaks HTTP: use its HTTP port, usually 4318"
            );
        }
    }
}

/// The SDK's providers of the signals that are on.
struct Senders {
    traces: Option<SdkTracerProvider>,
    metrics: Option<SdkMeterProvider>,
    logs: Option<SdkLoggerProvider>,
}

impl Senders {
    fn build(plans: &Plans, scrub: &Arc<Scrub>, resource: &Resource) -> Result<Self, Error> {
        let mut out = Self {
            traces: None,
            metrics: None,
            logs: None,
        };
        if let Plan::On(target) = &plans.traces {
            let provider = SdkTracerProvider::builder()
                .with_resource(resource.clone())
                .with_batch_exporter(export::spans(target, Arc::clone(scrub))?);
            out.traces = Some(provider.build());
        }
        if let Plan::On(target) = &plans.metrics {
            let provider = SdkMeterProvider::builder()
                .with_resource(resource.clone())
                .with_periodic_exporter(export::metrics(target, Arc::clone(scrub))?);
            out.metrics = Some(provider.build());
        }
        if let Plan::On(target) = &plans.logs {
            let provider = SdkLoggerProvider::builder()
                .with_resource(resource.clone())
                .with_batch_exporter(export::logs(target, Arc::clone(scrub))?);
            out.logs = Some(provider.build());
        }
        Ok(out)
    }
}

/// `OTEL_SERVICE_NAME` and `OTEL_RESOURCE_ATTRIBUTES`, then `name`, then the
/// SDK's `unknown_service:<binary>`.
fn resource(name: Option<String>) -> Resource {
    let resource = Resource::builder().build();
    let unnamed = resource
        .get(&"service.name".into())
        .is_none_or(|v| v.as_str().starts_with("unknown_service"));
    match name {
        Some(name) if unnamed => Resource::builder()
            .with_attribute(KeyValue::new("service.name", name))
            .build(),
        _ => resource,
    }
}

fn network(raw: &str) -> Result<IpNet, Error> {
    raw.parse::<IpNet>()
        .or_else(|_| raw.parse::<std::net::IpAddr>().map(IpNet::from))
        .map_err(|_| Error::Network(raw.to_owned()))
}

fn is_rustangos(meta: &Metadata<'_>) -> bool {
    meta.target() == "rustango" || meta.target().starts_with("rustango::")
}

/// Lines written while sending: sending them would write more.
fn is_the_exports(meta: &Metadata<'_>) -> bool {
    [
        "rustango_telemetry",
        "opentelemetry",
        "reqwest",
        "hyper",
        "rustls",
    ]
    .iter()
    .any(|t| meta.target().starts_with(t))
}

/// Keep it in a named variable until `main` ends: when it goes away it sends
/// what is left, for three seconds at most, and the export stops.
#[must_use = "write `let _telemetry = rustango_telemetry::init()?;`; without a name the export stops at once"]
pub struct Telemetry {
    senders: Senders,
    /// After `senders`, so a warning about the last send still reaches the file.
    _file: Option<WorkerGuard>,
}

impl std::fmt::Debug for Telemetry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Telemetry")
            .field("traces", &self.senders.traces.is_some())
            .field("metrics", &self.senders.metrics.is_some())
            .field("logs", &self.senders.logs.is_some())
            .finish_non_exhaustive()
    }
}

impl Drop for Telemetry {
    fn drop(&mut self) {
        layer::stop();
        // One thread each: a collector that never answers costs the limit once,
        // and `main` leaves without waiting for a stuck thread.
        let (done, wait) = std::sync::mpsc::channel();
        let mut open = 0;
        let mut stop = |stop: Box<dyn FnOnce() -> bool + Send>| {
            let done = done.clone();
            open += 1;
            std::thread::spawn(move || done.send(stop()));
        };
        if let Some(p) = self.senders.traces.take() {
            stop(Box::new(move || p.shutdown_with_timeout(LAST_SEND).is_ok()));
        }
        if let Some(p) = self.senders.metrics.take() {
            stop(Box::new(move || p.shutdown_with_timeout(LAST_SEND).is_ok()));
        }
        if let Some(p) = self.senders.logs.take() {
            stop(Box::new(move || p.shutdown_with_timeout(LAST_SEND).is_ok()));
        }
        let until = Instant::now() + LAST_SEND;
        let mut sent = true;
        for _ in 0..open {
            let left = until.saturating_duration_since(Instant::now());
            sent &= wait.recv_timeout(left).unwrap_or(false);
        }
        if !sent {
            tracing::warn!(
                target: "rustango_telemetry",
                "the last telemetry was not sent: the collector did not take it"
            );
        }
    }
}
