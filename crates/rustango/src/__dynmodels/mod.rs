//! What the `rustango-dynmodels` crate uses from core. No other crate may
//! use it, and it has no stability promise: only a new minor version changes it.
//!
//! It keeps the tenant rules here. A `TenantPin` comes only from a pool, the
//! schema a statement names is never handed out, and only `TenantPin::on`
//! gives a way to run one.

use crate::sql;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::BoxFuture;
use serde_json::Value;

use crate::core::{
    intern, is_framework_table, is_temp_table_name, AggregateQuery, BulkInsertQuery,
    BulkUpdateQuery, CountQuery, DecimalSpec, DeleteQuery, FieldSchema, FieldType, GenericM2MEntry,
    InsertQuery, Model, ModelEntry, ModelSchema, OrderItem, QueryError, SelectQuery, SqlValue,
    UpdateQuery, WhereExpr,
};
use crate::forms::body::{read_member, BodyMap, BodyValue};
use crate::forms::{absent_takes_default, collect_insert_values_with, Encoding, FormError};
use crate::migrate::v2::catalog::{self, read_table};
use crate::migrate::v2::render::TableRef;
use crate::migrate::v2::typemap;
use crate::orm::audit::{self, runtime, AuditOp};
use crate::query::QuerySet;
pub use crate::sql::error::RuleText;
use crate::sql::executor::row_to_json::Cell as RowCell;
use crate::sql::schema_alias::{self, in_tenant_schema};
use crate::sql::{
    executor, Dialect, DialectKind, ExecError, Pool, PoolId, PoolRef, PoolTx, SchemaAliasError,
    SqlExecutor,
};

#[cfg(feature = "admin")]
mod admin;
mod ddl;
mod limit;
mod links;
#[cfg(any(feature = "admin", feature = "tenancy"))]
mod web;
#[cfg(feature = "admin")]
pub(crate) use admin::admin_tables;
#[cfg(feature = "admin")]
pub use admin::{
    admin_rows, app_judges_rows, held_now, install_admin_tables, AdminButton, AdminFound,
    AdminRows, AdminTable, AdminTableError, AdminTableName, AdminTables, HeldNow,
};
pub use ddl::{
    answer_cell, apply_change, column_slot, column_slots, fk_constraint_name, own_function,
    query_slot, server_version, table_slot, trigger_names, unique_constraint_name, ChangeError,
    Changer, DdlTarget, Found, FunctionChange, KeepOld, RowTriggers, StoredQuery, TableChange,
    TriggerChange, ViewChange,
};
pub use limit::{is_lock_wait, is_stale_table, within, Asks, Stopped};
pub use links::{alias_of, Below, FindLinks, LinksError, LiveLinks, RowLinks};
#[cfg(feature = "tenancy")]
pub use web::owner_column;
#[cfg(any(feature = "admin", feature = "tenancy"))]
pub use web::{
    broken_rule_answer, check_cursor_field, check_json_path, database_answer, mount, not_found,
    refused_value_answer, still_referenced_answer, viewset, with_prefix, CallerNeed, RequestPin,
    RequestRefused, Throttle, WebAnswer,
};

#[cfg(test)]
mod tests;

/// The pool a model was read from, and the tenant schema its statements
/// name. It does not keep the pool open.
#[derive(Clone)]
pub struct TenantPin {
    pool: PoolRef,
    kind: DialectKind,
    schema: Option<Arc<str>>,
    /// The tenant whose share of an [`Interner`] its shapes take.
    owner: Option<Arc<str>>,
}

impl TenantPin {
    #[must_use]
    pub fn of(pool: &Pool) -> Self {
        Self {
            pool: PoolRef::of(pool),
            kind: pool.dialect().kind(),
            schema: sql::tenant_schema_of(pool).map(Arc::from),
            owner: sql::tenant_of(pool).map(Arc::from),
        }
    }

    #[must_use]
    pub fn kind(&self) -> DialectKind {
        self.kind
    }

    /// Both name one pool.
    #[must_use]
    pub fn same(&self, other: &Self) -> bool {
        self.pool.same(&other.pool)
    }

