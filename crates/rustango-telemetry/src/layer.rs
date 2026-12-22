//! The layers `trace` puts on the app's routes.

use std::sync::{Arc, OnceLock, RwLock};

use axum::extract::{Request, State};
use axum::http::HeaderMap;
use axum::middleware::{from_fn, from_fn_with_state, Next};
use axum::response::Response;
use axum::Router;
use axum_otel_metrics::HttpMetricsLayerBuilder;
use ipnet::IpNet;
use opentelemetry::propagation::TextMapPropagator as _;
use opentelemetry::trace::{SpanContext, Status, TraceContextExt as _, TraceState};
use opentelemetry::{Context, KeyValue};
use opentelemetry_http::HeaderExtractor;
use opentelemetry_instrumentation_tower::http::server::LayerBuilder;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use rustango::middleware::access_log::TenantField;
use rustango::middleware::real_ip::{client_ip, TrustedRealIp};
use rustango::middleware::tenant_log;

/// What the layers need from [`Setup`](crate::Setup).
pub(crate) struct Rules {
    pub(crate) traces: bool,
    pub(crate) metrics: bool,
    pub(crate) trusted: Vec<IpNet>,
    pub(crate) tenant: TenantField,
}

/// The export of this process; global like the subscriber and the SDK's providers.
enum Export {
    Never,
    On(Arc<Rules>),
    Stopped,
}

static EXPORT: RwLock<Export> = RwLock::new(Export::Never);

fn export(change: Export) {
    *EXPORT
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = change;
}

pub(crate) fn set_up(rules: Rules) {
    export(Export::On(Arc::new(rules)));
}

pub(crate) fn stop() {
    export(Export::Stopped);
}

pub(crate) fn was_set_up() -> bool {
    let export = EXPORT
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    !matches!(*export, Export::Never)
}

/// Trace and count the requests of `router`. Give it the router you pass to
/// `Cli::api`, after [`init`](crate::init).
///
/// With the export off it returns the router as it is. Do not wrap a router
/// twice: its requests would be counted twice.
#[allow(clippy::missing_panics_doc)] // The layer has no setting that can fail.
pub fn trace<S>(router: Router<S>) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    let rules = match &*EXPORT
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
    {
        Export::On(rules) => Arc::clone(rules),
        Export::Never => return refuse(router, "call `rustango_telemetry::init()` before `trace()`"),
        Export::Stopped => {
            return refuse(
                router,
                "the value of `init()` is gone already; write `let _telemetry = rustango_telemetry::init()?;` and not `let _ =`",
            )
        }
    };
    let (traces, metrics) = (rules.traces, rules.metrics);
    let mut router = router;
    if traces {
        // It counts requests too, but never gives back one that was cut off.
        let spans = LayerBuilder::builder()
            .with_metrics(false)
            .build()
            .expect("a layer with no settings builds");
        router = router
            .layer(from_fn(in_the_span))
            .layer(spans)
            .layer(from_fn_with_state(rules, before_the_span));
    }
    if metrics {
        router = router.layer(HttpMetricsLayerBuilder::new().build());
    }
    router
}

fn refuse<S>(router: Router<S>, why: &str) -> Router<S> {
    eprintln!("warning: telemetry: nothing is traced: {why}");
    router
}

/// What the layers around the span tell the one inside it, and back.
struct Ticket {
    /// The trace of a caller we do not trust.
    outside: Option<SpanContext>,
    tenant: TenantField,
    span: OnceLock<Context>,
}

/// Before the span starts: an outsider's trace header goes, so it cannot name
/// our trace or decide that it is recorded.
async fn before_the_span(
    State(rules): State<Arc<Rules>>,
    mut req: Request,
    next: Next,
) -> Response {
    let mut outside = None;
    if !is_trusted(&rules.trusted, &req) {
        let sent = TraceContextPropagator::new().extract(&HeaderExtractor(req.headers()));
        // Without its `tracestate`: that is free text.
        outside = Some(sent.span().span_context())
            .filter(|cx| cx.is_valid())
            .map(|cx| {
                let (trace, span, flags) = (cx.trace_id(), cx.span_id(), cx.trace_flags());
                SpanContext::new(trace, span, flags, true, TraceState::default())
            });
        req.headers_mut().remove("traceparent");
        req.headers_mut().remove("tracestate");
    }
    let ticket = Arc::new(Ticket {
        outside,
        tenant: rules.tenant,
        span: OnceLock::new(),
    });
    req.extensions_mut().insert(Arc::clone(&ticket));
    let response = next.run(req).await;
    // A task the handler spawned may still hold the span; the request is over.
    if let Some(cx) = ticket.span.get() {
        cx.span().end();
    }
    response
}

async fn in_the_span(mut req: Request, next: Next) -> Response {
    let Some(ticket) = req.extensions_mut().remove::<Arc<Ticket>>() else {
        return next.run(req).await;
    };
    let cx = Context::current();
    if let Some(outside) = &ticket.outside {
        cx.span().add_link(outside.clone(), Vec::new());
    }
    let _ = ticket.span.set(cx);
    let mut closing = Closing {
        ticket,
        answered: false,
    };
    let response = next.run(req).await;
    closing.answered = true;
    response
}

/// Finishes the span on drop, so also for a request that panicked or was cut off.
struct Closing {
    ticket: Arc<Ticket>,
    answered: bool,
}

impl Closing {
    fn tenant(&self) -> Option<String> {
        let tenant = tenant_log::current()?;
        let id = tenant.id.map_or_else(String::new, |id| id.to_string());
        match self.ticket.tenant {
            TenantField::Slug => Some(tenant.slug),
            TenantField::Id => Some(id),
            TenantField::Both => Some(format!("{}#{id}", tenant.slug)),
            _ => None,
        }
    }
}

impl Drop for Closing {
    fn drop(&mut self) {
        let Some(cx) = self.ticket.span.get() else {
            return;
        };
        if let Some(tenant) = self.tenant() {
            cx.span().set_attribute(KeyValue::new("tenant", tenant));
        }
        // The 500 or 504 is made further out, so nothing else marks this span.
        if std::thread::panicking() {
            cx.span().set_status(Status::error(""));
            cx.span()
                .set_attribute(KeyValue::new("error.type", "panic"));
        } else if !self.answered {
            cx.span()
                .set_attribute(KeyValue::new("error.type", "cancelled"));
        }
    }
}

fn is_trusted(trusted: &[IpNet], req: &Request) -> bool {
    if trusted.is_empty() {
        return false;
    }
    // A forwarding header nobody checked: the address is the proxy's, and
    // trusting it would trust everyone behind it.
    let headers = req.headers();
    if req.extensions().get::<TrustedRealIp>().is_none() && is_forwarded(headers) {
        return false;
    }
    client_ip(req.extensions(), headers)
        .is_some_and(|ip| trusted.iter().any(|net| net.contains(&ip.to_canonical())))
}

/// `via` and the rest too: a proxy may add those and not the address.
fn is_forwarded(headers: &HeaderMap) -> bool {
    headers.keys().any(|name| {
        let name = name.as_str();
        name.starts_with("x-forwarded-") || matches!(name, "forwarded" | "via" | "x-real-ip")
    })
}
