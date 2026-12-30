//! One request, from the moment rustango's own `http.request` span opens to the
//! answer that leaves: its span and its numbers. That span is outside every
//! other layer, so a panic, a time limit or a refused token is seen too.

use std::cell::RefCell;
use std::fmt::Debug;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant, SystemTime};

use ipnet::IpNet;
use opentelemetry::metrics::{Histogram, Meter, UpDownCounter};
use opentelemetry::trace::{
    Link, SpanBuilder, SpanContext, SpanKind, Status, TraceContextExt as _, Tracer as _,
};
use opentelemetry::{Context, ContextGuard, KeyValue};
use opentelemetry_sdk::trace::SdkTracer;
use rustango::config::Settings;
use rustango::middleware::access_log::TenantField;
use rustango::observe::TenantLabel;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Metadata, Subscriber};
use tracing_subscriber::layer::Context as Scope;
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::Layer;

use crate::queries::{self, Finished, Limit, Queries};

/// What a request needs from [`Setup`](crate::Setup).
pub(crate) struct Rules {
    pub(crate) tracer: Option<SdkTracer>,
    pub(crate) numbers: Option<Numbers>,
    pub(crate) trusted: Vec<IpNet>,
    pub(crate) tenant: TenantField,
    pub(crate) pages: Pages,
    pub(crate) queries: Option<Arc<Queries>>,
    /// Of queries and cache calls together.
    pub(crate) limit: Arc<Limit>,
}

impl Rules {
    /// How a span names `tenant`, as `Setup::tenant` asks.
    pub(crate) fn tenant_name(&self, tenant: &TenantLabel) -> Option<String> {
        let name = match (self.tenant, tenant.id) {
            (TenantField::Id, id) => id?.to_string(),
            (TenantField::Both, Some(id)) => format!("{}#{id}", tenant.slug),
            (TenantField::Slug | TenantField::Both, _) => tenant.slug.clone(),
            _ => return None,
        };
        (!name.is_empty()).then_some(name)
    }
}

/// The metrics of the requests.
pub(crate) struct Numbers {
    duration: Histogram<f64>,
    open: UpDownCounter<i64>,
    /// Of the request and of the answer; two more sets of series, so only when asked.
    sizes: Option<[Histogram<u64>; 2]>,
}

impl Numbers {
    pub(crate) fn new(meter: &Meter, sizes: bool) -> Self {
        let size = |name| meter.u64_histogram(name).with_unit("By").build();
        Self {
            duration: meter
                .f64_histogram("http.server.request.duration")
                .with_unit("s")
                .with_boundaries(vec![
                    0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1.0, 2.5, 5.0, 7.5, 10.0,
                ])
                .build(),
            open: meter
                .i64_up_down_counter("http.server.active_requests")
                .with_unit("{request}")
                .build(),
            sizes: sizes.then(|| {
                [
                    size("http.server.request.body.size"),
                    size("http.server.response.body.size"),
                ]
            }),
        }
    }
}

/// rustango's own pages. Nobody gives them to `trace`, so they go by prefix.
pub(crate) struct Pages {
    /// Traced as `GET /admin`, whatever comes after it.
    named: Vec<String>,
    /// Probes and assets: no span and no number.
    silent: Vec<String>,
}

impl Pages {
    pub(crate) fn new(settings: &Settings) -> Self {
        let s = &settings.routes;
        let mut named = vec!["/__login", "/__logout", "/__admin", "/__change-password"];
        // Where the pages are when nobody moved them, and the operator console.
        named.extend(["/login", "/logout", "/admin", "/change-password"]);
        named.extend(["/account/totp", "/__account/totp"]);
        named.extend([
            "/orgs",
            "/operators",
            "/db-servers",
            "/sso-shared",
            "/audit",
        ]);
        let silent = vec!["/_static", "/__static__", "/_brand", "/__brand__"];
        let own = |fixed: Vec<&str>, moved: &[&Option<String>]| {
            let moved = moved.iter().filter_map(|m| m.as_deref());
            let mut all: Vec<_> = moved
                .chain(fixed)
                .map(|p| p.trim_end_matches('/').to_owned())
                .filter(|p| !p.is_empty())
                .collect();
            // The longest first: `/ops/admin/login` is not `/ops`.
            all.sort_by_key(|p| std::cmp::Reverse(p.len()));
            all
        };
        Self {
            named: own(
                named,
                &[
                    &s.login_url,
                    &s.logout_url,
                    &s.admin_url,
                    &settings.admin.url_prefix,
                    &s.change_password_url,
                    &s.account_totp_url,
                ],
            ),
            silent: own(silent, &[&s.static_url, &s.brand_url]),
        }
    }

