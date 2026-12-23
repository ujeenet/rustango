use std::future::Future;
use std::marker::PhantomData;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;
use std::time::Duration;

use opentelemetry::trace::{
    SpanContext, SpanId, TraceContextExt as _, TraceFlags, TraceId, TraceState,
};
use opentelemetry::Context;
use rustango::jobs::{
    Dispatch, Enqueued, HistoryMode, Job, JobCtx, JobError, JobId, JobQueue, JobRegistry, JobSink,
    PayloadCodec,
};
use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};
use tracing::Span;
use tracing_opentelemetry::OpenTelemetrySpanExt as _;

use super::{failed, part_span, watched};

/// Wrap a queue once, and each run of a job registered through it gets a span
/// with a link to the request that sent the job.
///
/// It takes every queue: `DatabaseJobQueue`, `InMemoryJobQueue`, `TenantJobs`
/// to register, and `jobs.on(&tenant)` to send. The email job and webhooks work
/// through it too. Register and send through the wrapper: a job sent through it
/// carries a key `_trace` in its payload, which only a handler registered
/// through it takes out again.
///
/// **Two deploys.** A worker that does not have the wrapper yet sees the key.
/// Deploy [`without_key`](TracedQueue::without_key) first, to all servers, and
/// without it second. To remove the wrapper, or go back to a version without
/// it, deploy `without_key` again and wait until no older job is left, also
/// delayed, retried and failed ones. Otherwise a job with
/// `deny_unknown_fields`, or an enum, fails until its tries are used up, and a
/// map or a field with `#[serde(flatten)]` gets one entry more.
///
/// ```
/// use rustango::jobs::{InMemoryJobQueue, Job, JobError, JobRegistry as _, JobSink as _};
/// use rustango_telemetry::traced_queue;
///
/// #[derive(serde::Serialize, serde::Deserialize)]
/// struct Welcome {
///     user: i64,
/// }
///
/// impl Job for Welcome {
///     const NAME: &'static str = "welcome";
///     async fn run(&self) -> Result<(), JobError> {
///         Ok(())
///     }
/// }
///
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() -> Result<(), JobError> {
/// let queue = traced_queue(InMemoryJobQueue::new());
/// queue.register::<Welcome>().await;
/// queue.dispatch(&Welcome { user: 7 }).await?;
/// # Ok(())
/// # }
/// ```
pub fn traced_queue<Q>(queue: Q) -> TracedQueue<Q> {
    TracedQueue {
        inner: queue,
        key: true,
    }
}

/// A queue whose jobs are traced; see [`traced_queue`].
#[derive(Clone, Debug)]
pub struct TracedQueue<Q> {
    inner: Q,
    /// Whether a job sent through it carries [`KEY`].
    key: bool,
}

impl<Q> TracedQueue<Q> {
    /// The queue inside, for what only that type can do, such as
    /// `on_dead_letter`. A job sent straight to it has no link.
    pub fn inner(&self) -> &Q {
        &self.inner
    }

    /// Put no key into the jobs it sends, and still take it out of those it
    /// runs: the first deploy with the wrapper, and the last. The runs have
    /// their spans; those of jobs it sent have no link.
    ///
    /// ```
    /// # use rustango::jobs::InMemoryJobQueue;
    /// # use rustango_telemetry::traced_queue;
    /// let queue = traced_queue(InMemoryJobQueue::new()).without_key();
    /// ```
    #[must_use]
    pub fn without_key(mut self) -> Self {
        self.key = false;
        self
    }

    fn with_sender<T: Job>(&self, payload: &T) -> Option<Traced<T>> {
        self.key.then(|| Traced::with_sender(payload)).flatten()
    }
}

impl<Q: JobRegistry> JobRegistry for TracedQueue<Q> {
    async fn register<T: Job>(&self) {
        self.inner.register::<Traced<T>>().await;
    }

    async fn register_with<T, F, Fut>(&self, run: F)
    where
        T: Job,
        F: Fn(T, JobCtx) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), JobError>> + Send + 'static,
    {
        let run = Arc::new(run);
        self.inner
            .register_with(move |job: Traced<T>, ctx| {
                let run = Arc::clone(&run);
                async move {
                    let (job, sender) = job.received()?;
                    in_a_span::<T>(sender.as_ref(), async move { run(job, ctx).await }).await
                }
            })
            .await;
    }
}