    /// `true` once the pool is closed or dropped.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.pool.is_closed()
    }

    /// The one way to run a statement; `None` when `exec` runs on another pool.
    pub fn on<'c, E: SqlExecutor<'c>>(&self, exec: E) -> Option<Pinned<E>> {
        (exec.pool_addr() == Some(self.pool.addr())).then(|| Pinned {
            exec,
            schema: self.schema.clone(),
        })
    }

    /// A model of `table`, which is where the table of `like` is; else as
    /// [`TablePlace::model`]. It asks the database nothing.
    ///
    /// # Errors
    /// [`BudgetSpent`].
    pub fn model_beside(
        &self,
        like: &'static ModelSchema,
        table: &str,
        (interner, shape): (&Interner, &[u8]),
        build: impl FnOnce(&mut Leak<'_>) -> ModelSchema,
    ) -> Result<&'static ModelSchema, BudgetSpent> {
        self.model_at((table, like.table_schema), (interner, shape), build)
    }

    fn model_at(
        &self,
        (table, named): (&str, Option<&str>),
        (interner, shape): (&Interner, &[u8]),
        build: impl FnOnce(&mut Leak<'_>) -> ModelSchema,
    ) -> Result<&'static ModelSchema, BudgetSpent> {
        let place = named.map(|n| format!("in {n}")).unwrap_or_default();
        let key = intern::key(&[b"dyn", table.as_bytes(), place.as_bytes(), shape]);
        interner.built(self.owner.as_deref(), key, |leak| {
            let mut schema = build(leak);
            // Hex only: it goes in a comment.
            schema.shape = Some(leak.str(&crate::hex::hex_encode(&key[..6])));
            schema.table = leak.str(table);
            schema.table_schema = named.map(|n| leak.str(n));
            schema
        })
    }
}

/// One cell to read: its field, its name in the result set and in the row. A
/// joined column has names of its own, which are not kept for good.
pub struct Cell<'a> {
    pub field: &'static FieldSchema,
    pub label: &'a str,
    pub key: &'a str,
}

impl Cell<'static> {
    /// `field` under its own names.
    #[must_use]
    pub fn of(field: &'static FieldSchema) -> Self {
        Self {
            field,
            label: field.column,
            key: field.name,
        }
    }
}

fn row_cells<'a>(cells: &[Cell<'a>]) -> Vec<RowCell<'a>> {
    let cell = |c: &Cell<'a>| RowCell {
        field: c.field,
        label: c.label,
        key: c.key,
    };
    cells.iter().map(cell).collect()
}

/// An executor on the pin's own pool. Each statement names the tenant's schema.
pub struct Pinned<E> {
    exec: E,
    schema: Option<Arc<str>>,
}

