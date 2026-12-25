//! One place that hears when a request, a job, a cache call, a file, a mail or
//! a scheduled task begins and ends. [Telemetry][guide] is built on it.
//!
//! An [`Observer`] opens a `tracing` span for a piece of work and closes it.
//! [`install`] one before you build your cache, disks, mailer or routes:
//!
//! ```
//! use rustango::observe::{self, End, Observer, Work};
//!
//! struct Names;
//!
//! impl Observer for Names {
//!     fn begin(&self, work: &Work<'_>) -> tracing::Span {
//!         match work {
//!             Work::Job { name, .. } => tracing::info_span!("job", name),
//!             _ => tracing::Span::none(),
//!         }
//!     }
//!     fn end(&self, _: &tracing::Span, end: &End) {
//!         if let End::Failed(kind) = end {
//!             tracing::warn!(kind, "it failed");
//!         }
//!     }
//! }
//!
//! observe::install(Names).expect("the first one, and nothing is built yet");
//! ```
//!
//! Without an observer each piece of work costs one read of a static.
//! What a piece of work says about itself never holds a cache key, a file
//! name, an address or an error's text.
//!
//! **This module may change before 1.0.**
//!
//! [guide]: https://github.com/ujeenet/rustango/blob/main/docs/telemetry.md

// Which hooks call in here depends on the features.
#![cfg_attr(
    not(all(
        feature = "cache",
        feature = "email",
        feature = "jobs",
        feature = "scheduler",
        feature = "storage",
        feature = "manage"
    )),
    allow(dead_code)
)]

use std::future::Future;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};

use tracing::{Instrument as _, Span};

/// The resolved tenant, as logs and traces should name it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TenantLabel {
    /// `Org.slug`. Often a customer name, so treat logs holding it as
    /// customer data. `middleware::access_log::TenantField` logs the id instead.
    pub slug: String,
    /// `Org.id`. `None` only for an unsaved org, because `Auto<i64>` is
    /// optional; no request path produces that.
    pub id: Option<i64>,
}