    pub(crate) fn is_silent(&self, path: &str) -> bool {
        // A probe is one path: `/health/patients` is the app's own.
        matches!(path, "/health" | "/ready") || Self::find(&self.silent, path).is_some()
    }

    fn find<'a>(prefixes: &'a [String], path: &str) -> Option<&'a str> {
        let is_under = |prefix: &&String| {
            path.strip_prefix(prefix.as_str())
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        };
        prefixes.iter().find(is_under).map(String::as_str)
    }
}

/// What a request says about itself. The path decides, and does not leave.
#[derive(Default)]
pub(crate) struct Facts {
    pub(crate) method: &'static str,
    pub(crate) path: String,
    pub(crate) protocol: String,
    pub(crate) agent: String,
}

/// A made-up method must not become a span's name.
pub(crate) fn method(name: &str) -> &'static str {
    const KNOWN: [&str; 10] = [
        "GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS", "CONNECT", "TRACE", "QUERY",
    ];
    KNOWN.into_iter().find(|k| *k == name).unwrap_or("_OTHER")
}

/// Whose trace the request goes on with.
pub(crate) enum Caller {
    Nobody,
    /// Joined.
    Trusted(Context),
    /// Linked.
    Outside(SpanContext),
}

/// The request a piece of code runs in, found through the current context.
/// Weak: the request holds its context, and the context must not hold it back.
#[derive(Clone)]
struct Current(Weak<Request>);

pub(crate) fn current() -> Option<Arc<Request>> {
    Context::map_current(of)
}

/// The request `cx` belongs to.
pub(crate) fn of(cx: &Context) -> Option<Arc<Request>> {
    cx.get::<Current>().and_then(|c| c.0.upgrade())
}

/// Queries before `trace` said whether there is a span for them. All of a page
/// of rustango's wait when some callers are trusted.
const WAITING: usize = 200;

/// The name of a page the router's fallback served. Its path stays home.
const FALLBACK: &str = "(fallback)";

/// On the span of an address nobody serves: it does not leave.
pub(crate) const UNSERVED: &str = "rustango.unserved";

pub(crate) struct Request {
    rules: Arc<Rules>,
    started: SystemTime,
    clock: Instant,
    facts: Facts,
    /// Query spans sent, and those a limit kept back.
    queries: AtomicU32,
    left_out: AtomicU32,
    /// Outside the lock: a line can be logged while it is held.
    caller_trace: OnceLock<String>,
    state: Mutex<State>,
}

struct State {
    /// Holds this request, and its span once it has one.
    context: Context,
    /// `trace` saw it.
    claimed: bool,
    /// The route is the app's, not a page of rustango.
    own: bool,
    /// The router's fallback has it: a page, or an address nobody serves.
    /// The answer tells; until then its queries wait.
    unsure: bool,
    route: Option<String>,
    tenant: TenantLabel,
    status: Option<u16>,
    sizes: [Option<u64>; 2],
    error: Option<&'static str>,
    /// When it was cut off, and where. A time limit may still give it an answer.
    cut: Option<(Duration, ThreadId)>,
    waiting: Vec<Finished>,
    /// The last error of a query, told by the app.
    db_error: Option<String>,
    done: bool,
}

