//! Context that follows work off the request thread.
//!
//! `tokio::spawn` does not inherit `tokio::task_local!`, so a job runs
//! with none of the ambient context its caller had. An audit row written
//! from a job records `system` — so "who deleted this customer?" is a
//! dead end whenever a job did it.
//!
//! ## An explicit list, not every task-local
//!
//! It copies the task-locals named below, and only those. Declaring a
//! new `task_local!` does not opt it in.
//!
//! | task-local | copied? | why |
//! |---|---|---|
//! | `audit::AUDIT_SOURCE` (+ its tenant binding) | yes | who triggered the work |
//! | `ACTIVE_TZ` (the `i18n::timezone` override) | yes | a formatting preference |
//! | `sql::schema_alias::AMBIENT` | yes | the tenant's aliased schema names |
//! | `sql::executor::atomic::BLOCK` | **no** | the caller's live transaction and its on-commit queue |
//! | `signals::SUPPRESS_SIGNALS` | **no** | `save_quietly` must not silence a job days later |
//! | `admin::session::CURRENT_SESSION`, `CURRENT_CSRF_TOKEN` | **no** | belong to one request |
//! | `tenant_log::TENANT` | **no** | a log label for one request |
//! | the trace ([`crate::observe`]) | only by the job queues | a run links to its sender; a tick or a spawned task has none |
//!
//! A value that was never set is not copied as a default: the work sees
//! "no scope", exactly as its caller did.
//!
//! A source set by the tenant admin (or `audit::with_tenant_source`) names a user of that tenant, so it
//! is recorded only where writes are known to go there (a
//! `tenancy::with_tenant` or `for_each_tenant` pass over it); elsewhere,
//! the registry included, it reads as `system`.
//!
//! ## Where it is carried
//!
//! - `jobs::InMemoryJobQueue` captures at `dispatch`.
//! - `scheduler::Scheduler` captures at `every()`: a tick has no caller,
//!   so registration is the hand-off.
//! - `jobs::pg::PgJobQueue` stores it in `rustango_jobs.context` at
//!   `dispatch`. A table without that column (a hand-written migration
//!   not yet updated) runs jobs with no context, as before.
//!
//! ## What the source does not tell you
//!
//! A job's audit row names the enqueuer and nothing else, so it reads
//! identically to one written on the request itself. Recording *that*
//! it ran deferred needs its own column rather than a prefix on the
//! token, which would break the exact-match filters that read it: #1385.

use crate::observe::TraceLink;
use crate::orm::audit::{AuditSource, CapturedSource};

tokio::task_local! {
    /// The active timezone for this request / task (`i18n::timezone`).
    /// Not set means no override: render in UTC.
    pub(crate) static ACTIVE_TZ: chrono::FixedOffset;
}

/// The timezone override in force, or `None` when none is: "no override"
/// is not UTC.
pub(crate) fn active_override() -> Option<chrono::FixedOffset> {
    ACTIVE_TZ.try_with(|tz| *tz).ok()
}

/// A snapshot of the ambient context worth carrying into deferred work.
///
/// Capture at the point work is *handed off* (enqueue), not where it
/// runs — a worker is spawned at boot and has no caller.
#[derive(Debug, Clone)]
pub struct TaskContext {
    source: Option<CapturedSource>,
    offset: Option<chrono::FixedOffset>,
    names: Option<crate::sql::SchemaNames>,
    /// Where a job was queued. Only the queues set it, see [`Self::with_trace`].
    #[cfg_attr(not(feature = "jobs"), allow(dead_code))]
    trace: Option<TraceLink>,
}

impl TaskContext {
    /// Snapshot the current task's context.
    #[must_use]
    pub fn capture() -> Self {
        Self {
            source: CapturedSource::capture(),
            offset: active_override(),
            names: crate::sql::schema_alias::ambient_names(),
            trace: None,
        }
    }

    /// This context with the place a job was queued at. Not part of
    /// [`Self::capture`]: a scheduler or a spawned task is no job.
    #[cfg(feature = "jobs")]
    #[must_use]
    pub(crate) fn with_trace(mut self, trace: Option<TraceLink>) -> Self {
        self.trace = trace;
        self
    }

