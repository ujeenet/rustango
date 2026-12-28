//! Async executor — binds a `CompiledStatement` to sqlx and runs it.

use std::borrow::Cow;

use crate::core::{
    AggregateQuery, BulkInsertQuery, BulkUpdateQuery, CountQuery, DeleteQuery, InsertQuery, Model,
    SelectQuery, SqlValue, UpdateQuery,
};
use crate::query::{QuerySet, UpdateBuilder};

// PG-typed helpers below import these. Sqlite/MySQL-only builds only
// see the bi/tri-dialect `_pool` entry points from this module.
#[cfg(feature = "postgres")]
use sqlx::postgres::{PgArguments, PgRow};
#[cfg(feature = "postgres")]
use sqlx::query::{Query, QueryAs};

use super::writers::split_values;
use super::Dialect;
use super::ExecError;
#[cfg(feature = "postgres")]
use super::Postgres;
use super::TableTarget;

/// Reads the PK stored in a model's `ForeignKey` fields by name, so
/// prefetch can group children under the right parent. The `Model`
/// derive implements it; models with no FK fields get a no-op impl.
#[doc(hidden)]
pub trait FkPkAccess {
    /// Read the i64 PK in a `ForeignKey<T>` field by name.
    /// `None` for unknown or non-FK fields, or a non-i64 PK type
    /// (use [`Self::__rustango_fk_pk_value`] for those).
    fn __rustango_fk_pk(&self, field_name: &str) -> Option<i64>;

    /// Read the PK in a `ForeignKey<T, K>` field by name as a
    /// [`crate::core::SqlValue`]. Works for any PK type.
    /// `None` for unknown or non-FK fields.
    fn __rustango_fk_pk_value(&self, field_name: &str) -> Option<crate::core::SqlValue>;
}

/// Lets generic `fetch_on` code call a model's per-FK
/// `select_related` loaders. The `Model` derive implements it;
/// models with no FK fields get a no-op impl, so the bound on
/// `fetch_on` is always satisfied.
#[doc(hidden)]
#[cfg(feature = "postgres")]
pub trait LoadRelated {
    /// Stitch a `select_related`-loaded parent onto this instance's
    /// FK field. `field_name` is the FK field's Rust name (e.g.
    /// `"author"`); `alias` is the SELECT writer's alias prefix for
    /// that JOIN's columns. Unknown field names return `Ok(false)`,
    /// so directives that don't apply are skipped.
    ///
    /// # Errors
    /// `sqlx::Error` from `try_get` decoding the joined columns.
    fn __rustango_load_related(
        &mut self,
        row: &PgRow,
        field_name: &str,
        alias: &str,
    ) -> Result<bool, sqlx::Error>;

    /// The schema a by-position decoder reads; `None` reads by name.
    fn __rustango_decode_schema() -> Option<&'static crate::core::ModelSchema>
    where
        Self: Sized,
    {
        None
    }

    /// Whether `row`'s columns take the by-position decoder's field types.
    fn __rustango_types_at(row: &PgRow) -> bool
    where
        Self: Sized,
    {
        let _ = row;
        false
    }

    /// Decode `row` reading column `i` as field `i`.
    ///
    /// # Errors
    /// As `FromRow::from_row`.
    fn __rustango_from_row_at(row: &PgRow, at: crate::sql::ByPosition) -> Result<Self, sqlx::Error>
    where
        Self: Sized + for<'r> sqlx::FromRow<'r, PgRow>,
    {
        let _ = at;
        <Self as sqlx::FromRow<PgRow>>::from_row(row)
    }
}

/// Always-on marker when `postgres` is off — the macro emits an
/// empty impl unconditionally so generic bounds resolve.
#[cfg(not(feature = "postgres"))]
#[doc(hidden)]
pub trait LoadRelated {}
#[cfg(not(feature = "postgres"))]
impl<T> LoadRelated for T {}

/// Reduce `select_related` join aliases to the leaf ones — those that
/// no longer alias extends at a `__` boundary — each paired with its
/// first hop. One join is emitted per hop (`author`, `author__profile`),
/// but `__rustango_load_related` decodes the whole chain from the leaf,
/// so stitching only needs the leaves. A single-hop alias yields
/// `(alias, alias)`.
pub(crate) fn select_related_leaves(aliases: &[&'static str]) -> Vec<(&'static str, &'static str)> {
    aliases
        .iter()
        .copied()
        .filter(|a| {
            // Keep `a` only if no other alias extends it as `a__…`.
            !aliases.iter().any(|b| {
                *b != *a
                    && b.len() > a.len()
                    && b.starts_with(a)
                    && b.as_bytes()[a.len()..].starts_with(b"__")
            })
        })
        .map(|a| {
            let first_hop = a.split_once("__").map(|(h, _)| h).unwrap_or(a);
            (a, first_hop)
        })
        .collect()
}

/// Run `fetch` once per slice of `keys` that fits one `IN` list beside the
/// binds `base` already carries, and concatenate the rows.
/// `fetch` must add exactly one `IN` list over its keys to `base`.
pub(crate) async fn fetch_in_chunks<T, C, F, Fut>(
    pool: &Pool,
    base: &QuerySet<T>,
    keys: Vec<SqlValue>,
    fetch: F,
) -> Result<Chunked<C>, ExecError>
where
    T: Model,
    F: FnMut(Vec<SqlValue>) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<C>, ExecError>>,
{
    let batches = key_batches(pool.dialect(), base, keys)?;
    let split = batches.len() > 1;
    let rows = fetch_batches(batches, fetch).await?;
    Ok(Chunked { rows, split })
}

/// The `IN` lists [`fetch_in_chunks`] splits `keys` into.
fn key_batches<T: Model>(
    dialect: &dyn Dialect,
    base: &QuerySet<T>,
    keys: Vec<SqlValue>,
) -> Result<Vec<Vec<SqlValue>>, ExecError> {
    let select = base.clone().compile()?;
    in_batches(dialect, &select, base.is_sliced(), keys)
}

/// Rows [`fetch_in_chunks`] read over one or more `IN` lists. A collation
/// can fold keys in two lists onto one row, so split results may repeat it.
pub(crate) struct Chunked<C> {
    rows: Vec<C>,
    split: bool,
}

impl<C> Chunked<C> {
    /// The rows as read: for callers keying them so a repeat collapses,
    /// or whose keys no collation folds.
    pub(crate) fn rows(self) -> Vec<C> {
        self.rows
    }
}

impl<C: HasPkValue> Chunked<C> {
    /// Each row once, by primary key.
    pub(crate) fn distinct(self) -> Vec<C> {
        if self.split {
            __rustango_dedupe_by_pk(self.rows)
        } else {
            self.rows
        }
    }
}

/// [`fetch_in_chunks`] over a schema-level `base`, for callers with no
/// typed model. Rows are not deduped.
pub(crate) async fn fetch_select_in_chunks<C, F, Fut>(
    pool: &Pool,
    base: &SelectQuery,
    sliced: bool,
    keys: Vec<SqlValue>,
    fetch: F,
) -> Result<Vec<C>, ExecError>
where
    F: FnMut(Vec<SqlValue>) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<C>, ExecError>>,
{
    fetch_batches(
        select_key_batches(pool.dialect(), base, sliced, keys)?,
        fetch,
    )
    .await
}

/// `keys` split into the `IN` lists a schema-level `base` has bind room
/// for, for callers that read each batch themselves (on a transaction).
pub(crate) fn select_key_batches(
    dialect: &dyn Dialect,
    base: &SelectQuery,
    sliced: bool,
    keys: Vec<SqlValue>,
) -> Result<Vec<Vec<SqlValue>>, ExecError> {
    in_batches(dialect, base, sliced, keys)
}

async fn fetch_batches<C, F, Fut>(
    batches: Vec<Vec<SqlValue>>,
    mut fetch: F,
) -> Result<Vec<C>, ExecError>
where
    F: FnMut(Vec<SqlValue>) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<C>, ExecError>>,
{
    let mut out = Vec::new();
    for batch in batches {
        out.extend(fetch(batch).await?);
    }
    Ok(out)
}

/// Split `keys` into the `IN` lists `base` has bind room for. Exact
/// duplicates are dropped; keys a collation folds together are not, so
/// callers dedupe split results by row.
fn in_batches(
    dialect: &dyn Dialect,
    base: &SelectQuery,
    sliced: bool,
    keys: Vec<SqlValue>,
) -> Result<Vec<Vec<SqlValue>>, ExecError> {
    let room = bind_room(dialect, base)?;
    let keys = match one_in_list(dialect, room, keys) {
        Ok(keys) => return Ok(vec![keys]),
        Err(keys) => keys,
    };
    let size = in_chunk_size(base.model.table, keys.len(), room, sliced)?;
    Ok(keys.chunks(size).map(<[SqlValue]>::to_vec).collect())
}

/// `keys` as one `IN` list in `room` binds, deduped by the writer's key when
/// they do not fit as given. `Err` with the deduped keys past `room`.
fn one_in_list(
    dialect: &dyn Dialect,
    room: usize,
    keys: Vec<SqlValue>,
) -> Result<Vec<SqlValue>, Vec<SqlValue>> {
    // One `= ANY($n)` bind holds the whole list where arrays bind.
    let fits = |k: &[SqlValue]| room > 0 && crate::sql::writers::in_list_binds(dialect, k) <= room;
    if fits(&keys) {
        return Ok(keys);
    }
    let keys = dedupe(keys);
    if fits(&keys) {
        Ok(keys)
    } else {
        Err(keys)
    }
}

use crate::sql::writers::{dedupe, dedupe_by};

/// `keys` as the `IN` lists one statement over `T` can bind, for the
/// `find_many` / `destroy` shortcuts.
///
/// # Errors
/// [`ExecError::InListUnsplittable`] when `T`'s scopes fill the bind cap.
#[doc(hidden)]
pub fn __rustango_in_batches<T: Model>(
    keys: Vec<SqlValue>,
    pool: &Pool,
) -> Result<Vec<Vec<SqlValue>>, ExecError> {
    let base = QuerySet::<T>::default().compile()?;
    in_batches(pool.dialect(), &base, false, keys)
}

/// `rows` fetched over split `IN` lists, one per primary key: a collation
/// can match one row from keys in two batches.
#[doc(hidden)]
#[must_use]
pub fn __rustango_dedupe_by_pk<T: HasPkValue>(rows: Vec<T>) -> Vec<T> {
    let pks: Vec<SqlValue> = rows
        .iter()
        .map(HasPkValue::__rustango_pk_value_impl)
        .collect();
    dedupe_by(rows, &pks)
}

/// Binds left for an `IN` list beside the ones `base` already carries.
fn bind_room(dialect: &dyn Dialect, base: &SelectQuery) -> Result<usize, ExecError> {
    // Only the bind count matters: names cannot change it.
    let compiled = crate::sql::compile_with_names(crate::sql::SchemaNames::logical(), || {
        dialect.compile_select(base)
    });
    let carried = match compiled {
        Ok(stmt) => stmt.params().len(),
        // The base's own IN list already passes the cap: no room is left.
        Err(crate::sql::SqlError::InListUnsplittable { .. }) => return Ok(0),
        Err(e) => return Err(e.into()),
    };
    Ok(dialect.max_bind_params().saturating_sub(carried))
}

/// Keys per `IN` list: the `room` the query's own binds leave. Refused when
/// there is none, or when a limit or offset would apply per batch.
fn in_chunk_size(
    table: &'static str,
    keys: usize,
    room: usize,
    sliced: bool,
) -> Result<usize, ExecError> {
    if room == 0 || (sliced && keys > room) {
        return Err(ExecError::InListUnsplittable {
            table,
            keys,
            max: room,
        });
    }
    Ok(room)
}

/// Fails when the `select_related` LEFT JOIN under `alias` matched no row
/// though the FK is set: the target's PK cell is NULL, so the row is missing.
///
/// # Errors
/// `sqlx::Error::ColumnDecode` for a missing target row, or a missing PK column.
#[doc(hidden)]
pub fn __rustango_require_join<R>(
    row: &R,
    target: &crate::core::ModelSchema,
    alias: &str,
) -> Result<(), sqlx::Error>
where
    R: sqlx::Row,
    for<'a> &'a str: sqlx::ColumnIndex<R>,
{
    let Some(pk) = target.primary_key() else {
        return Ok(());
    };
    let col = crate::core::joins::joined_label(alias, pk.column);
    if sqlx::ValueRef::is_null(&row.try_get_raw(col.as_str())?) {
        return Err(sqlx::Error::ColumnDecode {
            index: col.to_string(),
            source: format!("foreign-key target row in `{}` is missing", target.table).into(),
        });
    }
    Ok(())
}

#[cfg(feature = "postgres")]
impl<T> QuerySet<T> where T: Model + for<'r> sqlx::FromRow<'r, PgRow> + Send + Unpin {}

/// One `fetch_paginated` row and its window total.
fn paged<T, R>(row: &R) -> Result<(T, i64), sqlx::Error>
where
    R: sqlx::Row,
    T: for<'r> sqlx::FromRow<'r, R>,
    for<'a> &'a str: sqlx::ColumnIndex<R>,
    i64: for<'r> sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
{
    Ok((T::from_row(row)?, row.try_get("__rustango_total")?))
}

/// An empty page has no row to carry the total: `counted` is it, or 0.
fn into_page<T>(rows: Vec<(T, i64)>, counted: Option<i64>) -> Page<T> {
    let total = rows
        .first()
        .map_or(counted.unwrap_or(0), |(_, total)| *total);
    Page {
        rows: rows.into_iter().map(|(row, _)| row).collect(),
        total,
    }
}

impl<T> QuerySet<T>
where
    T: Model + MaybePgFromRow + MaybeMyFromRow + MaybeSqliteFromRow + Send + Unpin,
{
    /// Fetch a page of rows **and** the total matching count in one
    /// round trip. `COUNT(*) OVER ()` returns the pre-LIMIT total on
    /// every row, so there is no second `SELECT COUNT(*)`.
    ///
    /// ```ignore
    /// let page: Page<Post> = Post::objects()
    ///     .where_(Post::published.eq(true))
    ///     .limit(20).offset(40)
    ///     .fetch_paginated_on(&mut conn).await?;
    /// assert!(page.total >= page.rows.len() as i64);
    /// ```
    ///
    /// SQL emitted (abridged):
    ///
    /// ```text
    /// SELECT id, title, ..., COUNT(*) OVER () AS "__rustango_total"
    /// FROM post WHERE ...
    /// ORDER BY ... LIMIT 20 OFFSET 40
    /// ```
    ///
    /// A page past the last row runs one `COUNT(*)` for its total (not
    /// on a bare sqlx Postgres executor, where it stays 0).
    /// MySQL needs 8.0 or later for the window function.
    ///
    /// # Errors
    /// As [`Self::fetch_on`].
    pub async fn fetch_paginated_on<'c, E: SqlExecutor<'c>>(
        self,
        exec: E,
    ) -> Result<Page<T>, ExecError> {
        let select = self.compile()?;
        let stmt = exec.render(|d| paginated_statement(d, &select))?;
        let count = exec.render(|d| total_statement(d, &select))?;
        let (rows, total) = exec
            .fetch_rows_or_count(stmt, count, |row| match row {
                #[cfg(feature = "postgres")]
                RowRef::Postgres(r) => paged::<T, _>(r),
                #[cfg(feature = "mysql")]
                RowRef::Mysql(r) => paged::<T, _>(r),
                #[cfg(feature = "sqlite")]
                RowRef::Sqlite(r) => paged::<T, _>(r),
            })
            .await?;
        Ok(into_page(rows, total))
    }

    /// [`QuerySet::in_bulk`] on a [`SqlExecutor`], e.g. `Tenant::conn()`
    /// whose connection holds the tenant's `search_path`.
    ///
    /// # Errors
    /// As [`Self::fetch_on`]; [`ExecError::InListUnsplittable`] when `ids`
    /// exceed one `IN` list, since one executor runs one statement.
    pub async fn in_bulk_on<'c, E, C, K, I, F>(
        self,
        column: C,
        ids: I,
        extract: F,
        executor: E,
    ) -> Result<std::collections::HashMap<K, T>, ExecError>
    where
        E: SqlExecutor<'c>,
        T: LoadRelated + MaybeMyLoadRelated + MaybeSqliteLoadRelated,
        C: crate::core::Column<Model = T>,
        K: Eq + std::hash::Hash + Into<crate::core::SqlValue>,
        I: IntoIterator<Item = K>,
        F: Fn(&T) -> K,
    {
        let _ = column;
        let id_values: Vec<crate::core::SqlValue> = ids.into_iter().map(|v| v.into()).collect();
        if id_values.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let room = bind_room(executor.dialect(), &self.clone().compile()?)?;
        let id_values = one_in_list(executor.dialect(), room, id_values).map_err(|keys| {
            ExecError::InListUnsplittable {
                table: T::SCHEMA.table,
                keys: keys.len(),
                max: room,
            }
        })?;
        let rows = self
            .filter_op(
                C::NAME,
                crate::core::Op::In,
                crate::core::SqlValue::List(id_values),
            )
            .fetch_on(executor)
            .await?;
        let mut out = std::collections::HashMap::with_capacity(rows.len());
        for row in rows {
            let key = extract(&row);
            out.insert(key, row);
        }
        Ok(out)
    }
}

mod page;
pub use page::Page;
use page::{paginated_statement, total_statement};

// The PG INSERT … RETURNING on a raw executor — see pg_on.rs.
#[cfg(feature = "postgres")]
mod pg_on;
#[cfg(feature = "postgres")]
pub(crate) use pg_on::pg_insert_returning;

// Writes on any `SqlExecutor` — see write_on.rs.
mod write_on;
pub use write_on::{
    bulk_insert_on, bulk_insert_owned_on, delete_on, insert_on, insert_owned_on,
    insert_returning_on, update_on,
};

mod raw_rows;
pub use raw_rows::{raw_query_rows, RawRow, RawRows};

pub(crate) mod row_to_json;
#[cfg(feature = "_dynmodels")]
pub(crate) use row_to_json::cells_as_json_strict_on;
#[cfg(feature = "passwords")]
pub(crate) use row_to_json::one_row_as_json_on;
#[cfg(feature = "postgres")]
pub use row_to_json::row_to_json;
#[cfg(feature = "mysql")]
pub use row_to_json::row_to_json_my;
#[cfg(feature = "sqlite")]
pub use row_to_json::row_to_json_sqlite;
#[cfg(all(feature = "serializer", any(feature = "admin", feature = "tenancy")))]
pub(crate) use row_to_json::select_one_row_both_tx;
pub(crate) use row_to_json::{raw_rows_as_json_strict_tx, select_rows_as_json_strict_tx};
pub use row_to_json::{select_one_row_as_json, select_rows_as_json};
#[cfg(any(feature = "admin", feature = "template_views"))]
pub(crate) use row_to_json::{select_one_row_as_json_tx, select_rows_as_json_tx};
pub(crate) use row_to_json::{select_rows_as_json_with, CellDecode, OnBadCell};

/// Each parent row with its count of `child_table` rows, on a [`SqlExecutor`],
/// e.g. `Tenant::conn()` whose connection holds the tenant's `search_path`.
///
/// # Errors
/// [`ExecError`] when the statement fails to build or run.
pub async fn annotate_count_children_on<'c, P, E>(
    parent_qs: crate::query::QuerySet<P>,
    child_table: &'static str,
    child_fk_column: &'static str,
    executor: E,
) -> Result<Vec<(P, i64)>, ExecError>
where
    P: Model + MaybePgFromRow + MaybeMyFromRow + MaybeSqliteFromRow + Send + Unpin,
    E: SqlExecutor<'c>,
{
    let stmt = executor
        .render(|d| annotate_count_statement(d, parent_qs, child_table, child_fk_column))?;
    run_on(executor, &stmt.sql, stmt.params, |row| match row {
        #[cfg(feature = "postgres")]
        RowRef::Postgres(r) => counted::<P, _>(r),
        #[cfg(feature = "mysql")]
        RowRef::Mysql(r) => counted::<P, _>(r),
        #[cfg(feature = "sqlite")]
        RowRef::Sqlite(r) => counted::<P, _>(r),
    })
    .await
}

/// One `annotate_count_children` row: the parent and its child count.
fn counted<P, R>(row: &R) -> Result<(P, i64), sqlx::Error>
where
    R: sqlx::Row,
    P: for<'r> sqlx::FromRow<'r, R>,
    for<'a> &'a str: sqlx::ColumnIndex<R>,
    i64: for<'r> sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
{
    Ok((P::from_row(row)?, row.try_get("__annotated_count")?))
}

