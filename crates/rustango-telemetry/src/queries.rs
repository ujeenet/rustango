//! A span for each database query, made from the line sqlx logs when a query is
//! over. The line is written on the thread that ran the query, inside the span
//! that asked for it, also when the query failed or was given up.

use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::fmt::Debug;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures_util::{Stream, StreamExt as _};
use opentelemetry::metrics::{Histogram, Meter};
use opentelemetry::trace::{
    Span as _, SpanBuilder, SpanId, SpanKind, Status, TraceContextExt as _, Tracer as _,
};
use opentelemetry::{Context, KeyValue};
use opentelemetry_sdk::trace::{SdkTracer, SpanData};
use rustango::sql::{sqlx, ExecError, RetryError};
use tracing::field::{Field, Visit};
use tracing::level_filters::LevelFilter;
use tracing::subscriber::Interest;
use tracing::{Event, Instrument as _, Metadata, Subscriber};
use tracing_subscriber::layer::{Context as Scope, Filter};
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::Layer;

use crate::request::{self, Request};
use crate::statement::{Kind, Statement, Tables};

/// sqlx's line for each query, and for a slow one at `warn`: it quotes the SQL.
pub(crate) fn holds_sql(target: &str) -> bool {
    target == "sqlx::query"
}

/// An error is told within this time after its query, or it marks the span
/// around it.
const FRESH: Duration = Duration::from_millis(10);
/// How long the sending thread waits for such an error: longer than `FRESH`.
const HOLD: Duration = Duration::from_millis(20);
/// Query spans in one second, of the whole process.
const PER_SECOND: u64 = 2_000;

/// The query options of [`Setup`](crate::Setup).
#[derive(Debug)]
pub(crate) struct Options {
    pub(crate) spans: bool,
    pub(crate) metrics: bool,
    /// Query spans of one request.
    pub(crate) most: u32,
    pub(crate) system: Option<String>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            spans: true,
            metrics: false,
            most: 200,
            system: None,
        }
    }
}

/// How many spans of queries and cache calls leave.
pub(crate) struct Limit {
    /// In one request.
    most: u32,
    /// The second, and the spans in it.
    window: AtomicU64,
}

impl Limit {
    pub(crate) fn new(most: u32) -> Self {
        Self {
            most,
            window: AtomicU64::new(0),
        }
    }

    /// Room for one more span, in `request` if it runs in one.
    pub(crate) fn take(&self, request: Option<&Request>) -> bool {
        let fits = request.is_none_or(|r| r.count_query(self.most)) && self.has_room();
        if !fits {
            LEFT_OUT.store(true, Ordering::Relaxed);
            if let Some(request) = request {
                request.leave_out();
            }
        }
        fits
    }

    /// One more span in this second.
    fn has_room(&self) -> bool {
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        let second = now.unwrap_or_default().as_secs() << 32;
        let next = |w: u64| {
            if w >> 32 << 32 == second {
                w + 1
            } else {
                second + 1
            }
        };
        // A CAS loop: `fetch_update` is deprecated on newer toolchains, `try_update` is past the MSRV.
        let mut before = self.window.load(Ordering::Relaxed);
        while let Err(seen) = self.window.compare_exchange_weak(
            before,
            next(before),
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            before = seen;
        }
        before >> 32 << 32 != second || before - second < PER_SECOND
    }
}

pub(crate) struct Queries {
    tracer: Option<SdkTracer>,
    duration: Option<Histogram<f64>>,
    limit: Arc<Limit>,
    system: Option<String>,
    tables: Tables,
    /// Found at the first query: by then the app has loaded its settings.
    main: OnceLock<Database>,
}

/// A query that is over, without its text.
pub(crate) struct Finished {
    statement: Statement,
    system: String,
    /// It surely went to the main database, so its address may be named.
    server: bool,
    rows: Option<u64>,
    end: SystemTime,
    took: Duration,
}

impl Queries {
    /// `None` when nothing about queries is sent.
    pub(crate) fn new(
        options: Options,
        limit: Arc<Limit>,
        tracer: Option<SdkTracer>,
        meter: Option<Meter>,
    ) -> Option<Self> {
        let tracer = tracer.filter(|_| options.spans && options.most > 0);
        let duration = meter.filter(|_| options.metrics).map(|m| {
            m.f64_histogram("db.client.operation.duration")
                .with_unit("s")
                .with_boundaries(vec![0.001, 0.005, 0.01, 0.05, 0.1, 0.5, 1.0, 5.0, 10.0])
                .build()
        });
        if tracer.is_none() && duration.is_none() {
            return None;
        }
        Some(Self {
            tracer,
            duration,
            limit,
            system: options.system,
            tables: Tables::registered(),
            main: OnceLock::new(),
        })
    }

