//! App code that runs inside a ViewSet's write, and what it may do there.

use std::any::Any;
use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::request::Parts;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};

use super::links::SentLinks;
use super::{json_error, json_server_error, write_failure, ViewSet, WriteAction};
use crate::core::{Column, Model, ModelSchema, SelectQuery, SqlValue, UserId};
use crate::http::api_errors::ApiError;
use crate::sql::{AfterCommit, DecodeModel, ExecError, PoolTx};

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
pub(super) type Values = Vec<(&'static str, SqlValue)>;

/// How long the hooks of one write may take unless [`ViewSet::hook_timeout`]
/// says otherwise: they hold a connection and a locked row.
const DEFAULT_HOOK_TIMEOUT: Duration = Duration::from_secs(10);

/// Your code around every create, update and delete of a ViewSet, in the
/// same transaction as the row. Set it with [`ViewSet::write_hooks`].
///
/// Each method does nothing until you write it. An `Err` undoes the whole
/// write. Keep slow network calls out: a hook holds the row's lock.
///
/// ```no_run
/// # use rustango::api::viewset::{HookError, WriteCtx, WriteHooks};
/// # #[derive(rustango::Model)] #[rustango(table = "post")]
/// # pub struct Post {
/// #     #[rustango(primary_key)] pub id: rustango::sql::Auto<i64>,
/// #     #[rustango(max_length = 80)] pub title: String,
/// #     #[rustango(max_length = 80)] pub slug: String,
/// # }
/// # fn slugify(s: &str) -> String { s.to_lowercase().replace(' ', "-") }
/// struct PostHooks;
///
/// impl WriteHooks for PostHooks {
///     type Model = Post;
///
///     async fn before_save(&self, ctx: &mut WriteCtx<'_, Post>) -> Result<(), HookError> {
///         if let Some(title) = ctx.get(Post::title)? {
///             ctx.set(Post::slug, slugify(&title))?;
///         }
///         Ok(())
///     }
/// }
/// # fn main() {}
/// ```
pub trait WriteHooks: Send + Sync + 'static {
    /// The model of the ViewSet these hooks belong to.
    type Model: Model + DecodeModel;

    /// Before an INSERT or UPDATE: the body passed every check, and
    /// [`WriteCtx::set`] can still change what is stored.
    fn before_save(
        &self,
        ctx: &mut WriteCtx<'_, Self::Model>,
    ) -> impl Future<Output = Result<(), HookError>> + Send {
        let _ = ctx;
        async { Ok(()) }
    }

    /// After the INSERT or UPDATE, before its commit; [`WriteCtx::key`] is set.
    fn after_save(
        &self,
        ctx: &mut WriteCtx<'_, Self::Model>,
    ) -> impl Future<Output = Result<(), HookError>> + Send {
        let _ = ctx;
        async { Ok(()) }
    }

    /// Before a delete or soft delete, once the caller may make it.
    fn before_delete(
        &self,
        ctx: &mut WriteCtx<'_, Self::Model>,
    ) -> impl Future<Output = Result<(), HookError>> + Send {
        let _ = ctx;
        async { Ok(()) }
    }

    /// After the delete, before its commit.
    fn after_delete(
        &self,
        ctx: &mut WriteCtx<'_, Self::Model>,
    ) -> impl Future<Output = Result<(), HookError>> + Send {
        let _ = ctx;
        async { Ok(()) }
    }

    /// A bulk delete named `keys` the caller cannot reach: gone, or hidden.
    /// [`OnMissing::Stop`], the default, deletes nothing and answers `404`;
    /// [`OnMissing::Skip`] deletes the rest and lists `keys` in the answer.
    fn missing_on_bulk_delete(
        &self,
        ctx: &mut WriteCtx<'_, Self::Model>,
        keys: &[SqlValue],
    ) -> impl Future<Output = Result<OnMissing, HookError>> + Send {
        let _ = (ctx, keys);
        async { Ok(OnMissing::Stop) }
    }
}

/// What a bulk delete does when some keys name no row the caller reaches.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum OnMissing {
    /// Delete nothing; answer `404`.
    #[default]
    Stop,
    /// Delete the rows found; answer `200` with `deleted` and `missing`.
    Skip,
}

/// Why a hook stops the write. `?` makes one from an [`ApiError`], an
/// [`ExecError`] or the field errors of a form.
#[derive(Debug)]
#[non_exhaustive]
pub enum HookError {
    /// Sent to the client as it is.
    Api(ApiError),
    /// A failed query. A deadlock runs the whole write once more, another
    /// lost conflict is a `503`, anything else a logged `500`.
    Db(ExecError),
    /// A column a hook may not read or set: a bug in the hook, a logged `500`.
    Column(String),
}
crate::sql::retry_error!(HookError, [Db]);