/// The `annotate_count_children` statement for dialect `d`.
fn annotate_count_statement<P: Model>(
    d: &dyn Dialect,
    parent_qs: crate::query::QuerySet<P>,
    child_table: &'static str,
    child_fk_column: &'static str,
) -> Result<super::CompiledStatement, ExecError> {
    let select = parent_qs.compile()?;
    let pk_field = select
        .model
        .primary_key()
        .ok_or(ExecError::MissingPrimaryKey {
            table: select.model.table,
        })?;
    let child = super::writers::ChildCount {
        child_table,
        fk_column: child_fk_column,
        parent_pk: pk_field.column,
    };
    Ok(super::writers::compile_select_with_child_count(
        d, &select, child,
    )?)
}

/// Read a model's PK as a [`crate::core::SqlValue`] through
/// [`HasPkValue`].
pub(super) fn extract_pk_value<P: HasPkValue>(parent: &P) -> crate::core::SqlValue {
    parent.__rustango_pk_value_impl()
}

/// Exposes a model's `__rustango_pk_value` to generic code, so
/// `fetch_with_prefetch` can read parent PKs without a caller closure.
#[doc(hidden)]
pub trait HasPkValue {
    fn __rustango_pk_value_impl(&self) -> crate::core::SqlValue;

    /// The value in SQL column `column`, for a child FK `on` a non-pk
    /// column. `None` for an unknown column.
    fn __rustango_column_value(&self, column: &str) -> Option<crate::core::SqlValue> {
        let _ = column;
        None
    }
}

#[cfg(feature = "postgres")]
impl<T: Model + Send> QuerySet<T> {}

impl<T: Model + Send> QuerySet<T> {
    /// EXPLAIN for this query on your own [`SqlExecutor`] with [`ExplainOptions`],
    /// on any backend (see [`explain_pool`] for each one's syntax).
    /// `analyze = true` really runs the query, side effects included,
    /// so it is opt-in.
    ///
    /// # Errors
    /// SQL-writing or driver failures from the EXPLAIN.
    pub async fn explain_on<'c, E: SqlExecutor<'c>>(
        self,
        options: ExplainOptions,
        executor: E,
    ) -> Result<Vec<String>, ExecError> {
        explain::explain_lines_on(executor, &self.compile()?, &options).await
    }
}

mod explain;
pub use explain::{explain_pool, ExplainFormat, ExplainOptions};

impl<T: Model + Send> QuerySet<T> {
    /// Bulk-DELETE every row matching this queryset's filters, on a
    /// [`SqlExecutor`] like [`Self::fetch_on`]. Returns the number of
    /// rows affected.
    ///
    /// # Errors
    /// Returns [`ExecError`] for schema, SQL-writing, or driver failures.
    pub async fn delete_on<'c, E: SqlExecutor<'c>>(self, executor: E) -> Result<u64, ExecError> {
        refuse_audited::<T>("`delete_on` cannot audit; use `Model::delete_where`")?;
        delete_on(&self.compile_delete()?, executor).await
    }
}

impl<T: Model + Send> UpdateBuilder<T> {
    /// Compile and run this `UpdateBuilder` on a [`SqlExecutor`].
    /// Returns the number of rows affected.
    ///
    /// # Errors
    /// Returns [`ExecError`] for schema, SQL-writing, or driver failures.
    pub async fn execute_on<'c, E: SqlExecutor<'c>>(self, executor: E) -> Result<u64, ExecError> {
        refuse_audited::<T>("`execute_on` cannot audit; use `execute`")?;
        let query = self.compile()?;
        query.validate()?;
        let stmt = executor.render(|d| d.compile_update(&query))?;
        write_on(executor, &stmt.sql, stmt.params).await
    }
}

impl<T: Model + Send> crate::query::InsertFrom<T> {
    /// Run the `INSERT … SELECT` on a [`SqlExecutor`] (a [`TempConn`](crate::sql::TempConn)
    /// for a temp table). Returns the number of rows inserted.
    ///
    /// # Errors
    /// [`ExecError::AuditUnsupported`] for an audited `T`; schema,
    /// SQL-writing or driver failures.
    pub async fn execute_on<'c, E: SqlExecutor<'c>>(self, executor: E) -> Result<u64, ExecError> {
        refuse_audited::<T>("`insert_from` writes rows it never reads, so it cannot audit them")?;
        let query = self.compile()?;
        let stmt = executor.render(|d| d.compile_insert_select(&query))?;
        write_on(executor, &stmt.sql, stmt.params).await
    }

    /// [`Self::execute_on`] on `pool`.
    ///
    /// # Errors
    /// As [`Self::execute_on`].
    pub async fn execute(self, pool: &Pool) -> Result<u64, ExecError> {
        self.execute_on(pool).await
    }
}

/// Gives `UpdateBuilder` an `execute(&Pool)` method that runs on
/// any backend, via [`update_pool`].
///
/// Import with `use rustango::sql::UpdaterPool;`.
pub trait UpdaterPool<T: Model + Send> {
    /// Compile and run the update against `pool`. Returns the number
    /// of rows affected.
    ///
    /// # Errors
    /// [`ExecError`] for schema, SQL-writing, or driver failures.
    fn execute(
        self,
        pool: &Pool,
    ) -> impl std::future::Future<Output = Result<u64, ExecError>> + Send;
}

impl<T: Model + Send> UpdaterPool<T> for UpdateBuilder<T> {
    async fn execute(self, pool: &Pool) -> Result<u64, ExecError> {
        let query = self.compile()?;
        // Audited models audit each updated row.
        if let Some(run) = T::__rustango_audited_update() {
            return run(pool, &query, crate::orm::audit::AuditOp::Update).await;
        }
        update_pool(&query, pool).await
    }
}

/// Refuse a write that cannot audit on an audited model.
#[doc(hidden)]
pub fn refuse_audited<T: Model>(reason: &'static str) -> Result<(), ExecError> {
    if T::SCHEMA.audit_track.is_some() {
        return Err(ExecError::AuditUnsupported {
            table: T::SCHEMA.table,
            reason,
        });
    }
    Ok(())
}

/// Like [`fetch_aggregate_dict`] but on any [`SqlExecutor`].
///
/// # Errors
/// [`ExecError`] if the query is invalid or the driver rejects it.
pub async fn fetch_aggregate_on<'c, E>(
    query: &AggregateQuery,
    executor: E,
) -> Result<Vec<std::collections::HashMap<String, SqlValue>>, ExecError>
where
    E: SqlExecutor<'c>,
{
    values::fetch_aggregate_dict_on(executor, query).await
}

// Result cells to `SqlValue`, one plan per result set.
mod decode;

#[cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]
mod bind;
#[cfg(feature = "mysql")]
pub(crate) use bind::bind_my;
#[cfg(feature = "postgres")]
pub(crate) use bind::bind_pg;
#[cfg(feature = "sqlite")]
pub(crate) use bind::bind_sqlite;

mod tx;
#[cfg(feature = "tenancy")]
pub(crate) use tx::own_claim_transaction;
pub use tx::{own_transaction, transaction_pool, write_transaction, PoolTx, TxConn};

// One executor for every `_on` method.
mod on;
#[cfg(all(feature = "tenancy", feature = "admin"))]
pub(crate) use on::claim_write_tx;
pub(crate) use on::RowRef;
use on::{on_pool, pool_exec, pool_rows};
pub use on::{write_tx, PoolConn, PooledConn, ReusableExecutor, SqlExecutor, WriteTx};

#[cfg(feature = "jobs-postgres")]
mod queue;
#[cfg(feature = "jobs-postgres")]
pub(crate) use queue::{
    begin_claim, change_on, claim_on, claims_alone, insert_if_changed_on, select_values_on,
};

mod atomic;
#[cfg(any(
    all(feature = "signals", feature = "sso"),
    feature = "jobs-postgres",
    feature = "cache",
    feature = "sse"
))]
pub(crate) use atomic::after_commit_on;
#[cfg(feature = "_axum")]
pub(crate) use atomic::atomic_request;
#[cfg(any(feature = "jobs", feature = "cache"))]
pub(crate) use atomic::in_any_block;
#[cfg(feature = "tenancy")]
pub(crate) use atomic::lock_on;
#[cfg(any(feature = "tenancy", feature = "cache"))]
pub(crate) use atomic::refuse_in_block;
pub(crate) use atomic::rolled_back;
#[cfg(any(feature = "tenancy", feature = "jobs-postgres"))]
pub(crate) use atomic::Cancel;
pub use atomic::{
    atomic, atomic_retry, atomic_with, in_atomic, on_commit, on_commit_pending, outside_atomic,
    AtomicOptions, AtomicTx, Isolation, RetryError, RetryOptions, TxGuard, TxSetting,
};
pub(crate) use atomic::{caught, in_block};
#[cfg(any(feature = "admin", feature = "tenancy"))]
pub(crate) use atomic::{commit_then, AfterCommit};

// `&Pool` dispatch. The `_pool` functions below take a [`Pool`],
// compile SQL through `pool.dialect()` and run it on the matching
// sqlx driver, so one call works against any backend. The older
// `&PgPool`-typed functions still work for existing callers.
use super::{BindParams, CompiledStatement, Pool};

/// `INSERT` on any backend: compiled for the [`Pool`]'s dialect.
///
/// # Errors
/// [`ExecError`] if the query is invalid or the driver rejects it.
pub async fn insert_pool(query: &InsertQuery, pool: &Pool) -> Result<(), ExecError> {
    query.validate()?;
    let stmt = pool.render(|d| d.compile_insert(query))?;
    write_on(pool, &stmt.sql, stmt.params).await?;
    Ok(())
}

/// `INSERT` that skips a duplicate: `Ok(true)` when the row went in,
/// `Ok(false)` when a unique key already held it. `query.on_conflict` is
/// replaced with `DoNothing`.
///
/// # Errors
/// [`ExecError`] if the query is invalid or the driver rejects it.
pub async fn insert_or_ignore(query: &InsertQuery, pool: &Pool) -> Result<bool, ExecError> {
    let query = InsertQuery {
        on_conflict: Some(crate::core::ConflictClause::DoNothing),
        ..query.clone()
    };
    on_pool!(
        pool,
        atomic::Stmt::Write,
        |tx| insert_or_ignore_tx(tx, &query).await,
        insert_or_ignore_alone(pool, &query).await
    )
}

/// [`insert_or_ignore`] outside an `atomic` block.
async fn insert_or_ignore_alone(pool: &Pool, query: &InsertQuery) -> Result<bool, ExecError> {
    query.validate()?;
    let stmt = pool.render(|d| d.compile_insert(query))?;
    match pool {
        // A skip reports one affected row here too (CLIENT_FOUND_ROWS),
        // so read the insert id the conflict clause sets instead.
        #[cfg(feature = "mysql")]
        Pool::Mysql(my) => {
            crate::sql::query_counter::bump();
            let q: sqlx::query::Query<'_, sqlx::MySql, sqlx::mysql::MySqlArguments> =
                crate::sql::audited::query(stmt.sql);
            let q = bind_my(q, stmt.params, &crate::sql::temp::NO_TEMPS)?;
            let done = q.execute(my).await?;
            Ok(done.rows_affected() > 0
                && done.last_insert_id() != crate::sql::mysql::SKIPPED_INSERT_ID)
        }
        #[allow(unreachable_patterns)]
        _ => Ok(execute_pool(pool, &stmt.sql, stmt.params).await? > 0),
    }
}

/// [`insert_or_ignore`] inside an open transaction.
///
/// # Errors
/// As [`insert_or_ignore`].
pub(crate) async fn insert_or_ignore_tx(
    tx: &mut PoolTx<'_>,
    query: &InsertQuery,
) -> Result<bool, ExecError> {
    let query = InsertQuery {
        on_conflict: Some(crate::core::ConflictClause::DoNothing),
        ..query.clone()
    };
    query.validate()?;
    let stmt = tx.render(|d| d.compile_insert(&query))?;
    #[cfg(feature = "mysql")]
    #[allow(irrefutable_let_patterns)]
    {
        let gate = atomic::gate(tx)?;
        if let TxConn::Mysql(t) = &mut tx.conn {
            // A skip reports one affected row too: read the insert id instead.
            crate::sql::query_counter::bump();
            let q: sqlx::query::Query<'_, sqlx::MySql, sqlx::mysql::MySqlArguments> =
                crate::sql::audited::query(stmt.sql);
            let q = bind_my(q, stmt.params, &tx.temps)?;
            let done = gate.check(q.execute(&mut **t).await.map_err(ExecError::from))?;
            return Ok(done.rows_affected() > 0
                && done.last_insert_id() != crate::sql::mysql::SKIPPED_INSERT_ID);
        }
    }
    Ok(execute_tx(tx, &stmt.sql, stmt.params).await? > 0)
}

/// [`raw_execute_pool`] that joins an open [`atomic`] block on `pool`.
#[cfg(feature = "sse")]
pub(crate) async fn raw_write(
    pool: &Pool,
    sql: &str,
    binds: Vec<SqlValue>,
) -> Result<u64, ExecError> {
    write_on(pool, sql, BindParams::check(pool.dialect(), binds)?).await
}

/// Run one raw single-row `INSERT` and return the new row's `id_col`, an
/// integer the database numbers. Write the statement without `RETURNING`:
/// PostgreSQL and SQLite get one added, MySQL's id comes with its reply.
///
/// Joins an open [`atomic`] block on `pool`; a failed insert there is
/// rolled back alone, so the block goes on.
///
/// ```no_run
/// # async fn demo(pool: &rustango::sql::Pool) -> Result<(), rustango::sql::ExecError> {
/// use rustango::sql::raw_insert_id;
/// let sql = format!("INSERT INTO notes (body) VALUES ({})", pool.dialect().placeholder(1));
/// let id = raw_insert_id(&sql, vec!["hi".into()], "id", pool).await?;
/// # Ok(()) }
/// ```
///
/// # Errors
/// Driver / SQL failures; [`ExecError::is_not_found`] when the statement
/// inserted no row (`ON CONFLICT DO NOTHING`, `INSERT IGNORE`); a decode
/// error when the id is not an integer, or on MySQL when the table has no
/// `AUTO_INCREMENT` column. Outside a block the row then stays.
pub async fn raw_insert_id(
    sql: &str,
    binds: Vec<SqlValue>,
    id_col: &str,
    pool: &Pool,
) -> Result<i64, ExecError> {
    let binds = BindParams::check(pool.dialect(), binds)?;
    on_pool!(
        pool,
        atomic::Stmt::Write,
        |tx| raw_insert_id_tx(tx, sql, binds, id_col).await,
        raw_insert_id_alone(pool, sql, binds, id_col).await
    )
}

/// The id in a MySQL INSERT's reply; it sends 0 when it numbered no row.
#[cfg(feature = "mysql")]
fn mysql_insert_id(done: &sqlx::mysql::MySqlQueryResult) -> Result<i64, ExecError> {
    match done.last_insert_id() {
        0 if done.rows_affected() == 0 => Err(sqlx::Error::RowNotFound.into()),
        0 => Err(sqlx::Error::Decode("the table has no AUTO_INCREMENT id".into()).into()),
        id => Ok(i64::try_from(id).unwrap_or(i64::MAX)),
    }
}

/// The `RETURNING` id, whatever integer width the column has.
fn returned_id(row: RowRef<'_>) -> Result<i64, sqlx::Error> {
    match decode::RawReader::default().list(row)?.first() {
        Some(SqlValue::I64(id)) => Ok(*id),
        Some(SqlValue::I32(id)) => Ok((*id).into()),
        Some(SqlValue::I16(id)) => Ok((*id).into()),
        _ => Err(sqlx::Error::Decode(
            "the id column is not an integer".into(),
        )),
    }
}

async fn raw_insert_id_alone(
    pool: &Pool,
    sql: &str,
    binds: BindParams,
    id_col: &str,
) -> Result<i64, ExecError> {
    match pool {
        // No RETURNING: the id comes from the INSERT's own reply.
        #[cfg(feature = "mysql")]
        Pool::Mysql(my) => {
            crate::sql::query_counter::bump();
            let q: sqlx::query::Query<'_, sqlx::MySql, sqlx::mysql::MySqlArguments> =
                crate::sql::audited::query(sql.to_owned());
            let q = bind_my(q, binds, &crate::sql::temp::NO_TEMPS)?;
            mysql_insert_id(&q.execute(my).await?)
        }
        #[allow(unreachable_patterns)]
        _ => {
            let sql = format!("{sql} RETURNING {}", pool.dialect().quote_ident(id_col));
            let ids = run_on(pool, &sql, binds, returned_id).await?;
            Ok(ids.into_iter().next().ok_or(sqlx::Error::RowNotFound)?)
        }
    }
}

async fn raw_insert_id_tx(
    tx: &mut PoolTx<'_>,
    sql: &str,
    binds: BindParams,
    id_col: &str,
) -> Result<i64, ExecError> {
    #[cfg(feature = "mysql")]
    #[allow(irrefutable_let_patterns)]
    {
        let gate = atomic::gate(tx)?;
        if let TxConn::Mysql(t) = &mut tx.conn {
            crate::sql::query_counter::bump();
            let q: sqlx::query::Query<'_, sqlx::MySql, sqlx::mysql::MySqlArguments> =
                crate::sql::audited::query(sql.to_owned());
            let q = bind_my(q, binds, &crate::sql::temp::NO_TEMPS)?;
            let done = gate.check(q.execute(&mut **t).await.map_err(ExecError::from))?;
            return mysql_insert_id(&done);
        }
    }
    let sql = format!("{sql} RETURNING {}", tx.dialect().quote_ident(id_col));
    let ids = run_on(tx, &sql, binds, returned_id).await?;
    Ok(ids.into_iter().next().ok_or(sqlx::Error::RowNotFound)?)
}

/// `INSERT` that returns the new row's data, on any backend. The
/// result shape differs per backend, so callers `match` on
/// [`InsertReturningPool`].
///
/// Postgres and SQLite use `INSERT … RETURNING` and give back the
/// whole row, with every requested column.
///
/// MySQL has no `RETURNING`, so it reads the insert id from the INSERT's
/// own reply. That is one auto-increment value, so `query.returning` must
/// name exactly one column, the model's `Auto<T>` PK. A skipped
/// `DoNothing` is `RowNotFound` on every backend.
///
/// # Errors
/// - [`ExecError::EmptyReturning`] when `query.returning` is empty.
/// - [`SqlError::FeatureNotSupportedInDialect`](crate::sql::SqlError::FeatureNotSupportedInDialect)
///   when MySQL is asked for a multi-column RETURNING.
/// - Validation, SQL-writing, or driver failures otherwise.
pub async fn insert_returning_pool(
    query: &InsertQuery,
    pool: &Pool,
) -> Result<InsertReturningPool, ExecError> {
    insert_returning_cow(pool, Cow::Borrowed(query)).await
}

/// [`insert_returning_pool`] that moves an owned query's values.
pub(crate) async fn insert_returning_cow(
    pool: &Pool,
    query: Cow<'_, InsertQuery>,
) -> Result<InsertReturningPool, ExecError> {
    on_pool!(
        pool,
        atomic::Stmt::Write,
        |tx| insert_returning_cow_tx(tx, query).await,
        insert_returning_alone(pool, query).await
    )
}

async fn insert_returning_alone(
    pool: &Pool,
    query: Cow<'_, InsertQuery>,
) -> Result<InsertReturningPool, ExecError> {
    crate::sql::query_counter::bump();
    query.validate()?;
    if query.returning.is_empty() {
        return Err(ExecError::EmptyReturning);
    }
    match pool {
        #[cfg(feature = "postgres")]
        Pool::Postgres(pg) => {
            let names = crate::sql::schema_alias::for_pool(pool);
            let row =
                pg_insert_returning(pg, &crate::sql::temp::NO_TEMPS, query, Some(names)).await?;
            Ok(InsertReturningPool::PgRow(row))
        }
        #[cfg(feature = "mysql")]
        Pool::Mysql(my) => {
            let names = crate::sql::schema_alias::for_pool(pool);
            // One connection: the upsert read-back must see its own write.
            let mut conn = my.acquire().await?;
            insert_mysql_auto_id(&mut conn, &crate::sql::temp::NO_TEMPS, query, Some(names)).await
        }
        #[cfg(feature = "sqlite")]
        Pool::Sqlite(sq) => {
            // SQLite 3.35+ has `INSERT … RETURNING`, so this mirrors
            // the Postgres path.
            let stmt = pool.render(|d| d.compile_insert_cow(query))?;
            let q: sqlx::query::Query<'_, sqlx::Sqlite, sqlx::sqlite::SqliteArguments> =
                crate::sql::audited::query(stmt.sql);
            let q = bind_sqlite(q, stmt.params, &crate::sql::temp::NO_TEMPS)?;
            let row = q.fetch_one(sq).await?;
            Ok(InsertReturningPool::SqliteRow(row))
        }
    }
}