    /// What [`Self::with_trace`] put there.
    #[cfg(feature = "jobs")]
    pub(crate) fn trace(&self) -> Option<&TraceLink> {
        self.trace.as_ref()
    }

    /// The audit source this context carries, if one was set.
    #[must_use]
    pub fn source(&self) -> Option<&AuditSource> {
        self.source.as_ref().map(CapturedSource::source)
    }

    /// Who queued the work, for a page or a record of `tenant` (its slug):
    /// `system` when the source names a user of another tenant.
    #[cfg(feature = "jobs-postgres")]
    pub(crate) fn source_token(&self, tenant: Option<&str>) -> Option<String> {
        let source = self.source.as_ref()?;
        Some(match source.tenant() {
            Some(of) if Some(of) != tenant => AuditSource::System.as_token(),
            _ => source.source().as_token(),
        })
    }

    /// This context for work that runs on `pool`: a tagged tenant or
    /// registry pool's alias names replace the captured ones.
    #[cfg(feature = "jobs-postgres")]
    #[must_use]
    pub(crate) fn on_pool(mut self, pool: &crate::sql::Pool) -> Self {
        if let Some(names) = crate::sql::schema_alias::tagged_names(pool) {
            self.names = Some(names);
        }
        self
    }

    /// The stored form for a queue whose envelope is a row; `None`
    /// when nothing was set, so the column stays NULL.
    #[cfg(feature = "jobs-postgres")]
    pub(crate) fn to_stored(&self) -> Option<serde_json::Value> {
        let schema_tenant = self
            .names
            .as_ref()
            .and_then(|n| n.tenant().map(str::to_owned));
        if self.source.is_none()
            && self.offset.is_none()
            && schema_tenant.is_none()
            && self.trace.is_none()
        {
            return None;
        }
        let stored = Stored {
            source: self.source.as_ref().map(|s| StoredSource::from(s.source())),
            tenant: self
                .source
                .as_ref()
                .and_then(|s| s.tenant().map(str::to_owned)),
            offset: self.offset.map(|o| o.local_minus_utc()),
            schema_tenant,
            trace: self.trace.as_ref().map(|t| t.as_str().into()),
        };
        serde_json::to_value(stored).ok()
    }

    /// Read back [`Self::to_stored`]. Anything unreadable gives the
    /// empty context: the job runs as `system`, never as a guess.
    #[cfg(feature = "jobs-postgres")]
    pub(crate) fn from_stored(value: Option<serde_json::Value>) -> Self {
        let empty = Self {
            source: None,
            offset: None,
            names: None,
            trace: None,
        };
        let Some(value) = value else { return empty };
        let Ok(stored) = serde_json::from_value::<Stored>(value) else {
            tracing::warn!(target: "rustango::jobs", "unreadable job context; running as system");
            return empty;
        };
        Self {
            source: stored
                .source
                .map(|s| CapturedSource::from_parts(s.into(), stored.tenant)),
            offset: stored.offset.and_then(chrono::FixedOffset::east_opt),
            // Resolved again under the rule the worker has now.
            names: stored
                .schema_tenant
                .as_deref()
                .map(crate::sql::schema_alias::names_for_tenant),
            trace: stored
                .trace
                .as_ref()
                .and_then(serde_json::Value::as_str)
                .and_then(TraceLink::new),
        }
    }

    /// Run `fut` with this context installed.
    pub async fn install<F, T>(self, fut: F) -> T
    where
        F: std::future::Future<Output = T>,
    {
        let fut = scoped(&crate::sql::schema_alias::AMBIENT, self.names, fut);
        let fut = async move {
            match self.offset {
                Some(offset) => ACTIVE_TZ.scope(offset, fut).await,
                None => fut.await,
            }
        };
        match self.source {
            Some(source) => source.scope(fut).await,
            None => fut.await,
        }
    }
}

