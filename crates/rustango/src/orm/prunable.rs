//! Model pruning: delete stale rows on a schedule.
//!
//! Long-lived tables fill up with expired sessions, old soft-deletes,
//! aged audit entries and finished jobs. Write a [`Prunable`] impl
//! that returns the queryset of rows to delete, register it with
//! [`register_prunable!`], then run `manage prune` or call
//! [`prune_all`] from cron or a background job.
//!
//! ## Quick start
//!
//! ```ignore
//! use rustango::orm::prunable::Prunable;
//! use rustango::query::QuerySet;
//! use rustango::Model;
//!
//! #[derive(Model)]
//! struct AuditEntry {
//!     #[rustango(primary_key)] id: rustango::Auto<i64>,
//!     created: chrono::DateTime<chrono::Utc>,
//!     // ...
//! }
//!
//! impl Prunable for AuditEntry {
//!     fn prune_queryset() -> QuerySet<Self> {
//!         // Anything older than 30 days is fair game.
//!         let cutoff = chrono::Utc::now() - chrono::Duration::days(30);
//!         QuerySet::<Self>::default().filter("created__lt", cutoff)
//!     }
//! }
//!
//! rustango::register_prunable!(AuditEntry);
//! ```
//!
//! Then run from the CLI:
//!
//! ```text
//! cargo run -- prune                  # delete all registered models
//! cargo run -- prune --model audit_entry      # the table name
//! cargo run -- prune --except sessions
//! cargo run -- prune --pretend        # count matches without deleting
//! cargo run -- prune --batch 5000     # 5000 rows per DELETE
//! ```
//!
//! Without a batch size each model is one `DELETE`, which on a big table
//! holds its locks until it ends. [`PruneOptions::with_batch`](crate::orm::prunable::PruneOptions::with_batch) splits it.
//!
//! Or programmatically from a background job:
//!
//! ```ignore
//! let reports = rustango::orm::prunable::prune_all(
//!     &pool,
//!     &rustango::orm::prunable::PruneOptions::default(),
//! ).await?;
//! for r in reports {
//!     tracing::info!(table = %r.table, rows = r.rows, "pruned");
//! }
//! ```
//!
//! [`Prunable`]: crate::orm::prunable::Prunable
//! [`prune_all`]: crate::orm::prunable::prune_all
//! [`register_prunable!`]: crate::register_prunable

#[cfg(feature = "tenancy")]
use crate::core::ModelScope;
use std::collections::HashSet;
use std::future::Future;
use std::num::NonZeroU32;
use std::ops::ControlFlow;
use std::pin::Pin;

use crate::core::Model;
use crate::query::QuerySet;
use crate::sql::{delete_pool, CounterPool, ExecError, Pool};

/// Boxed future returned by a registered prune or count thunk.
type ResultFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, ExecError>> + Send + 'a>>;

/// Marks a model as prunable and says which rows to delete. Also call
/// [`register_prunable!`](crate::register_prunable) so `manage prune`
/// can find the impl.
///
/// An empty queryset is fine; the run just deletes nothing.
///
/// The queryset is used exactly as you return it. The framework adds
/// no filter of its own, so your cutoff conditions, such as
/// `created < cutoff` or `deleted_at IS NOT NULL`, must be in the
/// impl. A queryset with no filter deletes the whole table.
pub trait Prunable: Model {
    /// The rows to delete. Called once per prune run.
    fn prune_queryset() -> QuerySet<Self>;
}

/// One registration. Build it with [`register_prunable!`].
#[doc(hidden)]
pub struct PrunableEntry {
    /// The model's table name, matched by `--model` and `--except`.
    pub name: &'static str,
    /// Counts the rows `prune` would delete. Used by `--pretend`.
    pub count: fn(&Pool) -> ResultFuture<'_, i64>,
    /// Runs the DELETEs and returns rows affected.
    pub prune: for<'a> fn(&'a Pool, Batches<'a>) -> ResultFuture<'a, u64>,
}

/// How one model is pruned: the batch size, and who hears the rows deleted
/// so far after each batch.
#[doc(hidden)]
pub struct Batches<'a> {
    size: Option<NonZeroU32>,
    after: &'a mut (dyn FnMut(u64) -> ControlFlow<()> + Send),
}

inventory::collect!(PrunableEntry);

/// Count thunk for [`register_prunable!`]. Public only because the
/// macro expands to a reference to it.
#[doc(hidden)]
pub fn __count_thunk<T>(pool: &Pool) -> ResultFuture<'_, i64>
where
    T: Prunable + Send + 'static,
    QuerySet<T>: CounterPool<T>,
{
    Box::pin(async move {
        let stale = T::prune_queryset();
        // What the delete refuses, a dry run must not count.
        stale.clone().compile_delete()?;
        stale.count(pool).await
    })
}