/// What [`insert_returning_pool`] gives back: a full row on Postgres
/// and SQLite; on MySQL the auto-assigned `i64` PK, plus the read-back row
/// when other returned columns were asked for.
/// Plumbing for the derive, not a stable API.
#[doc(hidden)]
pub enum InsertReturningPool {
    #[cfg(feature = "postgres")]
    PgRow(PgRow),
    #[cfg(feature = "mysql")]
    MySqlAutoId(i64),
    /// An upsert's id plus the other RETURNING columns, re-read by PK.
    #[cfg(feature = "mysql")]
    MySqlAutoIdRow(i64, sqlx::mysql::MySqlRow),
    #[cfg(feature = "sqlite")]
    SqliteRow(sqlx::sqlite::SqliteRow),
}

impl ::core::fmt::Debug for InsertReturningPool {
    fn fmt(&self, f: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
        match self {
            #[cfg(feature = "postgres")]
            Self::PgRow(_) => f.debug_tuple("PgRow").field(&"<PgRow>").finish(),
            #[cfg(feature = "mysql")]
            Self::MySqlAutoId(id) => f.debug_tuple("MySqlAutoId").field(id).finish(),
            #[cfg(feature = "mysql")]
            Self::MySqlAutoIdRow(id, _) => f
                .debug_tuple("MySqlAutoIdRow")
                .field(id)
                .field(&"<MySqlRow>")
                .finish(),
            #[cfg(feature = "sqlite")]
            Self::SqliteRow(_) => f.debug_tuple("SqliteRow").field(&"<SqliteRow>").finish(),
        }
    }
}

/// Run `query` without RETURNING and take the id from its own OK packet.
/// `SELECT LAST_INSERT_ID()` would read session state an earlier skip left.
#[cfg(feature = "mysql")]
async fn insert_mysql_auto_id(
    conn: &mut sqlx::MySqlConnection,
    held: &crate::sql::temp::Held,
    query: Cow<'_, InsertQuery>,
    names: Option<crate::sql::SchemaNames>,
) -> Result<InsertReturningPool, ExecError> {
    // The OK packet only carries an AUTO_INCREMENT id: refuse before the
    // write, or the row lands and its PK is lost. Only the
    // PK: other RETURNING columns (e.g. `generated_as`) stay unread here.
    if let Some(pk) = query.model.primary_key().filter(|pk| {
        query.returning.contains(&pk.column)
            && !query.columns.contains(&pk.column)
            && !pk.is_serial()
    }) {
        return Err(ExecError::GeneratedPkUnreadable {
            table: query.model.table,
            column: pk.column,
        });
    }
    // An upsert's other RETURNING columns (a conflict keeps the stored
    // `auto_now_add`) cannot ride the OK packet: re-read them below.
    let model = query.model;
    let extra: Vec<&'static str> = match (&query.on_conflict, model.primary_key()) {
        (Some(crate::core::ConflictClause::DoUpdate { .. }), Some(pk)) => query
            .returning
            .iter()
            .copied()
            .filter(|c| *c != pk.column)
            .collect(),
        _ => Vec::new(),
    };
    // A PK in the INSERT (Rust-filled) is the row's key; `last_insert_id` is
    // 0 for it. Else the OK packet's id names the row.
    let submitted_pk = model.primary_key().and_then(|pk| {
        let i = query.columns.iter().position(|c| *c == pk.column)?;
        Some(query.values[i].clone())
    });
    let stmt = crate::sql::schema_alias::render_in(names.clone(), || {
        super::mysql::DIALECT.compile_insert_auto_id(query)
    })?;
    let q: sqlx::query::Query<'_, sqlx::MySql, sqlx::mysql::MySqlArguments> =
        crate::sql::audited::query(stmt.sql);
    let q = bind_my(q, stmt.params, held)?;
    let done = q.execute(&mut *conn).await?;
    // A skipped `DoNothing` inserted no row, as RETURNING shows elsewhere.
    if done.last_insert_id() == crate::sql::mysql::SKIPPED_INSERT_ID {
        return Err(sqlx::Error::RowNotFound.into());
    }
    // `Auto<T>` is i64; ids above 2^63 cannot occur below the skip marker.
    let id = i64::try_from(done.last_insert_id()).unwrap_or(i64::MAX);
    let Some(pk) = model.primary_key().filter(|_| !extra.is_empty()) else {
        return Ok(InsertReturningPool::MySqlAutoId(id));
    };
    let mut select = crate::core::SelectQuery::new(model).where_clause(
        crate::core::WhereExpr::Predicate(crate::core::Filter::new(
            pk.column,
            crate::core::Op::Eq,
            submitted_pk.unwrap_or(SqlValue::I64(id)),
        )),
    );
    select.projection = Some(extra);
    // The read-back names the row the INSERT wrote, in the same database.
    let stmt = crate::sql::schema_alias::render_in(names, || {
        super::mysql::DIALECT.compile_select(&select)
    })?;
    let q: sqlx::query::Query<'_, sqlx::MySql, sqlx::mysql::MySqlArguments> =
        crate::sql::audited::query(stmt.sql);
    let q = bind_my(q, stmt.params, held)?;
    let row = q.fetch_one(&mut *conn).await?;
    Ok(InsertReturningPool::MySqlAutoIdRow(id, row))
}

/// The PK of the row `q` just inserted: the submitted value when the PK
/// column is in the INSERT, else the database-generated one.
pub(crate) fn inserted_pk(
    q: &InsertQuery,
    returning: &crate::sql::InsertReturningPool,
    pk_field: &crate::core::FieldSchema,
) -> Result<SqlValue, ExecError> {
    match q.columns.iter().position(|c| *c == pk_field.column) {
        Some(i) => Ok(q.values[i].clone()),
        None => generated_pk(returning, pk_field, q.model.table),
    }
}

/// Read a generated PK out of an INSERT's RETURNING, or MySQL's
/// `LAST_INSERT_ID()`. A PK it can't read is an error, never a stand-in.
fn generated_pk(
    returning: &crate::sql::InsertReturningPool,
    pk_field: &crate::core::FieldSchema,
    table: &'static str,
) -> Result<SqlValue, ExecError> {
    use crate::core::FieldType as T;
    let unreadable = || ExecError::GeneratedPkUnreadable {
        table,
        column: pk_field.column,
    };
    #[allow(unused_variables)]
    {
        match returning {
            #[cfg(feature = "postgres")]
            crate::sql::InsertReturningPool::PgRow(row) => {
                use crate::sql::sqlx::Row as _;
                let c = pk_field.column;
                Ok(match pk_field.ty {
                    T::I64 => SqlValue::I64(row.try_get(c)?),
                    T::I32 => SqlValue::I32(row.try_get(c)?),
                    T::I16 => SqlValue::I16(row.try_get(c)?),
                    T::String => SqlValue::String(row.try_get(c)?),
                    T::Uuid => SqlValue::Uuid(row.try_get(c)?),
                    _ => return Err(unreadable()),
                })
            }
            #[cfg(feature = "mysql")]
            // An id too wide for the key is unreadable, never wrapped.
            crate::sql::InsertReturningPool::MySqlAutoId(id)
            | crate::sql::InsertReturningPool::MySqlAutoIdRow(id, _) => match pk_field.ty {
                T::I64 => Ok(SqlValue::I64(*id)),
                T::I32 => i32::try_from(*id)
                    .map(SqlValue::I32)
                    .map_err(|_| unreadable()),
                T::I16 => i16::try_from(*id)
                    .map(SqlValue::I16)
                    .map_err(|_| unreadable()),
                _ => Err(unreadable()),
            },
            #[cfg(feature = "sqlite")]
            crate::sql::InsertReturningPool::SqliteRow(row) => {
                use crate::sql::sqlx::Row as _;
                let c = pk_field.column;
                Ok(match pk_field.ty {
                    T::I64 => SqlValue::I64(row.try_get(c)?),
                    T::I32 => SqlValue::I32(row.try_get(c)?),
                    T::I16 => SqlValue::I16(row.try_get(c)?),
                    T::String => SqlValue::String(row.try_get(c)?),
                    T::Uuid => sqlite_uuid_key(row, c)?,
                    _ => return Err(unreadable()),
                })
            }
        }
    }
}

/// Refuse an upsert before the write when `executor` cannot read the
/// stored PK back, or the struct would keep a key no row has.
#[doc(hidden)]
pub fn refuse_unreadable_pk<'c, E: SqlExecutor<'c>>(
    model: &'static crate::core::ModelSchema,
    executor: &E,
) -> Result<(), ExecError> {
    if executor.dialect().supports_returning() {
        return Ok(());
    }
    Err(ExecError::UpsertPkUnreadable {
        table: model.table,
        column: model.primary_key().map_or("", |pk| pk.column),
    })
}

/// The UUID PK a RETURNING row holds: the stored row's, not the one submitted.
///
/// # Errors
/// [`ExecError::GeneratedPkUnreadable`] when the row holds no UUID key.
#[doc(hidden)]
pub fn returned_uuid(
    model: &'static crate::core::ModelSchema,
    returning: &crate::sql::InsertReturningPool,
) -> Result<uuid::Uuid, ExecError> {
    let pk = model
        .primary_key()
        .ok_or(ExecError::MissingPrimaryKey { table: model.table })?;
    match generated_pk(returning, pk, model.table)? {
        SqlValue::Uuid(u) => Ok(u),
        SqlValue::String(s) => {
            uuid::Uuid::parse_str(&s).map_err(|_| ExecError::GeneratedPkUnreadable {
                table: model.table,
                column: pk.column,
            })
        }
        _ => Err(ExecError::GeneratedPkUnreadable {
            table: model.table,
            column: pk.column,
        }),
    }
}

/// Bound values are BLOBs; a column default may be TEXT. A TEXT
/// key stays text, so a re-read by it binds what is stored.
#[cfg(feature = "sqlite")]
fn sqlite_uuid_key(row: &sqlx::sqlite::SqliteRow, c: &str) -> Result<SqlValue, sqlx::Error> {
    use crate::sql::sqlx::Row as _;
    match row.try_get::<uuid::Uuid, _>(c) {
        Ok(u) => Ok(SqlValue::Uuid(u)),
        Err(e) => row
            .try_get::<String, _>(c)
            .ok()
            .filter(|s| uuid::Uuid::parse_str(s).is_ok())
            .map(SqlValue::String)
            .ok_or(e),
    }
}

/// `field` of every row `query` selects, as each row stores it.
#[cfg(all(
    feature = "sqlite",
    any(feature = "admin", feature = "tenancy", feature = "template_views")
))]
async fn sqlite_stored_column(
    pool: &Pool,
    query: &SelectQuery,
    field: &'static crate::core::FieldSchema,
) -> Result<Vec<SqlValue>, ExecError> {
    let query = query.clone().projection(vec![field.column]);
    let stmt = pool.render(|d| d.compile_select(&query))?;
    run_on(pool, &stmt.sql, stmt.params, |row| match row {
        RowRef::Sqlite(r) => sqlite_uuid_key(r, field.column),
        #[allow(unreachable_patterns)]
        _ => unreachable!("only called on a SQLite pool"),
    })
    .await
}

/// The UUID keys of the rows `query` selects, as stored; `None` where the
/// parsed form is the stored form (every backend but SQLite).
#[cfg(feature = "template_views")]
pub(crate) async fn select_stored_uuids(
    pool: &Pool,
    query: &SelectQuery,
    field: &'static crate::core::FieldSchema,
) -> Result<Option<Vec<SqlValue>>, ExecError> {
    #[cfg(feature = "sqlite")]
    if let (Pool::Sqlite(_), crate::core::FieldType::Uuid) = (pool, field.ty) {
        return sqlite_stored_column(pool, query, field).await.map(Some);
    }
    let _ = (pool, query, field);
    Ok(None)
}

/// `key` (parsed from `raw`) as the row stores it. Only a SQLite UUID key
/// differs: BLOB when bound, TEXT when a column default wrote it.
/// `None` when the UUID is stored in more than one form, i.e. names several rows.
#[cfg(any(feature = "admin", feature = "tenancy", feature = "template_views"))]
pub(crate) async fn stored_key(
    pool: &Pool,
    model: &'static crate::core::ModelSchema,
    pk_field: &'static crate::core::FieldSchema,
    key: SqlValue,
    raw: &str,
) -> Result<Option<SqlValue>, ExecError> {
    let mut keys = stored_keys(pool, model, pk_field, vec![(key, raw)]).await?;
    Ok(keys.remove(0))
}

/// [`stored_key`] for many `(key, raw)` pairs of `field`, in one read per chunk.
#[cfg(any(feature = "admin", feature = "tenancy", feature = "template_views"))]
pub(crate) async fn stored_keys(
    pool: &Pool,
    model: &'static crate::core::ModelSchema,
    field: &'static crate::core::FieldSchema,
    keys: Vec<(SqlValue, &str)>,
) -> Result<Vec<Option<SqlValue>>, ExecError> {
    #[cfg(feature = "sqlite")]
    if let (Pool::Sqlite(_), crate::core::FieldType::Uuid) = (pool, field.ty) {
        let uuid_of = |v: &SqlValue| match v {
            SqlValue::Uuid(u) => Some(*u),
            SqlValue::String(s) => uuid::Uuid::parse_str(s).ok(),
            _ => None,
        };
        let mut stored: std::collections::HashMap<uuid::Uuid, Vec<SqlValue>> =
            std::collections::HashMap::new();
        // Four binds per key, well under SQLite's 32766.
        for chunk in keys.chunks(4096) {
            // The raw spelling, plus the canonical text forms a default may write.
            let binds = chunk
                .iter()
                .flat_map(|(k, raw)| {
                    let mut b = vec![k.clone(), SqlValue::String((*raw).to_owned())];
                    if let Some(u) = uuid_of(k) {
                        b.push(SqlValue::String(u.hyphenated().to_string()));
                        b.push(SqlValue::String(u.simple().to_string()));
                    }
                    b
                })
                .collect();
            let query = SelectQuery::by_pk_in(model, field.column, binds);
            for v in sqlite_stored_column(pool, &query, field).await? {
                if let Some(u) = uuid_of(&v) {
                    let forms = stored.entry(u).or_default();
                    if !forms.contains(&v) {
                        forms.push(v);
                    }
                }
            }
        }
        return Ok(keys
            .into_iter()
            .map(|(k, _)| match uuid_of(&k).and_then(|u| stored.get(&u)) {
                Some(forms) if forms.len() > 1 => None,
                Some(forms) => forms.first().cloned(),
                None => Some(k),
            })
            .collect());
    }
    let _ = (pool, model, field);
    Ok(keys.into_iter().map(|(k, _)| Some(k)).collect())
}

/// `UPDATE` against either backend; returns rows affected.
///
/// # Errors
/// [`ExecError`] if the query is invalid or the driver rejects it.
pub async fn update_pool(query: &UpdateQuery, pool: &Pool) -> Result<u64, ExecError> {
    query.validate()?;
    let stmt = pool.render(|d| d.compile_update(query))?;
    write_on(pool, &stmt.sql, stmt.params).await
}

/// `DELETE` against either backend; returns rows affected.
///
/// # Errors
/// [`ExecError`] if the query is invalid or the driver rejects it.
pub async fn delete_pool(query: &DeleteQuery, pool: &Pool) -> Result<u64, ExecError> {
    let plan = pool.render(|d| crate::sql::compile_delete_plan(d, query))?;
    delete_plan_pool(pool, plan).await
}

/// Run `queries` all or none, for the generated `destroy` past the bind
/// cap: one transaction (a savepoint inside `atomic`) when more than one.
///
/// # Errors
/// As [`delete_pool`].
#[doc(hidden)]
pub async fn __rustango_delete_all_or_none(
    queries: Vec<DeleteQuery>,
    pool: &Pool,
) -> Result<u64, ExecError> {
    if let [query] = queries.as_slice() {
        return delete_pool(query, pool).await;
    }
    let plans = queries
        .iter()
        .map(|q| pool.render(|d| crate::sql::compile_delete_plan(d, q)))
        .collect::<Result<Vec<_>, _>>()?;
    atomic(pool, move |tx| {
        Box::pin(async move {
            let mut guard = tx.lock().await?;
            let mut deleted = 0;
            for plan in plans {
                deleted += run_delete_plan_tx(&mut guard, plan).await?;
            }
            Ok(deleted)
        })
    })
    .await
}

/// Run a [`DeletePlan`](crate::sql::DeletePlan) on `pool`, in one
/// transaction (a savepoint inside `atomic`) when it has links.
pub(crate) async fn delete_plan_pool(
    pool: &Pool,
    plan: crate::sql::DeletePlan,
) -> Result<u64, ExecError> {
    if plan.is_one_statement() {
        return write_on(pool, &plan.owner.sql, plan.owner.params).await;
    }
    atomic(pool, move |tx| {
        Box::pin(async move {
            let mut guard = tx.lock().await?;
            run_delete_plan_tx(&mut guard, plan).await
        })
    })
    .await
}

/// Run a [`DeletePlan`](crate::sql::DeletePlan) in `tx`: links, then the
/// owner, auditing the audited rows it cascades to.
pub(crate) async fn run_delete_plan_tx(
    tx: &mut PoolTx<'_>,
    plan: crate::sql::DeletePlan,
) -> Result<u64, ExecError> {
    match plan.cascade {
        Some(query) => crate::orm::audit::cascade::delete_with_audit(tx, &query).await,
        None => run_delete_statements_tx(tx, plan).await,
    }
}

/// A plan's statements in `tx`: links, then the owner; returns the owner's count.
pub(crate) async fn run_delete_statements_tx(
    tx: &mut PoolTx<'_>,
    plan: crate::sql::DeletePlan,
) -> Result<u64, ExecError> {
    for link in plan.links {
        execute_tx(tx, &link.sql, link.params).await?;
    }
    execute_tx(tx, &plan.owner.sql, plan.owner.params).await
}

/// `SELECT COUNT(*)` against either backend.
///
/// # Errors
/// [`ExecError`] if the query is invalid or the driver rejects it.
pub async fn count_rows_pool(query: &CountQuery, pool: &Pool) -> Result<i64, ExecError> {
    count_rows_on(pool, query).await
}

/// Multi-row `INSERT` on any backend. It does not read back `Auto<T>`
/// PKs the way [`bulk_insert_on`] does on Postgres, so the rows you
/// passed in keep their unset PKs.
///
/// Large batches are split to fit the backend's bind-parameter limit
/// and run in one transaction, so a failing batch rolls back the rest.
/// Inside an [`atomic`] block on the same pool, any size joins it as a
/// savepoint; do not hold its [`AtomicTx`] guard across this call.
///
/// # Errors
/// [`ExecError`] if the query is invalid or the driver rejects it.
pub async fn bulk_insert_pool(query: &BulkInsertQuery, pool: &Pool) -> Result<(), ExecError> {
    if query.rows.is_empty() {
        return Ok(());
    }
    // Keep every `pool.dialect()` a temporary: it yields `&dyn Dialect`,
    // which is not `Sync`, so holding one across an `.await` would make
    // this future non-Send.
    let stmts = pool.render(|d| compile_bulk_insert_batches(d, Cow::Borrowed(query)))?;
    execute_all_or_none(pool, stmts).await.map(drop)
}

/// Rows per batched statement: `binds_per_row` binds each under the
/// dialect's cap, and at most `max`.
pub(crate) fn rows_per_batch(dialect: &dyn Dialect, binds_per_row: usize, max: usize) -> usize {
    (dialect.max_bind_params() / binds_per_row.max(1)).clamp(1, max.max(1))
}

/// Run `stmts` all or none; returns rows affected. One statement alone
/// needs no transaction, but inside an [`atomic`] on `pool` any count
/// joins it as a savepoint.
pub(crate) async fn execute_all_or_none(
    pool: &Pool,
    mut stmts: Vec<super::CompiledStatement>,
) -> Result<u64, ExecError> {
    if stmts.len() == 1 {
        let stmt = stmts.remove(0);
        return write_on(pool, &stmt.sql, stmt.params).await;
    }
    atomic(pool, move |tx| {
        Box::pin(async move {
            let mut guard = tx.lock().await?;
            execute_batches_tx(&mut guard, stmts).await
        })
    })
    .await
}