impl<Q: JobSink> JobSink for TracedQueue<Q> {
    async fn dispatch<T: Job>(&self, payload: &T) -> Result<(), JobError> {
        match self.with_sender(payload) {
            Some(traced) => self.inner.dispatch(&traced).await,
            None => self.inner.dispatch(payload).await,
        }
    }

    async fn enqueue<T: Job>(&self, payload: &T, opts: Dispatch) -> Result<Enqueued, JobError> {
        match self.with_sender(payload) {
            Some(traced) => self.inner.enqueue(&traced, opts).await,
            None => self.inner.enqueue(payload, opts).await,
        }
    }

    async fn dispatch_at<T: Job>(
        &self,
        payload: &T,
        when: chrono::DateTime<chrono::Utc>,
    ) -> Result<JobId, JobError> {
        match self.with_sender(payload) {
            Some(traced) => self.inner.dispatch_at(&traced, when).await,
            None => self.inner.dispatch_at(payload, when).await,
        }
    }

    async fn cancel(&self, id: &JobId) -> Result<bool, JobError> {
        self.inner.cancel(id).await
    }
}

impl<Q: JobQueue> JobQueue for TracedQueue<Q> {
    async fn start(&self) {
        self.inner.start().await;
    }

    async fn shutdown(&self) {
        self.inner.shutdown().await;
    }

    async fn pending_count(&self) -> usize {
        self.inner.pending_count().await
    }
}

// ------------------------------------------------------------------ The run

/// One try of a job: a trace of its own, linked to the sender's.
async fn in_a_span<T: Job>(
    sender: Option<&Sender>,
    run: impl Future<Output = Result<(), JobError>>,
) -> Result<(), JobError> {
    let title = format!("process {}", T::NAME);
    let span = part_span!("jobs", "consumer", title.as_str(), parent: None);
    if let Some(sender) = sender {
        // Fails only when nothing records the span.
        let _ = span.set_parent(sender.decision());
        span.add_link(sender.0.clone());
    }
    // What the standard requires. The standard may still rename them.
    span.set_attribute("messaging.system", "rustango");
    span.set_attribute("messaging.operation.name", "process");
    span.set_attribute("messaging.operation.type", "process");
    span.set_attribute("messaging.destination.name", T::NAME);
    watched(span, run, mark).await
}

fn mark(span: &Span, out: &Result<(), JobError>) {
    let Err(e) = out else { return };
    let kind = match e {
        JobError::Retryable(_) => "retryable",
        JobError::Fatal(_) => "fatal",
        JobError::Queue(_) => "queue",
        JobError::TableMissing { .. } => "table_missing",
        JobError::Invalid { .. } => "invalid",
        JobError::Store(_) => "store",
        _ => "other",
    };
    failed(span, kind);
}

// ------------------------------------------------------------------ The key

/// Where a payload carries its sender. Stored in job rows: do not rename.
const KEY: &str = "_trace";

/// A flag the standard leaves unused. It tells our key from a field of the
/// app's own that also holds a `traceparent`.
const OURS: u8 = 0x80;

/// The span a job was sent from.
struct Sender(SpanContext);

impl Sender {
    fn current() -> Option<Self> {
        let sender = Context::map_current(|cx| cx.span().span_context().clone());
        sender.is_valid().then_some(Self(sender))
    }

    /// As a `traceparent`, 55 characters.
    fn to_text(&self) -> String {
        let flags = OURS | u8::from(self.0.is_sampled());
        format!("00-{}-{}-{flags:02x}", self.0.trace_id(), self.0.span_id())
    }