/// Prune thunk for [`register_prunable!`].
#[doc(hidden)]
pub fn __prune_thunk<'a, T>(pool: &'a Pool, batches: Batches<'a>) -> ResultFuture<'a, u64>
where
    T: Prunable + Send + 'static,
{
    Box::pin(async move {
        // Asked once, so rows that go stale meanwhile cannot keep it running.
        let stale = T::prune_queryset();
        let Some(size) = batches.size.map(|n| i64::from(n.get())) else {
            let rows = delete_rows(pool, stale).await?;
            let _ = (batches.after)(rows);
            return Ok(rows);
        };
        // The impl's own `limit` bounds the whole run.
        let mut left = stale.limit_set();
        let mut total = 0;
        while left != Some(0) {
            let take = left.map_or(size, |l| l.min(size));
            // A limited delete is `pk IN (the first rows)`, by primary key.
            let rows = delete_rows(pool, stale.clone().limit(take)).await?;
            let deleted = i64::try_from(rows).unwrap_or(i64::MAX);
            total += rows;
            left = left.map(|l| (l - deleted).max(0));
            if rows > 0 && (batches.after)(total).is_break() {
                break;
            }
            if deleted < take {
                break;
            }
        }
        Ok(total)
    })
}

async fn delete_rows<T: Model>(pool: &Pool, rows: QuerySet<T>) -> Result<u64, ExecError> {
    let query = rows.compile_delete()?;
    // Audited models audit each pruned row.
    match T::__rustango_audited_delete() {
        Some(run) => run(pool, &query).await,
        None => delete_pool(&query, pool).await,
    }
}

/// Register a [`Prunable`] impl so `manage prune`, [`prune_all`] and
/// [`prune_pretend`] can find it. Pass the model type only; the name
/// comes from its table.
///
/// ```ignore
/// rustango::register_prunable!(AuditEntry);
/// ```
#[macro_export]
macro_rules! register_prunable {
    ($t:ty) => {
        $crate::inventory::submit! {
            $crate::orm::prunable::PrunableEntry {
                name: <$t as $crate::core::Model>::SCHEMA.table,
                count: $crate::orm::prunable::__count_thunk::<$t>,
                prune: $crate::orm::prunable::__prune_thunk::<$t>,
            }
        }
    };
}

/// Picks which models a prune run covers, and how it deletes.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct PruneOptions {
    /// Run only these table names. Empty means all of them.
    pub only: Vec<String>,
    /// Always skip these table names. Wins over `only`.
    pub except: Vec<String>,
    /// Delete at most this many rows per statement, by primary key, until no
    /// matching row is left. Each batch commits on its own: requests get
    /// their turn in between, and a stop or an error keeps the batches done.
    /// `None` deletes a model's rows in one statement. Needs a model with one
    /// primary-key column.
    pub batch: Option<NonZeroU32>,
}

with_setters!(PruneOptions {
    with_only => only: Vec<String>,
    with_except => except: Vec<String>,
    with_batch => batch: Option<NonZeroU32>,
});

impl PruneOptions {
    /// `true` when this entry should run.
    fn allows(&self, name: &str) -> bool {
        if self.except.iter().any(|s| s == name) {
            return false;
        }
        if self.only.is_empty() {
            return true;
        }
        self.only.iter().any(|s| s == name)
    }
}

/// One line of a prune report.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PruneReport {
    /// The model's table name.
    pub table: String,
    /// Rows deleted, or rows that would be deleted under
    /// [`prune_pretend`].
    pub rows: u64,
}

/// Delete matching rows for every registered prunable that
/// [`PruneOptions`] allows. Returns one [`PruneReport`] per model that
/// ran. Use [`prune_pretend`] for a dry run.
///
/// Under tenancy, pass a tenant-scoped pool. This prunes only the
/// tenant that `pool` points at, and in schema mode a registry pool
/// reaches only `public`. Loop over tenants with
/// [`crate::tenancy::for_each_tenant`] to cover them all.
///
/// # Errors
///
/// Entries run one after another and the first error stops the loop.
/// Rows deleted before that point stay deleted; [`prune_each_batch`] tells
/// how many.
pub async fn prune_all(pool: &Pool, opts: &PruneOptions) -> Result<Vec<PruneReport>, ExecError> {
    prune_each_batch(pool, opts, |_| ControlFlow::Continue(())).await
}

