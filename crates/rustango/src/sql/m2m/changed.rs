//! The `m2m_changed` payload and the hook [`super::M2MManager`] sends it
//! through. `orm::signals::m2m` re-exports the types and installs the hook
//! when the first receiver connects, so the ORM never names the signals layer.

use crate::core::SqlValue;
use crate::sql::{executor, Pool};
use std::sync::OnceLock;

use futures_util::future::BoxFuture;

/// Which change caused the signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum M2mAction {
    /// One destination added, through `M2MManager::add_pool`.
    Add,
    /// One destination removed, through `M2MManager::remove_pool`.
    Remove,
    /// The whole set replaced, through `M2MManager::set`.
    Set,
    /// Every destination removed, through `M2MManager::clear`.
    Clear,
}

/// What an `m2m_changed` receiver gets. Build one with [`Self::new`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct M2mChangedContext {
    pub action: M2mAction,
    /// Name of the junction table, such as `"post_tags"`.
    pub through: &'static str,
    /// The column pointing at the source model. It tells relations
    /// apart when one junction table holds several.
    pub src_col: &'static str,
    /// The column pointing at the target model.
    pub dst_col: &'static str,
    /// Primary key of the source row that changed, as bound.
    pub src_pk: SqlValue,
    /// The destination keys involved, as bound. One id for `Add`
    /// and `Remove`, the new set for `Set`, and empty for `Clear`.
    pub dst_pks: Vec<SqlValue>,
    /// The owner's content type id for a generic M2M; `None` otherwise.
    pub content_type_id: Option<i64>,
    /// Keys newly linked: the id for `Add`, the new ones for `Set`.
    /// Empty for a `Set` whose old keys could not be read.
    pub added: Vec<SqlValue>,
    /// Keys unlinked: the id for `Remove`, the dropped ones for `Set`.
    /// Empty for `Clear`, and for a `Set` whose old keys could not be read.
    pub removed: Vec<SqlValue>,
}

impl M2mChangedContext {
    /// A context with no content type and an empty added/removed diff.
    #[must_use]
    pub fn new(
        action: M2mAction,
        through: &'static str,
        src_col: &'static str,
        dst_col: &'static str,
        src_pk: SqlValue,
        dst_pks: Vec<SqlValue>,
    ) -> Self {
        Self {
            action,
            through,
            src_col,
            dst_col,
            src_pk,
            dst_pks,
            content_type_id: None,
            added: Vec::new(),
            removed: Vec::new(),
        }
    }

    /// Set the generic owner's content type id.
    #[must_use]
    pub fn with_content_type(mut self, id: i64) -> Self {
        self.content_type_id = Some(id);
        self
    }

    /// Set the keys linked and unlinked by this change.
    #[must_use]
    pub fn with_diff(mut self, added: Vec<SqlValue>, removed: Vec<SqlValue>) -> Self {
        self.added = added;
        self.removed = removed;
        self
    }
}

/// Sends one `m2m_changed`; `None` when no receiver listens or signals are off.
pub(crate) type ChangedHook = fn(M2mChangedContext) -> Option<BoxFuture<'static, ()>>;

static HOOK: OnceLock<ChangedHook> = OnceLock::new();

/// Install the sender. Later calls keep the first one.
pub(crate) fn install(hook: ChangedHook) {
    let _ = HOOK.set(hook);
}

/// The send of the context `make` builds, for after the commit; `None` when
/// no receiver ever connected: `make` does not run.
pub(super) fn send(make: impl FnOnce() -> M2mChangedContext) -> Option<BoxFuture<'static, ()>> {
    HOOK.get().and_then(|hook| hook(make()))
}

/// Send the context `make` builds once the write on `pool` is committed: at
/// the commit of the [`atomic`](crate::sql::atomic) block around it, or now.
pub(super) async fn emit(pool: &Pool, make: impl FnOnce() -> M2mChangedContext) {
    if let Some(send) = send(make) {
        executor::run_when_committed(pool, send).await;
    }
}
