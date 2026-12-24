//! The one way to change a runtime object. What to change, and every check of
//! it, is the crate's work. Here is only what needs the engine's private parts:
//!
//! - [`DdlTarget`]: opens the login that may change tables, and never hands it out.
//! - [`DdlTarget::condition`], [`DdlTarget::expr`], [`DdlTarget::literal`]: DDL
//!   takes no binds, so the ORM's own writers put the values in the text.
//!   [`DdlTarget::query`] does it for a view, and [`ViewChange`] makes it.
//!   [`column_slot`] keeps the names of a spec out of the static memory.
//!   [`FunctionChange`] and [`TriggerChange`] name rustango's own functions and
//!   triggers; their code is written in `sql::routines`.
//! - [`apply_change`]: the migrate lock, its wait limit and the tenant's schema.
//! - [`Found`]: the live table and what uses it, from the engine's catalog reader.
//! - `change_table` in the runner: the steps run as a migration's do.

use std::future::Future;
#[cfg(feature = "tenancy")]
use std::sync::Arc;
use std::time::Duration;

use super::{Cell, Interner, LiveTable};
#[cfg(feature = "tenancy")]
use crate::core::tenant::{Org, StorageMode};
use crate::core::{AggregateQuery, Expr, FieldSchema, FieldType, ModelSchema, SqlValue, WhereExpr};
use crate::migrate::v2::catalog::{self, read_table};
use crate::migrate::v2::render::TableRef;
use crate::migrate::v2::run::{binlog_refuses_routines, BINLOG_REFUSES};
use crate::migrate::{LockScope, MigrateError, SchemaChange, SchemaSnapshot};
use crate::sql::{routines, DialectKind, Pool};
#[cfg(feature = "tenancy")]
use crate::sql::{PoolRole, TenantPlace};
#[cfg(feature = "tenancy")]
use crate::tenancy::pools_handle::ErasedPools;

pub use routines::{KeepOld, RowTriggers};

/// How long a change waits for a migration or another change to end.
const LOCK_WAIT: Duration = Duration::from_secs(10);

/// Whose objects a change may touch.
#[derive(Clone)]
pub struct DdlTarget {
    rows: Pool,
    #[cfg(feature = "tenancy")]
    tenant: Option<(Arc<dyn ErasedPools>, Arc<Org>)>,
}

/// `changes` move one table from `before` to `after`; `views` are made again
/// around them, or are the whole change.
#[derive(Default)]
pub struct TableChange {
    pub before: SchemaSnapshot,
    pub after: SchemaSnapshot,
    pub changes: Vec<SchemaChange>,
    pub views: Vec<ViewChange>,
    pub triggers: Vec<TriggerChange>,
    /// PostgreSQL only; the others have none.
    pub functions: Vec<FunctionChange>,
}

/// The triggers of one table. Either is safe to run twice.
pub enum TriggerChange {
    /// Make them, or make them again.
    Make(RowTriggers),
    Drop {
        table: String,
    },
}

/// One PostgreSQL function that a formula is. Either is safe to run twice.
pub enum FunctionChange {
    /// Make it, or make it again.
    Make {
        name: String,
        args: Vec<(String, FieldType)>,
        gives: FieldType,
        /// Over [`column_slot`]s of `args`.
        body: Expr,
    },
    Drop {
        name: String,
    },
}

/// One view of a change. Either is safe to run twice.
pub enum ViewChange {
    /// Make it, or make it again with this query.
    Make {
        name: String,
        query: StoredQuery,
    },
    Drop {
        name: String,
    },
}

/// The SQL of a view, which only [`DdlTarget::query`] writes, and its columns.
pub struct StoredQuery {
    sql: String,
    columns: Vec<String>,
}

/// A live table or view, and what in the database uses it.
pub struct Found {
    /// Of a view only the name.
    pub table: LiveTable,
    pub is_view: bool,
    pub views: Vec<String>,
    /// Tables with a foreign key to it.
    pub tables: Vec<String>,
    /// The triggers on it, of any origin.
    pub triggers: Vec<String>,
}