impl std::fmt::Display for HookError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Api(e) => e.fmt(f),
            Self::Db(e) => e.fmt(f),
            Self::Column(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for HookError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Api(e) => Some(e),
            Self::Db(e) => Some(e),
            Self::Column(_) => None,
        }
    }
}

impl From<ApiError> for HookError {
    fn from(e: ApiError) -> Self {
        Self::Api(e)
    }
}

impl From<ExecError> for HookError {
    fn from(e: ExecError) -> Self {
        Self::Db(e)
    }
}

/// A `422` with the errors by field, as a serializer answers.
impl From<crate::forms::FormErrors> for HookError {
    fn from(errs: crate::forms::FormErrors) -> Self {
        Self::Api(
            ApiError::validation("invalid input").with_details(super::form_errors_details(&errs)),
        )
    }
}

/// One write, as its hooks see it.
pub struct WriteCtx<'a, M> {
    call: Call<'a>,
    model: PhantomData<fn() -> M>,
}

impl<'a, M: Model> WriteCtx<'a, M> {
    /// The stored row, locked, as it was before this write; `None` on a create.
    #[must_use]
    pub fn old(&self) -> Option<&'a M> {
        self.call.old.and_then(|row| row.downcast_ref::<M>())
    }

    /// The row's primary key; `None` on a create until the row is written.
    #[must_use]
    pub fn key(&self) -> Option<&'a SqlValue> {
        self.call.key
    }

    /// The value this write stores in `column`; `None` when it leaves the
    /// column alone.
    ///
    /// # Errors
    /// [`HookError::Column`] when the value does not read as the column's type.
    pub fn get<C>(&self, column: C) -> Result<Option<C::Value>, HookError>
    where
        C: Column<Model = M>,
        C::Value: serde::de::DeserializeOwned,
    {
        let _ = column;
        let Some((_, v)) = self.call.values.iter().find(|(c, _)| *c == C::COLUMN) else {
            return Ok(None);
        };
        v.clone()
            .into_json()
            .and_then(|json| serde_json::from_value(json).ok())
            .map(Some)
            .ok_or_else(|| HookError::Column(format!("`{}` does not read back", C::NAME)))
    }

    /// Store `value` in `column`, also one the API does not show. The field's
    /// rules and the check of a foreign key run on it afterwards.
    ///
    /// # Errors
    /// [`HookError::Column`] outside `before_save`, and for a column no hook
    /// may set: one a filter backend sets, a credential, the soft-delete
    /// column, a superuser-only or generated one, the key of a stored row.
    pub fn set<C>(&mut self, column: C, value: impl Into<C::Value>) -> Result<(), HookError>
    where
        C: Column<Model = M>,
    {
        let _ = column;
        let refuse = |why: &str| Err(HookError::Column(format!("set(`{}`): {why}", C::NAME)));
        if !self.call.settable {
            return refuse("only before_save can change what is stored");
        }
        if let Some((_, why)) = self.call.locked.iter().find(|(c, _)| *c == C::COLUMN) {
            return refuse(why);
        }
        let value = value.into().into();
        match self.call.values.iter_mut().find(|(c, _)| *c == C::COLUMN) {
            Some((_, v)) => *v = value,
            None => self.call.values.push((C::COLUMN, value)),
        }
        Ok(())
    }

    /// The keys the body sent for the `many(writable)` relation `name`, each
    /// once; `None` when this write leaves its links alone. The ones stored
    /// for targets the caller cannot see stay, and are not listed.
    #[must_use]
    pub fn links(&self, name: &str) -> Option<&'a [SqlValue]> {
        let sent = self.call.links.iter().find(|l| l.relation == name)?;
        Some(&sent.keys)
    }

    /// The write's transaction: a query on it commits or rolls back with the
    /// row. A query on a pool would wait for the locks this write holds.
    pub fn tx(&mut self) -> &mut PoolTx<'static> {
        self.call.tx
    }

    /// The request without its body.
    #[must_use]
    pub fn parts(&self) -> &'a Parts {
        self.call.parts
    }

    /// The signed-in user of this API's tenant; `None` for an anonymous one.
    #[must_use]
    pub fn user_id(&self) -> Option<UserId> {
        self.call.caller.user_id
    }

    /// Whether that user is a superuser.
    #[must_use]
    pub fn is_superuser(&self) -> bool {
        self.call.caller.superuser
    }

    /// Run `work` once the write is committed, such as sending a mail. The
    /// answer waits for it. It is dropped when the write rolls back, and waits
    /// for the outer commit inside an open [`atomic`](crate::sql::atomic())
    /// block. A failure is logged; the row stays saved.
    pub fn after_commit<F, Err>(&mut self, work: F)
    where
        F: Future<Output = Result<(), Err>> + Send + 'static,
        Err: std::fmt::Display + 'static,
    {
        let table = M::SCHEMA.table;
        self.call.after.push(Box::pin(async move {
            if let Err(e) = work.await {
                tracing::error!(target: "rustango::viewset", table, error = %e, "after_commit failed");
            }
        }));
    }
}

