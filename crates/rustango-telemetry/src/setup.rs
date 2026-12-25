use std::sync::Arc;
use std::time::{Duration, Instant};

use ipnet::IpNet;
use opentelemetry::trace::TracerProvider as _;
use opentelemetry::{metrics::MeterProvider as _, KeyValue};
use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use opentelemetry_sdk::logs::SdkLoggerProvider;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::SdkTracerProvider;
use opentelemetry_sdk::Resource;
use rustango::config::Settings;
use rustango::middleware::access_log::TenantField;
use tracing::Metadata;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::filter::{filter_fn, FilterExt as _, LevelFilter};
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;
use tracing_subscriber::{EnvFilter, Layer as _};

use crate::console;
use crate::export;
use crate::layer;
use crate::observer::{CacheRoom, Spans};
use crate::queries::{self, holds_sql, Limit, Queries};
use crate::request::{is_the_request, Numbers, Pages, Requests, Rules};
use crate::resource;
use crate::target::{self, Plan, Signal};
use crate::wrap::connect_logins;
use crate::Error;

/// How long the end of the process waits for the last data.
const LAST_SEND: Duration = Duration::from_secs(3);

/// The options of the export. [`init`](crate::init) is `Setup::new().init()`.
#[derive(Debug, Default)]
#[must_use = "nothing happens until `.init()`"]
pub struct Setup {
    settings: Option<Settings>,
    tenant: TenantField,
    trusted: Vec<String>,
    spans: Option<String>,
    span_events: bool,
    body_sizes: bool,
    queries: queries::Options,
    resource: Vec<KeyValue>,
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

    /// How a request's span names its tenant: the slug (the default), the id,
    /// both, or [`TenantField::Off`]. A metric never names one.
    pub fn tenant(mut self, field: TenantField) -> Self {
        self.tenant = field;
        self
    }

    /// Callers whose trace a request joins, by address or network. Everyone
    /// else's request starts its own trace, with a link to theirs.
    ///
    /// Never list a network your proxy or load balancer is in: a request it
    /// passes on without a forwarding header would be trusted, whoever sent it.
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
    ///
    /// The crate's own spans, such as those of jobs, the cache and sign-ins, pass
    /// this filter too: one that does not start with `info` hides them. Requests
    /// and queries do not.
    pub fn spans(mut self, filter: impl Into<String>) -> Self {
        self.spans = Some(filter.into());
        self
    }

    /// Send your log lines and error texts inside the spans. They can hold
    /// personal data: a database error quotes the value it refused.
    pub fn span_events(mut self, on: bool) -> Self {
        self.span_events = on;
        self
    }

    /// Count how big requests and answers are, too. Off, because it triples the
    /// number of series a copy of the app makes in Prometheus.
    pub fn body_sizes(mut self, on: bool) -> Self {
        self.body_sizes = on;
        self
    }

    /// One span for each database query, inside the request, job or span it runs
    /// in. On by default. The SQL is never sent.
    pub fn query_spans(mut self, on: bool) -> Self {
        self.queries.spans = on;
        self
    }

    /// Count how long queries take, `db.client.operation.duration`. Off, because
    /// it looks at every query, also of a request that is not recorded.
    pub fn query_metrics(mut self, on: bool) -> Self {
        self.queries.metrics = on;
        self
    }

    /// How many query and cache spans one request sends at most: 200 when you do
    /// not say.
    /// The request's span says how many were left out.
    pub fn max_queries(mut self, most: u32) -> Self {
        self.queries.most = most;
        self
    }

    /// The name of the database program: `postgresql`, `mysql`, `mariadb`,
    /// `sqlite`. The crate reads it from the app's database address, and that
    /// says `mysql` for a `MariaDB` server too.
    pub fn database_system(mut self, name: impl Into<String>) -> Self {
        self.queries.system = Some(name.into());
        self
    }

    /// Facts about this app that go with everything it sends, such as
    /// `("deployment.environment.name", "staging")`. They win over the
    /// `OTEL_*` variables and over what the crate finds out by itself.
    ///
    /// Leave `service.instance.id` out, or give each running process its own.
    pub fn resource<I, K, V>(mut self, facts: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        let facts = facts.into_iter();
        self.resource
            .extend(facts.map(|(k, v)| KeyValue::new(k.into(), v.into())));
        self
    }

    /// Set up the logs and the export. Call it once, before anything else logs.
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
        let settings = self.settings.map_or_else(load_settings, Ok)?;
        let plans = Plans {
            traces: target::plan(Signal::Traces)?,
            metrics: target::plan(Signal::Metrics)?,
            logs: target::plan(Signal::Logs)?,
        };
        target::check_sampler()?;
        let trusted = self.trusted.iter().map(|n| network(n));
        let trusted = trusted.collect::<Result<_, _>>()?;
        let filter = self.spans.unwrap_or_else(|| "info".to_owned());
        let filter = EnvFilter::try_new(&filter).map_err(|e| Error::SpanFilter {
            filter,
            reason: e.to_string(),
        })?;
        let events = self.span_events;
        let (resource, shared_id) = resource::resource(self.resource);
        let senders = Senders::build(&plans, events, &resource)?;