/// Why a change did not run, or not to its end.
#[derive(Debug)]
pub enum ChangeError {
    /// Another run holds the migrate lock, or a lock on the table.
    Busy,
    /// It cannot run here: no statement of it did.
    NotBegun(String),
    /// It failed. What ran before on MySQL stays.
    Failed(String),
}

impl DdlTarget {
    /// The one database behind `pool`: of an app without tenants, or of a
    /// tenant with its own database, as a job of that tenant has it.
    ///
    /// # Errors
    /// The registry's pool, or a schema tenant's: its login cannot change tables.
    pub fn own(pool: &Pool) -> Result<Self, String> {
        #[cfg(feature = "tenancy")]
        pool.with_role(|role| match role {
            None | Some(PoolRole::Tenant(TenantPlace::Database(_))) => Ok(()),
            Some(PoolRole::Registry) => {
                Err("this is the registry's pool: name the tenant".to_owned())
            }
            #[cfg(feature = "postgres")]
            Some(PoolRole::Tenant(TenantPlace::Schema(_))) => Err(
                "a schema tenant's own login cannot change tables: use the server's tenant pools"
                    .to_owned(),
            ),
        })?;
        Ok(Self {
            rows: pool.clone(),
            #[cfg(feature = "tenancy")]
            tenant: None,
        })
    }

    /// `org`'s tables.
    ///
    /// # Errors
    /// The tenant's pool does not open.
    #[cfg(feature = "tenancy")]
    pub async fn tenant<DB: crate::tenancy::TenantDb>(
        pools: &Arc<crate::tenancy::TenantPools<DB>>,
        org: &Org,
    ) -> Result<Self, String> {
        let rows = pools.scoped_pool(org).await.map_err(|e| e.to_string())?;
        Self::of_tenant(pools.clone(), &Arc::new(org.clone()), rows)
    }

    #[cfg(feature = "tenancy")]
    pub(super) fn of_tenant(
        pools: Arc<dyn ErasedPools>,
        org: &Arc<Org>,
        rows: Pool,
    ) -> Result<Self, String> {
        if org.storage_mode == StorageMode::Schema
            && crate::sql::tenant_schema_of(&rows).as_deref() != Some(org.effective_schema())
        {
            return Err(format!(
                "tenant `{}`'s pool does not name its schema",
                org.slug
            ));
        }
        Ok(Self {
            rows,
            tenant: Some((pools, org.clone())),
        })
    }

    /// Put `org`'s target on an admin request, for [`Self::of_admin`]: the
    /// admin finds its tenant itself, so no tenant context names the pools.
    #[cfg(all(feature = "admin", feature = "tenancy"))]
    pub(crate) fn offer<DB: crate::tenancy::TenantDb>(
        request: &mut axum::http::Extensions,
        pools: &Arc<crate::tenancy::TenantPools<DB>>,
        org: &Org,
        rows: &Pool,
    ) {
        if super::admin_tables().is_none() {
            return;
        }
        let target = Self::of_tenant(pools.clone(), &Arc::new(org.clone()), rows.clone());
        if let Ok(target) = target {
            request.insert(target);
        }
    }

    /// Where an admin request may change tables: its tenant, else the app's
    /// one database behind `pool`.
    ///
    /// # Errors
    /// As [`Self::own`].
    #[cfg(feature = "admin")]
    pub fn of_admin(request: &axum::http::Extensions, pool: &Pool) -> Result<Self, String> {
        let offered = request.get::<Self>().cloned();
        offered.map_or_else(|| Self::own(pool), Ok)
    }

    /// The pool for rows, never for DDL.
    #[must_use]
    pub fn rows(&self) -> &Pool {
        &self.rows
    }

    #[must_use]
    pub fn kind(&self) -> DialectKind {
        self.rows.dialect().kind()
    }