/// Run `stmts` in order in `tx`; returns the rows they affected.
pub(crate) async fn execute_batches_tx(
    tx: &mut PoolTx<'_>,
    stmts: Vec<super::CompiledStatement>,
) -> Result<u64, ExecError> {
    let mut affected = 0;
    for stmt in stmts {
        affected += execute_tx(tx, &stmt.sql, stmt.params).await?;
    }
    Ok(affected)
}

/// Check `query` against field limits like [`insert_pool`] does,
/// then compile it in batches that fit the backend's bind-parameter cap.
///
/// One multi-row INSERT binds `rows × columns` parameters: 65535 on
/// Postgres, 32766 on SQLite, `max_allowed_packet` on MySQL. Past the
/// cap the driver fails with an opaque error.
///
/// An owned `query`'s values move into the statements uncopied.
pub(crate) fn compile_bulk_insert_batches(
    dialect: &dyn Dialect,
    query: Cow<'_, BulkInsertQuery>,
) -> Result<Vec<super::CompiledStatement>, ExecError> {
    query.validate()?;
    if query.rows.is_empty() {
        return Ok(Vec::new());
    }
    // Before chunking, so a repeated key resolves the same in any batch.
    let query = BulkInsertQuery::last_per_conflict_key(query);
    let max_rows = rows_per_batch(dialect, query.columns.len(), usize::MAX);
    if query.rows.len() <= max_rows {
        return Ok(vec![dialect.compile_bulk_insert_cow(query)?]);
    }
    let (head, rows) = split_values(query);
    row_chunks(rows, max_rows)
        .map(|rows| {
            let batch = BulkInsertQuery {
                rows,
                ..head.header()
            };
            dialect
                .compile_bulk_insert_cow(Cow::Owned(batch))
                .map_err(ExecError::from)
        })
        .collect()
}

/// `rows` in chunks of at most `max`: moved when owned, copied once when borrowed.
fn row_chunks(
    rows: Cow<'_, [Vec<SqlValue>]>,
    max: usize,
) -> Box<dyn Iterator<Item = Vec<Vec<SqlValue>>> + '_> {
    match rows {
        Cow::Borrowed(rows) => Box::new(rows.chunks(max).map(<[_]>::to_vec)),
        Cow::Owned(rows) => {
            let mut rows = rows.into_iter();
            Box::new(std::iter::from_fn(move || {
                let chunk: Vec<_> = rows.by_ref().take(max).collect();
                (!chunk.is_empty()).then_some(chunk)
            }))
        }
    }
}

/// `UPDATE … FROM (VALUES …)` (Postgres) / `UPDATE … INNER JOIN
/// (VALUES …)` (MySQL); returns rows affected.
///
/// Rows past the bind cap go in batches inside one transaction.
///
/// # Errors
/// [`ExecError`] if the query is invalid or the driver rejects it.
pub async fn bulk_update_pool(query: &BulkUpdateQuery, pool: &Pool) -> Result<u64, ExecError> {
    bulk_update_on(query, pool).await
}

/// [`bulk_update_pool`] on any [`SqlExecutor`]: its batches in one
/// transaction (a raw sqlx executor takes one batch only).
///
/// # Errors
/// As [`bulk_update_pool`].
pub async fn bulk_update_on<'c, E: SqlExecutor<'c>>(
    query: &BulkUpdateQuery,
    exec: E,
) -> Result<u64, ExecError> {
    if query.rows.is_empty() {
        return Ok(0);
    }
    let stmts =
        exec.render(|d| compile_bulk_update_batches(d, Cow::Borrowed(query), usize::MAX))?;
    exec.run_batches(stmts).await
}

/// Compile `query` in batches of at most `max` rows that fit the bind cap;
/// an owned `query`'s values move into them uncopied.
pub(crate) fn compile_bulk_update_batches(
    dialect: &dyn Dialect,
    query: Cow<'_, BulkUpdateQuery>,
    max: usize,
) -> Result<Vec<super::CompiledStatement>, ExecError> {
    query.validate()?;
    // Each row binds its PK plus one value per column.
    let max_rows = rows_per_batch(dialect, query.update_columns.len() + 1, max);
    if query.rows.is_empty() {
        return Ok(Vec::new());
    }
    if query.rows.len() <= max_rows {
        return Ok(vec![dialect.compile_bulk_update_cow(query)?]);
    }
    let (head, rows) = split_values(query);
    row_chunks(rows, max_rows)
        .map(|rows| {
            let batch = BulkUpdateQuery::new(head.model, head.update_columns.clone(), rows);
            dialect
                .compile_bulk_update_cow(Cow::Owned(batch))
                .map_err(ExecError::from)
        })
        .collect()
}

/// Run arbitrary SQL with bound `SqlValue` params; returns rows
/// affected.
///
/// The SQL must use the dialect's placeholder shape. Build it with
/// `pool.dialect().placeholder(n)`. Note that `n` is ignored outside
/// Postgres, so binds must appear in the same order as their
/// placeholders in the text.
///
/// # Errors
/// Driver / SQL failures.
pub async fn raw_execute_pool(
    sql: &str,
    binds: Vec<SqlValue>,
    pool: &Pool,
) -> Result<u64, ExecError> {
    pool_exec(
        pool,
        atomic::Stmt::Plain,
        sql,
        BindParams::check(pool.dialect(), binds)?,
    )
    .await
}

/// [`raw_execute_pool`] inside an open [`PoolTx`], so several writes
/// share one transaction. Finish with [`PoolTx::commit`].
///
/// # Errors
/// Driver / SQL failures.
pub async fn raw_execute_tx(
    sql: &str,
    binds: Vec<SqlValue>,
    tx: &mut tx::PoolTx<'_>,
) -> Result<u64, ExecError> {
    execute_tx(tx, sql, BindParams::check(tx.dialect(), binds)?).await
}

/// [`raw_execute_pool`] on any [`SqlExecutor`]: a held [`PoolConn`] for
/// statements that must share one session without a transaction (MySQL
/// `GET_LOCK` around DDL, `SET` variables, temp tables), a [`PoolTx`], or
/// a [`Pool`].
///
/// ```no_run
/// # async fn demo(pool: &rustango::sql::Pool) -> Result<(), rustango::sql::ExecError> {
/// use rustango::sql::raw_execute_on;
/// let mut conn = pool.acquire().await?;
/// raw_execute_on("SET @job = 1", vec![], &mut conn).await?;
/// # Ok(()) }
/// ```
///
/// # Errors
/// Driver / SQL failures.
pub async fn raw_execute_on<'c, E: SqlExecutor<'c>>(
    sql: &str,
    binds: Vec<SqlValue>,
    executor: E,
) -> Result<u64, ExecError> {
    let params = BindParams::check(executor.dialect(), binds)?;
    write_on(executor, sql, params).await
}

/// [`raw_execute_tx`] for an already-checked statement.
pub(crate) async fn raw_execute_stmt_tx(
    tx: &mut tx::PoolTx<'_>,
    stmt: CompiledStatement,
) -> Result<u64, ExecError> {
    let (sql, params) = stmt.into_parts();
    execute_tx(tx, &sql, params).await
}

/// Take the lock an insert into `model`'s table needs, or fail at once with
/// a lock wait error. PostgreSQL only; elsewhere the insert limits its own
/// wait and this sends nothing.
#[cfg(feature = "jobs-postgres")]
pub(crate) async fn lock_for_insert_tx(
    model: &'static crate::core::ModelSchema,
    tx: &mut tx::PoolTx<'_>,
) -> Result<(), ExecError> {
    if let Some(stmt) = tx.render(|d| crate::sql::compile_insert_lock(d, model))? {
        raw_execute_stmt_tx(tx, stmt).await?;
    }
    Ok(())
}

/// Run a `;`-separated DDL script on any backend, safe to re-run.
/// Use it for the "make sure this table exists" step in modules that
/// ship their own schema constants. Empty fragments are skipped.
///
/// Errors that mean "the object already exists" are ignored, so a
/// second run succeeds. Everything else is returned.
///
/// # Errors
/// The driver error, except for the already-exists cases. Inside an
/// [`atomic`] block on a MySQL pool, the [`ExecError::InAtomic`] refusal:
/// MySQL would commit the block on DDL.
pub async fn run_ddl_idempotent(ddl: &str, pool: &Pool) -> Result<(), ExecError> {
    refuse_ddl_in_block(pool, Ddl::Transactional)?;
    for stmt in ddl.split(';').map(str::trim).filter(|s| !s.is_empty()) {
        // A caught "already exists" must not abort the block on PG.
        let run = pool_exec(pool, atomic::Stmt::Plain, stmt, BindParams::default());
        match atomic::caught(pool, run).await {
            Ok(_) => {}
            Err(crate::sql::ExecError::Driver(err)) => {
                // Two ways a re-run can fail with the job already done:
                //
                //  * MySQL has no `CREATE INDEX IF NOT EXISTS`, so the
                //    second run raises ER_DUP_KEYNAME.
                //  * Postgres has that syntax but it is not atomic, so
                //    two processes starting together can both pass the
                //    existence check and one loses the race.
                //
                // The object exists either way, so continue.
                if !crate::sql::is_mysql_dup_index_error(&err)
                    && !crate::sql::is_pg_dup_object_error(&err)
                {
                    return Err(err.into());
                }
            }
            Err(other) => return Err(other),
        }
    }
    Ok(())
}

/// An index a boot-time `ensure_table` keeps on its table.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BootIndex {
    pub(crate) name: &'static str,
    pub(crate) columns: &'static [&'static str],
    pub(crate) unique: bool,
    /// The `WHERE` of a partial index; a plain index where the backend has none.
    pub(crate) partial: Option<&'static str>,
}

impl BootIndex {
    pub(crate) fn ddl(&self, d: &dyn Dialect, table: &str) -> String {
        self.ddl_with(d, table, false)
    }

    /// `CONCURRENTLY` when `concurrent`, which only PostgreSQL takes.
    fn ddl_with(&self, d: &dyn Dialect, table: &str, concurrent: bool) -> String {
        let cols: Vec<String> = self.columns.iter().map(|c| d.quote_ident(c)).collect();
        let mut sql = format!(
            "CREATE {}INDEX {}{}{} ON {} ({})",
            if self.unique { "UNIQUE " } else { "" },
            if concurrent { "CONCURRENTLY " } else { "" },
            if d.supports_create_index_if_not_exists() {
                "IF NOT EXISTS "
            } else {
                ""
            },
            d.quote_ident(self.name),
            d.quote_ident(table),
            cols.join(", ")
        );
        if let Some(cond) = self.partial.filter(|_| d.supports_partial_index()) {
            sql.push_str(" WHERE ");
            sql.push_str(cond);
        }
        sql
    }
}

/// Create each of `indexes` that `table` lacks, read by [`index_names`]:
/// PG takes a SHARE lock for `CREATE INDEX IF NOT EXISTS` before it checks,
/// so a boot would queue behind any open write on the table.
///
/// # Errors
/// As [`run_ddl_idempotent`], and the catalog read's driver error.
pub(crate) async fn ensure_indexes(
    pool: &Pool,
    table: &str,
    indexes: &[BootIndex],
) -> Result<(), ExecError> {
    let d = pool.dialect();
    if let Some(lock) = d.index_build_lock_sql().filter(|_| !atomic::in_block(pool)) {
        return ensure_indexes_locked(pool, lock, table, indexes).await;
    }
    // In a block the lock would hold a transaction open that another boot's
    // concurrent build waits for; the plain build there skips any it finds.
    let have = index_names(pool, table).await?;
    for ix in indexes.iter().filter(|ix| !have.contains(ix.name)) {
        run_ddl_idempotent(&ix.ddl(d, table), pool).await?;
    }
    Ok(())
}

/// How often a boot tries the index lock another boot holds.
const INDEX_LOCK_RETRY: std::time::Duration = std::time::Duration::from_millis(100);

/// [`ensure_indexes`] under a lock per table, so an invalid index is a
/// failed build, never one in progress: it is dropped and built again.
/// Concurrent only on a table with rows. All on one connection, closed on
/// drop, so its session lock never reaches the pool.
async fn ensure_indexes_locked(
    pool: &Pool,
    lock: &str,
    table: &str,
    indexes: &[BootIndex],
) -> Result<(), ExecError> {
    let d = pool.dialect();
    let mut conn = pool.acquire().await?;
    conn.close_on_drop();
    let named = || vec![SqlValue::String(table.to_owned())];
    loop {
        let got: Vec<(bool,)> = raw_query_on(lock, named(), &mut conn).await?;
        if got.first().is_some_and(|g| g.0) {
            break;
        }
        tokio::time::sleep(INDEX_LOCK_RETRY).await;
    }
    let names = |rows: Vec<(String,)>| -> Vec<String> { rows.into_iter().map(|(n,)| n).collect() };
    let all = names(raw_query_on(d.index_names_sql(), named(), &mut conn).await?);
    let invalid = match d.invalid_index_names_sql() {
        Some(sql) => names(raw_query_on(sql, named(), &mut conn).await?),
        None => Vec::new(),
    };
    let missing: Vec<&BootIndex> = indexes
        .iter()
        .filter(|ix| !all.iter().any(|n| n == ix.name) || invalid.iter().any(|n| n == ix.name))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    // A plain build of an empty table is instant and waits on no old transaction.
    let probe = format!("SELECT 1 FROM {} LIMIT 1", d.quote_ident(table));
    let rows: Vec<(i32,)> = raw_query_on(&probe, Vec::new(), &mut conn).await?;
    let concurrent = !rows.is_empty() && d.supports_concurrent_index();
    let drop_sql = |name: &str| {
        format!(
            "DROP INDEX {}IF EXISTS {}",
            if concurrent { "CONCURRENTLY " } else { "" },
            d.quote_ident(name)
        )
    };
    for ix in missing {
        if invalid.iter().any(|n| n == ix.name) {
            raw_execute_on(&drop_sql(ix.name), Vec::new(), &mut conn).await?;
        }
        let ddl = if concurrent {
            ix.ddl_with(d, table, true)
        } else {
            ix.ddl(d, table)
        };
        let built = match raw_execute_on(&ddl, Vec::new(), &mut conn).await {
            // A twin from a process without the lock.
            Err(ExecError::Driver(e)) if crate::sql::is_pg_dup_object_error(&e) => Ok(0),
            other => other,
        };
        if built.is_err() && concurrent {
            // Ours under the lock: a failed concurrent build leaves it invalid.
            if let Err(e) = raw_execute_on(&drop_sql(ix.name), Vec::new(), &mut conn).await {
                tracing::warn!(target: "rustango::sql", index = ix.name, error = %e, "dropping a failed index build failed");
            }
        }
        built?;
    }
    Ok(())
}

/// The columns and lowercased types of the `table` an unqualified name finds,
/// if it is in the connection's own schema. Joins an open block on `pool`.
///
/// # Errors
/// The catalog read's driver error.
#[cfg(feature = "jobs-postgres")]
pub(crate) async fn column_types(
    pool: &Pool,
    table: &str,
) -> Result<std::collections::HashMap<String, String>, ExecError> {
    let rows: Vec<(String, String)> = raw_query_pool(
        pool.dialect().column_types_sql(),
        vec![SqlValue::String(table.to_owned())],
        pool,
    )
    .await?;
    Ok(rows
        .into_iter()
        .map(|(name, ty)| (name, ty.to_ascii_lowercase()))
        .collect())
}

/// Fails when the connection's own schema has `table` and this login may not
/// read it: MySQL's catalog hides such a table, so [`column_types`] is empty.
///
/// # Errors
/// The denial, or a failed read of the schema's name.
#[cfg(feature = "jobs-postgres")]
pub(crate) async fn check_not_denied(pool: &Pool, table: &str) -> Result<(), ExecError> {
    let d = pool.dialect();
    // Qualified: an unqualified name would reach `public`'s table on a schema tenant.
    let own = match d.own_schema_sql() {
        Some(sql) => raw_query_pool::<(Option<String>,)>(sql, Vec::new(), pool)
            .await?
            .into_iter()
            .next()
            .and_then(|(name,)| name),
        None => None,
    };
    let target = match own {
        Some(schema) => format!("{}.{}", d.quote_ident(&schema), d.quote_ident(table)),
        None => d.quote_ident(table),
    };
    let probe = format!("SELECT 1 FROM {target} LIMIT 0");
    match raw_query_pool::<(i32,)>(&probe, Vec::new(), pool).await {
        Err(e) if e.is_permission_denied() => Err(e),
        _ => Ok(()),
    }
}

/// The last id `table`'s generated `column` gave out, `Some(None)` before the
/// first. `None` where an id written by hand moves the generator itself.
///
/// # Errors
/// The driver's.
#[cfg(all(feature = "admin", feature = "jobs-postgres"))]
pub(crate) async fn last_generated_id_tx(
    table: &str,
    column: &str,
    tx: &mut tx::PoolTx<'_>,
) -> Result<Option<Option<i64>>, ExecError> {
    let Some(sql) = tx.dialect().last_generated_id_sql() else {
        return Ok(None);
    };
    let binds = vec![table.into(), column.into()];
    let last: Vec<(Option<i64>,)> = raw_query_tx(sql, binds, tx).await?;
    Ok(Some(last.into_iter().next().and_then(|r| r.0)))
}

/// The indexes on `table` in the connection's own schema, from the catalog:
/// no table lock, unlike PG's `CREATE INDEX IF NOT EXISTS`.
///
/// # Errors
/// The catalog read's driver error.
pub(crate) async fn index_names(
    pool: &Pool,
    table: &str,
) -> Result<std::collections::HashSet<String>, ExecError> {
    let rows: Vec<(String,)> = raw_query_pool(
        pool.dialect().index_names_sql(),
        vec![SqlValue::String(table.to_owned())],
        pool,
    )
    .await?;
    Ok(rows.into_iter().map(|(name,)| name).collect())
}

/// Which DDL [`refuse_ddl_in_block`] is asked about.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ddl {
    /// Runs in a transaction on PG and SQLite; MySQL commits on it.
    Transactional,
    /// Cannot run in a transaction anywhere (`CREATE INDEX CONCURRENTLY`).
    NonTransactional,
}

/// Refuse DDL that would end or break an `atomic` block on `pool`: any DDL
/// on MySQL (it commits the block), and `ddl` that no backend runs in a
/// transaction. PG / SQLite transactional DDL joins the block.
pub(crate) fn refuse_ddl_in_block(pool: &Pool, ddl: Ddl) -> Result<(), ExecError> {
    if ddl == Ddl::NonTransactional {
        return atomic::refuse_in_block(
            pool,
            "DDL that cannot run in a transaction",
            "run it outside the block",
        );
    }
    if pool.dialect().kind() == crate::sql::DialectKind::Mysql {
        return atomic::refuse_in_block(
            pool,
            "DDL on MySQL",
            "MySQL commits the transaction on DDL; run it outside the block",
        );
    }
    Ok(())
}

// ---- internal dispatch helpers ----

/// `save()`'s UPDATE count: no row matched the PK is `RowNotFound`, not `Ok(0)`.
#[doc(hidden)]
pub fn row_saved(n: u64) -> Result<u64, ExecError> {
    if n == 0 {
        return Err(sqlx::Error::RowNotFound.into());
    }
    Ok(n)
}

/// What a `save_if` did. `Stale` covers a gone row too: telling the two
/// apart would cost a second read on every lost race.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
#[must_use]
pub enum SaveIf {
    /// The column still held the expected value: the row was written.
    Saved,
    /// Another write changed the column first, or the row is gone:
    /// nothing was written or audited. Reload and retry.
    Stale,
}

impl SaveIf {
    /// `true` for [`SaveIf::Saved`].
    #[must_use]
    pub fn is_saved(self) -> bool {
        matches!(self, Self::Saved)
    }
}

/// `save_if`'s guarded UPDATE count as its outcome.
#[doc(hidden)]
pub fn save_if_outcome(n: u64) -> SaveIf {
    if n == 0 {
        SaveIf::Stale
    } else {
        SaveIf::Saved
    }
}