/// Every framework task-local of the running request, for work that
/// finishes the request on another task right after it (an `on_commit`
/// callback, an `outside_atomic` write). Unlike [`TaskContext`] it keeps
/// the request-only ones too; never the `atomic` block.
pub(crate) struct Inherited {
    source: Option<AuditSource>,
    source_tenant: Option<Option<String>>,
    write_tenant: Option<crate::orm::audit::WriteScope>,
    offset: Option<chrono::FixedOffset>,
    names: Option<crate::sql::SchemaNames>,
    #[cfg(feature = "signals")]
    quiet: Option<bool>,
    #[cfg(feature = "_http_layers")]
    tenant_label:
        Option<std::sync::Arc<std::sync::OnceLock<crate::middleware::tenant_log::TenantLabel>>>,
    #[cfg(feature = "config")]
    settings: Option<crate::config::Settings>,
}

fn grab<T: Clone + 'static>(key: &'static tokio::task::LocalKey<T>) -> Option<T> {
    key.try_with(Clone::clone).ok()
}

async fn scoped<T: 'static, F: std::future::Future>(
    key: &'static tokio::task::LocalKey<T>,
    value: Option<T>,
    fut: F,
) -> F::Output {
    match value {
        Some(v) => key.scope(v, fut).await,
        None => fut.await,
    }
}

fn sync_scoped<T: 'static, R>(
    key: &'static tokio::task::LocalKey<T>,
    value: Option<T>,
    f: impl FnOnce() -> R,
) -> R {
    match value {
        Some(v) => key.sync_scope(v, f),
        None => f(),
    }
}

impl Inherited {
    /// Snapshot the running task's framework task-locals.
    pub(crate) fn capture() -> Self {
        Self {
            source: grab(&crate::orm::audit::AUDIT_SOURCE),
            source_tenant: grab(&crate::orm::audit::SOURCE_TENANT),
            write_tenant: grab(&crate::orm::audit::WRITE_TENANT),
            offset: active_override(),
            // A request's names may sit in its slot, not in `AMBIENT`.
            names: crate::sql::schema_alias::ambient_names(),
            #[cfg(feature = "signals")]
            quiet: grab(&crate::orm::signals::SUPPRESS_SIGNALS),
            #[cfg(feature = "_http_layers")]
            tenant_label: grab(&crate::middleware::tenant_log::TENANT),
            #[cfg(feature = "config")]
            settings: grab(&crate::testkit::settings::OVERLAY),
        }
    }

    /// Run `fut` with the snapshot installed.
    pub(crate) async fn scope<F: std::future::Future>(self, fut: F) -> F::Output {
        let fut = scoped(&crate::orm::audit::AUDIT_SOURCE, self.source, fut);
        let fut = scoped(&crate::orm::audit::SOURCE_TENANT, self.source_tenant, fut);
        let fut = scoped(&crate::orm::audit::WRITE_TENANT, self.write_tenant, fut);
        let fut = scoped(&ACTIVE_TZ, self.offset, fut);
        let fut = scoped(&crate::sql::schema_alias::AMBIENT, self.names, fut);
        #[cfg(feature = "signals")]
        let fut = scoped(&crate::orm::signals::SUPPRESS_SIGNALS, self.quiet, fut);
        #[cfg(feature = "_http_layers")]
        let fut = scoped(
            &crate::middleware::tenant_log::TENANT,
            self.tenant_label,
            fut,
        );
        #[cfg(feature = "config")]
        let fut = scoped(&crate::testkit::settings::OVERLAY, self.settings, fut);
        fut.await
    }