    /// Only what [`Self::to_text`] writes.
    fn from_text(text: &str) -> Option<Self> {
        let parts: Vec<&str> = text.split('-').collect();
        let ["00", trace, span, flags] = parts[..] else {
            return None;
        };
        let hex = |part: &str, len| {
            part.len() == len && part.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        };
        if !(hex(trace, 32) && hex(span, 16) && hex(flags, 2)) {
            return None;
        }
        let flags = u8::from_str_radix(flags, 16).ok()?;
        let sampled = TraceFlags::new(flags & !OURS);
        let known = sampled == TraceFlags::SAMPLED || sampled == TraceFlags::NOT_SAMPLED;
        let sender = SpanContext::new(
            TraceId::from_hex(trace).ok()?,
            SpanId::from_hex(span).ok()?,
            sampled,
            true,
            TraceState::default(),
        );
        (flags & OURS != 0 && known && sender.is_valid()).then_some(Self(sender))
    }

    /// Take our key out of a stored payload.
    fn take_from(payload: &mut Value) -> Option<Self> {
        let payload = payload.as_object_mut()?;
        let sender = Self::from_text(payload.get(KEY)?.as_str()?)?;
        payload.remove(KEY);
        Some(sender)
    }

    /// A parent with the sender's decision and no ids: a `parentbased_` sampler
    /// follows it, and the run still starts a trace of its own. Else a link
    /// could lead to a trace nobody kept.
    fn decision(&self) -> Context {
        Context::new().with_remote_span_context(SpanContext::new(
            TraceId::INVALID,
            SpanId::INVALID,
            self.0.trace_flags(),
            true,
            TraceState::default(),
        ))
    }
}

// ------------------------------------------------------------------ The job

/// `T` as the inner queue sees it: the same name, seal, history and retries.
enum Traced<T> {
    /// On its way to the queue, its payload with [`KEY`].
    Sent {
        payload: Map<String, Value>,
        max_attempts: u32,
        job: PhantomData<T>,
    },
    /// As a worker got it.
    Received { job: T, sender: Option<Sender> },
}

impl<T: Job> Traced<T> {
    /// `None` when there is nothing to link to, or no place for the key: the
    /// job then goes as it is.
    fn with_sender(job: &T) -> Option<Self> {
        let sender = Sender::current()?;
        let Ok(Value::Object(mut payload)) = serde_json::to_value(job) else {
            return None;
        };
        if payload.contains_key(KEY) {
            return None;
        }
        payload.insert(KEY.to_owned(), Value::String(sender.to_text()));
        // As the queues read it: a panic in there must not reach the request.
        let max_attempts = catch_unwind(AssertUnwindSafe(|| job.max_attempts()));
        Some(Self::Sent {
            payload,
            max_attempts: max_attempts.unwrap_or(T::MAX_ATTEMPTS),
            job: PhantomData,
        })
    }

    fn received(self) -> Result<(T, Option<Sender>), JobError> {
        match self {
            Self::Received { job, sender } => Ok((job, sender)),
            Self::Sent { .. } => Err(not_received()),
        }
    }
}

fn not_received() -> JobError {
    JobError::Queue("the queue ran a job it has not stored".to_owned())
}

impl<T: Job> Serialize for Traced<T> {
    fn serialize<S: Serializer>(&self, to: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Sent { payload, .. } => payload.serialize(to),
            Self::Received { job, .. } => job.serialize(to),
        }
    }
}

impl<'de, T: Job> Deserialize<'de> for Traced<T> {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        let mut payload = Value::deserialize(from)?;
        let sender = Sender::take_from(&mut payload);
        let job = serde_json::from_value(payload).map_err(D::Error::custom)?;
        Ok(Self::Received { job, sender })
    }
}

// Every item is written out, also one with a default: a forgotten `PAYLOAD`
// would store a sealed job in clear. `tests/wrappers_forward.rs` checks it.
impl<T: Job> Job for Traced<T> {
    const NAME: &'static str = T::NAME;
    const PAYLOAD: PayloadCodec = T::PAYLOAD;
    const HISTORY: HistoryMode = T::HISTORY;
    const HISTORY_ERRORS: bool = T::HISTORY_ERRORS;
    const MAX_ATTEMPTS: u32 = T::MAX_ATTEMPTS;