impl Request {
    /// `None` for a probe or an asset.
    pub(crate) fn start(rules: Arc<Rules>, facts: Facts) -> Option<Arc<Self>> {
        if rules.pages.is_silent(&facts.path) {
            return None;
        }
        let request = Arc::new_cyclic(|this: &Weak<Self>| Self {
            rules,
            started: SystemTime::now(),
            clock: Instant::now(),
            facts,
            queries: AtomicU32::new(0),
            left_out: AtomicU32::new(0),
            caller_trace: OnceLock::new(),
            state: Mutex::new(State {
                context: Context::new().with_value(Current(this.clone())),
                claimed: false,
                own: false,
                unsure: false,
                route: None,
                tenant: TenantLabel {
                    slug: String::new(),
                    id: None,
                },
                status: None,
                sizes: [None; 2],
                error: None,
                cut: None,
                waiting: Vec::new(),
                db_error: None,
                done: false,
            }),
        });
        if let Some(page) = Pages::find(&request.rules.pages.named, &request.facts.path) {
            let mut state = request.state();
            state.route = Some(page.to_owned());
            // It may be the app's own route, called by one of these: wait for
            // `trace`, or for the end.
            if request.rules.trusted.is_empty() {
                request.open_span(&mut state, Caller::Nobody);
            }
        }
        if let Some(numbers) = &request.rules.numbers {
            numbers.open.add(1, &request.labels());
        }
        Some(request)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn labels(&self) -> [KeyValue; 2] {
        [
            KeyValue::new("http.request.method", self.facts.method),
            KeyValue::new("url.scheme", "http"),
        ]
    }

    pub(crate) fn context(&self) -> Context {
        self.state().context.clone()
    }

    /// `trace` names the route, and the caller. `None` when another `trace` did.
    pub(crate) fn claim(&self, route: Option<&str>, caller: Caller) -> Option<Context> {
        let mut state = self.state();
        if std::mem::replace(&mut state.claimed, true) {
            return None;
        }
        if let Some(route) = route {
            state.route = Some(route.to_owned());
            state.own = true;
        } else if state.route.is_none() {
            state.route = Some(FALLBACK.to_owned());
            state.unsure = true;
            self.open_span(&mut state, caller);
            return Some(state.context.clone());
        }
        if state.context.has_active_span() {
            // The app's own route under a prefix of rustango.
            let span = state.context.span();
            if let Some(route) = route {
                span.update_name(self.name(route));
            }
            if let Caller::Outside(from) = caller {
                span.add_link(from, Vec::new());
            }
        } else {
            self.open_span(&mut state, caller);
        }
        Some(self.decided(state))
    }

    /// The span is there, or there will be none: the queries that waited follow.
    fn decided(&self, mut state: MutexGuard<'_, State>) -> Context {
        let (context, waiting) = (state.context.clone(), std::mem::take(&mut state.waiting));
        drop(state);
        if let Some(queries) = &self.rules.queries {
            for query in waiting {
                queries.send(query, &context, Some(self));
            }
        }
        context
    }

    /// Now, by the clock of this request: the computer's may jump meanwhile.
    pub(crate) fn now(&self) -> SystemTime {
        self.started + self.clock.elapsed()
    }

    /// Nobody knows yet if this request has a span.
    pub(crate) fn is_undecided(&self) -> bool {
        let state = self.state();
        !state.claimed && !state.done
    }

    /// `cx` is in the span of this request, and that one may not leave.
    pub(crate) fn is_unsure(&self, cx: &Context) -> bool {
        let state = self.state();
        state.unsure && state.context.span().span_context() == cx.span().span_context()
    }

    pub(crate) fn keep(&self, query: Finished) {
        let mut state = self.state();
        if state.waiting.len() < WAITING {
            state.waiting.push(query);
        } else {
            self.leave_out();
        }
    }

    /// One more query span; `false` when the request has `most` already.
    pub(crate) fn count_query(&self, most: u32) -> bool {
        self.queries.fetch_add(1, Ordering::Relaxed) < most
    }

    pub(crate) fn leave_out(&self) {
        self.left_out.fetch_add(1, Ordering::Relaxed);
    }

    /// `false` when `cx` is in a span of the app, inside this request.
    pub(crate) fn is_span_of(&self, cx: &Context) -> bool {
        self.state().context.span().span_context() == cx.span().span_context()
    }

    /// The trace the visitor said he is in, trusted or not.
    pub(crate) fn caller_trace(&self) -> Option<&str> {
        self.caller_trace.get().map(String::as_str)
    }

    pub(crate) fn db_error(&self, what: String) {
        self.state().db_error = Some(what);
    }

    fn name(&self, route: &str) -> String {
        match self.facts.method {
            "_OTHER" => format!("HTTP {route}"),
            method => format!("{method} {route}"),
        }
    }

    /// The span is built from the lists here and in `end`. What is in neither
    /// cannot leave.
    fn open_span(&self, state: &mut State, caller: Caller) {
        let (Some(tracer), Some(route)) = (&self.rules.tracer, &state.route) else {
            return;
        };
        let (parent, links) = match caller {
            Caller::Nobody => (Context::new(), Vec::new()),
            Caller::Trusted(cx) => (cx, Vec::new()),
            Caller::Outside(cx) => (Context::new(), vec![Link::with_context(cx)]),
        };
        let builder = SpanBuilder::from_name(self.name(route))
            .with_kind(SpanKind::Server)
            .with_start_time(self.started)
            .with_attributes(self.labels())
            .with_links(links);
        state.context = state
            .context
            .with_span(tracer.build_with_context(builder, &parent));
    }

    pub(crate) fn tenant(&self, tenant: TenantLabel) {
        self.state().tenant = tenant;
    }

    pub(crate) fn size(&self, of: usize, bytes: Option<u64>) {
        self.state().sizes[of] = bytes;
    }

    pub(crate) fn panicked(&self) {
        self.state().error = Some("panic");
    }

    /// The handler is gone without an answer.
    pub(crate) fn cut(&self) {
        self.state().cut = Some((self.clock.elapsed(), thread::current().id()));
    }

    /// The end of one step: a request cut in it that has no answer by now gets
    /// none. A step of a task it started, on another thread, does not count.
    fn end_if_cut(&self) {
        let cut = self.state().cut;
        if cut.is_some_and(|(_, on)| on == thread::current().id()) {
            self.end(None);
        }
    }

    /// The first end counts. A task it started may hold rustango's span longer.
    pub(crate) fn end(&self, status: Option<u16>) {
        let mut state = self.state();
        if std::mem::replace(&mut state.done, true) {
            return;
        }
        state.status = status.or(state.status);
        if !state.claimed && !state.context.has_active_span() {
            // A page of rustango's own, after all.
            self.open_span(&mut state, Caller::Nobody);
        }
        // An address nobody serves is a scanner's more often than not. It is
        // counted without a route, and it stays unsure: its queries go nowhere.
        if state.unsure && state.status == Some(404) {
            state.route = None;
            state.waiting.clear();
            let unserved = KeyValue::new(UNSERVED, true);
            state.context.span().set_attribute(unserved);
        } else if std::mem::take(&mut state.unsure) {
            state.own = true;
        }
        let took = match (state.status, state.cut) {
            (None, Some((cut, _))) => cut,
            _ => self.clock.elapsed(),
        };
        let failed = state.error.is_some() || state.status.is_some_and(|s| s >= 500);
        let error = match (state.error, state.status) {
            (Some(known), _) => Some(known.to_owned()),
            (None, Some(status)) if failed => Some(status.to_string()),
            (None, None) => Some("cancelled".to_owned()),
            _ => None,
        };
        let mut found = Vec::new();
        if let Some(status) = state.status {
            found.push(KeyValue::new(
                "http.response.status_code",
                i64::from(status),
            ));
        }
        let is_a_status = state.error.is_none() && state.status.is_some();
        let tenant = self.rules.tenant_name(&state.tenant);
        let (route, sizes) = (state.route.take(), state.sizes);
        let (own, db_error) = (state.own, state.db_error.take());
        let context = self.decided(state);

        let span = context.span();
        span.set_attributes(found.iter().cloned());
        if let Some(error) = &error {
            // `23505` says more than `500`; the numbers keep the status.
            let error = db_error
                .filter(|_| is_a_status)
                .unwrap_or_else(|| error.clone());
            span.set_attribute(KeyValue::new("error.type", error));
        }
        let left_out = self.left_out.load(Ordering::Relaxed);
        if left_out > 0 {
            span.set_attribute(KeyValue::new(
                "rustango.queries_left_out",
                i64::from(left_out),
            ));
        }
        let version = self.facts.protocol.strip_prefix("HTTP/");
        // rustango's own pages are the operators': their browsers stay out.
        let agent = Some(&self.facts.agent).filter(|a| own && !a.is_empty());
        for (key, value) in [
            // Late, and once: the SDK keeps both values of a key given twice.
            ("http.route", route.clone()),
            ("url.path", route.clone()),
            ("network.protocol.version", version.map(str::to_owned)),
            ("user_agent.original", agent.cloned()),
            ("tenant", tenant),
        ] {
            if let Some(value) = value {
                span.set_attribute(KeyValue::new(key, value));
            }
        }
        if failed {
            span.set_status(Status::error(""));
        }
        span.end_with_timestamp(self.started + took);

        let Some(numbers) = &self.rules.numbers else {
            return;
        };
        numbers.open.add(-1, &self.labels());
        found.extend(self.labels());
        found.extend(error.map(|e| KeyValue::new("error.type", e)));
        found.extend(route.map(|r| KeyValue::new("http.route", r)));
        numbers.duration.record(took.as_secs_f64(), &found);
        if let Some(histograms) = &numbers.sizes {
            for (histogram, bytes) in histograms.iter().zip(sizes) {
                if let Some(bytes) = bytes {
                    histogram.record(bytes, &found);
                }
            }
        }
    }
}

/// rustango's span around a whole request.
pub(crate) fn is_the_request(meta: &Metadata<'_>) -> bool {
    meta.is_span() && meta.name() == "http.request" && meta.target() == "rustango::tracing_layer"
}

/// Follows rustango's span, and makes the request known to the code inside it.
pub(crate) struct Requests(pub(crate) Arc<Rules>);

thread_local! {
    /// The contexts of the requests this thread is inside of. A second guard
    /// when the request got its span in this step, see [`stay_inside`].
    static INSIDE: RefCell<Vec<(Id, [Option<ContextGuard>; 2])>> = const { RefCell::new(Vec::new()) };
}

/// The handler is over, and this step goes on outside of it: the access log and
/// a caught panic write their lines now. When the span was made in this same
/// step, the context around them does not know it yet.
pub(crate) fn stay_inside(request: &Arc<Request>) {
    let is_ours = current().is_some_and(|now| Arc::ptr_eq(&now, request));
    let context = request.context();
    if !is_ours || !context.has_active_span() || Context::map_current(Context::has_active_span) {
        return;
    }
    INSIDE.with(|inside| {
        if let Some((_, guards)) = inside.borrow_mut().last_mut() {
            guards[1] = Some(context.attach());
        }
    });
}

impl Requests {
    fn find<S>(id: &Id, scope: &Scope<'_, S>) -> Option<Arc<Request>>
    where
        S: Subscriber + for<'a> LookupSpan<'a>,
    {
        // The lock is gone when this returns: what follows can log.
        let span = scope.span(id)?;
        let found = span.extensions().get::<Arc<Request>>().cloned();
        found
    }
}

impl<S> Layer<S> for Requests
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attributes: &Attributes<'_>, id: &Id, scope: Scope<'_, S>) {
        let mut seen = Seen::default();
        attributes.record(&mut seen);
        let Some(request) = Request::start(Arc::clone(&self.0), seen.facts) else {
            return;
        };
        if let Some(span) = scope.span(id) {
            span.extensions_mut().insert(request);
        }
    }