/// The signed-in caller, read before the write began.
#[derive(Clone, Copy, Default)]
pub(crate) struct HookCaller {
    pub(crate) user_id: Option<UserId>,
    pub(crate) superuser: bool,
}

/// What one hook call works on.
pub(super) struct Call<'a> {
    pub(super) parts: &'a Parts,
    pub(super) caller: HookCaller,
    /// The columns no hook may set, and why.
    pub(super) locked: &'a [(&'static str, &'static str)],
    pub(super) old: Option<&'a StoredRow>,
    pub(super) key: Option<&'a SqlValue>,
    pub(super) links: &'a [SentLinks],
    pub(super) values: &'a mut Values,
    pub(super) settable: bool,
    pub(super) tx: &'a mut PoolTx<'static>,
    pub(super) after: &'a mut Vec<AfterCommit>,
}

/// A model row whose type only its [`HookBridge`] knows.
pub(super) type StoredRow = dyn Any + Send + Sync;

#[derive(Clone, Copy)]
pub(super) enum Event {
    BeforeSave,
    AfterSave,
    BeforeDelete,
    AfterDelete,
}

/// [`WriteHooks`] without its model type.
pub(super) trait HookBridge: Send + Sync {
    fn schema(&self) -> &'static ModelSchema;

    fn load<'a>(
        &'a self,
        tx: &'a mut PoolTx<'static>,
        q: &'a SelectQuery,
    ) -> BoxFuture<'a, Result<Option<Box<StoredRow>>, ExecError>>;

    fn call<'a>(&'a self, event: Event, call: Call<'a>) -> BoxFuture<'a, Result<(), HookError>>;

    fn missing<'a>(
        &'a self,
        call: Call<'a>,
        keys: &'a [SqlValue],
    ) -> BoxFuture<'a, Result<OnMissing, HookError>>;
}

struct Typed<H>(H);

impl<H: WriteHooks> HookBridge for Typed<H> {
    fn schema(&self) -> &'static ModelSchema {
        <H::Model as Model>::SCHEMA
    }

    fn load<'a>(
        &'a self,
        tx: &'a mut PoolTx<'static>,
        q: &'a SelectQuery,
    ) -> BoxFuture<'a, Result<Option<Box<StoredRow>>, ExecError>> {
        Box::pin(async move {
            let rows = crate::sql::select_rows_tx_with_related::<H::Model>(q, tx).await?;
            Ok(rows
                .into_iter()
                .next()
                .map(|m| Box::new(m) as Box<StoredRow>))
        })
    }

    fn call<'a>(&'a self, event: Event, call: Call<'a>) -> BoxFuture<'a, Result<(), HookError>> {
        Box::pin(async move {
            let mut ctx = WriteCtx::<H::Model> {
                call,
                model: PhantomData,
            };
            match event {
                Event::BeforeSave => self.0.before_save(&mut ctx).await,
                Event::AfterSave => self.0.after_save(&mut ctx).await,
                Event::BeforeDelete => self.0.before_delete(&mut ctx).await,
                Event::AfterDelete => self.0.after_delete(&mut ctx).await,
            }
        })
    }

    fn missing<'a>(
        &'a self,
        call: Call<'a>,
        keys: &'a [SqlValue],
    ) -> BoxFuture<'a, Result<OnMissing, HookError>> {
        Box::pin(async move {
            let mut ctx = WriteCtx::<H::Model> {
                call,
                model: PhantomData,
            };
            self.0.missing_on_bulk_delete(&mut ctx, keys).await
        })
    }
}

/// The hooks of a ViewSet and how long one write's may take.
#[derive(Clone)]
pub(super) struct Hooked {
    pub(super) bridge: Option<Arc<dyn HookBridge>>,
    pub(super) limit: Duration,
}

impl Default for Hooked {
    fn default() -> Self {
        Self {
            bridge: None,
            limit: DEFAULT_HOOK_TIMEOUT,
        }
    }
}

impl ViewSet {
    /// Run `hooks` around every create, update and delete, in the write's
    /// transaction, after the framework's own checks. What they store is
    /// checked again before the commit. Setting it twice keeps the last.
    ///
    /// # Panics
    /// At mount, when the hooks are for another model, or the model is
    /// audited by a recorder that cannot run in a transaction.
    #[must_use]
    pub fn write_hooks(mut self, hooks: impl WriteHooks) -> Self {
        self.hooked.bridge = Some(Arc::new(Typed(hooks)));
        self
    }