impl<'c, E: SqlExecutor<'c>> Pinned<E> {
    /// Rows as `cells`; one that does not decode is an error.
    ///
    /// # Errors
    /// [`ExecError`].
    pub async fn rows(
        self,
        query: &SelectQuery,
        cells: &[Cell<'_>],
    ) -> Result<Vec<Value>, ExecError> {
        let cells = row_cells(cells);
        let run = sql::cells_as_json_strict_on(self.exec, |d| d.compile_select(query), &cells);
        in_tenant_schema(self.schema, run).await
    }

    /// [`Self::rows`], which MySQL and MariaDB stop after `limit`; the others
    /// know it from [`within`].
    ///
    /// # Errors
    /// [`ExecError`].
    pub async fn rows_within(
        self,
        mut query: SelectQuery,
        cells: &[Cell<'_>],
        limit: Duration,
    ) -> Result<Vec<Value>, ExecError> {
        query.run_time_limit = Some(limit);
        self.rows(&query, cells).await
    }

    /// The first rows of a view's or a summary table's query, before it is saved.
    ///
    /// # Errors
    /// [`ExecError`].
    pub async fn answer(
        self,
        query: &AggregateQuery,
        cells: &[Cell<'_>],
        limit: Duration,
    ) -> Result<Vec<Value>, ExecError> {
        let cells = row_cells(cells);
        let render = |d: &dyn Dialect| sql::compile_answer(d, query, limit);
        let run = sql::cells_as_json_strict_on(self.exec, render, &cells);
        in_tenant_schema(self.schema, run).await
    }

    /// Insert every row `query` gives into `target`; returns how many.
    ///
    /// # Errors
    /// [`ExecError`].
    pub async fn fill(
        self,
        target: &'static ModelSchema,
        columns: &[&str],
        query: &AggregateQuery,
        limit: Duration,
    ) -> Result<u64, ExecError> {
        in_tenant_schema(self.schema, async move {
            let render = |d: &dyn Dialect| sql::compile_fill(d, target, columns, query, limit);
            let stmt = self.exec.render(render)?;
            let (sql, params) = stmt.into_parts();
            executor::write_on(self.exec, &sql, params).await
        })
        .await
    }

    /// # Errors
    /// [`ExecError`].
    pub async fn count(self, query: &CountQuery) -> Result<i64, ExecError> {
        in_tenant_schema(self.schema, sql::count_rows_on(self.exec, query)).await
    }

    /// Totals, one map per group; a cell that does not decode is an error.
    ///
    /// # Errors
    /// [`ExecError`].
    pub async fn aggregate(
        self,
        query: &AggregateQuery,
    ) -> Result<Vec<HashMap<String, SqlValue>>, ExecError> {
        let run = executor::fetch_aggregate_strict_on(self.exec, query);
        in_tenant_schema(self.schema, run).await
    }

    /// Insert one row; returns its key. This and the other writes also write
    /// the audit entries of a model with `audit_track`.
    ///
    /// # Errors
    /// [`ExecError`].
    pub async fn insert(
        self,
        mut query: InsertQuery,
        pk: &'static FieldSchema,
    ) -> Result<SqlValue, ExecError> {
        query.returning = vec![pk.column];
        if runtime::audits(query.model) {
            let work = self.in_tx(move |tx| {
                Box::pin(async move { audit::insert_tx_on(tx, &query, pk).await })
            });
            return work.await;
        }
        let run = executor::insert_returning_on(query.clone(), self.exec);
        let returning = in_tenant_schema(self.schema, run).await?;
        sql::inserted_pk(&query, &returning, pk)
    }

    /// Insert many rows, in statements as large as the database takes. When
    /// `query` updates the rows that are there, `same` finds those, in parts.
    ///
    /// # Errors
    /// [`ExecError`].
    pub async fn insert_many(
        self,
        query: BulkInsertQuery,
        same: Vec<WhereExpr>,
    ) -> Result<(), ExecError> {
        if runtime::audits(query.model) {
            let work = self.in_tx(move |tx| {
                Box::pin(async move {
                    match query.on_conflict {
                        Some(_) => runtime::upsert(tx, query, &same).await,
                        None => runtime::insert_many(tx, &query).await,
                    }
                })
            });
            return work.await;
        }
        let run = executor::bulk_insert_owned_on(query, self.exec);
        in_tenant_schema(self.schema, run).await.map(drop)
    }

    /// Set values of their own in many rows, found by the key.
    ///
    /// # Errors
    /// [`ExecError`].
    pub async fn update_many(self, query: &BulkUpdateQuery) -> Result<u64, ExecError> {
        if runtime::audits(query.model) {
            let query = query.clone();
            let work = self
                .in_tx(move |tx| Box::pin(async move { runtime::update_many(tx, &query).await }));
            return work.await;
        }
        in_tenant_schema(self.schema, sql::bulk_update_on(query, self.exec)).await
    }

    /// # Errors
    /// [`ExecError`].
    pub async fn update(self, query: &UpdateQuery) -> Result<u64, ExecError> {
        self.update_as(query, AuditOp::Update).await
    }

    /// [`Self::update`] that takes rows out of the trash, as the audit log says.
    ///
    /// # Errors
    /// [`ExecError`].
    pub async fn restore(self, query: &UpdateQuery) -> Result<u64, ExecError> {
        self.update_as(query, AuditOp::Restore).await
    }

    async fn update_as(self, query: &UpdateQuery, op: AuditOp) -> Result<u64, ExecError> {
        if runtime::audits(query.model) {
            let query = query.clone();
            let work = self
                .in_tx(move |tx| Box::pin(async move { runtime::update(tx, &query, op).await }));
            return work.await;
        }
        in_tenant_schema(self.schema, sql::update_on(query, self.exec)).await
    }

    /// # Errors
    /// [`ExecError`].
    pub async fn delete(self, query: &DeleteQuery) -> Result<u64, ExecError> {
        if runtime::audits(query.model) {
            let query = query.clone();
            let work =
                self.in_tx(move |tx| Box::pin(async move { runtime::delete(tx, &query).await }));
            return work.await;
        }
        let run = executor::delete_on(query, self.exec);
        in_tenant_schema(self.schema, run).await
    }

    /// Mark rows as deleted by `stamp`; `rows` finds them after it too.
    ///
    /// # Errors
    /// [`ExecError`].
    pub async fn mark_deleted(
        self,
        stamp: &UpdateQuery,
        rows: WhereExpr,
    ) -> Result<u64, ExecError> {
        if !runtime::audits(stamp.model) {
            return self.update(stamp).await;
        }
        let stamp = stamp.clone();
        let work = self.in_tx(move |tx| {
            Box::pin(async move {
                let rows = (rows.clone(), rows);
                audit::remove_rows_tx(tx, stamp.model, rows, Some(&stamp)).await
            })
        });
        work.await
    }

    /// Run `work` in one transaction, or a savepoint of the open one.
    ///
    /// # Errors
    /// Those of `work`.
    pub async fn in_tx<T, X>(
        self,
        work: impl for<'t, 'p> FnOnce(&'t mut PoolTx<'p>) -> BoxFuture<'t, Result<T, X>>
            + Send
            + 'static,
    ) -> Result<T, X>
    where
        T: Send + 'static,
        X: From<ExecError> + Send + 'static,
    {
        in_tenant_schema(self.schema, self.exec.in_tx(Box::new(work))).await
    }
}

/// A step of an open transaction that can fail alone.
pub struct Savepoint(crate::sql::executor::Savepoint);

impl Savepoint {
    /// # Errors
    /// [`ExecError`].
    pub async fn open(tx: &mut PoolTx<'_>) -> Result<Self, ExecError> {
        crate::sql::executor::Savepoint::open(tx).await.map(Self)
    }

    /// # Errors
    /// [`ExecError`].
    pub async fn keep(self, tx: &mut PoolTx<'_>) -> Result<(), ExecError> {
        self.0.keep(tx).await
    }

    /// Take the step back; the transaction goes on.
    ///
    /// # Errors
    /// [`ExecError`]: the whole transaction is over.
    pub async fn undo(self, tx: &mut PoolTx<'_>) -> Result<(), ExecError> {
        self.0.undo(tx).await
    }
}

/// Which pool this is, for a cache key.
#[must_use]
pub fn pool_addr(pool: &Pool) -> usize {
    PoolId::addr_of(pool)
}

/// Where one table is read: an alias from code, else a schema-mode tenant's
/// schema from the pool's tag, else the connection's own.
pub struct TablePlace {
    pool: Pool,
    pin: TenantPin,
    at: TableRef,
    /// The model's `table_schema`: the alias or the tenant mark.
    named: Option<String>,
    alias: bool,
}

impl TablePlace {
    /// Runs no SQL.
    ///
    /// # Errors
    /// The alias `logical` has no schema here.
    pub fn of(table: &str, logical: Option<&str>, pool: &Pool) -> Result<Self, SchemaAliasError> {
        let mut pin = TenantPin::of(pool);
        let (schema, named) = if let Some(logical) = logical {
            if pin.kind == DialectKind::Sqlite {
                return Err(SchemaAliasError::Unsupported {
                    logical: logical.to_owned(),
                    reason: schema_alias::SQLITE_UNSUPPORTED,
                });
            }
            let physical = schema_alias::for_pool(pool).physical(logical)?.to_owned();
            pin.schema = None;
            (Some(physical), Some(logical.to_owned()))
        } else {
            let own = pin.schema.as_deref().map(str::to_owned);
            let mark = own.is_some().then(|| schema_alias::mark().to_owned());
            (own, mark)
        };
        Ok(Self {
            pool: pool.clone(),
            pin,
            at: TableRef {
                table: table.to_owned(),
                schema,
            },
            named,
            alias: logical.is_some(),
        })
    }

    #[must_use]
    pub fn kind(&self) -> DialectKind {
        self.pin.kind
    }

    /// The live table; `None` when there is none.
    ///
    /// # Errors
    /// The catalog read failed.
    pub async fn read(&self) -> Result<Option<LiveTable>, CatalogError> {
        match read_table(&self.pool, self.at.clone()).await {
            Ok(live) => Ok(live.map(|t| LiveTable::of(self.pin.kind, t))),
            Err(e) => Err(CatalogError(e.0.to_string())),
        }
    }

    /// The names of the triggers on it, of any origin.
    ///
    /// # Errors
    /// The catalog read failed.
    pub async fn triggers(&self) -> Result<Vec<String>, CatalogError> {
        let names = catalog::all_triggers_on(&self.pool, &self.at).await;
        names.map_err(|e| CatalogError(e.0.to_string()))
    }

    /// The alias, when its schema is shared by every tenant and so read-only.
    #[must_use]
    pub fn shared(&self) -> Option<&str> {
        self.named
            .as_deref()
            .filter(|n| self.alias && schema_alias::refuse_shared_write(n).is_err())
    }

    /// The model `build` gives for `shape`, built once per shape. Its table
    /// and the schema are set here; the name is for people, and they read it in
    /// errors.
    ///
    /// # Errors
    /// [`BudgetSpent`] for a new shape past the interner's cap.
    pub fn model(
        &self,
        interner: &Interner,
        shape: &[u8],
        build: impl FnOnce(&mut Leak<'_>) -> ModelSchema,
    ) -> Result<(&'static ModelSchema, TenantPin), BudgetSpent> {
        let at = (self.at.table.as_str(), self.named.as_deref());
        let schema = self.pin.model_at(at, (interner, shape), build)?;
        Ok((schema, self.pin.clone()))
    }
}

/// The interner, or the tenant's share of it, is full: a new shape was not built.
#[derive(Debug, Clone, Copy)]
pub struct BudgetSpent {
    pub bytes: usize,
    /// What the tenant has, when only its share is spent.
    pub share: Option<usize>,
}

impl From<intern::Full> for BudgetSpent {
    fn from(full: intern::Full) -> Self {
        Self {
            bytes: full.cap,
            share: full.share,
        }
    }
}

/// Why the live catalog could not be read.
#[derive(Debug)]
pub struct CatalogError(pub String);

/// Schemas leaked once per shape, under a byte cap.
pub struct Interner(intern::Interner);

impl Interner {
    #[must_use]
    pub const fn new(label: &'static str, cap: usize) -> Self {
        Self(intern::Interner::new(label, cap))
    }

    /// The model `build` gives for `key`, built once: names that last for
    /// something no single table has, such as the columns of a join.
    ///
    /// # Errors
    /// [`BudgetSpent`] for a new key past the cap.
    pub fn model(
        &self,
        key: &[&[u8]],
        build: impl FnOnce(&mut Leak<'_>) -> ModelSchema,
    ) -> Result<&'static ModelSchema, BudgetSpent> {
        self.built(None, intern::key(key), build)
    }

    fn built(
        &self,
        owner: Option<&str>,
        key: [u8; 32],
        build: impl FnOnce(&mut Leak<'_>) -> ModelSchema,
    ) -> Result<&'static ModelSchema, BudgetSpent> {
        let build =
            |leak: &mut intern::Leak| Ok::<_, std::convert::Infallible>(build(&mut Leak(leak)));
        match self.0.get_or_build_for(owner, key, build) {
            Ok(schema) => Ok(schema),
            Err(intern::InternError::Full(full)) => Err(full.into()),
            Err(intern::InternError::Build(never)) => match never {},
        }
    }

    /// Bytes leaked so far.
    #[must_use]
    pub fn used(&self) -> usize {
        self.0.used()
    }

    /// Whether the tenant of `pool` may add a shape of `bytes`.
    ///
    /// # Errors
    /// [`BudgetSpent`] when not.
    pub fn has_room(&self, pool: &Pool, bytes: usize) -> Result<(), BudgetSpent> {
        let owner = sql::tenant_of(pool);
        Ok(self.0.has_room(owner.as_deref(), bytes)?)
    }

    /// Set the cap for a test; returns the old one.
    #[cfg(feature = "testkit")]
    pub fn set_cap(&self, cap: usize) -> usize {
        self.0.set_cap(cap)
    }
}

/// Bytes that all interners of the process leaked so far.
#[cfg(feature = "testkit")]
#[must_use]
pub fn leaked_bytes() -> usize {
    intern::LEAKED.load(std::sync::atomic::Ordering::Relaxed)
}

/// Leaks what one schema needs, counted against the interner's cap.
pub struct Leak<'a>(&'a mut intern::Leak);

impl Leak<'_> {
    pub fn str(&mut self, s: &str) -> &'static str {
        self.0.str(s)
    }

    pub fn slice<T>(&mut self, v: Vec<T>) -> &'static [T] {
        self.0.slice(v)
    }
}