    /// Saves the reading and the span. sqlx puts its text together all the same:
    /// `enabled!` says yes whenever any layer has a filter of its own.
    fn is_wanted(&self) -> bool {
        self.duration.is_some()
            || Context::map_current(|cx| {
                if cx.has_active_span() {
                    cx.span().span_context().is_sampled()
                } else {
                    request::of(cx).is_some_and(|r| r.is_undecided())
                }
            })
    }

    fn finished(&self, seen: Seen<'_>) {
        let request = request::current();
        LAST.set(None);
        let Some(statement) = seen.statement.filter(|s| s.kind != Kind::SetUp) else {
            return;
        };
        let main = self.main.get_or_init(Database::main);
        let on_sqlite = thread::current()
            .name()
            .is_some_and(|n| n.starts_with("sqlx-sqlite-worker"));
        let system = match (on_sqlite, &self.system) {
            (true, _) => "sqlite",
            (false, Some(named)) => named,
            (false, None) if main.system == "sqlite" => "other_sql",
            (false, None) => &main.system,
        };
        let query = Finished {
            system: system.to_owned(),
            // A job may use any database, and so may an app with tenants: a
            // spawned task or a streamed answer no longer knows its tenant.
            server: !on_sqlite && request.is_some() && !self.tables.has_tenants(),
            rows: (seen.rows > 0 || statement.summary.starts_with("SELECT")).then_some(seen.rows),
            end: request.as_ref().map_or_else(SystemTime::now, |r| r.now()),
            took: seen.took,
            statement,
        };
        if let Some(duration) = &self.duration {
            duration.record(query.took.as_secs_f64(), &query.labels());
        }
        let cx = Context::current();
        let asked = cx.span().span_context().clone();
        if !cx.has_active_span() {
            if let Some(request) = request.filter(|r| r.is_undecided()) {
                request.keep(query);
            }
            return;
        }
        if !asked.is_sampled() {
            return;
        }
        if let Some(request) = request.as_ref().filter(|r| r.is_unsure(&cx)) {
            request.keep(query);
            return;
        }
        // One with rows did not fail, nor did a `COMMIT` the app never sees.
        let may_fail = seen.rows + seen.affected == 0 && query.statement.kind == Kind::Work;
        if let Some(query) = self.send(query, &cx, request.as_deref()) {
            LAST.set((may_fail && !on_sqlite).then(|| Last {
                asked: asked.span_id(),
                query,
                at: Instant::now(),
            }));
        }
    }

    /// The query's span, if its parent is recorded and no limit is reached.
    pub(crate) fn send(
        &self,
        query: Finished,
        parent: &Context,
        request: Option<&Request>,
    ) -> Option<SpanId> {
        let tracer = self.tracer.as_ref()?;
        if !parent.span().span_context().is_sampled() {
            return None;
        }
        if !self.limit.take(request) {
            return None;
        }
        let mut attributes = query.labels();
        if let Some(rows) = query.rows {
            let rows = i64::try_from(rows).unwrap_or(i64::MAX);
            attributes.push(KeyValue::new("db.response.returned_rows", rows));
        }
        if query.server {
            let main = self.main.get_or_init(Database::main);
            attributes.extend(main.place.iter().cloned());
        }
        let name = match query.statement.summary {
            empty if empty.is_empty() => query.system,
            summary => summary,
        };
        let builder = SpanBuilder::from_name(name)
            .with_kind(SpanKind::Client)
            .with_start_time(query.end.checked_sub(query.took).unwrap_or(query.end))
            .with_attributes(attributes);
        let mut span = tracer.build_with_context(builder, parent);
        let id = span.span_context().span_id();
        span.end_with_timestamp(query.end);
        Some(id)
    }
}

impl Finished {
    fn labels(&self) -> Vec<KeyValue> {
        let mut labels = Vec::with_capacity(6);
        labels.push(KeyValue::new("db.system.name", self.system.clone()));
        if !self.statement.summary.is_empty() {
            let summary = self.statement.summary.clone();
            labels.push(KeyValue::new("db.query.summary", summary));
        }
        labels
    }
}

/// The database of `DATABASE_URL`. Never its user, password or, for `SQLite`, file.
struct Database {
    system: String,
    place: Vec<KeyValue>,
}

impl Database {
    fn main() -> Self {
        // On a thread of its own: reading it can log, and here a line is open.
        let read = std::thread::Builder::new().spawn(|| {
            let quiet = tracing::subscriber::NoSubscriber::default();
            tracing::subscriber::with_default(quiet, rustango::env::database_url_from_env)
        });
        let url = read.ok().and_then(|r| r.join().ok()?.ok());
        Self::at(&url.unwrap_or_default())
    }