/// Run a parameterized statement that returns no rows. Shared by the
/// non-`FromRow` `_pool` functions.
async fn execute_pool(pool: &Pool, sql: &str, binds: BindParams) -> Result<u64, ExecError> {
    refuse_in_migration_step()?;
    // Counts toward `assert_num_queries`; a no-op outside tests.
    crate::sql::query_counter::bump();
    match pool {
        #[cfg(feature = "postgres")]
        Pool::Postgres(pg) => {
            let q: Query<'_, sqlx::Postgres, PgArguments> =
                crate::sql::audited::query(sql.to_owned());
            let q = bind_pg(q, binds, &crate::sql::temp::NO_TEMPS)?;
            Ok(q.execute(pg).await?.rows_affected())
        }
        #[cfg(feature = "mysql")]
        Pool::Mysql(my) => {
            let q: sqlx::query::Query<'_, sqlx::MySql, sqlx::mysql::MySqlArguments> =
                crate::sql::audited::query(sql.to_owned());
            let q = bind_my(q, binds, &crate::sql::temp::NO_TEMPS)?;
            Ok(q.execute(my).await?.rows_affected())
        }
        #[cfg(feature = "sqlite")]
        Pool::Sqlite(sq) => {
            let q: sqlx::query::Query<'_, sqlx::Sqlite, sqlx::sqlite::SqliteArguments> =
                crate::sql::audited::query(sql.to_owned());
            let q = bind_sqlite(q, binds, &crate::sql::temp::NO_TEMPS)?;
            Ok(q.execute(sq).await?.rows_affected())
        }
    }
}

// `&mut PoolTx` dispatch: the `_tx` helpers below mirror the `_pool`
// ones but run against an open transaction from `transaction_pool`.

// `insert_tx` / `update_tx` / `delete_tx` all funnel through here, so
// one query-counter bump covers all three. `raw_execute_tx` bumps on
// its own and does not reach this.
async fn execute_tx(tx: &mut PoolTx<'_>, sql: &str, binds: BindParams) -> Result<u64, ExecError> {
    let gate = atomic::gate(tx)?;
    gate.check(
        async {
            crate::sql::query_counter::bump();
            match &mut tx.conn {
                #[cfg(feature = "postgres")]
                TxConn::Postgres(t) => {
                    let q: Query<'_, sqlx::Postgres, PgArguments> =
                        crate::sql::audited::query(sql.to_owned());
                    let q = bind_pg(q, binds, &tx.temps)?;
                    Ok(q.execute(&mut **t).await?.rows_affected())
                }
                #[cfg(feature = "mysql")]
                TxConn::Mysql(t) => {
                    let q: sqlx::query::Query<'_, sqlx::MySql, sqlx::mysql::MySqlArguments> =
                        crate::sql::audited::query(sql.to_owned());
                    let q = bind_my(q, binds, &tx.temps)?;
                    Ok(q.execute(&mut **t).await?.rows_affected())
                }
                #[cfg(feature = "sqlite")]
                TxConn::Sqlite(t) => {
                    let q: sqlx::query::Query<'_, sqlx::Sqlite, sqlx::sqlite::SqliteArguments> =
                        crate::sql::audited::query(sql.to_owned());
                    let q = bind_sqlite(q, binds, &tx.temps)?;
                    Ok(q.execute(&mut **t).await?.rows_affected())
                }
            }
        }
        .await,
    )
}

/// [`insert_pool`] inside an open transaction, so the write joins the
/// caller's transaction.
///
/// # Errors
/// As [`insert_pool`].
pub async fn insert_tx(query: &InsertQuery, tx: &mut PoolTx<'_>) -> Result<(), ExecError> {
    query.validate()?;
    let stmt = tx.render(|d| d.compile_insert(query))?;
    execute_tx(tx, &stmt.sql, stmt.params).await?;
    Ok(())
}

/// [`insert_returning_pool`] inside an open transaction.
///
/// # Errors
/// As [`insert_returning_pool`].
pub async fn insert_returning_tx(
    query: &InsertQuery,
    tx: &mut PoolTx<'_>,
) -> Result<InsertReturningPool, ExecError> {
    insert_returning_cow_tx(tx, Cow::Borrowed(query)).await
}

/// [`insert_returning_tx`] that moves an owned query's values.
pub(crate) async fn insert_returning_cow_tx(
    tx: &mut PoolTx<'_>,
    query: Cow<'_, InsertQuery>,
) -> Result<InsertReturningPool, ExecError> {
    let gate = atomic::gate(tx)?;
    gate.check(
        async {
            crate::sql::query_counter::bump();
            query.validate()?;
            if query.returning.is_empty() {
                return Err(ExecError::EmptyReturning);
            }
            let names = Some(PoolTx::schema_names(tx));
            match &mut tx.conn {
                #[cfg(feature = "postgres")]
                TxConn::Postgres(t) => {
                    let row = pg_insert_returning(&mut **t, &tx.temps, query, names).await?;
                    Ok(InsertReturningPool::PgRow(row))
                }
                #[cfg(feature = "mysql")]
                TxConn::Mysql(t) => insert_mysql_auto_id(&mut **t, &tx.temps, query, names).await,
                #[cfg(feature = "sqlite")]
                TxConn::Sqlite(t) => {
                    let stmt = crate::sql::schema_alias::render_in(names, || {
                        super::sqlite::DIALECT.compile_insert_cow(query)
                    })?;
                    let q: sqlx::query::Query<'_, sqlx::Sqlite, sqlx::sqlite::SqliteArguments> =
                        crate::sql::audited::query(stmt.sql);
                    let q = bind_sqlite(q, stmt.params, &tx.temps)?;
                    let row = q.fetch_one(&mut **t).await?;
                    Ok(InsertReturningPool::SqliteRow(row))
                }
            }
        }
        .await,
    )
}

/// Run `query` in `tx` with `RETURNING <pk>`, in bind-sized batches, and
/// give back the PK of every row it wrote. PG and SQLite only.
///
/// # Errors
/// As [`bulk_insert_pool`]; [`ExecError::AuditUnsupported`] on MySQL.
pub(crate) async fn bulk_insert_pks_tx(
    tx: &mut PoolTx<'_>,
    query: &BulkInsertQuery,
) -> Result<Vec<SqlValue>, ExecError> {
    let pk = query
        .model
        .primary_key()
        .ok_or(ExecError::MissingPrimaryKey {
            table: query.model.table,
        })?;
    let mut batch = BulkInsertQuery::new(query.model, query.columns.clone(), query.rows.clone())
        .returning(vec![pk.column]);
    batch.on_conflict.clone_from(&query.on_conflict);
    let rows = bulk_insert_rows_tx(tx, Cow::Owned(batch)).await?;
    rows.iter()
        .map(|row| generated_pk(row, pk, query.model.table))
        .collect()
}

/// Run `query` in `tx` in bind-sized batches and give back its `RETURNING`
/// rows in row order; none when it returns nothing. MySQL cannot return rows.
///
/// # Errors
/// As [`bulk_insert_pool`]; [`ExecError::AuditUnsupported`] for rows on MySQL.
// A MySQL-only build has no backend that returns rows.
#[cfg_attr(
    not(any(feature = "postgres", feature = "sqlite")),
    allow(unused_mut, unused_variables)
)]
pub(crate) async fn bulk_insert_rows_tx(
    tx: &mut PoolTx<'_>,
    query: Cow<'_, BulkInsertQuery>,
) -> Result<Vec<InsertReturningPool>, ExecError> {
    if query.returning.is_empty() {
        let stmts = tx.render(|d| compile_bulk_insert_batches(d, query))?;
        execute_batches_tx(tx, stmts).await?;
        return Ok(Vec::new());
    }
    // Before compiling: the MySQL writer refuses RETURNING itself.
    #[cfg(feature = "mysql")]
    if matches!(tx.conn, TxConn::Mysql(_)) && !query.rows.is_empty() {
        return Err(ExecError::AuditUnsupported {
            table: query.model.table,
            reason: "MySQL has no RETURNING to read the written rows",
        });
    }
    let mut out = Vec::with_capacity(query.rows.len());
    let stmts = tx.render(|d| compile_bulk_insert_batches(d, query))?;
    for stmt in stmts {
        out.extend(returned_rows_tx(tx, stmt).await?);
    }
    Ok(out)
}

/// Every row `stmt`, a write with RETURNING, gives back. PG and SQLite only.
#[cfg_attr(
    not(any(feature = "postgres", feature = "sqlite")),
    allow(unused_variables)
)]
async fn returned_rows_tx(
    tx: &mut PoolTx<'_>,
    stmt: crate::sql::CompiledStatement,
) -> Result<Vec<InsertReturningPool>, ExecError> {
    // Gated like `execute_tx`: after a rollback this would commit in autocommit.
    let gate = atomic::gate(tx)?;
    let ran: Result<Vec<InsertReturningPool>, ExecError> = async {
        crate::sql::query_counter::bump();
        match &mut tx.conn {
            #[cfg(feature = "postgres")]
            TxConn::Postgres(t) => {
                Ok(
                    bind_pg(crate::sql::audited::query(stmt.sql), stmt.params, &tx.temps)?
                        .fetch_all(&mut **t)
                        .await?
                        .into_iter()
                        .map(InsertReturningPool::PgRow)
                        .collect::<Vec<_>>(),
                )
            }
            #[cfg(feature = "mysql")]
            TxConn::Mysql(_) => unreachable!("the MySQL writer refuses RETURNING"),
            #[cfg(feature = "sqlite")]
            TxConn::Sqlite(t) => {
                Ok(
                    bind_sqlite(crate::sql::audited::query(stmt.sql), stmt.params, &tx.temps)?
                        .fetch_all(&mut **t)
                        .await?
                        .into_iter()
                        .map(InsertReturningPool::SqliteRow)
                        .collect::<Vec<_>>(),
                )
            }
        }
    }
    .await;
    gate.check(ran)
}

/// [`update_tx`] with `RETURNING <returning>`: the rows as written. PG and
/// SQLite only.
///
/// # Errors
/// As [`update_tx`]; the writer refuses RETURNING on MySQL.
pub(crate) async fn update_returning_tx(
    tx: &mut PoolTx<'_>,
    query: &UpdateQuery,
    returning: &[&'static str],
) -> Result<Vec<InsertReturningPool>, ExecError> {
    query.validate()?;
    let stmt = tx.render(|d| crate::sql::compile_update_returning(d, query, returning))?;
    returned_rows_tx(tx, stmt).await
}

/// `UPDATE` inside an open transaction; returns rows affected.
///
/// # Errors
/// As [`update_pool`].
pub async fn update_tx(query: &UpdateQuery, tx: &mut PoolTx<'_>) -> Result<u64, ExecError> {
    query.validate()?;
    let stmt = tx.render(|d| d.compile_update(query))?;
    execute_tx(tx, &stmt.sql, stmt.params).await
}

/// `DELETE` inside an open transaction; returns rows affected.
///
/// # Errors
/// As [`delete_pool`].
pub async fn delete_tx(query: &DeleteQuery, tx: &mut PoolTx<'_>) -> Result<u64, ExecError> {
    let plan = tx.render(|d| crate::sql::compile_delete_plan(d, query))?;
    run_delete_plan_tx(tx, plan).await
}

/// How far a truncate reaches past its own table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum TruncateMode {
    /// Delete every row; each FK's `ON DELETE` applies, so a row that
    /// restricts the delete refuses the truncate.
    Plain,
    /// Also empty every table that references it, transitively, whatever
    /// its `ON DELETE`.
    Cascade,
}

/// The tables with an FK to `table`, transitively, from the catalog, as
/// `(schema, table)`: a schema for one in another database (MySQL).
async fn referencing_tables(
    tx: &mut PoolTx<'_>,
    table: &str,
) -> Result<Vec<(Option<String>, String)>, ExecError> {
    // The tenant's sibling databases only: the whole server's catalog is slow.
    #[cfg(feature = "tenancy")]
    let names = tx::PoolTx::schema_names(tx);
    #[cfg(feature = "tenancy")]
    let siblings = names.siblings();
    #[cfg(not(feature = "tenancy"))]
    let siblings: Vec<&str> = Vec::new();
    let Some(sql) = tx.dialect().referencing_tables_sql(&siblings) else {
        return Ok(Vec::new());
    };
    let same = |a: &(Option<String>, String), b: &(Option<String>, String)| {
        a.0 == b.0 && a.1.eq_ignore_ascii_case(&b.1)
    };
    let mut seen = vec![(None, table.to_owned())];
    let mut frontier = seen.clone();
    while let Some((schema, parent)) = frontier.pop() {
        let at = tx
            .dialect()
            .catalog_table(TableTarget::in_schema(schema.as_deref(), &parent));
        let rows: Vec<(Option<String>, String)> =
            raw_query_tx(&sql, vec![SqlValue::String(at)], tx).await?;
        for child in rows {
            if !seen.iter().any(|t| same(t, &child)) {
                seen.push(child.clone());
                frontier.push(child);
            }
        }
    }
    seen.remove(0);
    Ok(seen)
}

/// An FK refusal. SQLite reports a `RESTRICT` one as a trigger failure (1811).
pub(crate) fn is_fk_refusal(db: &dyn sqlx::error::DatabaseError) -> bool {
    db.is_foreign_key_violation()
        || (db.code().as_deref() == Some("1811") && db.message() == "FOREIGN KEY constraint failed")
}

/// A plain truncate's FK refusal, named for the table.
pub(crate) fn truncate_refusal(table: &'static str, mode: TruncateMode, e: ExecError) -> ExecError {
    match e {
        ExecError::Driver(sqlx::Error::Database(db))
            if mode == TruncateMode::Plain && is_fk_refusal(db.as_ref()) =>
        {
            ExecError::TruncateReferenced {
                table,
                source: sqlx::Error::Database(db),
            }
        }
        other => other,
    }
}

/// Truncate `model`'s table in `tx` after clearing its generic M2M junction
/// rows, so a reused id inherits no links. The audited tables it takes rows
/// from through FKs get a bulk entry. Returns a plain truncate's deleted rows.
pub(crate) async fn truncate_tx(
    tx: &mut PoolTx<'_>,
    model: &'static crate::core::ModelSchema,
    mode: TruncateMode,
) -> Result<u64, ExecError> {
    truncate_refused(model, mode)?;
    let table = model.table;
    // A plain truncate is a `DELETE` through the writer: a `schema = "…"`
    // model names its own table there, and a shared name stays read-only.
    let plain = match mode {
        TruncateMode::Plain => {
            let all = DeleteQuery::new(model, crate::core::WhereExpr::And(Vec::new()));
            Some(tx.render(|d| d.compile_delete(&all))?)
        }
        TruncateMode::Cascade => None,
    };
    for link in crate::sql::m2m::generic_m2m_truncate_links(table) {
        let stmt = tx.render(|d| d.compile_delete(&link))?;
        execute_tx(tx, &stmt.sql, stmt.params).await?;
    }
    let referencing = match mode {
        TruncateMode::Plain => Vec::new(),
        TruncateMode::Cascade => referencing_tables(tx, table).await?,
    };
    let before = crate::orm::audit::cascade::truncate_counts(tx, table, mode).await?;
    // `TRUNCATE` reports no count.
    let affected = match plain {
        Some(stmt) => execute_tx(tx, &stmt.sql, stmt.params)
            .await
            .map_err(|e| truncate_refusal(table, mode, e))?,
        None => {
            let referencing: Vec<TableTarget<'_>> = referencing
                .iter()
                .map(|(s, t)| TableTarget::in_schema(s.as_deref(), t))
                .collect();
            for sql in tx.dialect().truncate_cascade_sql(table, &referencing) {
                execute_tx(tx, &sql, BindParams::default())
                    .await
                    .map_err(|e| truncate_refusal(table, mode, e))?;
            }
            0
        }
    };
    crate::orm::audit::cascade::emit_truncated(tx, table, before).await?;
    Ok(affected)
}

/// `DELETE` every row of `model`'s table, and its generic M2M junction
/// rows, in one transaction. Backs the derived `Model::truncate`.
///
/// Each FK's `ON DELETE` applies on every backend: a `RESTRICT` / `NO ACTION`
/// row still pointing here refuses the whole truncate. Ids keep counting.
///
/// # Errors
/// [`ExecError::TruncateReferenced`] while such a row exists; a shared
/// schema alias's [`SchemaAliasError::SharedReadOnly`](crate::sql::SchemaAliasError::SharedReadOnly);
/// driver errors.
pub async fn truncate(
    model: &'static crate::core::ModelSchema,
    pool: &Pool,
) -> Result<u64, ExecError> {
    run_truncate(pool, model, TruncateMode::Plain).await
}

/// A pool has no temp table: refuse before a raw-name statement could hit
/// a real table of the same name.
/// A truncate `model` can never run; checked before a transaction opens,
/// since a dropped pool transaction discards its connection.
pub(crate) fn truncate_refused(
    model: &'static crate::core::ModelSchema,
    mode: TruncateMode,
) -> Result<(), ExecError> {
    refuse_temp(model)?;
    match mode {
        TruncateMode::Plain => Ok(()),
        TruncateMode::Cascade => refuse_qualified(model, "truncate_cascade"),
    }
}

fn refuse_temp(model: &'static crate::core::ModelSchema) -> Result<(), ExecError> {
    if model.temporary {
        return Err(crate::sql::TempTableError::OnWrongConnection { table: model.table }.into());
    }
    Ok(())
}

/// [`truncate`], also emptying every table that references `model`'s,
/// transitively and whatever its `ON DELETE`. `TRUNCATE … CASCADE` on
/// Postgres; on MySQL / SQLite a `DELETE` per table, FK checks off / deferred.
///
/// # Errors
/// [`ExecError::QualifiedTableUnsupported`] on a `schema = "…"` model;
/// driver errors; nothing is emptied then.
pub async fn truncate_cascade(
    model: &'static crate::core::ModelSchema,
    pool: &Pool,
) -> Result<(), ExecError> {
    run_truncate(pool, model, TruncateMode::Cascade)
        .await
        .map(drop)
}

/// A cascade looks referencing tables up in the connection's own catalog,
/// so on a model in another database it would miss them. Refused.
fn refuse_qualified(
    model: &'static crate::core::ModelSchema,
    operation: &'static str,
) -> Result<(), ExecError> {
    match model.table_schema {
        Some(schema) => Err(ExecError::qualified_table_unsupported(
            operation,
            schema,
            model.table,
        )),
        None => Ok(()),
    }
}

async fn run_truncate(
    pool: &Pool,
    model: &'static crate::core::ModelSchema,
    mode: TruncateMode,
) -> Result<u64, ExecError> {
    truncate_refused(model, mode)?;
    let mut tx = write_tx(pool).await?;
    let affected = truncate_tx(&mut tx, model, mode).await?;
    tx.commit()
        .await
        .map_err(|e| truncate_refusal(model.table, mode, e))?;
    Ok(affected)
}

/// [`bulk_insert_pool`] inside an open transaction, split to fit the
/// backend's bind-parameter limit the same way.
///
/// # Errors
/// As [`bulk_insert_pool`].
pub async fn bulk_insert_tx(query: &BulkInsertQuery, tx: &mut PoolTx<'_>) -> Result<(), ExecError> {
    let stmts = tx.render(|d| compile_bulk_insert_batches(d, Cow::Borrowed(query)))?;
    execute_batches_tx(tx, stmts).await.map(drop)
}

/// `SELECT` inside an open transaction, with optional `select_related`
/// join decoding. Mirrors [`select_rows_pool_with_related`] but
/// executes against `tx`.
///
/// # Errors
/// As [`select_rows_pool_with_related`].
pub async fn select_rows_tx_with_related<T>(
    query: &SelectQuery,
    tx: &mut PoolTx<'_>,
) -> Result<Vec<T>, ExecError>
where
    T: DecodeModel,
{
    select_rows_with_related_on(tx, query).await
}

/// [`count_rows_pool`] inside an open transaction.
///
/// # Errors
/// As [`count_rows_pool`].
pub async fn count_tx(query: &CountQuery, tx: &mut PoolTx<'_>) -> Result<i64, ExecError> {
    count_rows_on(tx, query).await
}

/// [`count_rows_pool`] on any [`SqlExecutor`].
pub(crate) async fn count_rows_on<'c, E: SqlExecutor<'c>>(
    exec: E,
    query: &CountQuery,
) -> Result<i64, ExecError> {
    let stmt = exec.render(|d| d.compile_count(query))?;
    count_stmt_on(exec, stmt).await
}

