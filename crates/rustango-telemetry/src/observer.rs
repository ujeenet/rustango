//! What rustango tells about jobs, the cache, files, mail and the scheduler,
//! as spans. See `rustango::observe`.

use axum::Router;
use std::sync::Arc;

use opentelemetry::trace::{
    SpanContext, SpanId, TraceContextExt as _, TraceFlags, TraceId, TraceState,
};
use opentelemetry::Context;
use rustango::observe::{End, Facts, Observer, TenantLabel, TraceLink, Work};
use tracing::subscriber::Interest;
use tracing::{Metadata, Span};
use tracing_opentelemetry::OpenTelemetrySpanExt as _;
use tracing_subscriber::layer::{Context as Scope, Filter};

use crate::layer;
use crate::queries::Limit;
use crate::request::{self, Rules};
use crate::wrap::{cancelled, close, failed, part_span};

/// The observer [`init`](crate::init) installs.
pub(crate) struct Spans(pub(crate) Arc<Rules>);

impl Observer for Spans {
    fn begin(&self, work: &Work<'_>) -> Span {
        if self.0.tracer.is_none() || layer::is_stopped() {
            return Span::none();
        }
        match *work {
            Work::Job {
                name,
                sender,
                tenant,
                ..
            } => self.job(name, sender, tenant),
            Work::Cache { op, .. } if is_recorded() => {
                part_span!("cache", "internal", format!("cache.{op}").as_str())
            }
            Work::Storage { op, .. } => {
                part_span!("storage", "client", format!("storage.{op}").as_str())
            }
            Work::Email { bytes, .. } => {
                let span = part_span!("email", "client", "email.send");
                span.set_attribute("email.bytes", number(bytes));
                span
            }
            Work::Task { name, .. } => part_span!("task", "internal", name),
            _ => Span::none(),
        }
    }

    fn end(&self, span: &Span, end: &End) {
        match *end {
            End::Done(facts) => done(span, facts),
            End::Failed(kind) => failed(span, kind),
            End::Panicked => failed(span, "panic"),
            _ => cancelled(span),
        }
        close(span);
    }

    fn link(&self) -> Option<TraceLink> {
        Sender::current()?.to_link()
    }

    fn routes(&self, router: Router) -> Router {
        crate::trace(router)
    }

    fn is_tracing(&self) -> bool {
        self.0.tracer.is_some()
    }
}

impl Spans {
    /// One run of a job: a trace of its own, linked to the sender's.
    fn job(
        &self,
        name: &'static str,
        sender: Option<&TraceLink>,
        tenant: Option<&TenantLabel>,
    ) -> Span {
        let span = part_span!("jobs", "consumer", format!("process {name}").as_str(), parent: None);
        if let Some(sender) = sender.and_then(Sender::from_link) {
            if let Some(decision) = sender.decision() {
                // Fails only when nothing records the span.
                let _ = span.set_parent(decision);
            }
            span.add_link(sender.place);
        }
        // What the standard requires. The standard may still rename them.
        span.set_attribute("messaging.system", "rustango");
        span.set_attribute("messaging.operation.name", "process");
        span.set_attribute("messaging.operation.type", "process");
        span.set_attribute("messaging.destination.name", name);
        if let Some(tenant) = tenant.and_then(|t| self.0.tenant_name(t)) {
            span.set_attribute("tenant", tenant);
        }
        span
    }
}

/// A cache is also used between requests, and would fill the traces.
fn is_recorded() -> bool {
    Context::map_current(|cx| cx.span().span_context().is_sampled())
}

/// Cache calls share the request's limit of queries. A filter, and the last one
/// of its layer: a call that another filter refused takes no room.
pub(crate) struct CacheRoom(pub(crate) Arc<Limit>);

impl<S> Filter<S> for CacheRoom {
    fn enabled(&self, meta: &Metadata<'_>, _: &Scope<'_, S>) -> bool {
        !is_cache(meta) || self.0.take(request::current().as_deref())
    }

    /// Asks again for each cache call, and never for the rest.
    fn callsite_enabled(&self, meta: &'static Metadata<'static>) -> Interest {
        if is_cache(meta) {
            Interest::sometimes()
        } else {
            Interest::always()
        }
    }
}

fn is_cache(meta: &Metadata<'_>) -> bool {
    meta.is_span() && meta.target() == "rustango_telemetry::cache"
}