/// A piece of work that begins.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub enum Work<'a> {
    /// One run of a job.
    #[non_exhaustive]
    Job {
        name: &'static str,
        /// 1 for the first run.
        attempt: u32,
        /// What [`Observer::link`] said when the job was queued.
        sender: Option<&'a TraceLink>,
        /// The tenant whose worker runs it.
        tenant: Option<&'a TenantLabel>,
    },
    /// A call of a cache, such as `get`.
    #[non_exhaustive]
    Cache { op: &'static str },
    /// A call of a disk, such as `save`.
    #[non_exhaustive]
    Storage { op: &'static str },
    /// A mail on its way out: its texts and attachments, before encoding.
    #[non_exhaustive]
    Email { bytes: u64 },
    /// One tick of a scheduled task.
    #[non_exhaustive]
    Task { name: &'a str },
}

impl<'a> Work<'a> {
    pub(crate) fn job(
        name: &'static str,
        attempt: u32,
        sender: Option<&'a TraceLink>,
        tenant: Option<&'a TenantLabel>,
    ) -> Self {
        Self::Job {
            name,
            attempt,
            sender,
            tenant,
        }
    }

    pub(crate) fn cache(op: &'static str) -> Self {
        Self::Cache { op }
    }

    pub(crate) fn storage(op: &'static str) -> Self {
        Self::Storage { op }
    }

    pub(crate) fn email(bytes: u64) -> Self {
        Self::Email { bytes }
    }

    pub(crate) fn task(name: &'a str) -> Self {
        Self::Task { name }
    }
}

/// How a piece of work ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum End {
    Done(Facts),
    /// It gave an error of this kind: one of rustango's own words, such as
    /// `timeout`, never the error's text.
    Failed(&'static str),
    Panicked,
    /// It was dropped before it was over.
    Cancelled,
}

/// What came out of finished work, where that makes sense.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Facts {
    /// A cache or a disk had what was asked for.
    pub hit: Option<bool>,
    pub bytes: Option<u64>,
}

impl End {
    pub(crate) fn done() -> Self {
        Self::Done(Facts::default())
    }

    pub(crate) fn hit(hit: bool) -> Self {
        Self::Done(Facts {
            hit: Some(hit),
            bytes: None,
        })
    }

    pub(crate) fn moved(bytes: usize) -> Self {
        Self::Done(Facts {
            hit: None,
            bytes: Some(size(bytes)),
        })
    }

    pub(crate) fn read(bytes: Option<usize>) -> Self {
        Self::Done(Facts {
            hit: Some(bytes.is_some()),
            bytes: bytes.map(size),
        })
    }
}

pub(crate) fn size(bytes: usize) -> u64 {
    u64::try_from(bytes).unwrap_or(u64::MAX)
}

/// Where a job was queued, as its observer wrote it. Stored with the job:
/// short, and nothing but visible ASCII.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TraceLink(Box<str>);

impl TraceLink {
    /// At most this many characters.
    pub const MAX: usize = 64;

    /// `None` for an empty text, one over [`Self::MAX`], or one with a space
    /// or anything else that is not visible ASCII.
    #[must_use]
    pub fn new(text: &str) -> Option<Self> {
        let fits = (1..=Self::MAX).contains(&text.len());
        (fits && text.bytes().all(|b| b.is_ascii_graphic())).then(|| Self(text.into()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Opens and closes a span for each piece of work. Every method runs on the
/// path of the work itself, so keep them fast. One that panics is said once in
/// the log, and its work goes on without a span.
pub trait Observer: Send + Sync + 'static {
    /// The span `work` runs in; [`Span::none`] leaves this one out.
    fn begin(&self, work: &Work<'_>) -> Span;

    /// The work of `span` is over. Not called for a disabled span.
    fn end(&self, span: &Span, end: &End);

    /// Where the running code is, to be stored with a job it queues.
    fn link(&self) -> Option<TraceLink> {
        None
    }

    /// Whether any span leaves. With `false` the start does not say what is
    /// traced.
    fn is_tracing(&self) -> bool {
        true
    }

    /// Called once for each router of the app, before rustango's own layers.
    #[cfg(feature = "_axum")]
    fn routes(&self, router: axum::Router) -> axum::Router {
        router
    }
}

/// Why [`install`] has something to say.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum InstallError {
    /// The first observer stays.
    #[error("an observer is installed already")]
    AlreadyInstalled,
    /// The observer is installed, but a cache, a disk, a mailer or a router
    /// was built before it and is not observed.
    #[error(
        "the observer is installed, but a cache, disk, mailer or router was built before it and is not observed; install it first"
    )]
    AfterFirstUse,
}

static OBSERVER: OnceLock<Box<dyn Observer>> = OnceLock::new();
/// Something that is observed from its building on was built without one.
static BUILT_WITHOUT: AtomicBool = AtomicBool::new(false);

/// Install the observer of this process. Call it first in `main`.
///
/// # Errors
/// See [`InstallError`]. After [`InstallError::AfterFirstUse`] it is installed
/// all the same.
pub fn install(observer: impl Observer) -> Result<(), InstallError> {
    OBSERVER
        .set(Box::new(observer))
        .map_err(|_| InstallError::AlreadyInstalled)?;
    if BUILT_WITHOUT.load(Ordering::Relaxed) {
        return Err(InstallError::AfterFirstUse);
    }
    Ok(())
}

/// What `call` gets from the observer. Every call of one goes through here:
/// `None` without one, and when it panicked, because the work must go on.
fn ask<T>(call: impl FnOnce(&'static dyn Observer) -> T) -> Option<T> {
    static SAID: AtomicBool = AtomicBool::new(false);
    let observer = OBSERVER.get()?.as_ref();
    let answer = catch_unwind(AssertUnwindSafe(|| call(observer)));
    if answer.is_err() && !SAID.swap(true, Ordering::Relaxed) {
        tracing::error!(
            target: "rustango::observe",
            "the observer panicked; the app goes on, and some of its work is not traced"
        );
    }
    answer.ok()
}

pub(crate) fn is_on() -> bool {
    OBSERVER.get().is_some()
}

/// The parts that are observed from their building on, for the start line.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Part {
    Routes = 1,
    Mail = 2,
    Cache = 4,
    Disks = 8,
}

static PARTS: AtomicU8 = AtomicU8::new(0);
static JOBS: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());

/// Whether to observe `part`, which is being built. Without an observer it is
/// noted, so a later [`install`] can say what it missed.
pub(crate) fn wants(part: Part) -> bool {
    if is_on() {
        PARTS.fetch_or(part as u8, Ordering::Relaxed);
        true
    } else {
        BUILT_WITHOUT.store(true, Ordering::Relaxed);
        false
    }
}

/// A job type a worker of this process can run.
pub(crate) fn note_job(name: &'static str) {
    if is_on() {
        let mut jobs = JOBS.lock().unwrap_or_else(PoisonError::into_inner);
        if !jobs.contains(&name) {
            jobs.push(name);
        }
    }
}

/// Work that is being observed. Dropped without [`Watch::finish`] it panicked
/// or was cut off.
pub(crate) struct Watch {
    span: Span,
    ended: bool,
}

impl Watch {
    pub(crate) fn finish(mut self, end: &End) {
        self.end(end);
    }

    fn end(&mut self, end: &End) {
        if !std::mem::replace(&mut self.ended, true) {
            ask(|observer| observer.end(&self.span, end));
        }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.end(&if std::thread::panicking() {
            End::Panicked
        } else {
            End::Cancelled
        });
    }
}

/// `None` without an observer, or when it leaves this work out.
pub(crate) fn begin(work: &Work<'_>) -> Option<Watch> {
    let span = ask(|observer| observer.begin(work))?;
    // Not `then_some`: a `Watch` that is made and dropped says "cancelled".
    (!span.is_disabled()).then(|| Watch { span, ended: false })
}

/// Run `work` under `watch`; `end` says how it went. Without one it is the
/// plain call. A closure, so `work` starts inside its span.
pub(crate) async fn watched<F: Future>(
    watch: Option<Watch>,
    work: impl FnOnce() -> F,
    end: impl FnOnce(&F::Output) -> End,
) -> F::Output {
    let Some(watch) = watch else {
        return work().await;
    };
    let span = watch.span.clone();
    let out = async { work().await }.instrument(span).await;
    watch.finish(&end(&out));
    out
}

/// Where the running code is, for a job it queues.
pub(crate) fn link() -> Option<TraceLink> {
    ask(|observer| observer.link())?
}

/// The app's own `router`, observed. Each router goes through here once.
#[cfg(feature = "_axum")]
pub(crate) fn routes(router: axum::Router) -> axum::Router {
    if !wants(Part::Routes) {
        return router;
    }
    ask(|observer| observer.routes(router.clone())).unwrap_or(router)
}

/// When the server or the workers start: what is observed, or that nobody
/// listens although a collector is named. Each is said once.
pub(crate) fn announce() {
    static WARNED: AtomicBool = AtomicBool::new(false);
    static SAID: Mutex<Option<(u8, String)>> = Mutex::new(None);
    if !is_on() {
        if let Some(name) = names_a_collector(|name| std::env::var(name).ok()) {
            if !WARNED.swap(true, Ordering::Relaxed) {
                tracing::warn!(
                    target: "rustango::observe",
                    "{name} is set, but nothing is traced: add the crate `rustango-telemetry` and call `rustango_telemetry::init()` first in `main`"
                );
            }
        }
        return;
    }
    if ask(|observer| observer.is_tracing()) == Some(false) {
        return;
    }
    let parts = PARTS.load(Ordering::Relaxed);
    let jobs = JOBS.lock().unwrap_or_else(PoisonError::into_inner);
    let jobs = if jobs.is_empty() {
        "none".to_owned()
    } else {
        jobs.join(",")
    };
    let now = Some((parts, jobs.clone()));
    // A queue the app starts itself may run before its routes are there.
    if std::mem::replace(
        &mut *SAID.lock().unwrap_or_else(PoisonError::into_inner),
        now.clone(),
    ) == now
    {
        return;
    }
    let has = |part: Part| parts & part as u8 != 0;
    tracing::info!(
        target: "rustango::observe",
        routes = has(Part::Routes), jobs, mail = has(Part::Mail),
        cache = has(Part::Cache), disks = has(Part::Disks),
        "traced"
    );
}

/// The variable of OpenTelemetry that asks for an export: the common address, or
/// that of one signal.
fn names_a_collector(var: impl Fn(&str) -> Option<String>) -> Option<&'static str> {
    if var("OTEL_SDK_DISABLED").is_some_and(|v| v.trim().eq_ignore_ascii_case("true")) {
        return None;
    }
    [
        "OTEL_EXPORTER_OTLP_ENDPOINT",
        "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
        "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
        "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT",
    ]
    .into_iter()
    .find(|name| var(name).is_some_and(|address| !address.trim().is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_link_is_short_and_visible() {
        let longest = "a".repeat(TraceLink::MAX);
        assert_eq!(TraceLink::new(&longest).unwrap().as_str(), longest);
        for bad in ["", "a b", "a\n", "é", &"a".repeat(TraceLink::MAX + 1)] {
            assert!(TraceLink::new(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn a_collector_is_named_by_an_address_unless_the_sdk_is_off() {
        let env = |set: &'static str, address: &'static str, off: &'static str| {
            names_a_collector(move |name| match name {
                "OTEL_SDK_DISABLED" => Some(off.to_owned()),
                _ => (name == set).then(|| address.to_owned()),
            })
        };
        for signal in ["", "TRACES_", "METRICS_", "LOGS_"] {
            let name = format!("OTEL_EXPORTER_OTLP_{signal}ENDPOINT");
            let name: &'static str = name.leak();
            assert_eq!(env(name, "http://localhost:4318", ""), Some(name));
            assert_eq!(env(name, "http://localhost:4318", "TRUE"), None);
            assert_eq!(env(name, " ", ""), None);
        }
        assert_eq!(names_a_collector(|_| None), None);
    }
}