/// A table as the catalog has it now.
pub struct LiveTable {
    pub name: String,
    pub columns: Vec<LiveColumn>,
    pub indexes: Vec<LiveIndex>,
    pub fks: Vec<LiveFk>,
    /// The names of its CHECK constraints.
    pub checks: Vec<String>,
}

/// One live index, the ones of the key and of constraints included.
pub struct LiveIndex {
    pub name: String,
    pub columns: Vec<String>,
    pub unique: bool,
    /// It covers only the rows of its `WHERE`.
    pub partial: bool,
}

/// Why the database refused the values of a row of a table with `rules`, for
/// people; `None` for any other error. Another row may still go in.
/// Here because the codes of the drivers are read in the core only.
#[must_use]
pub fn refused_values(e: &ExecError, rules: &[RuleText]) -> Option<String> {
    e.refused_values(rules)
}

/// The one of `rules` that refused the write.
#[must_use]
pub fn broken_rule<'r>(e: &ExecError, rules: &'r [RuleText]) -> Option<&'r RuleText> {
    e.broken_rule(rules)
}

/// A delete the database refused because other rows point to the row.
#[must_use]
pub fn is_still_referenced(e: &ExecError) -> bool {
    e.is_still_referenced()
}

/// Why `text` cannot be a value of `field`, in words that follow its name;
/// `None` when it can. The admin's forms use the same words.
#[must_use]
pub fn unfit_value(field: &FieldSchema, text: &str) -> Option<String> {
    crate::forms::words::unfit(field, text)
}