    fn at(url: &str) -> Self {
        let scheme = url.split(':').next().unwrap_or_default();
        let (system, usual) = match scheme.to_ascii_lowercase().as_str() {
            "postgres" | "postgresql" => ("postgresql", 5432),
            "mysql" => ("mysql", 3306),
            "sqlite" => ("sqlite", 0),
            _ => ("other_sql", 0),
        };
        let mut place = Vec::new();
        let url = rustango::http::reqwest::Url::parse(url).ok();
        if let Some(url) = url.filter(|_| usual > 0) {
            if let Some(host) = url.host_str().filter(|h| !h.is_empty()) {
                place.push(KeyValue::new("server.address", host.to_owned()));
            }
            if let Some(port) = url.port().filter(|p| *p != usual) {
                place.push(KeyValue::new("server.port", i64::from(port)));
            }
            let name = url.path().trim_start_matches('/');
            if !name.is_empty() {
                place.push(KeyValue::new("db.namespace", name.to_owned()));
            }
        }
        Self {
            system: system.to_owned(),
            place,
        }
    }
}

/// The layer that hears sqlx, and nothing else.
pub(crate) fn layer<S>(queries: Arc<Queries>) -> Box<dyn Layer<S> + Send + Sync>
where
    S: Subscriber + for<'a> LookupSpan<'a> + Send + Sync,
{
    let only = OnlyQueries(Arc::clone(&queries));
    Hears(queries).with_filter(only).boxed()
}

struct Hears(Arc<Queries>);

impl<S: Subscriber> Layer<S> for Hears {
    fn on_event(&self, event: &Event<'_>, _: Scope<'_, S>) {
        // The filter said so too, but a line logged inside this one undoes that.
        if !holds_sql(event.metadata().target()) {
            return;
        }
        let mut seen = Seen {
            tables: &self.0.tables,
            statement: None,
            rows: 0,
            affected: 0,
            took: Duration::ZERO,
        };
        event.record(&mut seen);
        self.0.finished(seen);
    }
}

/// "Never" for every other line, so a line that is off stays as cheap as it was.
struct OnlyQueries(Arc<Queries>);

impl<S> Filter<S> for OnlyQueries {
    fn enabled(&self, meta: &Metadata<'_>, _: &Scope<'_, S>) -> bool {
        holds_sql(meta.target()) && self.0.is_wanted()
    }

    fn callsite_enabled(&self, meta: &'static Metadata<'static>) -> Interest {
        if holds_sql(meta.target()) {
            Interest::sometimes()
        } else {
            Interest::never()
        }
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        Some(LevelFilter::DEBUG)
    }
}

struct Seen<'a> {
    tables: &'a Tables,
    statement: Option<Statement>,
    rows: u64,
    affected: u64,
    took: Duration,
}

impl Visit for Seen<'_> {
    fn record_str(&mut self, field: &Field, value: &str) {
        // `summary` is the whole statement, or its start and a `…`. Then
        // `db.statement` holds the rest.
        let whole = match field.name() {
            "summary" => !value.ends_with('…'),
            "db.statement" => !value.is_empty(),
            _ => false,
        };
        if whole {
            self.statement = Some(Statement::read(value, self.tables));
        }
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        match field.name() {
            "rows_returned" => self.rows = value,
            "rows_affected" => self.affected = value,
            _ => {}
        }
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        if field.name() == "elapsed_secs" {
            self.took = Duration::try_from_secs_f64(value).unwrap_or_default();
        }
    }

    fn record_debug(&mut self, _: &Field, _: &dyn Debug) {}
}

#[derive(Clone, Copy)]
struct Last {
    /// The span the query ran in.
    asked: SpanId,
    query: SpanId,
    at: Instant,
}

thread_local! {
    /// The last query of this thread that may have failed. An error comes back in
    /// the same step as the query's line.
    static LAST: Cell<Option<Last>> = const { Cell::new(None) };
}

/// A step of a request is over: this thread may go on with another one.
pub(crate) fn step_is_over() {
    LAST.set(None);
}

/// Failed queries whose span is on its way out already.
static FAILED: Mutex<VecDeque<(SpanId, String)>> = Mutex::new(VecDeque::new());
/// A limit kept a span back.
static LEFT_OUT: AtomicBool = AtomicBool::new(false);