    fn on_record(&self, id: &Id, values: &Record<'_>, scope: Scope<'_, S>) {
        let Some(request) = Self::find(id, &scope) else {
            return;
        };
        let mut seen = Seen::default();
        values.record(&mut seen);
        if let Some(trace) = seen.caller_trace {
            let _ = request.caller_trace.set(trace);
        }
        let mut state = request.state();
        state.status = seen.status.or(state.status);
        state.sizes[1] = seen.size.or(state.sizes[1]);
        state.tenant.id = seen.tenant_id.or(state.tenant.id);
        if let Some(slug) = seen.tenant {
            state.tenant.slug = slug;
        }
        drop(state);
        // The last thing rustango writes when the answer leaves.
        if seen.answered {
            request.end(None);
        }
    }

    fn on_enter(&self, id: &Id, scope: Scope<'_, S>) {
        if let Some(request) = Self::find(id, &scope) {
            let guard = request.context().attach();
            INSIDE.with(|inside| inside.borrow_mut().push((id.clone(), [Some(guard), None])));
        }
    }

    fn on_exit(&self, id: &Id, scope: Scope<'_, S>) {
        let (guard, is_still_inside) = INSIDE.with(|inside| {
            let mut inside = inside.borrow_mut();
            let at = inside.iter().rposition(|(inner, _)| inner == id);
            let guard = at.map(|at| inside.remove(at));
            (guard, inside.iter().any(|(inner, _)| inner == id))
        });
        if let Some((_, [first, second])) = guard {
            drop(second);
            drop(first);
        }
        if is_still_inside {
            return;
        }
        queries::step_is_over();
        if let Some(request) = Self::find(id, &scope) {
            request.end_if_cut();
        }
    }