fn done(span: &Span, facts: Facts) {
    let (hit, bytes) = match span.metadata().map(Metadata::name) {
        Some("cache") => ("cache.hit", "cache.bytes"),
        Some("storage") => ("storage.hit", "storage.bytes"),
        _ => return,
    };
    if let Some(found) = facts.hit {
        span.set_attribute(hit, found);
    }
    if let Some(len) = facts.bytes {
        span.set_attribute(bytes, number(len));
    }
}

/// A count as a span holds it.
fn number(n: u64) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

/// Marks a link that was made in a request.
const IN_REQUEST: &str = "-request";

/// The place a job was sent from.
struct Sender {
    place: SpanContext,
    /// A request's decision holds for the job too. A job that sends the next
    /// one hands no decision on, else a chain would be recorded always or never.
    decides: bool,
}

impl Sender {
    fn current() -> Option<Self> {
        let place = Context::map_current(|cx| cx.span().span_context().clone());
        place.is_valid().then(|| Self {
            place,
            decides: request::current().is_some(),
        })
    }

    /// A `traceparent`, and [`IN_REQUEST`]. Stored in job rows: old ones must
    /// stay readable.
    fn to_link(&self) -> Option<TraceLink> {
        TraceLink::new(&format!(
            "00-{}-{}-{:02x}{}",
            self.place.trace_id(),
            self.place.span_id(),
            u8::from(self.place.is_sampled()),
            if self.decides { IN_REQUEST } else { "" },
        ))
    }

    /// Only what [`Self::to_link`] writes.
    fn from_link(link: &TraceLink) -> Option<Self> {
        let text = link.as_str();
        let (place, decides) = match text.strip_suffix(IN_REQUEST) {
            Some(place) => (place, true),
            None => (text, false),
        };
        let parts: Vec<&str> = place.split('-').collect();
        let ["00", trace, span, flags] = parts[..] else {
            return None;
        };
        let hex = |part: &str, len| {
            part.len() == len && part.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        };
        if !(hex(trace, 32) && hex(span, 16)) {
            return None;
        }
        let flags = match flags {
            "00" => TraceFlags::NOT_SAMPLED,
            "01" => TraceFlags::SAMPLED,
            _ => return None,
        };
        let place = SpanContext::new(
            TraceId::from_hex(trace).ok()?,
            SpanId::from_hex(span).ok()?,
            flags,
            true,
            TraceState::default(),
        );
        place.is_valid().then_some(Self { place, decides })
    }

    /// A parent with the request's decision and no ids: a `parentbased_` sampler
    /// follows it, and the run still starts a trace of its own. Else a link
    /// could lead to a trace nobody kept.
    fn decision(&self) -> Option<Context> {
        self.decides.then(|| {
            Context::new().with_remote_span_context(SpanContext::new(
                TraceId::INVALID,
                SpanId::INVALID,
                self.place.trace_flags(),
                true,
                TraceState::default(),
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TRACE: &str = "4bf92f3577b34da6a3ce929d0e0e4736";
    const SPAN: &str = "00f067aa0ba902b7";

    #[test]
    fn a_link_reads_back_as_it_was_written() {
        for sampled in [0_u8, 1] {
            for tail in ["", IN_REQUEST] {
                let text = format!("00-{TRACE}-{SPAN}-0{sampled}{tail}");
                let sender = Sender::from_link(&TraceLink::new(&text).unwrap()).unwrap();
                assert_eq!(sender.place.is_sampled(), sampled == 1);
                assert_eq!(sender.decision().is_some(), !tail.is_empty());
                assert_eq!(sender.to_link().unwrap().as_str(), text);
            }
        }
        let zeros = "0".repeat(32);
        for other in [
            format!("01-{TRACE}-{SPAN}-01"),
            format!("00-{TRACE}-{SPAN}-81"),
            format!("00-{zeros}-{SPAN}-01"),
            format!("00-{}-{SPAN}-01", TRACE.to_uppercase()),
            format!("00-{TRACE}-{SPAN}-01-more"),
            format!("00-+{}-{SPAN}-01", &TRACE[1..]),
            "anything".to_owned(),
        ] {
            let link = TraceLink::new(&other).unwrap();
            assert!(Sender::from_link(&link).is_none(), "{other}");
        }
    }
}