/// Run a compiled `SELECT COUNT(*)` on `exec`.
pub(crate) async fn count_stmt_on<'c, E: SqlExecutor<'c>>(
    exec: E,
    stmt: crate::sql::CompiledStatement,
) -> Result<i64, ExecError> {
    fn cell_i64<R>(row: &R) -> Result<i64, sqlx::Error>
    where
        R: sqlx::Row,
        usize: sqlx::ColumnIndex<R>,
        i64: for<'r> sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
    {
        row.try_get(0)
    }
    let counts = run_on(exec, &stmt.sql, stmt.params, |row| match row {
        #[cfg(feature = "postgres")]
        RowRef::Postgres(r) => cell_i64(r),
        #[cfg(feature = "mysql")]
        RowRef::Mysql(r) => cell_i64(r),
        #[cfg(feature = "sqlite")]
        RowRef::Sqlite(r) => cell_i64(r),
    })
    .await?;
    Ok(counts.first().copied().ok_or(sqlx::Error::RowNotFound)?)
}

/// Up to the first three columns of `row` as optional strings; missing ones are `None`.
pub(crate) fn opt_strings(row: RowRef<'_>) -> Result<OptStrings, sqlx::Error> {
    fn cells<R>(row: &R) -> Result<OptStrings, sqlx::Error>
    where
        R: sqlx::Row,
        usize: sqlx::ColumnIndex<R>,
        Option<String>: for<'r> sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
    {
        let at = |i: usize| -> Result<Option<String>, sqlx::Error> {
            if i < row.len() {
                row.try_get(i)
            } else {
                Ok(None)
            }
        };
        Ok([at(0)?, at(1)?, at(2)?, at(3)?])
    }
    match row {
        #[cfg(feature = "postgres")]
        RowRef::Postgres(r) => cells(r),
        #[cfg(feature = "mysql")]
        RowRef::Mysql(r) => cells(r),
        #[cfg(feature = "sqlite")]
        RowRef::Sqlite(r) => cells(r),
    }
}

/// What [`opt_strings`] reads: up to four text cells, `None` past the row.
pub(crate) type OptStrings = [Option<String>; 4];

/// Run one statement on `exec`, decoding row by row, refused on an
/// `atomic` transaction the server already ended. Counted here, so every
/// `_on` read is.
pub(crate) async fn run_on<'c, E, U, F>(
    exec: E,
    sql: &str,
    params: BindParams,
    decode: F,
) -> Result<Vec<U>, ExecError>
where
    E: SqlExecutor<'c>,
    U: Send,
    F: FnMut(RowRef<'_>) -> Result<U, sqlx::Error> + Send,
{
    let guard = exec.guard()?;
    crate::sql::query_counter::bump();
    guard.check(exec.fetch_rows(sql, params, decode).await)
}

/// [`run_on`] for a statement that returns no rows: the rows affected.
/// Each executor counts the statement where it runs it.
pub(crate) async fn write_on<'c, E: SqlExecutor<'c>>(
    exec: E,
    sql: &str,
    params: BindParams,
) -> Result<u64, ExecError> {
    let guard = exec.guard()?;
    guard.check(exec.execute_rows(sql, params).await)
}

mod traits;
#[cfg(feature = "mysql")]
pub use traits::LoadRelatedMy;
#[cfg(feature = "sqlite")]
pub use traits::LoadRelatedSqlite;
pub use traits::{
    DecodeModel, MaybeMyFromRow, MaybeMyLoadRelated, MaybePgFromRow, MaybeSqliteFromRow,
    MaybeSqliteLoadRelated,
};

/// Run a `SelectQuery` on any backend and decode each row into `T`.
/// It ignores `select_related` joins; use
/// [`select_rows_pool_with_related`] when the query has them.
///
/// # Errors
/// [`ExecError`] if the query is invalid, the driver rejects it, or a
/// column does not decode into `T`.
pub async fn select_rows_pool<T>(query: &SelectQuery, pool: &Pool) -> Result<Vec<T>, ExecError>
where
    T: MaybePgFromRow + MaybeMyFromRow + MaybeSqliteFromRow + Send + Unpin,
{
    select_rows_on(query, pool).await
}

/// [`select_rows_pool`] on any [`SqlExecutor`].
pub(crate) async fn select_rows_on<'c, T>(
    query: &SelectQuery,
    executor: impl SqlExecutor<'c>,
) -> Result<Vec<T>, ExecError>
where
    T: MaybePgFromRow + MaybeMyFromRow + MaybeSqliteFromRow + Send + Unpin,
{
    let stmt = executor.render(|d| d.compile_select(query))?;
    run_on(executor, &stmt.sql, stmt.params, from_row::<T>).await
}

/// Decode `row` into `T`, on any backend.
fn from_row<T>(row: RowRef<'_>) -> Result<T, sqlx::Error>
where
    T: MaybePgFromRow + MaybeMyFromRow + MaybeSqliteFromRow,
{
    match row {
        #[cfg(feature = "postgres")]
        RowRef::Postgres(r) => <T as sqlx::FromRow<'_, PgRow>>::from_row(r),
        #[cfg(feature = "mysql")]
        RowRef::Mysql(r) => <T as sqlx::FromRow<'_, sqlx::mysql::MySqlRow>>::from_row(r),
        #[cfg(feature = "sqlite")]
        RowRef::Sqlite(r) => <T as sqlx::FromRow<'_, sqlx::sqlite::SqliteRow>>::from_row(r),
    }
}

/// Single-row variant of [`select_rows_pool`]. Returns `Ok(None)`
/// when no rows match.
///
/// # Errors
/// [`ExecError`] if the query is invalid, the driver rejects it, or a
/// column does not decode into `T`.
pub async fn select_one_row_pool<T>(
    query: &SelectQuery,
    pool: &Pool,
) -> Result<Option<T>, ExecError>
where
    T: MaybePgFromRow + MaybeMyFromRow + MaybeSqliteFromRow + Send + Unpin,
{
    // Capped at one row: the database sends no rows the caller drops.
    let mut one = query.clone();
    one.cap_one_row();
    Ok(select_rows_pool(&one, pool).await?.into_iter().next())
}

/// Aggregates on any backend: runs an `AggregateQuery`
/// (GROUP BY / HAVING / aggregate expressions) and decodes each row
/// into `T`.
///
/// # Errors
/// [`ExecError`] if the query is invalid, the driver rejects it, or a
/// column does not decode into `T`.
pub async fn fetch_aggregate_pool<T>(
    query: &AggregateQuery,
    pool: &Pool,
) -> Result<Vec<T>, ExecError>
where
    T: MaybePgFromRow + MaybeMyFromRow + MaybeSqliteFromRow + Send + Unpin,
{
    fetch_aggregate_rows_on(query, pool).await
}

/// [`fetch_aggregate_pool`] on any [`SqlExecutor`].
pub(crate) async fn fetch_aggregate_rows_on<'c, T>(
    query: &AggregateQuery,
    executor: impl SqlExecutor<'c>,
) -> Result<Vec<T>, ExecError>
where
    T: MaybePgFromRow + MaybeMyFromRow + MaybeSqliteFromRow + Send + Unpin,
{
    let stmt = executor.render(|d| d.compile_aggregate(query))?;
    run_on(executor, &stmt.sql, stmt.params, from_row::<T>).await
}

// `.values_dict()` / `.values_list()` projection.
mod values;
#[cfg(feature = "_dynmodels")]
pub(crate) use values::fetch_aggregate_strict_on;
#[allow(unused_imports)]
pub use values::{
    column_takes, fetch_aggregate_dict, fetch_values_dict, fetch_values_flat, fetch_values_list,
    try_get_at, try_get_flat, try_get_flat_my, try_get_flat_scaled, try_get_flat_sqlite,
    FlatScalar, MaybeMyScalar, MaybePgScalar, MaybeSqliteScalar,
};
pub(crate) use values::{fetch_values_flat_on, fetch_values_list_on};

/// Raw SQL on any backend: runs it with bound `SqlValue`
/// params and decodes each row into `T`.
///
/// The SQL must use the dialect's placeholder shape. Build it with
/// `pool.dialect().placeholder(n)`. Note that `n` is ignored outside
/// Postgres, so binds must appear in the same order as their
/// placeholders in the text.
///
/// # Errors
/// [`ExecError`] if the driver rejects the SQL, or a column does not
/// decode into `T`.
pub async fn raw_query_pool<T>(
    sql: &str,
    binds: Vec<SqlValue>,
    pool: &Pool,
) -> Result<Vec<T>, ExecError>
where
    T: MaybePgFromRow + MaybeMyFromRow + MaybeSqliteFromRow + Send + Unpin,
{
    query_checked(sql, BindParams::check(pool.dialect(), binds)?, pool).await
}

/// [`raw_query_pool`] for an already-checked statement.
pub(crate) async fn raw_query_stmt<T>(
    stmt: CompiledStatement,
    pool: &Pool,
) -> Result<Vec<T>, ExecError>
where
    T: MaybePgFromRow + MaybeMyFromRow + MaybeSqliteFromRow + Send + Unpin,
{
    let (sql, params) = stmt.into_parts();
    query_checked(&sql, params, pool).await
}

async fn query_checked<T>(sql: &str, params: BindParams, pool: &Pool) -> Result<Vec<T>, ExecError>
where
    T: MaybePgFromRow + MaybeMyFromRow + MaybeSqliteFromRow + Send + Unpin,
{
    crate::sql::query_counter::bump();
    pool_rows(pool, atomic::Stmt::Plain, sql, params, from_row::<T>).await
}

/// [`raw_query_pool`] inside an open [`PoolTx`], for reads that must
/// see the transaction: read-after-write, `FOR UPDATE` locks, and
/// lookup-then-modify flows.
///
/// # Errors
/// Driver / SQL failures.
pub async fn raw_query_tx<T>(
    sql: &str,
    binds: Vec<SqlValue>,
    tx: &mut tx::PoolTx<'_>,
) -> Result<Vec<T>, ExecError>
where
    T: MaybePgFromRow + MaybeMyFromRow + MaybeSqliteFromRow + Send + Unpin,
{
    query_tx_checked(tx, sql, BindParams::check(tx.dialect(), binds)?).await
}

/// [`raw_query_pool`] on any [`SqlExecutor`]; see [`raw_execute_on`].
///
/// ```no_run
/// # async fn demo(pool: &rustango::sql::Pool) -> Result<(), rustango::sql::ExecError> {
/// use rustango::sql::raw_query_on;
/// let mut conn = pool.acquire().await?;
/// let got: Vec<(i64,)> = raw_query_on("SELECT 1", vec![], &mut conn).await?;
/// # Ok(()) }
/// ```
///
/// # Errors
/// [`ExecError`] if the driver rejects the SQL, or a column does not
/// decode into `T`.
// `impl` keeps the `raw_query_on::<T>(…)` turbofish working.
pub async fn raw_query_on<'c, T>(
    sql: &str,
    binds: Vec<SqlValue>,
    executor: impl SqlExecutor<'c>,
) -> Result<Vec<T>, ExecError>
where
    T: MaybePgFromRow + MaybeMyFromRow + MaybeSqliteFromRow + Send + Unpin,
{
    let params = BindParams::check(executor.dialect(), binds)?;
    run_on(executor, sql, params, from_row::<T>).await
}

async fn query_tx_checked<T>(
    tx: &mut tx::PoolTx<'_>,
    sql: &str,
    binds: BindParams,
) -> Result<Vec<T>, ExecError>
where
    T: MaybePgFromRow + MaybeMyFromRow + MaybeSqliteFromRow + Send + Unpin,
{
    let gate = atomic::gate(tx)?;
    gate.check(
        async {
            // Counts toward `assert_num_queries`; a no-op outside tests.
            crate::sql::query_counter::bump();
            match &mut tx.conn {
                #[cfg(feature = "postgres")]
                TxConn::Postgres(t) => {
                    let q: QueryAs<'_, sqlx::Postgres, T, PgArguments> =
                        crate::sql::audited::query_as::<_, T>(sql.to_owned());
                    let q = bind_pg(q, binds, &tx.temps)?;
                    Ok(q.fetch_all(&mut **t).await?)
                }
                #[cfg(feature = "mysql")]
                TxConn::Mysql(t) => {
                    let q: sqlx::query::QueryAs<'_, sqlx::MySql, T, sqlx::mysql::MySqlArguments> =
                        crate::sql::audited::query_as::<_, T>(sql.to_owned());
                    let q = bind_my(q, binds, &tx.temps)?;
                    Ok(q.fetch_all(&mut **t).await?)
                }
                #[cfg(feature = "sqlite")]
                TxConn::Sqlite(t) => {
                    let q: sqlx::query::QueryAs<
                        '_,
                        sqlx::Sqlite,
                        T,
                        sqlx::sqlite::SqliteArguments,
                    > = crate::sql::audited::query_as::<_, T>(sql.to_owned());
                    let q = bind_sqlite(q, binds, &tx.temps)?;
                    Ok(q.fetch_all(&mut **t).await?)
                }
            }
        }
        .await,
    )
}

/// Run a `.dates(field, kind)` queryset. Wraps its SELECT in
/// `SELECT DISTINCT <trunc(col)> FROM (<inner>) ORDER BY …` to get
/// the distinct truncated dates.
///
/// # Errors
/// - [`ExecError::Query`] forwarded from the underlying
///   [`raw_query_pool`] call.
/// - Driver / SQL errors on decode (e.g. NULL date columns surface as
///   sqlx decode errors when the column type isn't `Option<NaiveDate>`).
pub async fn fetch_dates_pool<T: crate::core::Model + Send>(
    qs: crate::query::DatesQuerySet<T>,
    pool: &Pool,
) -> Result<Vec<chrono::NaiveDate>, ExecError> {
    fetch_dates_on(qs, pool).await
}

/// [`fetch_dates_pool`] on any [`SqlExecutor`].
///
/// # Errors
/// As [`fetch_dates_pool`].
pub async fn fetch_dates_on<'c, T: crate::core::Model + Send, E: SqlExecutor<'c>>(
    qs: crate::query::DatesQuerySet<T>,
    exec: E,
) -> Result<Vec<chrono::NaiveDate>, ExecError> {
    let column = qs.resolve_column()?;
    let bucket = crate::sql::DateBucket::Date(qs.kind);
    let rows: Vec<(chrono::NaiveDate,)> =
        date_buckets_on(exec, &qs.qs.compile()?, column, bucket, qs.descending).await?;
    Ok(rows.into_iter().map(|r| r.0).collect())
}

/// Run a `.datetimes(field, kind)` queryset: [`fetch_dates_pool`] with
/// finer buckets (`Hour` / `Minute` / `Second`) and a `DateTime<Utc>`
/// result.
///
/// # Errors
/// Same shape as [`fetch_dates_pool`].
pub async fn fetch_datetimes_pool<T: crate::core::Model + Send>(
    qs: crate::query::DateTimesQuerySet<T>,
    pool: &Pool,
) -> Result<Vec<chrono::DateTime<chrono::Utc>>, ExecError> {
    fetch_datetimes_on(qs, pool).await
}

/// [`fetch_datetimes_pool`] on any [`SqlExecutor`].
///
/// # Errors
/// As [`fetch_datetimes_pool`].
pub async fn fetch_datetimes_on<'c, T: crate::core::Model + Send, E: SqlExecutor<'c>>(
    qs: crate::query::DateTimesQuerySet<T>,
    exec: E,
) -> Result<Vec<chrono::DateTime<chrono::Utc>>, ExecError> {
    let column = qs.resolve_column()?;
    let bucket = crate::sql::DateBucket::DateTime(qs.kind);
    let rows: Vec<(chrono::DateTime<chrono::Utc>,)> =
        date_buckets_on(exec, &qs.qs.compile()?, column, bucket, qs.descending).await?;
    Ok(rows.into_iter().map(|r| r.0).collect())
}

/// The distinct truncated `column` values of `inner`, one row each.
async fn date_buckets_on<'c, E: SqlExecutor<'c>, R>(
    exec: E,
    inner: &SelectQuery,
    column: &'static str,
    bucket: crate::sql::DateBucket,
    descending: bool,
) -> Result<Vec<R>, ExecError>
where
    R: MaybePgFromRow + MaybeMyFromRow + MaybeSqliteFromRow + Send,
{
    // The inner SELECT keeps WHERE / JOINs / LIMIT; the outer orders by bucket.
    let stmt =
        exec.render(|d| crate::sql::compile_date_buckets(d, inner, column, bucket, descending))?;
    run_on(exec, &stmt.sql, stmt.params, from_row).await
}

/// Gives `QuerySet` a `count(&Pool)` method that works on any backend.
///
/// Import with `use rustango::sql::CounterPool;`.
pub trait CounterPool<T: Model + Send> {
    /// Count rows matching the queryset's filters.
    ///
    /// # Errors
    /// [`ExecError`] for schema, SQL-writing, or driver failures.
    fn count(self, pool: &Pool)
        -> impl std::future::Future<Output = Result<i64, ExecError>> + Send;
}

impl<T: Model + Send> CounterPool<T> for QuerySet<T> {
    async fn count(self, pool: &Pool) -> Result<i64, ExecError> {
        let Some(select) = self.compile_unless_none()? else {
            return Ok(0);
        };
        count_rows_pool(&CountQuery::from_select(select), pool).await
    }
}

/// Boolean predicates on a `QuerySet`: `exists`,
/// `is_empty`, `doesnt_exist` and `contains_pk`.
///
/// All of them count at most one row (`LIMIT 1` in a derived table), so
/// they stop at the first match.
///
/// Import with `use rustango::sql::ExistsPool;`.
pub trait ExistsPool<T: Model + Send> {
    /// `Ok(true)` when at least one row matches the queryset's
    /// filters.
    ///
    /// # Errors
    /// As [`CounterPool::count`].
    fn exists(
        self,
        pool: &Pool,
    ) -> impl std::future::Future<Output = Result<bool, ExecError>> + Send;

    /// `Ok(true)` when the queryset matches no rows. The inverse of
    /// [`Self::exists`], easier to read than `!qs.exists(..).await?`.
    ///
    /// # Errors
    /// As [`Self::exists`].
    fn is_empty(
        self,
        pool: &Pool,
    ) -> impl std::future::Future<Output = Result<bool, ExecError>> + Send;

    /// Alias for [`Self::is_empty`].
    ///
    /// # Errors
    /// As [`Self::is_empty`].
    fn doesnt_exist(
        self,
        pool: &Pool,
    ) -> impl std::future::Future<Output = Result<bool, ExecError>> + Send;

    /// `Ok(true)` when the queryset contains the row with this PK.
    /// The PK column comes from `T::SCHEMA`.
    ///
    /// # Errors
    /// As [`Self::exists`], plus an `ExecError::Query` when the model
    /// has no primary key.
    fn contains_pk(
        self,
        pool: &Pool,
        pk_value: impl Into<crate::core::SqlValue> + Send,
    ) -> impl std::future::Future<Output = Result<bool, ExecError>> + Send;
}

impl<T: Model + Send> ExistsPool<T> for QuerySet<T> {
    async fn exists(self, pool: &Pool) -> Result<bool, ExecError> {
        let Some(select) = self.compile_unless_none()? else {
            return Ok(false);
        };
        Ok(count_rows_pool(&CountQuery::exists(select), pool).await? > 0)
    }

    async fn is_empty(self, pool: &Pool) -> Result<bool, ExecError> {
        Ok(!self.exists(pool).await?)
    }

    async fn doesnt_exist(self, pool: &Pool) -> Result<bool, ExecError> {
        self.is_empty(pool).await
    }

    async fn contains_pk(
        self,
        pool: &Pool,
        pk_value: impl Into<crate::core::SqlValue> + Send,
    ) -> Result<bool, ExecError> {
        let Some(pk_field) = T::SCHEMA.primary_key() else {
            return Err(ExecError::Query(crate::core::QueryError::UnknownField {
                model: T::SCHEMA.name,
                field: "primary_key".into(),
            }));
        };
        self.filter_op(pk_field.name, crate::core::Op::Eq, pk_value.into())
            .exists(pool)
            .await
    }
}

/// [`QuerySet::fetch_paginated_on`] on any backend: a page of rows
/// and the pre-LIMIT total in one round trip, via `COUNT(*) OVER ()`.
/// An empty result gives `Page { rows: vec![], total: 0 }`.
///
/// MySQL needs 8.0 or later for that window function. On MySQL 5.7,
/// call `count_rows_pool` and `select_rows_pool` separately.
///
/// # Errors
/// As [`QuerySet::fetch_paginated_on`].
pub async fn fetch_paginated_pool<T>(
    qs: crate::query::QuerySet<T>,
    pool: &Pool,
) -> Result<Page<T>, ExecError>
where
    T: Model + MaybePgFromRow + MaybeMyFromRow + MaybeSqliteFromRow + Send + Unpin,
{
    qs.fetch_paginated_on(pool).await
}