/// One live foreign key.
pub struct LiveFk {
    /// `None` on SQLite when it has no name.
    pub name: Option<String>,
    pub columns: Vec<String>,
    pub to: String,
    pub to_columns: Vec<String>,
    /// `CASCADE`, `SET NULL`, `NO ACTION` and so on.
    pub on_delete: String,
}

/// One live column.
pub struct LiveColumn {
    pub name: String,
    /// The catalog's type text.
    pub raw_type: String,
    pub nullable: bool,
    /// `DEFAULT` as SQL text.
    pub default: Option<String>,
    /// The expression of a generated column.
    pub generated: Option<String>,
    /// The server numbers it.
    pub auto: bool,
    /// 1-based position in the primary key; `0` when not in it.
    pub pk: u32,
    /// A unique index covers every row by this column alone.
    pub unique: bool,
    /// `None` when no field type carries it.
    pub mapped: Option<MappedType>,
    kind: DialectKind,
    facts: typemap::TypeFacts,
}

/// A live type as a field sees it.
#[derive(Clone)]
pub struct MappedType {
    pub ty: FieldType,
    pub max_length: Option<u32>,
    pub decimal: Option<DecimalSpec>,
    pub choices: Vec<String>,
    pub case_insensitive: bool,
    /// The type can be read but not written.
    pub read_only: bool,
}