    /// [`Self::scope`] for a sync `f`.
    pub(crate) fn sync_scope<R>(self, f: impl FnOnce() -> R) -> R {
        let f = move || sync_scoped(&crate::orm::audit::AUDIT_SOURCE, self.source, f);
        let f = move || sync_scoped(&crate::orm::audit::SOURCE_TENANT, self.source_tenant, f);
        let f = move || sync_scoped(&crate::orm::audit::WRITE_TENANT, self.write_tenant, f);
        let f = move || sync_scoped(&ACTIVE_TZ, self.offset, f);
        let f = move || sync_scoped(&crate::sql::schema_alias::AMBIENT, self.names, f);
        #[cfg(feature = "signals")]
        let f = move || sync_scoped(&crate::orm::signals::SUPPRESS_SIGNALS, self.quiet, f);
        #[cfg(feature = "_http_layers")]
        let f = move || sync_scoped(&crate::middleware::tenant_log::TENANT, self.tenant_label, f);
        #[cfg(feature = "config")]
        let f = move || sync_scoped(&crate::testkit::settings::OVERLAY, self.settings, f);
        f()
    }
}

/// `rustango_jobs.context`. A fixed shape of its own, so changing
/// `AuditSource` cannot silently change what old rows decode to.
/// Stored format: additive; an unreadable value runs the job as `system`.
#[cfg(feature = "jobs-postgres")]
#[derive(serde::Serialize, serde::Deserialize)]
struct Stored {
    source: Option<StoredSource>,
    tenant: Option<String>,
    offset: Option<i32>,
    /// The database name the job's schema names resolve from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    schema_tenant: Option<String>,
    /// Any JSON, so a bad link costs only the link and never the source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    trace: Option<serde_json::Value>,
}

/// Stored format: additive; an unknown kind runs the job as `system`.
#[cfg(feature = "jobs-postgres")]
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum StoredSource {
    System,
    User { id: String },
    Custom { label: String },
}

#[cfg(feature = "jobs-postgres")]
impl From<&AuditSource> for StoredSource {
    fn from(s: &AuditSource) -> Self {
        match s {
            AuditSource::System => Self::System,
            AuditSource::User { id } => Self::User { id: id.clone() },
            AuditSource::Custom(label) => Self::Custom {
                label: label.clone(),
            },
        }
    }
}

