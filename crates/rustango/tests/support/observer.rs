//! An observer that keeps what it hears. There is one per process, so each
//! test holds [`listen`]'s guard.

#[cfg(feature = "_axum")]
use axum::Router;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use rustango::observe::{self, End, Observer, TenantLabel, TraceLink, Work};
use tracing::Span;

/// One piece of work, in the order they began.
#[derive(Clone, Debug)]
pub struct Heard {
    pub what: String,
    pub sender: Option<String>,
    pub tenant: Option<TenantLabel>,
    pub end: Option<End>,
    span: tracing::Id,
}

static HEARD: Mutex<Vec<Heard>> = Mutex::new(Vec::new());
/// Routers that went through [`Observer::routes`].
static ROUTERS: Mutex<usize> = Mutex::new(0);

pub struct Recorder;

impl Observer for Recorder {
    fn begin(&self, work: &Work<'_>) -> Span {
        let (what, sender, tenant) = match *work {
            Work::Job {
                name,
                attempt,
                sender,
                tenant,
                ..
            } => (format!("job {name} #{attempt}"), sender, tenant),
            Work::Cache { op, .. } => (format!("cache {op}"), None, None),
            Work::Storage { op, .. } => (format!("storage {op}"), None, None),
            Work::Email { bytes, .. } => (format!("email {bytes}"), None, None),
            Work::Task { name, .. } => (format!("task {name}"), None, None),
            _ => panic!("new work: {work:?}"),
        };
        let span = tracing::info_span!("work");
        HEARD.lock().unwrap().push(Heard {
            what,
            sender: sender.map(|s| s.as_str().to_owned()),
            tenant: tenant.cloned(),
            end: None,
            span: span.id().expect("a subscriber takes it"),
        });
        span
    }

    fn end(&self, span: &Span, end: &End) {
        let mut heard = HEARD.lock().unwrap();
        let of = |h: &&mut Heard| Some(&h.span) == span.id().as_ref();
        let work = heard.iter_mut().find(of).expect("it began");
        assert!(work.end.is_none(), "ended twice: {work:?}");
        work.end = Some(*end);
    }

    /// The name of the span the code runs in.
    fn link(&self) -> Option<TraceLink> {
        TraceLink::new(Span::current().metadata()?.name())
    }

    #[cfg(feature = "_axum")]
    fn routes(&self, router: Router) -> Router {
        *ROUTERS.lock().unwrap() += 1;
        router
    }
}

/// Install the recorder once, and forget what it heard before.
pub async fn listen() -> tokio::sync::MutexGuard<'static, ()> {
    static ONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    static ON: OnceLock<()> = OnceLock::new();
    let one = ONE.lock().await;
    ON.get_or_init(|| {
        tracing::subscriber::set_global_default(tracing_subscriber::registry()).unwrap();
        observe::install(Recorder).unwrap();
    });
    HEARD.lock().unwrap().clear();
    *ROUTERS.lock().unwrap() = 0;
    one
}

pub fn heard() -> Vec<Heard> {
    HEARD.lock().unwrap().clone()
}

pub fn routers() -> usize {
    *ROUTERS.lock().unwrap()
}

/// `what` of each piece of work that is over.
pub fn over() -> Vec<String> {
    let over = heard().into_iter().filter(|h| h.end.is_some());
    over.map(|h| h.what).collect()
}

pub async fn until(what: &str, done: impl Fn() -> bool) {
    for _ in 0..1000 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("never: {what}: {:?}", heard());
}