/// [`prune_all`], calling `after` once a batch is committed, with the
/// model's rows deleted so far. [`ControlFlow::Break`] ends the run there;
/// the reports then hold what it deleted.
///
/// ```no_run
/// # use std::{num::NonZeroU32, ops::ControlFlow, time::{Duration, Instant}};
/// # use rustango::orm::prunable::{prune_each_batch, PruneOptions};
/// # async fn demo(pool: &rustango::sql::Pool) -> Result<(), rustango::sql::ExecError> {
/// // Prune for ten minutes at most; the next run goes on from there.
/// let end = Instant::now() + Duration::from_secs(600);
/// let opts = PruneOptions::default().with_batch(NonZeroU32::new(5000));
/// let reports = prune_each_batch(pool, &opts, |_| match Instant::now() < end {
///     true => ControlFlow::Continue(()),
///     false => ControlFlow::Break(()),
/// })
/// .await?;
/// # drop(reports); Ok(()) }
/// ```
///
/// # Errors
///
/// As [`prune_all`].
pub async fn prune_each_batch<F>(
    pool: &Pool,
    opts: &PruneOptions,
    mut after: F,
) -> Result<Vec<PruneReport>, ExecError>
where
    F: FnMut(&PruneReport) -> ControlFlow<()> + Send,
{
    let mut reports = Vec::new();
    for entry in inventory::iter::<PrunableEntry> {
        if !opts.allows(entry.name) {
            continue;
        }
        let mut report = PruneReport {
            table: entry.name.to_owned(),
            rows: 0,
        };
        let mut stop = false;
        let mut told = |rows| {
            report.rows = rows;
            let next = after(&report);
            stop = next.is_break();
            next
        };
        let batches = Batches {
            size: opts.batch,
            after: &mut told,
        };
        let rows = (entry.prune)(pool, batches).await?;
        report.rows = rows;
        reports.push(report);
        if stop {
            break;
        }
    }
    Ok(reports)
}

/// Dry run of [`prune_all`]: counts the rows instead of deleting
/// them. Use it to preview a prune before you run it for real.
///
/// # Errors
///
/// As [`prune_all`]: the first error stops the loop.
pub async fn prune_pretend(
    pool: &Pool,
    opts: &PruneOptions,
) -> Result<Vec<PruneReport>, ExecError> {
    let mut reports = Vec::new();
    for entry in inventory::iter::<PrunableEntry> {
        if !opts.allows(entry.name) {
            continue;
        }
        let rows = (entry.count)(pool).await?;
        reports.push(PruneReport {
            table: entry.name.to_owned(),
            // `count` is i64; clamp so the report stays unsigned.
            rows: u64::try_from(rows.max(0)).unwrap_or(0),
        });
    }
    Ok(reports)
}

/// The registered prunable tables whose model lives in `scope`; a table no
/// model owns counts as tenant, as migrations count it.
#[cfg(feature = "tenancy")]
pub(crate) fn names_in_scope(scope: ModelScope) -> Vec<&'static str> {
    registered_names()
        .into_iter()
        .filter(|n| {
            crate::core::ModelEntry::for_table(n).map_or(ModelScope::Tenant, |e| e.schema.scope)
                == scope
        })
        .collect()
}

/// Every registered prunable table name. Use it to list them, or to
/// check a `--model` or `--except` flag before running.
#[must_use]
pub fn registered_names() -> Vec<&'static str> {
    let mut seen: HashSet<&'static str> = HashSet::new();
    let mut out = Vec::new();
    for entry in inventory::iter::<PrunableEntry> {
        if seen.insert(entry.name) {
            out.push(entry.name);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_allow_when_empty() {
        let opts = PruneOptions::default();
        assert!(opts.allows("foo"));
        assert!(opts.allows("bar"));
    }

    #[test]
    fn options_only_restricts_to_listed() {
        let opts = PruneOptions {
            only: vec!["foo".into()],
            ..PruneOptions::default()
        };
        assert!(opts.allows("foo"));
        assert!(!opts.allows("bar"));
    }

    #[test]
    fn options_except_excludes_listed() {
        let opts = PruneOptions {
            except: vec!["foo".into()],
            ..PruneOptions::default()
        };
        assert!(!opts.allows("foo"));
        assert!(opts.allows("bar"));
    }

    #[test]
    fn options_except_takes_precedence_over_only() {
        let opts = PruneOptions {
            only: vec!["foo".into(), "bar".into()],
            except: vec!["foo".into()],
            batch: None,
        };
        assert!(!opts.allows("foo"));
        assert!(opts.allows("bar"));
        assert!(!opts.allows("baz"));
    }
}