#[cfg(feature = "jobs-postgres")]
impl From<StoredSource> for AuditSource {
    fn from(s: StoredSource) -> Self {
        match s {
            StoredSource::System => Self::System,
            StoredSource::User { id } => Self::User { id },
            StoredSource::Custom { label } => Self::Custom(label),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::orm::audit::{current_source, with_source, AuditSource};

    /// Work nobody triggered captures nothing, and installs nothing: no
    /// invented actor, and no explicit UTC override.
    #[tokio::test]
    async fn no_scope_stays_no_scope() {
        let ctx = TaskContext::capture();
        assert!(ctx.source().is_none());
        assert!(ctx.offset.is_none());
        let (token, tz) = ctx
            .install(async { (current_source().as_token(), super::active_override()) })
            .await;
        assert_eq!(token, "system");
        assert_eq!(tz, None);
    }

    #[tokio::test]
    async fn capture_takes_the_active_source() {
        with_source(AuditSource::User { id: "42".into() }, async {
            let ctx = TaskContext::capture();
            assert_eq!(
                ctx.source().map(AuditSource::as_token).as_deref(),
                Some("user:42")
            );
        })
        .await;
    }

    /// A tenant user's id is recorded only on writes known to go to that
    /// tenant; elsewhere it falls back to `system` (#1229).
    #[cfg(feature = "tenancy")]
    #[tokio::test]
    async fn a_tenant_bound_source_stays_in_its_tenant() {
        use crate::orm::audit::{with_tenant_source, writing_to_tenant};
        let ctx = with_tenant_source(AuditSource::User { id: "42".into() }, "a".into(), async {
            assert_eq!(current_source().as_token(), "user:42", "the request itself");
            TaskContext::capture()
        })
        .await;
        let tokens = tokio::spawn(ctx.install(async {
            let unknown = current_source().as_token();
            let in_a =
                writing_to_tenant("a".into(), None, async { current_source().as_token() }).await;
            let in_b =
                writing_to_tenant("b".into(), None, async { current_source().as_token() }).await;
            let explicit = with_source(AuditSource::Custom("cli".into()), async {
                writing_to_tenant("b".into(), None, async { current_source().as_token() }).await
            })
            .await;
            (unknown, in_a, in_b, explicit)
        }))
        .await
        .expect("join");
        assert_eq!(tokens.0, "system", "write target unknown");
        assert_eq!(tokens.1, "user:42");
        assert_eq!(tokens.2, "system", "tenant B must not get A's user id");
        assert_eq!(tokens.3, "cli", "an explicit source is not bound");
    }

    /// A record of tenant B, or of no tenant, must not get tenant A's user id.
    #[cfg(all(feature = "jobs-postgres", feature = "tenancy"))]
    #[tokio::test]
    async fn the_source_token_names_a_user_only_to_its_tenant() {
        use crate::orm::audit::with_tenant_source;
        let user = AuditSource::User { id: "42".into() };
        let ctx = with_tenant_source(user.clone(), "a".into(), async { TaskContext::capture() });
        let ctx = ctx.await;
        assert_eq!(ctx.source_token(Some("a")).as_deref(), Some("user:42"));
        assert_eq!(ctx.source_token(Some("b")).as_deref(), Some("system"));
        assert_eq!(ctx.source_token(None).as_deref(), Some("system"));
        let plain = with_source(user, async { TaskContext::capture() }).await;
        assert_eq!(plain.source_token(Some("b")).as_deref(), Some("user:42"));
        assert_eq!(TaskContext::capture().source_token(None), None);
    }

    /// The stored form keeps source, tenant binding and offset; an
    /// empty context stores NULL and garbage reads back as empty.
    #[cfg(all(feature = "jobs-postgres", feature = "tenancy"))]
    #[tokio::test]
    async fn stored_context_round_trips() {
        use crate::orm::audit::{with_tenant_source, writing_to_tenant};
        let offset = chrono::FixedOffset::east_opt(3 * 3600).unwrap();
        let ctx = with_tenant_source(AuditSource::User { id: "42".into() }, "a".into(), async {
            crate::i18n::timezone::with_offset(offset, async { TaskContext::capture() }).await
        })
        .await;
        let back = TaskContext::from_stored(ctx.to_stored());
        assert_eq!(back.offset, Some(offset));
        let (in_a, in_b) = back
            .install(async {
                (
                    writing_to_tenant("a".into(), None, async { current_source().as_token() })
                        .await,
                    writing_to_tenant("b".into(), None, async { current_source().as_token() })
                        .await,
                )
            })
            .await;
        assert_eq!((in_a.as_str(), in_b.as_str()), ("user:42", "system"));

        assert!(TaskContext::capture().to_stored().is_none());
        let junk = TaskContext::from_stored(Some(serde_json::json!({"source": 7})));
        assert!(junk.source().is_none() && junk.offset.is_none());
    }

    /// The whole point: a spawned task sees the captured context, which
    /// `tokio::spawn` alone would have dropped.
    #[tokio::test]
    async fn context_survives_a_spawn() {
        let ctx = with_source(AuditSource::User { id: "7".into() }, async {
            TaskContext::capture()
        })
        .await;

        let token =
            tokio::spawn(async move { ctx.install(async { current_source().as_token() }).await })
                .await
                .expect("join");

        assert_eq!(token, "user:7");
    }

    /// Without the context, a spawn is exactly the bug this exists for.
    #[tokio::test]
    async fn a_bare_spawn_still_loses_it() {
        let token = with_source(AuditSource::User { id: "9".into() }, async {
            tokio::spawn(async { current_source().as_token() })
                .await
                .expect("join")
        })
        .await;
        assert_eq!(token, "system", "bare spawn should NOT inherit");
    }

    /// A job dispatched from inside a job keeps the original actor, with
    /// no marker accumulating between the hops.
    #[tokio::test]
    async fn chaining_jobs_keeps_the_original_actor() {
        let first = with_source(AuditSource::User { id: "42".into() }, async {
            TaskContext::capture()
        })
        .await;

        let second = first.install(async { TaskContext::capture() }).await;

        assert_eq!(
            second.source().map(AuditSource::as_token).as_deref(),
            Some("user:42")
        );
    }
}