    fn on_close(&self, id: Id, scope: Scope<'_, S>) {
        if let Some(request) = Self::find(&id, &scope) {
            request.end(None);
        }
    }
}

/// The fields of rustango's span this crate reads.
#[derive(Default)]
struct Seen {
    facts: Facts,
    status: Option<u16>,
    size: Option<u64>,
    tenant: Option<String>,
    tenant_id: Option<i64>,
    caller_trace: Option<String>,
    answered: bool,
}

impl Visit for Seen {
    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "http.request.method" => self.facts.method = method(value),
            "url.path" => value.clone_into(&mut self.facts.path),
            "network.protocol.version" => value.clone_into(&mut self.facts.protocol),
            "user_agent.original" => value.clone_into(&mut self.facts.agent),
            "tenant" => self.tenant = Some(value.to_owned()),
            "trace_id" => self.caller_trace = Some(value.to_owned()),
            _ => {}
        }
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        match field.name() {
            "http.response.status_code" => self.status = u16::try_from(value).ok(),
            "http.response.body.size" => self.size = Some(value),
            _ => {}
        }
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        if field.name() == "org_id" {
            self.tenant_id = Some(value);
        }
    }

    fn record_f64(&mut self, field: &Field, _: f64) {
        self.answered |= field.name() == "duration_ms";
    }

    fn record_debug(&mut self, _: &Field, _: &dyn Debug) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A task the request started ends its steps while the 504 is on its way.
    #[test]
    fn only_the_thread_that_cut_a_request_ends_it() {
        let rules = Rules {
            tracer: None,
            numbers: None,
            trusted: Vec::new(),
            tenant: TenantField::Off,
            pages: Pages::new(&Settings::default()),
            queries: None,
            limit: Arc::new(Limit::new(200)),
        };
        let request = Request::start(Arc::new(rules), Facts::default()).unwrap();
        request.cut();
        thread::scope(|s| {
            s.spawn(|| request.end_if_cut());
        });
        assert!(!request.state().done);
        request.end_if_cut();
        assert!(request.state().done);
    }

    #[test]
    fn a_page_is_found_by_whole_words() {
        let mut settings = Settings::default();
        settings.routes.admin_url = Some("/ops/admin/".to_owned());
        settings.admin.url_prefix = Some("/back-office".to_owned());
        settings.routes.static_url = Some("/files".to_owned());
        let pages = Pages::new(&settings);
        let named = |path| Pages::find(&pages.named, path);
        assert_eq!(named("/ops/admin/user/7/edit"), Some("/ops/admin"));
        assert_eq!(named("/back-office/user/7"), Some("/back-office"));
        assert_eq!(named("/admin"), Some("/admin"));
        assert_eq!(named("/administrators"), None);
        assert_eq!(named("/wp-login.php"), None);
        assert!(pages.is_silent("/health") && pages.is_silent("/files/a.css"));
        assert!(!pages.is_silent("/healthy") && !pages.is_silent("/"));
        // The app's own page under a probe's name.
        assert!(!pages.is_silent("/health/patients") && !pages.is_silent("/ready/1"));
    }
}
