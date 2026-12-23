//! Spans around what an app calls: jobs, other services, cache, files, mail.
//!
//! They are `tracing` spans, so the queries and the app's own spans inside land
//! under them. What each may hold is written where it is made, and nothing else.

use std::future::Future;

use opentelemetry::trace::{Status, TraceContextExt as _};
use tracing::{Instrument as _, Span};
use tracing_opentelemetry::OpenTelemetrySpanExt as _;

#[cfg(feature = "cache")]
mod cache;
#[cfg(feature = "email")]
mod email;
#[cfg(feature = "jobs")]
mod jobs;
#[cfg(feature = "login")]
mod login;
mod send;
#[cfg(feature = "storage")]
mod storage;
mod task;

#[cfg(feature = "cache")]
pub use cache::traced_cache;
#[cfg(feature = "email")]
pub use email::traced_mailer;
#[cfg(feature = "jobs")]
pub use jobs::{traced_queue, TracedQueue};
#[cfg(feature = "login")]
pub use login::trace_logins;
pub use send::{send, with_trace};
#[cfg(feature = "storage")]
pub use storage::traced_storage;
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
use part_span;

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
            self.span.set_attribute("error.type", "cancelled");
        }
        // A task it spawned may still hold the span; the work is over.
        self.span.context().span().end();
    }
}

/// Mark `span` as failed. `kind` is one of our own words or a type's name,
/// never an error's text: that can quote a key, an address or a value.
fn failed(span: &Span, kind: &'static str) {
    span.set_attribute("error.type", kind);
    span.set_status(Status::error(""));
}

/// `true` inside a request, job or task that is recorded.
#[cfg(feature = "cache")]
fn is_recorded() -> bool {
    opentelemetry::Context::map_current(|cx| cx.span().span_context().is_sampled())
}

/// A length as a span holds it.
#[cfg(any(feature = "cache", feature = "email", feature = "storage"))]
fn bytes(len: usize) -> i64 {
    i64::try_from(len).unwrap_or(i64::MAX)
}