/// The sending thread, for each group of spans.
pub(crate) fn mark_failed(batch: &mut [SpanData]) {
    static SAID: AtomicBool = AtomicBool::new(false);
    if LEFT_OUT.load(Ordering::Relaxed) && !SAID.swap(true, Ordering::Relaxed) {
        tracing::warn!(
            target: "rustango_telemetry",
            "some query spans are not sent: a request sends 200 of queries and cache calls at most, or what `Setup::max_queries` says, and the app 2000 a second"
        );
    }
    // The last query may have ended this moment, and its error is a step behind.
    thread::sleep(HOLD);
    let mut failed = FAILED.lock().unwrap_or_else(PoisonError::into_inner);
    if failed.is_empty() {
        return;
    }
    let mut left: HashMap<SpanId, String> = failed.drain(..).collect();
    for span in batch {
        if let Some(what) = left.remove(&span.span_context.span_id()) {
            span.attributes.extend(facts(&what));
            span.status = Status::error("");
        }
    }
    failed.extend(left);
}

/// A database's own code, or a word of ours.
fn facts(what: &str) -> Vec<KeyValue> {
    let mut facts = vec![KeyValue::new("error.type", what.to_owned())];
    if !WORDS.contains(&what) {
        facts.push(KeyValue::new("db.response.status_code", what.to_owned()));
    }
    facts
}

const WORDS: [&str; 3] = ["pool_timeout", "connection", "_OTHER"];

/// Say that a query failed. Call it where you get the error, before the next
/// `.await`: then it marks that query's span. Later, and always on `SQLite`, it
/// marks the span around it.
///
/// Only the database's error code is sent, never its text. "No row found" is not
/// an error.
pub fn record_db_error(err: &impl RetryError) {
    const MOST: usize = 1024;
    let last = LAST.take();
    let Some(err) = err.exec_error().filter(|e| !e.is_not_found()) else {
        return;
    };
    let what = match (err.db_code(), err) {
        (Some(code), _) => code,
        (None, ExecError::Driver(sqlx::Error::PoolTimedOut)) => WORDS[0].to_owned(),
        (None, ExecError::Driver(sqlx::Error::Io(_) | sqlx::Error::Tls(_))) => WORDS[1].to_owned(),
        _ => WORDS[2].to_owned(),
    };
    let cx = Context::current();
    let request = request::of(&cx);
    if let Some(request) = &request {
        // It shows the code if its answer is an error.
        request.db_error(what.clone());
    }
    if let Some(last) = last.filter(|l| l.at.elapsed() < FRESH) {
        if last.asked == cx.span().span_context().span_id() && err.db_code().is_some() {
            let mut failed = FAILED.lock().unwrap_or_else(PoisonError::into_inner);
            // Of spans that were dropped on the way.
            while failed.len() >= MOST {
                failed.pop_front();
            }
            failed.push_back((last.query, what));
            return;
        }
    }
    if !request.is_some_and(|r| r.is_span_of(&cx)) {
        cx.span().set_attributes(facts(&what));
    }
}

/// Keep the queries of a streamed answer inside its request. Without it they
/// have no span, because the handler is over when they run.
///
/// ```
/// # use futures_util::{stream, StreamExt as _};
/// # use axum::{body::{Body, Bytes}, response::Response};
/// async fn export() -> Response {
///     let rows = stream::iter(["1\n", "2\n"]); // a query, in your app
///     let lines = rows.map(|row| Ok::<_, std::io::Error>(Bytes::from(row)));
///     Response::new(Body::from_stream(rustango_telemetry::in_request(lines)))
/// }
/// ```
pub fn in_request<T: Stream>(stream: T) -> impl Stream<Item = T::Item> {
    let mut stream = Box::pin(stream.in_current_span());
    futures_util::stream::poll_fn(move |cx| {
        let span = stream.span().clone();
        let _inside = span.enter();
        stream.as_mut().inner_pin_mut().poll_next_unpin(cx)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_says_the_place_and_not_the_login() {
        let read = |url| {
            let db = Database::at(url);
            let place = db.place.iter().map(|k| format!(" {}={}", k.key, k.value));
            db.system + &place.collect::<String>()
        };
        for (url, says) in [
            (
                "postgres://zz:leak@db.internal:6432/shop?sslmode=require",
                "postgresql server.address=db.internal server.port=6432 db.namespace=shop",
            ),
            (
                "Postgres://zz:leak@db.internal/shop",
                "postgresql server.address=db.internal db.namespace=shop",
            ),
            (
                "mysql://zz:leak@10.0.0.7:3306/shop",
                "mysql server.address=10.0.0.7 db.namespace=shop",
            ),
            ("sqlite:///home/zzleak/app.db", "sqlite"),
            ("", "other_sql"),
        ] {
            assert_eq!(read(url), says);
        }
    }

    #[test]
    fn a_second_has_room_for_so_many() {
        let limit = Limit::new(200);
        let sent = (0..PER_SECOND * 5).filter(|_| limit.has_room()).count();
        // The clock may turn once or twice on the way.
        let sent = u64::try_from(sent).unwrap();
        assert!((PER_SECOND..=PER_SECOND * 3).contains(&sent), "{sent}");
    }
}