    /// The longest the hooks and `validate_in` checks of one write may take
    /// together, 10 seconds by default. Past it the write is rolled back and
    /// answers `503`.
    ///
    /// # Panics
    /// If `limit` is zero.
    #[must_use]
    pub fn hook_timeout(mut self, limit: Duration) -> Self {
        assert!(
            !limit.is_zero(),
            "ViewSet `{}`: hook_timeout(0) would refuse every write",
            self.schema.table
        );
        self.hooked.limit = limit;
        self
    }

    /// Whether a write of this kind runs app code, or stores links, in its
    /// transaction.
    pub(super) fn runs_in_tx(&self, kind: crate::core::WriteKind) -> bool {
        self.hooked.bridge.is_some()
            || self
                .serializers
                .write(kind)
                .is_some_and(|b| b.checks_in_tx() || !b.link_fields().is_empty())
    }

    /// App code needs the write in one transaction, its audit entry included.
    pub(super) fn assert_hooks_fit(&self) {
        use crate::core::WriteKind;
        let table = self.schema.table;
        if let Some(bridge) = &self.hooked.bridge {
            let theirs = bridge.schema();
            assert!(
                theirs.table == table && theirs.name == self.schema.name,
                "ViewSet `{table}`: write_hooks are for `{}`; set their `type Model` to this model",
                theirs.table
            );
        }
        let updates = self.mounts(WriteAction::Update) && self.runs_in_tx(WriteKind::Update);
        let deletes = self.mounts(WriteAction::Destroy) && self.hooked.bridge.is_some();
        if let Some(needs) = crate::orm::audit::outside_tx(self.schema, updates, deletes) {
            panic!(
                "ViewSet `{table}`: its audit entry for {needs} is written outside the \
                 transaction, so write_hooks, validate_in and many(writable) cannot undo it. \
                 Derive the model with #[rustango(audit(..))], or drop them"
            );
        }
    }
}

/// Why an attempt at a write ended without a saved row.
pub(super) enum Failed {
    Answer(Response),
    /// The database broke a deadlock by undoing this write: worth one repeat.
    Deadlock(Response),
    /// App code ran out of time, maybe in a query: its connection may be
    /// busy, so the answer does not wait for the rollback.
    TimedOut,
}

impl From<Response> for Failed {
    fn from(resp: Response) -> Self {
        Self::Answer(resp)
    }
}

impl Failed {
    /// A failed statement of the write itself.
    pub(super) fn write(context: &str, e: &ExecError, entry: Option<usize>) -> Self {
        let (status, msg) = write_failure(context, e);
        let resp = json_error(status, &prefixed(entry, &msg));
        if e.is_deadlock() {
            Self::Deadlock(resp)
        } else {
            Self::Answer(resp)
        }
    }

    /// A failed read or app query: the client's doing only as a lost conflict.
    pub(super) fn query(context: &str, e: &ExecError) -> Self {
        if e.is_transient() {
            return Self::write(context, e, None);
        }
        Self::Answer(json_server_error(context, e))
    }

    /// A failed read of a write: as [`Self::query`] with app code in it, and
    /// the `500` it always was without.
    pub(super) fn read(hooked: bool, context: &str, e: &ExecError) -> Self {
        if hooked {
            Self::query(context, e)
        } else {
            Self::Answer(json_server_error(context, e))
        }
    }

    pub(super) fn into_response(self) -> Response {
        match self {
            Self::Answer(r) | Self::Deadlock(r) => r,
            Self::TimedOut => {
                tracing::error!(target: "rustango::viewset", "write hooks ran past their time limit");
                json_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "the write took too long, try again",
                )
            }
        }
    }
}

impl From<HookError> for Failed {
    fn from(e: HookError) -> Self {
        match e {
            HookError::Api(e) => Self::Answer(e.into_response()),
            HookError::Db(e) => Self::query("viewset::write_hooks", &e),
            HookError::Column(msg) => Self::Answer(json_server_error("viewset::write_hooks", &msg)),
        }
    }
}

/// `bulk entry 3: msg`, or `msg` for a single write.
pub(super) fn prefixed(entry: Option<usize>, msg: &str) -> String {
    entry.map_or_else(|| msg.to_owned(), |i| format!("bulk entry {i}: {msg}"))
}

/// The time one attempt's app code has left.
pub(super) struct Budget(Duration);

impl Budget {
    pub(super) fn new(limit: Duration) -> Self {
        Self(limit)
    }

    pub(super) async fn run<T>(
        &mut self,
        work: impl Future<Output = Result<T, HookError>>,
    ) -> Result<T, Failed> {
        let began = Instant::now();
        let done = tokio::time::timeout(self.0, work).await;
        self.0 = self.0.saturating_sub(began.elapsed());
        done.map_err(|_| Failed::TimedOut)?.map_err(Failed::from)
    }
}