impl LiveTable {
    /// Nothing but a name, of a view.
    fn named(name: &str) -> Self {
        Self {
            name: name.to_owned(),
            columns: Vec::new(),
            indexes: Vec::new(),
            fks: Vec::new(),
            checks: Vec::new(),
        }
    }

    fn of(kind: DialectKind, t: catalog::LiveTable) -> Self {
        let indexes = t.indexes;
        let unique = |c: &catalog::LiveColumn| {
            c.pk == 0
                && indexes.iter().any(|ix| {
                    ix.unique
                        && ix.valid
                        && ix.predicate.is_none()
                        && ix.columns == [c.name.as_str()]
                })
        };
        let columns = t.columns.into_iter().map(|c| LiveColumn {
            unique: unique(&c),
            mapped: c.mapped(kind).map(|m| MappedType {
                ty: m.ty,
                max_length: m.max_length,
                decimal: m.decimal,
                choices: m.choices,
                case_insensitive: m.case_insensitive,
                read_only: m.read_only.is_some(),
            }),
            name: c.name,
            raw_type: c.raw_type,
            nullable: c.nullable,
            default: c.default,
            generated: c.generated.map(|g| g.expr),
            auto: c.auto,
            pk: c.pk,
            kind,
            facts: c.facts,
        });
        let columns = columns.collect();
        let indexes = indexes.into_iter().filter(|ix| ix.valid);
        Self {
            name: t.name,
            columns,
            indexes: indexes
                .map(|ix| LiveIndex {
                    name: ix.name,
                    columns: ix.columns,
                    unique: ix.unique,
                    partial: ix.predicate.is_some(),
                })
                .collect(),
            fks: t
                .fks
                .into_iter()
                .map(|fk| LiveFk {
                    name: fk.name,
                    columns: fk.columns,
                    to: fk.ref_table,
                    to_columns: fk.ref_columns,
                    on_delete: fk.on_delete,
                })
                .collect(),
            checks: t.checks.into_iter().filter_map(|c| c.name).collect(),
        }
    }
}