    /// `expr` over [`column_slot`]s of `columns`, for a check or a partial index.
    ///
    /// # Errors
    /// A value or an operator that DDL cannot carry here.
    pub fn condition(&self, expr: &WhereExpr, columns: &[&str]) -> Result<String, String> {
        crate::sql::inline_condition(self.rows.dialect(), expr, slots(0), columns)
    }

    /// `expr` over [`column_slot`]s of `columns`, for a generated column.
    ///
    /// # Errors
    /// As [`Self::condition`].
    pub fn expr(&self, expr: &Expr, columns: &[&str]) -> Result<String, String> {
        crate::sql::inline_expr(self.rows.dialect(), expr, slots(0), columns)
    }

    /// `query` for a view, over the places of [`query_slot`] and [`table_slot`]:
    /// `tables` are their names, each table's own first and then its columns.
    /// `columns` name what the query gives, in its order.
    ///
    /// # Errors
    /// As [`Self::condition`].
    pub fn query(
        &self,
        query: &AggregateQuery,
        tables: &[Vec<&str>],
        columns: Vec<String>,
    ) -> Result<StoredQuery, String> {
        let mut names = vec![""; TABLES * SLOTS + TABLES];
        for (i, table) in tables.iter().enumerate().take(TABLES) {
            let (own, columns) = table.split_first().ok_or("a table without a name")?;
            names[TABLES * SLOTS + i] = own;
            for (place, column) in columns.iter().enumerate().take(SLOTS) {
                names[i * SLOTS + place] = column;
            }
        }
        let sql = crate::sql::inline_query(self.rows.dialect(), query, &names)?;
        Ok(StoredQuery { sql, columns })
    }

    /// `value` as a column default.
    ///
    /// # Errors
    /// As [`Self::condition`].
    pub fn literal(&self, value: &SqlValue) -> Result<String, String> {
        crate::sql::literal::write(self.rows.dialect(), value).map_err(str::to_owned)
    }

    /// The pool that may change tables, and the schema it must be on.
    #[allow(clippy::unused_async)] // one signature on every build
    async fn open(&self) -> Result<(Pool, Option<String>), MigrateError> {
        #[cfg(feature = "tenancy")]
        if let Some((pools, org)) = &self.tenant {
            let pool = pools
                .ddl(org)
                .await
                .map_err(|e| MigrateError::Validation(e.to_string()))?;
            let schema = org.storage_mode == StorageMode::Schema;
            return Ok((pool, schema.then(|| org.effective_schema().to_owned())));
        }
        Ok((self.rows.clone(), None))
    }
}

/// The most columns a table in [`DdlTarget::expr`] has.
const SLOTS: usize = 64;
/// The most tables a query in [`DdlTarget::query`] reads.
const TABLES: usize = 6;

/// One model for each place of a table in a query, for every DDL: the ORM wants
/// names that last, and those of each new spec would fill the memory.
fn slots(table: usize) -> &'static ModelSchema {
    static MODEL: Interner = Interner::new("dynmodels ddl", 8 << 20);
    use FieldType as T;
    let types = [
        T::I16,
        T::I32,
        T::I64,
        T::F32,
        T::F64,
        T::Bool,
        T::String,
        T::DateTime,
        T::Date,
        T::Time,
        T::Uuid,
        T::Json,
        T::Binary,
        T::Decimal,
    ];
    let model = MODEL.model(&[b"slots", &table.to_le_bytes()], |leak| {
        let all = (0..SLOTS).flat_map(|i| types.iter().map(move |ty| (i, *ty)));
        let fields = all.map(|(i, ty)| {
            let name = leak.str(&slot_name(table * SLOTS + i, ty));
            FieldSchema::new(name, name, ty)
        });
        let fields = fields.collect();
        let name = format!("{}{}:", crate::sql::COLUMN_SLOT, TABLES * SLOTS + table);
        let name = leak.str(&name);
        let mut model = ModelSchema::new(name, name);
        model.fields = leak.slice(fields);
        model
    });
    model.unwrap_or_else(|_| unreachable!("one model of a fixed size"))
}

