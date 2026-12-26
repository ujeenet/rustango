//! `trace`: what the layer around rustango's request cannot see, the route and
//! the caller.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use axum::body::HttpBody as _;
use axum::extract::{MatchedPath, Request, State};
use axum::http::{header, HeaderMap, Version};
use axum::middleware::{from_fn_with_state, Next};
use axum::response::Response;
use axum::Router;
use ipnet::IpNet;
use opentelemetry::propagation::TextMapPropagator as _;
use opentelemetry::trace::{FutureExt as _, SpanContext, TraceContextExt as _, TraceState};
use opentelemetry_http::HeaderExtractor;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use rustango::middleware::real_ip::{client_ip, TrustedRealIp};
use rustango::middleware::tenant_log;

use crate::request::{self, Caller, Facts, Rules};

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

pub(crate) fn set_up(rules: Arc<Rules>) {
    export(Export::On(rules));
}

/// Beside [`EXPORT`], so a piece of work costs no lock.
static STOPPED: AtomicBool = AtomicBool::new(false);
const GONE: &str = "the value of `init()` is gone already; write `let _telemetry = rustango_telemetry::init()?;` and not `let _ =`";

pub(crate) fn stop() {
    export(Export::Stopped);
    STOPPED.store(true, Ordering::Relaxed);
}

/// Whether the work that begins comes too late. Said once: a process that only
/// runs workers has no router to say it.
pub(crate) fn is_stopped() -> bool {
    static SAID: AtomicBool = AtomicBool::new(false);
    let stopped = STOPPED.load(Ordering::Relaxed);
    if stopped && !SAID.swap(true, Ordering::Relaxed) {
        warn(GONE);
    }
    stopped
}

pub(crate) fn was_set_up() -> bool {
    let export = EXPORT
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    !matches!(*export, Export::Never)
}

/// Name the requests of `router` by their routes. `Cli`, `server::Builder` and
/// `server::AppBuilder` do it for every router you give them. You need it only
/// for a router that you serve without them, after [`init`](crate::init). Doing
/// it twice changes nothing.
///
/// With the export off it returns the router as it is.
pub fn trace<S>(router: Router<S>) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    let rules = match &*EXPORT
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
    {
        Export::On(rules) => Arc::clone(rules),
        Export::Never => {
            return refuse(router, "call `rustango_telemetry::init()` before `trace()`")
        }
        Export::Stopped => return refuse(router, GONE),
    };
    if rules.tracer.is_none() && rules.numbers.is_none() {
        return router;
    }
    router.layer(from_fn_with_state(rules, claim))
}

fn refuse<S>(router: Router<S>, why: &str) -> Router<S> {
    warn(why);
    router
}

fn warn(why: &str) {
    eprintln!("warning: telemetry: nothing is traced: {why}");
}

async fn claim(State(rules): State<Arc<Rules>>, req: Request, next: Next) -> Response {
    let route = req
        .extensions()
        .get::<MatchedPath>()
        .map(|m| m.as_str().to_owned());
    // Without rustango around it, the request starts here and ends here.
    let (alone, request) = match request::current() {
        Some(request) => (false, request),
        // Left out by rustango's span already; a router's fallback gets it too.
        None if route.is_none() && rules.pages.is_silent(req.uri().path()) => {
            return next.run(req).await
        }
        None => match request::Request::start(Arc::clone(&rules), facts(&req)) {
            Some(request) => (true, request),
            None => return next.run(req).await,
        },
    };
    let Some(cx) = request.claim(route.as_deref(), caller(&rules, &req)) else {
        return next.run(req).await;
    };
    request.size(0, length(req.headers()));
    let mut closing = Closing {
        request,
        alone,
        status: None,
    };
    let response = next.run(req).with_context(cx).await;
    // rustango sees the header only, which is mostly added after it.
    let bytes = response.body().size_hint().exact();
    closing
        .request
        .size(1, length(response.headers()).or(bytes));
    closing.status = Some(response.status().as_u16());
    response
}

fn facts(req: &Request) -> Facts {
    let agent = req.headers().get(header::USER_AGENT);
    let agent = agent.and_then(|a| a.to_str().ok()).unwrap_or_default();
    Facts {
        method: request::method(req.method().as_str()),
        // Not a probe or a page of rustango: somebody gave it to `trace`.
        path: String::new(),
        protocol: match req.version() {
            Version::HTTP_2 => "HTTP/2".to_owned(),
            version => format!("{version:?}"),
        },
        agent: agent.chars().take(512).collect(),
    }
}

fn length(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(header::CONTENT_LENGTH)?
        .to_str()
        .ok()?
        .parse()
        .ok()
}

/// An outsider's header cannot name our trace or decide that it is recorded.
fn caller(rules: &Rules, req: &Request) -> Caller {
    let sent = TraceContextPropagator::new().extract(&HeaderExtractor(req.headers()));
    let from = sent.span().span_context().clone();
    if !from.is_valid() {
        return Caller::Nobody;
    }
    if is_trusted(&rules.trusted, req) {
        return Caller::Trusted(sent);
    }
    // Without its `tracestate`: that is free text.
    let (trace, span, flags) = (from.trace_id(), from.span_id(), from.trace_flags());
    let from = SpanContext::new(trace, span, flags, true, TraceState::default());
    Caller::Outside(from)
}

/// Runs on drop, so also for a request that panicked or was cut off.
struct Closing {
    request: Arc<request::Request>,
    alone: bool,
    status: Option<u16>,
}

impl Drop for Closing {
    fn drop(&mut self) {
        if let Some(tenant) = tenant_log::current() {
            self.request.tenant(tenant);
        }
        // The 500 or 504 is made further out.
        if std::thread::panicking() {
            self.request.panicked();
        } else if self.status.is_none() {
            self.request.cut();
        }
        if self.alone {
            self.request.end(self.status);
        } else {
            request::stay_inside(&self.request);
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