impl LiveColumn {
    /// The live type can hold values of `ty`.
    #[must_use]
    pub fn holds(&self, ty: FieldType) -> bool {
        typemap::compatible(self.kind, &self.raw_type, &self.facts, ty)
    }
}

/// No model from outside may serve `table` (ASCII case-insensitive): a
/// framework, temporary or SQLite table, or one that a many-to-many relation
/// of a derived model writes (an auto junction, a through model's, a generic one).
#[must_use]
pub fn is_reserved_table(table: &str) -> bool {
    let lower = table.to_ascii_lowercase();
    if is_framework_table(&lower) || is_temp_table_name(&lower) || lower.starts_with("sqlite_") {
        return true;
    }
    let plain = inventory::iter::<ModelEntry>
        .into_iter()
        .flat_map(|e| e.schema.m2m.iter().map(|m| m.through));
    let generic = inventory::iter::<GenericM2MEntry>
        .into_iter()
        .map(|g| g.through);
    plain.chain(generic).any(|t| t.eq_ignore_ascii_case(table))
}

/// A column named `name` holds a credential, unless its field says no.
#[must_use]
pub fn is_credential_name(name: &str) -> bool {
    crate::secret_keys::is_credential_column_name(name)
}

/// Whether the app has a permission source of its own: rights in it cannot be
/// deleted with a runtime table, so the add-on does not use a name twice.
#[must_use]
pub fn app_keeps_rights() -> bool {
    #[cfg(feature = "tenancy")]
    return crate::auth::grants::has_app_source();
    #[cfg(not(feature = "tenancy"))]
    false
}