fn slot_name(place: usize, ty: FieldType) -> String {
    format!("{}{place}:{ty:?}", crate::sql::COLUMN_SLOT)
}

/// How many places [`column_slot`] has: the most columns of one table.
#[must_use]
pub const fn column_slots() -> usize {
    SLOTS
}

/// What [`DdlTarget::expr`] writes as the name at `place` of its `columns`.
#[must_use]
pub fn column_slot(place: usize, ty: FieldType) -> Option<&'static str> {
    query_slot(0, place, ty)
}

/// What [`DdlTarget::query`] writes as the column at `place` of its table
/// number `table`; the first is the query's own.
#[must_use]
pub fn query_slot(table: usize, place: usize, ty: FieldType) -> Option<&'static str> {
    Some(slot(table, place, ty)?.column)
}

/// The table number `table` of a query for [`DdlTarget::query`].
#[must_use]
pub fn table_slot(table: usize) -> Option<&'static ModelSchema> {
    (table < TABLES).then(|| slots(table))
}

fn slot(table: usize, place: usize, ty: FieldType) -> Option<&'static FieldSchema> {
    table_slot(table)?.field_by_column(&slot_name(table * SLOTS + place, ty))
}

/// The cell `key` of an answer, of type `ty`, which the query calls `label`:
/// no model has it.
#[must_use]
pub fn answer_cell<'a>(label: &'a str, key: &'a str, ty: FieldType) -> Option<Cell<'a>> {
    let field = slot(0, 0, ty)?;
    Some(Cell { field, label, key })
}

/// The two halves of a change, both run under the migrate lock.
pub trait Changer: Send {
    type Out: Send;
    type Error: Send;

    /// What to run, given the live tables, one per name.
    fn decide(
        &mut self,
        live: Vec<Option<Found>>,
    ) -> impl Future<Output = Result<TableChange, Self::Error>> + Send;

    /// Record the end: the live tables after it, and why it failed if it did.
    /// Not called when [`Self::decide`] refused.
    fn done(
        &mut self,
        live: Vec<Option<Found>>,
        failed: Option<ChangeError>,
    ) -> impl Future<Output = Result<Self::Out, Self::Error>> + Send;
}

/// Change one object of `target`, known as each of `names` (two for a rename).
///
/// # Errors
/// [`ChangeError`] when nothing was decided; the inner error is `by`'s own.
pub async fn apply_change<C: Changer>(
    target: &DdlTarget,
    names: &[&str],
    by: &mut C,
) -> Result<Result<C::Out, C::Error>, ChangeError> {
    crate::sql::refuse_ddl_in_block(&target.rows, crate::sql::Ddl::NonTransactional)
        .map_err(|e| ChangeError::Failed(e.to_string()))?;
    let (pool, schema) = target.open().await.map_err(failed)?;
    if schema.is_some() {
        let on = crate::migrate::ensure::creation_schema(&pool)
            .await
            .map_err(|e| failed(MigrateError::Driver(e)))?;
        if on != schema {
            return Err(ChangeError::Failed(format!(
                "the tenant's pool is on schema {on:?}, not {schema:?}"
            )));
        }
    }
    let scope = match &schema {
        #[cfg(all(feature = "tenancy", feature = "postgres"))]
        Some(s) => LockScope::Schema(s.clone()),
        _ => LockScope::Session,
    };
    let held = crate::migrate::with_migrate_lock_held_v2(&pool, &scope, || async {
        Ok(locked(&pool, schema.as_deref(), names, by).await)
    });
    match crate::migrate::with_lock_timeout(LOCK_WAIT, held).await {
        Ok(done) => done,
        Err(e) => Err(failed(e)),
    }
}