        let limit = Arc::new(Limit::new(self.queries.most));
        let tracer = |name| senders.traces.as_ref().map(|t| t.tracer(name));
        let queries = Queries::new(
            self.queries,
            Arc::clone(&limit),
            tracer("rustango_telemetry"),
            senders
                .metrics
                .as_ref()
                .map(|m| m.meter("rustango_telemetry")),
        );
        let queries = queries.map(Arc::new);
        let rules = Arc::new(Rules {
            tracer: tracer("rustango_telemetry"),
            numbers: senders
                .metrics
                .as_ref()
                .map(|m| Numbers::new(&m.meter("rustango_telemetry"), self.body_sizes)),
            trusted,
            tenant: self.tenant,
            pages: Pages::new(&settings),
            queries: queries.clone(),
            limit,
        });

        let mut console = console::layers(&settings.logging);
        if senders.traces.is_some() || senders.metrics.is_some() {
            let only = filter_fn(is_the_request).with_max_level_hint(LevelFilter::INFO);
            let requests = Requests(Arc::clone(&rules));
            console.layers.push(requests.with_filter(only).boxed());
        }
        if let Some(traces) = &senders.traces {
            // Whatever the filter says: rustango's own spans name operators and
            // double the request span.
            let ours = filter_fn(move |m| {
                (m.is_span() || events) && !is_rustangos(m) && !holds_sql(m.target())
            });
            console.layers.push(
                tracing_opentelemetry::layer()
                    .with_threads(false)
                    // Source paths can hold a user name.
                    .with_location(false)
                    .with_error_events_to_exceptions(events)
                    .with_error_fields_to_exceptions(events)
                    .with_error_records_to_exceptions(events)
                    .with_tracer(traces.tracer("rustango_telemetry"))
                    .with_filter(filter.and(ours).and(CacheRoom(Arc::clone(&rules.limit))))
                    .boxed(),
            );
        }
        if let Some(logs) = &senders.logs {
            let level = console::level(&settings.logging);
            console.layers.push(
                OpenTelemetryTracingBridge::new(logs)
                    .with_filter(
                        level.and(filter_fn(|m| !is_the_exports(m) && !holds_sql(m.target()))),
                    )
                    .boxed(),
            );
        }
        // Last: what it does with a query must not come between a line and the
        // layers that refused it.
        if let Some(queries) = queries {
            console.layers.push(queries::layer(queries));
        }
        tracing_subscriber::registry()
            .with(console.layers)
            .try_init()
            .map_err(|_| Error::LogsAlreadySetUp)?;

        senders.set_global();
        layer::set_up(Arc::clone(&rules));
        if rules.tracer.is_some() {
            connect_logins();
        }
        // Also with the export off: rustango then knows that nothing is missing.
        let observed = rustango::observe::install(Spans(rules));
        let headers = target::other_propagators();
        for warning in console.warnings.iter().chain(&shared_id).chain(&headers) {
            tracing::warn!(target: "rustango_telemetry", "{warning}");
        }
        if let Err(e) = observed {
            tracing::warn!(target: "rustango_telemetry", "call `rustango_telemetry::init()` first in `main`: {e}");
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
        let service = resource::text(resource, "service.name");
        let instance = resource::text(resource, "service.instance.id");
        tracing::info!(
            target: "rustango_telemetry",
            service, instance, traces = %self.traces, metrics = %self.metrics, logs = %self.logs,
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
    fn build(plans: &Plans, events: bool, resource: &Resource) -> Result<Self, Error> {
        let mut out = Self {
            traces: None,
            metrics: None,
            logs: None,
        };
        if let Plan::On(target) = &plans.traces {
            let provider = SdkTracerProvider::builder()
                .with_resource(resource.clone())
                .with_span_processor(export::spans(target, events)?);
            out.traces = Some(provider.build());
        }
        if let Plan::On(target) = &plans.metrics {
            let provider = SdkMeterProvider::builder()
                .with_resource(resource.clone())
                .with_periodic_exporter(export::metrics(target)?);
            out.metrics = Some(provider.build());
        }
        if let Plan::On(target) = &plans.logs {
            let provider = SdkLoggerProvider::builder()
                .with_resource(resource.clone())
                .with_batch_exporter(export::logs(target)?);
            out.logs = Some(provider.build());
        }
        Ok(out)
    }

    /// For code that asks OpenTelemetry itself.
    fn set_global(&self) {
        opentelemetry::global::set_text_map_propagator(TraceContextPropagator::new());
        if let Some(traces) = &self.traces {
            opentelemetry::global::set_tracer_provider(traces.clone());
        }
        if let Some(metrics) = &self.metrics {
            opentelemetry::global::set_meter_provider(metrics.clone());
        }
    }
}

fn load_settings() -> Result<Settings, Error> {
    match Settings::load_from_env() {
        // `Cli::with_settings_from_env` warns about it.
        Err(e) if e.is_missing_config() => Ok(Settings::default()),
        loaded => loaded.map_err(|e| Error::Settings(e.location())),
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