mod prefetch;
pub use prefetch::{
    __reverse_fk_key, fetch_with_prefetch, fetch_with_prefetch_filtered, fetch_with_prefetch_on,
    fetch_with_prefetch_related, fetch_with_prefetch_related_filtered,
    fetch_with_prefetch_related_on,
};
#[cfg(feature = "serializer")]
pub(crate) use prefetch::{check_prefetch_related, prefetch_related_of};

/// [`select_rows_pool`] that also decodes `select_related` joins.
/// With no joins it takes the same fast path. With joins it fetches
/// raw rows and stitches each join alias onto the decoded model.
///
/// The extra [`LoadRelated`] and [`MaybeMyLoadRelated`] bounds are
/// satisfied by every `#[derive(Model)]` type.
///
/// # Errors
/// As [`select_rows_pool`].
pub async fn select_rows_pool_with_related<T>(
    query: &SelectQuery,
    pool: &Pool,
) -> Result<Vec<T>, ExecError>
where
    T: DecodeModel,
{
    select_rows_with_related_on(pool, query).await
}

/// [`select_rows_pool_with_related`] on any [`SqlExecutor`].
pub(crate) async fn select_rows_with_related_on<'c, T, E>(
    exec: E,
    query: &SelectQuery,
) -> Result<Vec<T>, ExecError>
where
    E: SqlExecutor<'c>,
    T: DecodeModel,
{
    select_rows_mapped_on(exec, query, None, Missing::Error, |_, t| t).await
}

/// [`select_rows_pool_with_related`] for joins whose `ON` also scopes the
/// target: a parent the scope hides reads as not loaded, not as an error.
#[cfg(any(feature = "admin", feature = "tenancy"))]
pub(crate) async fn select_rows_scoped_related<T: DecodeModel>(
    query: &SelectQuery,
    pool: &Pool,
) -> Result<Vec<T>, ExecError> {
    select_rows_mapped_on(pool, query, None, Missing::Unloaded, |_, t| t).await
}

/// What a `select_related` join that matched no row means.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Missing {
    /// The key names no row: an error.
    Error,
    /// The join's scope hid the row: the chain loads up to the hop before it.
    #[cfg_attr(
        not(all(feature = "serializer", any(feature = "admin", feature = "tenancy"))),
        allow(dead_code)
    )]
    Unloaded,
}

/// The longest prefix of the chain `leaf` whose every hop joined a row.
fn joined_prefix<R>(
    row: &R,
    query: &SelectQuery,
    leaf: &'static str,
) -> Result<Option<&'static str>, sqlx::Error>
where
    R: sqlx::Row,
    for<'a> &'a str: sqlx::ColumnIndex<R>,
{
    let mut reached = None;
    // Hops are lowered in chain order, so each prefix precedes its extensions.
    for join in &query.joins {
        let a = join.alias;
        let on_chain =
            leaf == a || (leaf.starts_with(a) && leaf.as_bytes()[a.len()..].starts_with(b"__"));
        if !on_chain || !query.select_related.contains(&a) {
            continue;
        }
        let Some(pk) = join.target.primary_key() else {
            break;
        };
        let label = crate::core::joins::joined_label(a, pk.column);
        if sqlx::ValueRef::is_null(&row.try_get_raw(label.as_str())?) {
            break;
        }
        reached = Some(a);
    }
    Ok(reached)
}

/// [`select_rows_with_related_on`], each row paired with its `key` result
/// column decoded as the given type.
pub(crate) async fn select_rows_keyed_on<'c, T, E>(
    exec: E,
    query: &SelectQuery,
    key: (&str, Option<crate::core::FieldType>),
) -> Result<Vec<(SqlValue, T)>, ExecError>
where
    E: SqlExecutor<'c>,
    T: DecodeModel,
{
    select_rows_mapped_on(exec, query, Some(key), Missing::Error, |k, t| (k, t)).await
}

/// Decode each row and its `key` cell (`Null` without one) through `out`.
async fn select_rows_mapped_on<'c, T, E, U>(
    exec: E,
    query: &SelectQuery,
    key: Option<(&str, Option<crate::core::FieldType>)>,
    missing: Missing,
    out: fn(SqlValue, T) -> U,
) -> Result<Vec<U>, ExecError>
where
    E: SqlExecutor<'c>,
    U: Send,
    T: DecodeModel,
{
    let stmt = exec.render(|d| d.compile_select(query))?;
    // Each JOIN target is stitched from the same row, once per FK chain
    // (from its leaf alias). No joins: plain decode.
    let leaves = select_related_leaves(&query.select_related);
    let leaves = &leaves;
    // By position only where the writer put `T`'s own columns first.
    let lead = stmt.leading_columns();
    #[cfg(feature = "postgres")]
    let mut pg_at = lead.and_then(|l| l.by_position(T::__rustango_decode_schema()?));
    #[cfg(feature = "mysql")]
    let mut my_at = lead.and_then(|l| l.by_position(T::__rustango_decode_schema_my()?));
    #[cfg(feature = "sqlite")]
    let sqlite_at = lead.and_then(|l| l.by_position(T::__rustango_decode_schema_sqlite()?));
    run_on(exec, &stmt.sql, stmt.params, |row| match row {
        #[cfg(feature = "postgres")]
        RowRef::Postgres(row) => {
            let mut t = match pg_at.as_mut() {
                Some(at) => {
                    T::__rustango_from_row_at(row, at.settle(|| T::__rustango_types_at(row)))?
                }
                None => <T as sqlx::FromRow<PgRow>>::from_row(row)?,
            };
            for &(leaf, first_hop) in leaves {
                if let Some(alias) = chain_to_load(row, query, leaf, missing)? {
                    let _ = t.__rustango_load_related(row, alias, first_hop)?;
                }
            }
            Ok(out(key_cell(row, key)?, t))
        }
        #[cfg(feature = "mysql")]
        RowRef::Mysql(row) => {
            let mut t = match my_at.as_mut() {
                Some(at) => {
                    T::__rustango_from_row_at_my(row, at.settle(|| T::__rustango_types_at_my(row)))?
                }
                None => <T as sqlx::FromRow<sqlx::mysql::MySqlRow>>::from_row(row)?,
            };
            for &(leaf, first_hop) in leaves {
                if let Some(alias) = chain_to_load(row, query, leaf, missing)? {
                    let _ = t.__rustango_load_related_my(row, alias, first_hop)?;
                }
            }
            Ok(out(key_cell(row, key)?, t))
        }
        #[cfg(feature = "sqlite")]
        RowRef::Sqlite(row) => {
            let mut t = match sqlite_at {
                Some(at) => T::__rustango_from_row_at_sqlite(row, at)?,
                None => <T as sqlx::FromRow<sqlx::sqlite::SqliteRow>>::from_row(row)?,
            };
            for &(leaf, first_hop) in leaves {
                if let Some(alias) = chain_to_load(row, query, leaf, missing)? {
                    let _ = t.__rustango_load_related_sqlite(row, alias, first_hop)?;
                }
            }
            Ok(out(key_cell(row, key)?, t))
        }
    })
    .await
}

/// The alias to decode the chain `leaf` from: all of it, or under
/// [`Missing::Unloaded`] its joined prefix (`None`: not even the first hop).
fn chain_to_load<R>(
    row: &R,
    query: &SelectQuery,
    leaf: &'static str,
    missing: Missing,
) -> Result<Option<&'static str>, sqlx::Error>
where
    R: sqlx::Row,
    for<'a> &'a str: sqlx::ColumnIndex<R>,
{
    match missing {
        Missing::Error => Ok(Some(leaf)),
        Missing::Unloaded => joined_prefix(row, query, leaf),
    }
}

/// The `key` column of `row`; `Null` when there is none.
fn key_cell<R: decode::DecodeRow>(
    row: &R,
    key: Option<(&str, Option<crate::core::FieldType>)>,
) -> Result<SqlValue, sqlx::Error>
where
    for<'a> &'a str: sqlx::ColumnIndex<R>,
{
    key.map_or(Ok(SqlValue::Null), |(name, ty)| {
        decode::named_cell(row, name, ty)
    })
}

/// Gives `QuerySet` a `fetch(&Pool)` method that works on any
/// backend. `select_related` joins are decoded for you.
pub trait FetcherPool<T>
where
    T: Model + DecodeModel,
{
    /// Compile the queryset and fetch every matching row.
    ///
    /// # Errors
    /// [`ExecError`] for schema, SQL-writing, or driver failures.
    fn fetch(
        self,
        pool: &Pool,
    ) -> impl std::future::Future<Output = Result<Vec<T>, ExecError>> + Send;
}

impl<T> FetcherPool<T> for QuerySet<T>
where
    T: Model + DecodeModel,
{
    async fn fetch(self, pool: &Pool) -> Result<Vec<T>, ExecError> {
        let select = self.compile()?;
        select_rows_pool_with_related(&select, pool).await
    }
}

// `_on` twins of the pool methods: run on a held `PoolConn`, a `PoolTx`,
// or any Postgres sqlx executor.
impl<T> QuerySet<T>
where
    T: Model + DecodeModel,
{
    /// [`FetcherPool::fetch`] on a [`SqlExecutor`], e.g. a connection
    /// from [`Pool::acquire`] shared by a handler's queries. On Postgres
    /// it also takes `Tenant::conn()`, which holds the tenant's `search_path`.
    ///
    /// # Errors
    /// As [`FetcherPool::fetch`].
    pub async fn fetch_on<'c, E: SqlExecutor<'c>>(self, exec: E) -> Result<Vec<T>, ExecError> {
        let select = self.compile()?;
        select_rows_with_related_on(exec, &select).await
    }

    /// [`Self::first`] on a [`SqlExecutor`].
    ///
    /// # Errors
    /// As [`Self::first`].
    pub async fn first_on<'c, E: SqlExecutor<'c>>(self, exec: E) -> Result<Option<T>, ExecError> {
        let qs = ensure_pk_ordering(self, /*reverse=*/ false);
        Ok(qs.limit(1).fetch_on(exec).await?.into_iter().next())
    }
}

impl<T: Model + Send> QuerySet<T> {
    /// [`CounterPool::count`] on a [`SqlExecutor`].
    ///
    /// # Errors
    /// As [`CounterPool::count`].
    pub async fn count_on<'c, E: SqlExecutor<'c>>(self, exec: E) -> Result<i64, ExecError> {
        let Some(select) = self.compile_unless_none()? else {
            return Ok(0);
        };
        count_rows_on(exec, &CountQuery::from_select(select)).await
    }

    /// [`ExistsPool::exists`] on a [`SqlExecutor`].
    ///
    /// # Errors
    /// As [`ExistsPool::exists`].
    pub async fn exists_on<'c, E: SqlExecutor<'c>>(self, exec: E) -> Result<bool, ExecError> {
        let Some(select) = self.compile_unless_none()? else {
            return Ok(false);
        };
        Ok(count_rows_on(exec, &CountQuery::exists(select)).await? > 0)
    }
}

// Single-row sugar over `FetcherPool`. Each method sets an
// `order_by`, adds `limit(1)` and forwards to `fetch`.
impl<T> crate::query::QuerySet<T>
where
    T: Model + DecodeModel,
{
    /// Fetch the first row by the current ordering, or `None` when
    /// nothing matches. With no `order_by`, it sorts by primary key
    /// ASC, so the result is stable.
    ///
    /// # Errors
    /// As [`FetcherPool::fetch`].
    pub async fn first(self, pool: &Pool) -> Result<Option<T>, ExecError> {
        let qs = ensure_pk_ordering(self, /*reverse=*/ false);
        let rows = qs.limit(1).fetch(pool).await?;
        Ok(rows.into_iter().next())
    }

    /// Fetch the last row by the current ordering, or `None` when
    /// nothing matches. It flips every sort direction and takes the
    /// first row, so no `OFFSET COUNT(*) - 1` is needed. With no
    /// `order_by`, it sorts by primary key DESC. On a sliced queryset
    /// (`limit` / `offset`) it reads the slice and returns its last row.
    ///
    /// # Errors
    /// As [`FetcherPool::fetch`].
    pub async fn last(self, pool: &Pool) -> Result<Option<T>, ExecError> {
        // A non-empty tail ends at the table's last row: two bounded reads.
        if self.is_offset_only() {
            if self.clone().limit(1).fetch(pool).await?.is_empty() {
                return Ok(None);
            }
            let qs = ensure_pk_ordering(self.without_offset(), /*reverse=*/ true);
            return Ok(qs.limit(1).fetch(pool).await?.into_iter().next());
        }
        // Flipping would move the window to the other end of the table.
        if self.is_sliced() {
            let qs = ensure_pk_ordering(self, /*reverse=*/ false);
            return Ok(qs.fetch(pool).await?.pop());
        }
        let qs = ensure_pk_ordering(self, /*reverse=*/ true);
        let rows = qs.limit(1).fetch(pool).await?;
        Ok(rows.into_iter().next())
    }

    /// Fetch the row with the smallest non-NULL `field`, or `None` when
    /// nothing matches. It replaces any `order_by` already set.
    ///
    /// # Errors
    /// As [`FetcherPool::fetch`]. After a set operation a nullable `field`
    /// is refused: [`QueryError::AfterSetOperation`](crate::core::QueryError).
    pub async fn earliest(self, field: &str, pool: &Pool) -> Result<Option<T>, ExecError> {
        self.end_by(field, false, pool).await
    }

    /// Fetch the row with the largest non-NULL `field`, or `None` when
    /// nothing matches. It replaces any `order_by` already set.
    ///
    /// # Errors
    /// As [`Self::earliest`].
    pub async fn latest(self, field: &str, pool: &Pool) -> Result<Option<T>, ExecError> {
        self.end_by(field, true, pool).await
    }

    /// One end of `field`. NULLs are skipped, as each backend sorts them
    /// to a different end.
    async fn end_by(self, field: &str, desc: bool, pool: &Pool) -> Result<Option<T>, ExecError> {
        // Merged rows take no filter; a column with no NULLs needs none.
        let no_nulls = T::SCHEMA.field(field).is_some_and(|f| !f.nullable);
        let set = if self.has_set_operation() && no_nulls {
            self
        } else {
            self.filter(&format!("{field}__isnull"), false)
        };
        let rows = set.reorder(&[(field, desc)]).limit(1).fetch(pool).await?;
        Ok(rows.into_iter().next())
    }

    /// Fetch the row with this PK that also matches the queryset's
    /// filters, or `None`. Unlike `Model::find(pk, &pool)`, the
    /// filters already on the queryset still apply.
    ///
    /// ```ignore
    /// let post = Post::objects()
    ///     .filter("published", true)
    ///     .find(42_i64, &pool).await?;
    /// // Some(post) only when row 42 is also published.
    /// ```
    ///
    /// A model with no primary key gives
    /// `ExecError::Query(QueryError::UnknownField)`.
    ///
    /// # Errors
    /// As [`FetcherPool::fetch`].
    pub async fn find(self, pk: impl Into<SqlValue>, pool: &Pool) -> Result<Option<T>, ExecError> {
        self.where_key(pk).first(pool).await
    }

    /// [`Self::first`], but an empty result is an error instead of
    /// `None`. The queryset's filters still apply, so it fails only
    /// when nothing matches them.
    ///
    /// # Errors
    /// As [`Self::first`]; additionally
    /// `ExecError::Driver(sqlx::Error::RowNotFound)` when the
    /// queryset returns no rows.
    pub async fn first_or_fail(self, pool: &Pool) -> Result<T, ExecError> {
        match self.first(pool).await? {
            Some(row) => Ok(row),
            None => Err(ExecError::Driver(sqlx::Error::RowNotFound)),
        }
    }

    /// [`Self::find`], but a miss is an error instead of `None`.
    ///
    /// ```ignore
    /// let post = Post::objects()
    ///     .filter("published", true)
    ///     .find_or_fail(42_i64, &pool).await?;
    /// // -> Ok(post) when row 42 is published;
    /// //    Err(RowNotFound) when missing or not published.
    /// ```
    ///
    /// # Errors
    /// As [`Self::first_or_fail`].
    pub async fn find_or_fail(self, pk: impl Into<SqlValue>, pool: &Pool) -> Result<T, ExecError> {
        self.where_key(pk).first_or_fail(pool).await
    }

    /// Fetch the one row matching this queryset. It is an error if
    /// no row matches ([`sqlx::Error::RowNotFound`]) or if more than
    /// one does ([`ExecError::MultipleRowsReturned`]). Uses `LIMIT 2`,
    /// so it does not scan the whole result.
    ///
    /// ```ignore
    /// let post = Post::objects()
    ///     .filter("slug", "hello-world".to_string())
    ///     .sole(&pool).await?;
    /// ```
    ///
    /// # Errors
    /// As [`FetcherPool::fetch`]; additionally
    /// `ExecError::Driver(sqlx::Error::RowNotFound)` on empty
    /// result, [`ExecError::MultipleRowsReturned`] on >1 matches.
    pub async fn sole(self, pool: &Pool) -> Result<T, ExecError> {
        let mut rows = self.limit(2).fetch(pool).await?;
        match rows.len() {
            0 => Err(ExecError::Driver(sqlx::Error::RowNotFound)),
            1 => Ok(rows.remove(0)),
            n => Err(ExecError::MultipleRowsReturned {
                op: "sole",
                table: T::SCHEMA.name,
                count: n,
            }),
        }
    }

    /// The largest row by the column in
    /// `#[rustango(get_latest_by = "<col>")]`. Use [`Self::latest`]
    /// to name the field yourself.
    ///
    /// # Errors
    /// As [`FetcherPool::fetch`]; also an error when the model does
    /// not declare `get_latest_by`.
    pub async fn latest_default(self, pool: &Pool) -> Result<Option<T>, ExecError> {
        let Some((field, attr_desc)) = T::SCHEMA.get_latest_by else {
            return Err(ExecError::Driver(sqlx::Error::Configuration(
                ::std::format!(
                    "`{model}::latest_default()` requires `#[rustango(get_latest_by = \"<col>\")]`",
                    model = T::SCHEMA.name
                )
                .into(),
            )));
        };
        // The attribute only names the column; `.latest()` is always
        // the descending end.
        let _ = attr_desc;
        self.latest(field, pool).await
    }

    /// The other end of [`Self::latest_default`].
    ///
    /// # Errors
    /// As [`Self::latest_default`].
    pub async fn earliest_default(self, pool: &Pool) -> Result<Option<T>, ExecError> {
        let Some((field, _attr_desc)) = T::SCHEMA.get_latest_by else {
            return Err(ExecError::Driver(sqlx::Error::Configuration(
                ::std::format!(
                    "`{model}::earliest_default()` requires `#[rustango(get_latest_by = \"<col>\")]`",
                    model = T::SCHEMA.name
                )
                .into(),
            )));
        };
        self.earliest(field, pool).await
    }

    /// Read the results
    /// `chunk_size` rows at a time with `LIMIT N OFFSET M`, so a huge
    /// export never has to fit in memory. The queryset is compiled
    /// here, so a schema error surfaces before the first chunk.
    ///
    /// ```ignore
    /// // Two iteration styles, both work:
    /// let mut iter = Post::objects()
    ///     .where_(Post::published.eq(true))
    ///     .order_by(&[("id", false)])
    ///     .iterator(2_000)?;
    ///
    /// // 1. Whole-chunk loop:
    /// while let Some(chunk) = iter.next_chunk(&pool).await? {
    ///     for post in chunk { /* … */ }
    /// }
    ///
    /// // 2. Row-by-row loop (buffer one chunk internally):
    /// while let Some(post) = iter.next_row(&pool).await? {
    ///     /* … */
    /// }
    /// ```
    ///
    /// **Set an order.** Without a stable sort, `OFFSET` returns
    /// unpredictable rows across chunks. Call
    /// `.order_by(&[("pk", …)])` first. This is not enforced, since
    /// some drains do not care about order.
    ///
    /// **Cost.** Each chunk re-runs the query with a larger offset,
    /// and the database scans the skipped rows every time, so deep
    /// paging does O(n²) work. For real streaming on Postgres, use
    /// `transaction()` with sqlx's `fetch(...)` Stream API. This
    /// chunker is the simple option that works on every backend.
    ///
    /// **Writes can skew the result.** Each chunk is its own query,
    /// so a row inserted ahead of the offset can be missed, and a
    /// delete can shift a row into the next chunk and return it
    /// twice. Read-only or append-only tables are fine.
    ///
    /// **Inside an [`atomic`] block on the pool** each chunk runs on the
    /// block's transaction, keeps its row locks, and pages by primary key
    /// (`WHERE pk > last`) instead of OFFSET, so rows the loop updates out
    /// of the filter are not skipped. Order by the primary key only, or not
    /// at all; another order returns [`ExecError::InAtomic`].
    ///
    /// **Outside a block `select_for_update()` is lost:** each chunk
    /// runs in its own implicit transaction, so row locks are released
    /// between chunks.
    ///
    /// # Errors
    /// [`QueryError`](crate::core::QueryError) if the queryset fails
    /// to compile.
    ///
    /// # Panics
    /// If `chunk_size <= 0`. Such a size would silently yield no
    /// rows, which is almost always a bug.
    pub fn iterator(self, chunk_size: i64) -> Result<ChunkedIter<T>, crate::core::QueryError> {
        assert!(
            chunk_size > 0,
            "QuerySet::iterator: chunk_size must be > 0; got {chunk_size}"
        );
        let query = self.compile()?;
        // Chunks page within the queryset's own window.
        let (limit, offset) = if query.compound.is_empty() {
            (query.limit, query.offset)
        } else {
            (query.compound_limit, query.compound_offset)
        };
        let offset = offset.unwrap_or(0).max(0);
        Ok(ChunkedIter {
            query,
            chunk_size,
            offset,
            end: limit.map(|n| offset.saturating_add(n.max(0))),
            exhausted: false,
            buffer: std::collections::VecDeque::new(),
            seen: 0,
            last_key: None,
            _model: std::marker::PhantomData,
        })
    }

    /// Fetch rows
    /// by a list of column values and return them in a `HashMap`
    /// keyed by that column.
    ///
    /// `column` is a typed [`crate::core::Column`], so the compiler
    /// checks it against the model. The SQL becomes
    /// `… WHERE <column> IN (…)`. `extract` reads the key off each
    /// fetched row, which also lets you choose how to unwrap
    /// `Auto<T>` or `ForeignKey<T, K>`.
    ///
    /// An empty `ids` returns an empty map and runs no SQL.
    ///
    /// ```ignore
    /// use std::collections::HashMap;
    /// use rustango::sql::Auto;
    ///
    /// // Keyed by the Auto<i64> PK. A fetched row is always Set.
    /// let books: HashMap<i64, Book> = Book::objects()
    ///     .in_bulk(Book::id, [1_i64, 2, 3], |b| match b.id {
    ///         Auto::Set(v) => v,
    ///         Auto::Unset  => unreachable!("fetched row has PK"),
    ///     }, &pool)
    ///     .await?;
    ///
    /// // Or key by any other unique column.
    /// let books_by_isbn: HashMap<String, Book> = Book::objects()
    ///     .in_bulk(Book::isbn, ["isbn-1", "isbn-2"], |b| b.isbn.clone(), &pool)
    ///     .await?;
    /// ```
    ///
    /// If two rows share a key, which only happens on a non-unique
    /// column, the later row wins. Prefer a unique column.
    ///
    /// # Errors
    /// As [`FetcherPool::fetch`];
    /// [`ExecError::InListUnsplittable`] when `ids` exceed one `IN` list
    /// and the queryset has a limit or offset, or binds of its own fill the cap.
    pub async fn in_bulk<C, K, I, F>(
        self,
        column: C,
        ids: I,
        extract: F,
        pool: &Pool,
    ) -> Result<std::collections::HashMap<K, T>, ExecError>
    where
        C: crate::core::Column<Model = T>,
        K: Eq + std::hash::Hash + Into<crate::core::SqlValue>,
        I: IntoIterator<Item = K>,
        F: Fn(&T) -> K,
    {
        // `column` only carries the `Column<Model = T>` bound; the
        // filter below uses its field `NAME`.
        let _ = column;
        let id_values: Vec<crate::core::SqlValue> = ids.into_iter().map(|v| v.into()).collect();
        if id_values.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let rows = fetch_in_chunks(pool, &self, id_values, |keys| {
            self.clone()
                .filter_op(
                    C::NAME,
                    crate::core::Op::In,
                    crate::core::SqlValue::List(keys),
                )
                .fetch(pool)
        })
        .await?
        // Keyed into a map, so a row two lists return lands once.
        .rows();
        let mut out = std::collections::HashMap::with_capacity(rows.len());
        for row in rows {
            let key = extract(&row);
            out.insert(key, row);
        }
        Ok(out)
    }
}