async fn locked<C: Changer>(
    pool: &Pool,
    schema: Option<&str>,
    names: &[&str],
    by: &mut C,
) -> Result<Result<C::Out, C::Error>, ChangeError> {
    let live = read(pool, schema, names).await?;
    let change = match by.decide(live).await {
        Ok(change) => change,
        Err(e) => return Ok(Err(e)),
    };
    let TableChange {
        before,
        after,
        changes,
        views,
        triggers,
        functions,
    } = change;
    let ran = match steps_around(pool, &views, &triggers, &functions).await {
        Err(why) => Err(ChangeError::NotBegun(why)),
        Ok((first, last)) if changes.is_empty() && first.is_empty() && last.is_empty() => Ok(()),
        Ok((first, last)) => {
            crate::migrate::change_table(pool, names[0], first, changes, last, &before, after)
                .await
                .map_err(failed)
        }
    };
    let live = read(pool, schema, names).await?;
    Ok(by.done(live, ran.err()).await)
}

/// What to run before and after the table's own changes. PostgreSQL changes no
/// column a view reads, and all of it is one transaction there. The others keep
/// the old view until the end, so a failed change does not lose it.
async fn view_steps(
    pool: &Pool,
    views: &[ViewChange],
) -> Result<(Vec<String>, Vec<String>), String> {
    let d = pool.dialect();
    let postgres = d.kind() == DialectKind::Postgres;
    let mut invoker = false;
    if postgres && !views.is_empty() {
        let sql = "SELECT current_setting('server_version_num')";
        let version: Vec<(String,)> = crate::sql::raw_query_pool(sql, Vec::new(), pool)
            .await
            .map_err(|e| e.to_string())?;
        let version = version.first().and_then(|v| v.0.parse::<u32>().ok());
        invoker = version.is_some_and(|v| v >= 150_000);
    }
    let (mut first, mut last) = (Vec::new(), Vec::new());
    for v in views {
        let name = match v {
            ViewChange::Make { name, query } => {
                last.extend(crate::sql::create_view(
                    d,
                    name,
                    &query.columns,
                    &query.sql,
                    invoker,
                ));
                name
            }
            ViewChange::Drop { name } => name,
        };
        if postgres {
            first.push(crate::sql::drop_view(d, name));
        } else if matches!(v, ViewChange::Drop { .. }) {
            last.push(crate::sql::drop_view(d, name));
        }
    }
    Ok((first, last))
}

/// What each of `names` is now.
async fn read(
    pool: &Pool,
    schema: Option<&str>,
    names: &[&str],
) -> Result<Vec<Option<Found>>, ChangeError> {
    let error = |e: catalog::CatalogError| ChangeError::Failed(e.0);
    let mut out = Vec::with_capacity(names.len());
    for name in names {
        let at = TableRef {
            table: (*name).to_owned(),
            schema: schema.map(str::to_owned),
        };
        if catalog::is_view(pool, &at).await.map_err(error)? {
            out.push(Some(Found {
                table: LiveTable::named(name),
                is_view: true,
                views: Vec::new(),
                tables: Vec::new(),
                triggers: Vec::new(),
            }));
            continue;
        }
        let used = catalog::used_by(pool, &at).await.map_err(error)?;
        let triggers = catalog::all_triggers_on(pool, &at).await.map_err(error)?;
        let live = read_table(pool, at).await.map_err(error)?;
        out.push(live.map(|t| Found {
            table: LiveTable::of(pool.dialect().kind(), t),
            is_view: false,
            views: used.views,
            tables: used.tables,
            triggers,
        }));
    }
    Ok(out)
}