    fn retry_backoff(failed_attempt: u32) -> Duration {
        T::retry_backoff(failed_attempt)
    }

    fn max_attempts(&self) -> u32 {
        match self {
            Self::Sent { max_attempts, .. } => *max_attempts,
            Self::Received { job, .. } => job.max_attempts(),
        }
    }

    fn retry_delay(&self, failed_attempt: u32) -> Duration {
        match self {
            Self::Sent { .. } => T::retry_backoff(failed_attempt),
            Self::Received { job, .. } => job.retry_delay(failed_attempt),
        }
    }

    async fn run(&self) -> Result<(), JobError> {
        let Self::Received { job, sender } = self else {
            return Err(not_received());
        };
        in_a_span::<T>(sender.as_ref(), job.run()).await
    }

    async fn run_with(&self, ctx: &JobCtx) -> Result<(), JobError> {
        let Self::Received { job, sender } = self else {
            return Err(not_received());
        };
        in_a_span::<T>(sender.as_ref(), job.run_with(ctx)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TRACE: &str = "4bf92f3577b34da6a3ce929d0e0e4736";
    const SPAN: &str = "00f067aa0ba902b7";

    #[test]
    fn only_our_own_key_is_read() {
        for sampled in [0_u8, 1] {
            let text = format!("00-{TRACE}-{SPAN}-8{sampled}");
            let sender = Sender::from_text(&text).unwrap();
            assert_eq!(sender.0.is_sampled(), sampled == 1);
            assert_eq!(sender.to_text(), text);
            assert_eq!(text.len(), 55);
        }
        let zeros = "0".repeat(32);
        for other in [
            // An app's own field with a real `traceparent`.
            format!("00-{TRACE}-{SPAN}-01"),
            format!("01-{TRACE}-{SPAN}-81"),
            format!("00-{TRACE}-{SPAN}-83"),
            format!("00-{zeros}-{SPAN}-81"),
            format!("00-{}-{SPAN}-81", TRACE.to_uppercase()),
            format!("00-{TRACE}-{SPAN}-81-more"),
            format!("00-+{}-{SPAN}-81", &TRACE[1..]),
            String::new(),
        ] {
            assert!(Sender::from_text(&other).is_none(), "{other}");
        }
    }

    #[derive(Serialize, Deserialize)]
    struct Odd;

    impl Job for Odd {
        const NAME: &'static str = "odd";
        const PAYLOAD: PayloadCodec = PayloadCodec::Sealed;
        const HISTORY: HistoryMode = HistoryMode::Never;
        const HISTORY_ERRORS: bool = true;
        const MAX_ATTEMPTS: u32 = 77;
        fn retry_backoff(_: u32) -> Duration {
            Duration::from_secs(78)
        }
        fn max_attempts(&self) -> u32 {
            79
        }
        fn retry_delay(&self, _: u32) -> Duration {
            Duration::from_secs(80)
        }
        async fn run(&self) -> Result<(), JobError> {
            Ok(())
        }
    }

    #[test]
    fn the_queue_sees_the_same_job() {
        type Wrapped = Traced<Odd>;
        assert_eq!(Wrapped::NAME, "odd");
        assert_eq!(Wrapped::PAYLOAD, PayloadCodec::Sealed);
        assert_eq!(Wrapped::HISTORY, HistoryMode::Never);
        const { assert!(Wrapped::HISTORY_ERRORS) };
        assert_eq!(Wrapped::MAX_ATTEMPTS, 77);
        assert_eq!(Wrapped::retry_backoff(0), Duration::from_secs(78));
        let job = Wrapped::Received {
            job: Odd,
            sender: None,
        };
        assert_eq!(job.max_attempts(), 79);
        assert_eq!(job.retry_delay(0), Duration::from_secs(80));
    }
}