mod get_or_create;
#[cfg(feature = "_dynmodels")]
pub(crate) use get_or_create::Savepoint;
pub use get_or_create::{
    get_or_create, get_or_create_as, get_or_create_tx, update_or_create, update_or_create_tx,
};

/// Give the queryset a deterministic order before taking one row.
/// An existing `order_by` is kept, or flipped when `reverse`;
/// otherwise the model's primary key is used.
fn ensure_pk_ordering<T: Model>(
    qs: crate::query::QuerySet<T>,
    reverse: bool,
) -> crate::query::QuerySet<T> {
    if !qs.has_order_by() {
        let pk = T::SCHEMA.primary_key().map(|f| f.name);
        if let Some(pk_name) = pk {
            return qs.reorder(&[(pk_name, reverse)]);
        }
        // No PK: leave the order empty and take whatever row the
        // dialect returns first.
        qs
    } else if reverse {
        qs.flip_order_by()
    } else {
        qs
    }
}

/// [`FetcherPool`] for an open transaction, so a read and the writes
/// that follow it share one transaction.
pub trait FetcherTx<T>
where
    T: Model + DecodeModel,
{
    /// Compile the queryset and fetch every matching row inside the
    /// open transaction.
    ///
    /// # Errors
    /// As [`FetcherPool::fetch`].
    fn fetch_tx(
        self,
        tx: &mut PoolTx<'_>,
    ) -> impl std::future::Future<Output = Result<Vec<T>, ExecError>> + Send;
}

impl<T> FetcherTx<T> for QuerySet<T>
where
    T: Model + DecodeModel,
{
    async fn fetch_tx(self, tx: &mut PoolTx<'_>) -> Result<Vec<T>, ExecError> {
        let select = self.compile()?;
        select_rows_tx_with_related(&select, tx).await
    }
}

mod iter;
pub use iter::ChunkedIter;

#[cfg(all(test, feature = "sqlite"))]
mod ddl_in_block_tests {
    use super::*;

    /// Non-transactional DDL is refused in a block on any backend; SQLite
    /// runs transactional DDL in it.
    #[tokio::test]
    async fn non_transactional_ddl_is_refused_in_a_block() {
        let pool = Pool::connect("sqlite::memory:").await.unwrap();
        assert!(refuse_ddl_in_block(&pool, Ddl::NonTransactional).is_ok());
        let p = pool.clone();
        atomic(&pool, move |_tx| {
            Box::pin(async move {
                let r = refuse_ddl_in_block(&p, Ddl::NonTransactional);
                assert!(matches!(r, Err(ExecError::InAtomic { .. })), "got {r:?}");
                assert!(refuse_ddl_in_block(&p, Ddl::Transactional).is_ok());
                Ok::<_, ExecError>(())
            })
        })
        .await
        .unwrap();
    }
}

#[cfg(test)]
mod in_chunk_tests {
    use super::*;

    #[test]
    fn integer_widths_dedupe_as_one_key() {
        use crate::sql::writers::dedupe_key;
        assert_eq!(dedupe_key(&SqlValue::I32(1)), dedupe_key(&SqlValue::I64(1)));
        assert_eq!(dedupe_key(&SqlValue::I16(1)), dedupe_key(&SqlValue::I64(1)));
        assert_ne!(dedupe_key(&SqlValue::I64(1)), dedupe_key(&SqlValue::I64(2)));
        assert_ne!(
            dedupe_key(&SqlValue::String("1".into())),
            dedupe_key(&SqlValue::I64(1))
        );
    }

    #[test]
    fn a_query_that_cannot_be_split_is_refused() {
        assert_eq!(in_chunk_size("t", 10, 10, true).unwrap(), 10);
        assert!(matches!(
            in_chunk_size("t", 11, 10, true),
            Err(ExecError::InListUnsplittable {
                keys: 11,
                max: 10,
                ..
            })
        ));
        assert_eq!(in_chunk_size("t", 11, 10, false).unwrap(), 10);
        assert!(matches!(
            in_chunk_size("t", 5, 0, false),
            Err(ExecError::InListUnsplittable { max: 0, .. })
        ));
    }

    #[test]
    fn rows_per_batch_fits_the_bind_cap_and_the_row_cap() {
        let pg = &crate::sql::Postgres;
        assert_eq!(rows_per_batch(pg, 6, 100), 100);
        assert_eq!(rows_per_batch(pg, 6, usize::MAX), 65535 / 6);
        assert_eq!(
            rows_per_batch(&crate::sql::Sqlite, 3, usize::MAX),
            32766 / 3
        );
        // A row wider than the cap still gets a batch of its own.
        assert_eq!(rows_per_batch(pg, 70_000, usize::MAX), 1);
        assert_eq!(rows_per_batch(pg, 0, 0), 1);
    }
}

#[cfg(all(test, feature = "mysql"))]
mod generated_pk_tests {
    use super::*;
    use crate::core::{FieldSchema, FieldType};

    #[test]
    fn a_mysql_id_too_wide_for_the_pk_is_refused() {
        let id = |n| crate::sql::InsertReturningPool::MySqlAutoId(n);
        let small = FieldSchema::new("id", "id", FieldType::I16);
        let int = FieldSchema::new("id", "id", FieldType::I32);
        assert_eq!(generated_pk(&id(7), &small, "t").unwrap(), SqlValue::I16(7));
        for (n, f) in [(70_000, &small), (3_000_000_000, &int)] {
            assert!(matches!(
                generated_pk(&id(n), f, "t"),
                Err(ExecError::GeneratedPkUnreadable { table: "t", .. })
            ));
        }
    }
}

#[cfg(test)]
mod last_per_conflict_key_tests {
    use super::*;
    use crate::core::{ConflictClause, FieldSchema, FieldType, ModelSchema};

    const ROW: &ModelSchema = &{
        const FIELDS: &[FieldSchema] = &[
            FieldSchema::new("a", "a", FieldType::I64),
            FieldSchema::new("b", "b", FieldType::I64),
            FieldSchema::new("v", "v", FieldType::I64),
        ];
        let mut s = ModelSchema::new("UpsertRow", "upsert_row");
        s.fields = FIELDS;
        s
    };

    /// An upsert of `(a, b, v)` rows on the `target` key.
    fn upsert(target: &[&'static str], rows: Vec<[SqlValue; 3]>) -> BulkInsertQuery {
        let mut q = BulkInsertQuery::new(
            ROW,
            vec!["a", "b", "v"],
            rows.into_iter().map(Vec::from).collect(),
        );
        q.on_conflict = Some(ConflictClause::DoUpdate {
            target: target.to_vec(),
            update_columns: vec!["v"],
        });
        q
    }

    fn kept(q: &BulkInsertQuery) -> Vec<SqlValue> {
        BulkInsertQuery::last_per_conflict_key(Cow::Borrowed(q))
            .rows
            .iter()
            .map(|r| r[2].clone())
            .collect()
    }

    fn row(a: Option<i64>, b: i64, v: i64) -> [SqlValue; 3] {
        [
            a.map_or(SqlValue::Null, SqlValue::I64),
            SqlValue::I64(b),
            SqlValue::I64(v),
        ]
    }

    #[test]
    fn null_keys_never_collapse() {
        let q = upsert(
            &["a"],
            vec![row(None, 1, 1), row(None, 1, 2), row(Some(1), 1, 3)],
        );
        assert_eq!(
            kept(&q),
            [SqlValue::I64(1), SqlValue::I64(2), SqlValue::I64(3)]
        );
        // A composite key with one NULL part is no key either.
        let q = upsert(&["a", "b"], vec![row(None, 1, 1), row(None, 1, 2)]);
        assert_eq!(kept(&q), [SqlValue::I64(1), SqlValue::I64(2)]);
    }

    #[test]
    fn a_composite_key_matches_on_every_part() {
        let q = upsert(
            &["a", "b"],
            vec![row(Some(1), 1, 1), row(Some(1), 2, 2), row(Some(1), 1, 3)],
        );
        assert_eq!(kept(&q), [SqlValue::I64(2), SqlValue::I64(3)]);
    }

    /// The repeat is resolved before chunking: the earlier row is gone from
    /// the first batch, not left to clash with the later one in another.
    #[cfg(feature = "sqlite")]
    #[test]
    fn a_key_repeated_across_a_chunk_boundary_keeps_the_last() {
        let d = &crate::sql::Sqlite;
        let per_batch = i64::try_from(rows_per_batch(d, 3, usize::MAX)).unwrap();
        let mut rows: Vec<[SqlValue; 3]> = (0..per_batch).map(|i| row(Some(i), 0, i)).collect();
        rows.push(row(Some(0), 0, -1));
        let batches =
            compile_bulk_insert_batches(d, Cow::Owned(upsert(&["a", "b"], rows))).unwrap();
        let params: Vec<&SqlValue> = batches.iter().flat_map(|s| s.params()).collect();
        assert_eq!(params.len(), usize::try_from(per_batch).unwrap() * 3);
        assert_eq!(
            params[..3],
            [&SqlValue::I64(1), &SqlValue::I64(0), &SqlValue::I64(1)]
        );
        assert_eq!(params[params.len() - 1], &SqlValue::I64(-1));
    }
}

/// An owned query's values move into the compiled statements: the bound
/// `String` is the caller's own buffer, not a copy.
#[cfg(all(test, feature = "sqlite"))]
mod owned_compile_tests {
    use super::*;
    use crate::core::{FieldSchema, FieldType, ModelSchema};

    const ROW: &ModelSchema = &{
        const FIELDS: &[FieldSchema] = &[
            {
                let mut f = FieldSchema::new("id", "id", FieldType::I64);
                f.primary_key = true;
                f
            },
            FieldSchema::new("s", "s", FieldType::String),
        ];
        let mut s = ModelSchema::new("OwnedRow", "owned_row");
        s.fields = FIELDS;
        s
    };

    /// `n` rows of `(id, text)` and the address of each text buffer.
    fn rows(n: i64) -> (Vec<Vec<SqlValue>>, Vec<*const u8>) {
        let texts: Vec<String> = (0..n).map(|i| format!("row {i}")).collect();
        let ptrs = texts.iter().map(|t| t.as_ptr()).collect();
        let rows = (0..n)
            .zip(texts)
            .map(|(i, t)| vec![SqlValue::I64(i), SqlValue::String(t)])
            .collect();
        (rows, ptrs)
    }

    fn bound_ptrs(stmts: &[crate::sql::CompiledStatement]) -> Vec<*const u8> {
        stmts
            .iter()
            .flat_map(|s| s.params())
            .filter_map(|v| match v {
                SqlValue::String(t) => Some(t.as_ptr()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn bulk_insert_moves_values_in_one_or_many_batches() {
        let d = &crate::sql::Sqlite;
        let per_batch = i64::try_from(rows_per_batch(d, 2, usize::MAX)).unwrap();
        for n in [3, per_batch + 3] {
            let (rows, ptrs) = rows(n);
            let q = BulkInsertQuery::new(ROW, vec!["id", "s"], rows);
            let stmts = compile_bulk_insert_batches(d, Cow::Owned(q)).unwrap();
            assert_eq!(stmts.len(), if n > per_batch { 2 } else { 1 });
            assert_eq!(bound_ptrs(&stmts), ptrs, "{n} rows were copied");
        }
    }

    #[test]
    fn bulk_update_moves_values_in_one_or_many_batches() {
        let d = &crate::sql::Sqlite;
        for (n, max) in [(3, usize::MAX), (5, 2)] {
            let (rows, ptrs) = rows(n);
            let q = BulkUpdateQuery::new(ROW, vec!["s"], rows);
            let stmts = compile_bulk_update_batches(d, Cow::Owned(q), max).unwrap();
            assert_eq!(bound_ptrs(&stmts), ptrs, "{n} rows were copied");
        }
    }

    #[test]
    fn insert_moves_values() {
        let (mut rows, ptrs) = rows(1);
        let q = InsertQuery::new(ROW, vec!["id", "s"], rows.remove(0));
        let stmt = crate::sql::Sqlite
            .compile_insert_cow(Cow::Owned(q))
            .unwrap();
        assert_eq!(bound_ptrs(&[stmt]), ptrs);
    }
}

#[cfg(test)]
mod pool_dispatch_tests {
    // All inner tests are `#[cfg(feature = "mysql")]` gated; without
    // that feature the imports show as unused.
    #[allow(unused_imports)]
    use super::*;

    /// A `Pool::Mysql` must pick the MySQL dialect, so the SQL it
    /// ships uses backticks and `?`. No live DB needed.
    #[cfg(feature = "mysql")]
    #[tokio::test]
    async fn mysql_pool_dispatch_uses_mysql_dialect() {
        let my = crate::sql::MySqlPoolOptions::new()
            .max_connections(1)
            .connect_lazy("mysql://user:pass@localhost:1/none")
            .unwrap();
        let pool: Pool = my.into();
        // Guards against a refactor hard-coding Postgres.
        assert_eq!(pool.dialect().kind(), crate::sql::DialectKind::Mysql);
        assert_eq!(pool.dialect().quote_ident("col"), "`col`");
        assert_eq!(pool.dialect().placeholder(1), "?");
    }

    /// The same for Postgres: both arms of the dispatch are reachable.
    #[cfg(feature = "postgres")]
    #[tokio::test]
    async fn postgres_pool_dispatch_uses_postgres_dialect() {
        let pg = crate::sql::PgPoolOptions::new()
            .max_connections(1)
            .connect_lazy("postgres://localhost:1/none")
            .unwrap();
        let pool: Pool = pg.into();
        assert_eq!(pool.dialect().kind(), crate::sql::DialectKind::Postgres);
        assert_eq!(pool.dialect().quote_ident("col"), "\"col\"");
        assert_eq!(pool.dialect().placeholder(1), "$1");
    }

    /// Compile-time guard for the `MaybeMyFromRow` blanket impl.
    /// `()` implements sqlx's `FromRow<R>` for any `R`, so it is the
    /// safest probe under either feature set.
    #[test]
    fn maybe_my_from_row_resolves_for_unit_type() {
        fn check<T: super::MaybeMyFromRow>() {}
        check::<()>();
    }

    /// `select_related_leaves` reduces join aliases to the deepest in
    /// each FK chain, paired with the first-hop alias.
    #[test]
    fn select_related_leaves_keeps_deepest_chain_aliases() {
        // Single-hop FKs come back as (alias, alias).
        assert_eq!(
            super::select_related_leaves(&["author", "editor"]),
            vec![("author", "author"), ("editor", "editor")],
        );
        // A multi-hop chain emits a join per hop; only the leaf survives,
        // paired with the first hop (where the base FK lives).
        assert_eq!(
            super::select_related_leaves(&[
                "author",
                "author__profile",
                "author__profile__country"
            ]),
            vec![("author__profile__country", "author")],
        );
        // A single-hop FK alongside a chain.
        assert_eq!(
            super::select_related_leaves(&["editor", "author", "author__profile"]),
            vec![("editor", "editor"), ("author__profile", "author")],
        );
        // A shared prefix without a `__` boundary keeps both:
        // `authorship` is not a child of `author`.
        assert_eq!(
            super::select_related_leaves(&["author", "authorship"]),
            vec![("author", "author"), ("authorship", "authorship")],
        );
    }
}

tokio::task_local! {
    /// Set while a migration data step runs (5.4).
    static IN_MIGRATION_STEP: ();
}

/// Run `f` as a migration data step: every `&Pool` entry point refuses
/// inside it, so the step writes only through its own unit.
pub(crate) async fn migration_step<F: std::future::Future>(f: F) -> F::Output {
    IN_MIGRATION_STEP.scope((), f).await
}

/// Whether a migration data step is running on this task.
pub(crate) fn in_migration_step() -> bool {
    IN_MIGRATION_STEP.try_with(|()| ()).is_ok()
}

/// The escape guard of the `&Pool` entry points.
///
/// # Errors
/// [`ExecError::InMigrationStep`] inside a migration data step.
pub(crate) fn refuse_in_migration_step() -> Result<(), ExecError> {
    if in_migration_step() {
        return Err(ExecError::InMigrationStep);
    }
    Ok(())
}