/// Every trigger, and what makes the triggers and functions again. As with a
/// view, all of it is one transaction on PostgreSQL and SQLite. MySQL has no
/// trigger while the change runs.
async fn steps_around(
    pool: &Pool,
    views: &[ViewChange],
    triggers: &[TriggerChange],
    functions: &[FunctionChange],
) -> Result<(Vec<String>, Vec<String>), String> {
    let d = pool.dialect();
    let (mut first, views) = view_steps(pool, views).await?;
    let mut last = Vec::new();
    let makes = |t: &TriggerChange| matches!(t, TriggerChange::Make(_));
    if triggers.iter().any(makes) && binlog_refuses_routines(pool).await {
        return Err(BINLOG_REFUSES.to_owned());
    }
    for t in triggers {
        let table = match t {
            TriggerChange::Make(t) => {
                last.extend(routines::create_triggers(d, t)?);
                &t.table
            }
            TriggerChange::Drop { table } => table,
        };
        first.extend(routines::drop_triggers(d, table));
    }
    let postgres = d.kind() == DialectKind::Postgres;
    for f in functions.iter().filter(|_| postgres) {
        let like = match f {
            FunctionChange::Make {
                name, args, gives, ..
            } => Some(routines::signature(d, name, args, *gives)?),
            FunctionChange::Drop { .. } => None,
        };
        let (FunctionChange::Make { name, .. } | FunctionChange::Drop { name }) = f;
        let there = catalog::own_functions(pool, name, like.as_ref()).await;
        let there = there.map_err(|e| e.0)?;
        let others = there.iter().filter(|(_, same)| !same);
        first.extend(others.map(|(args, _)| routines::drop_function(d, name, args)));
        match f {
            FunctionChange::Make {
                name,
                args,
                gives,
                body,
            } => {
                let columns: Vec<&str> = args.iter().map(|a| a.0.as_str()).collect();
                let body = crate::sql::inline_expr(d, body, slots(0), &columns);
                // One that is not ours is no longer replaced: that is an error.
                let ours = there.iter().any(|(_, same)| *same);
                let made = body
                    .and_then(|b| routines::create_function(d, name, args, *gives, &b, ours));
                last.extend(made?);
            }
            FunctionChange::Drop { .. } => {}
        }
    }
    last.extend(views);
    Ok((first, last))
}

/// Whether PostgreSQL's function `name` is one rustango wrote; `None` when there
/// is none, as on every other database.
///
/// # Errors
/// The query failed.
pub async fn own_function(target: &DdlTarget, name: &str) -> Result<Option<bool>, String> {
    let found = catalog::own_function(&target.rows, name).await;
    found.map_err(|e| e.0)
}

/// The triggers `t` makes on `target`, by name.
#[must_use]
pub fn trigger_names(target: &DdlTarget, t: &RowTriggers) -> Vec<String> {
    routines::trigger_names(target.rows.dialect(), t)
}

/// The version of the database server.
///
/// # Errors
/// The query failed.
pub async fn server_version(pool: &Pool) -> Result<String, crate::sql::ExecError> {
    let Some(sql) = pool.dialect().server_version_sql() else {
        return Ok(String::new());
    };
    let rows: Vec<(String,)> = crate::sql::raw_query_pool(sql, Vec::new(), pool).await?;
    Ok(rows.into_iter().next().map(|r| r.0).unwrap_or_default())
}

fn failed(e: MigrateError) -> ChangeError {
    match e {
        MigrateError::LockTimeout(_) | MigrateError::TableLocked { .. } => ChangeError::Busy,
        // Its own text is about migration files.
        MigrateError::PartiallyApplied { source, .. } => {
            ChangeError::Failed(crate::sql::driver_message(&source).to_string())
        }
        e => ChangeError::Failed(e.to_string()),
    }
}

/// The name a migration gives the relation of `column`.
#[must_use]
pub fn fk_constraint_name(table: &str, column: &str) -> String {
    crate::migrate::ddl::fk_constraint_name(table, column)
}

/// The name a migration gives the unique constraint of `column`.
#[must_use]
pub fn unique_constraint_name(table: &str, column: &str) -> String {
    crate::migrate::ddl::unique_constraint_name(table, column)
}