/// A model's table whose rows say which runtime tables exist. `flush`,
/// `dumpdata` and `loaddata` leave it out: they do not move those tables.
#[non_exhaustive]
pub struct RegisterOfTables(&'static str);

impl RegisterOfTables {
    #[must_use]
    pub const fn new(table: &'static str) -> Self {
        Self(table)
    }
}

inventory::collect!(RegisterOfTables);

pub(crate) fn is_register(table: &str) -> bool {
    inventory::iter::<RegisterOfTables>
        .into_iter()
        .any(|r| r.0 == table)
}

/// A queryset over a runtime schema; `T` is only a marker.
#[must_use]
pub fn queryset<T: Model>(schema: &'static ModelSchema) -> QuerySet<T> {
    QuerySet::for_schema(schema)
}

/// `qs` by its own order, else by the primary key.
#[must_use]
pub fn ordered_or_by_pk<T: Model>(qs: QuerySet<T>) -> QuerySet<T> {
    qs.ordered_or_by_pk()
}

/// One page of `qs`, inside its own limit and offset; `page` counts from 1.
#[must_use]
pub fn page_within<T: Model>(qs: QuerySet<T>, page: i64, per_page: i64) -> QuerySet<T> {
    qs.page_within(page, per_page)
}

/// The reads of the last row of `qs`: it is the last one the second finds. When
/// there is a first, it must find a row too.
#[must_use]
pub fn last_row<T: Model>(qs: QuerySet<T>) -> (Option<QuerySet<T>>, QuerySet<T>) {
    qs.last_row()
}

/// The order `rows` had before `query` grouped them, by the rule of a derived
/// model's aggregate.
///
/// # Errors
/// [`QueryError::OrderNotInResult`] for an order the result has no column for.
pub fn carried_order<T: Model>(
    rows: QuerySet<T>,
    query: &AggregateQuery,
) -> Result<Vec<OrderItem>, QueryError> {
    crate::query::carried_order(rows, query)
}

/// The check of texts that a model's `validators` calls `name`, and why it
/// refuses `text`.
///
/// # Errors
/// The names there are, when this is none of them.
pub fn named_validator(
    name: &str,
    text: Option<&str>,
) -> Result<(&'static str, Option<String>), String> {
    crate::core::named_validator(name, text)
}

/// `seg` is a lookup such as `gte`, not a key path.
#[must_use]
pub fn is_lookup(seg: &str) -> bool {
    crate::query::is_lookup_suffix(seg)
}

/// A JSON write body, each member read by its field's type.
#[derive(Default)]
pub struct JsonBody(BodyMap);

impl JsonBody {
    pub fn set(&mut self, field: &FieldSchema, value: &Value) {
        let member = BodyValue::from_json(value, Some(field), None);
        self.0.insert(field.name.to_owned(), member);
    }

    #[must_use]
    pub fn has(&self, field: &FieldSchema) -> bool {
        self.0.contains_key(field.name)
    }

    /// The value sent for `field`; `None` when it was not sent.
    ///
    /// # Errors
    /// The value does not fit the field.
    pub fn read(&self, field: &FieldSchema) -> Result<Option<SqlValue>, FormError> {
        self.0.get(field.name).map(|m| m.read(field)).transpose()
    }

    /// `(column, value)` pairs for an INSERT. Left out: columns that are not
    /// `writable`, and absent ones a column default fills.
    ///
    /// # Errors
    /// A value is missing or does not fit its field.
    pub fn insert_values(
        &self,
        schema: &'static ModelSchema,
        writable: impl Fn(&FieldSchema) -> bool,
    ) -> Result<Vec<(&'static str, SqlValue)>, FormError> {
        let skip: Vec<&str> = schema
            .fields
            .iter()
            .filter(|f| !writable(f) || (absent_takes_default(f, Encoding::Json) && !self.has(f)))
            .map(|f| f.name)
            .collect();
        collect_insert_values_with(schema, &skip, |f| {
            read_member(f, self.0.get(f.name), Encoding::Json)
        })
    }
}
