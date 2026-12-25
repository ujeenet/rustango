//! Spans around what an app calls: other services, and work of its own.
//!
//! They are `tracing` spans, so the queries and the app's own spans inside land
//! under them. What each may hold is written where it is made, and nothing else.

use std::future::Future;

use opentelemetry::trace::{Status, TraceContextExt as _};
use tracing::{Instrument as _, Span};
use tracing_opentelemetry::OpenTelemetrySpanExt as _;

mod login;
mod send;
mod task;

pub(crate) use login::connect as connect_logins;
pub use send::{send, with_trace};
pub use task::{task, Outcome};

/// A span of the target `rustango_telemetry::<part>`, so `Setup::spans` can
/// switch one part off.
macro_rules! part_span {
    ($part:literal, $kind:literal, $name:expr $(, parent: $parent:expr)?) => {
        ::tracing::info_span!(
            target: concat!("rustango_telemetry::", $part),
            $(parent: $parent,)?
            $part,
            otel.name = $name,
            otel.kind = $kind,
        )
    };
}
pub(crate) use part_span;

/// Run `work` inside `span`; `facts` writes on it what came out.
async fn watched<W: Future>(
    span: Span,
    work: W,
    facts: impl FnOnce(&Span, &W::Output),
) -> W::Output {
    let mut open = Open {
        span,
        answered: false,
    };
    let out = work.instrument(open.span.clone()).await;
    facts(&open.span, &out);
    open.answered = true;
    out
}

/// Ends the span on drop, so also for work that panicked or was cut off.
struct Open {
    span: Span,
    answered: bool,
}

impl Drop for Open {
    fn drop(&mut self) {
        if std::thread::panicking() {
            failed(&self.span, "panic");
        } else if !self.answered {
            cancelled(&self.span);
        }
        close(&self.span);
    }
}

/// Mark `span` as failed. `kind` is one of our own words or a type's name,
/// never an error's text: that can quote a key, an address or a value.
pub(crate) fn failed(span: &Span, kind: &'static str) {
    span.set_attribute("error.type", kind);
    span.set_status(Status::error(""));
}

pub(crate) fn cancelled(span: &Span) {
    span.set_attribute("error.type", "cancelled");
}

/// Here, not when the last handle goes: a task the work spawned may still hold
/// the span, and closing would add the layer's own timings.
pub(crate) fn close(span: &Span) {
    span.context().span().end();
}
