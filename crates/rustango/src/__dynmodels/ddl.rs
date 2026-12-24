//! The one way to change a runtime object. What to change, and every check of
//! it, is the crate's work. Here is only what needs the engine's private parts:
//!
//! - [`DdlTarget`]: opens the login that may change tables, and never hands it out.
//! - [`DdlTarget::condition`], [`DdlTarget::expr`], [`DdlTarget::literal`]: DDL
//!   takes no binds, so the ORM's own writers put the values in the text.
//!   [`column_slot`] keeps the names of a spec out of the static memory.
//! - [`apply_change`]: the migrate lock, its wait limit and the tenant's schema.
//! - [`Found`]: the live table and what uses it, from the engine's catalog reader.
//! - `change_table` in the runner: the steps run as a migration's do.

use std::future::Future;
#[cfg(feature = "tenancy")]
use std::sync::Arc;
use std::time::Duration;

use super::{Interner, LiveTable};
#[cfg(feature = "tenancy")]
use crate::core::tenant::{Org, StorageMode};
use crate::core::{Expr, FieldSchema, FieldType, ModelSchema, SqlValue, WhereExpr};
use crate::migrate::v2::catalog::{self, read_table};
use crate::migrate::v2::render::TableRef;
use crate::migrate::{LockScope, MigrateError, SchemaChange, SchemaSnapshot};
use crate::sql::{DialectKind, Pool};
#[cfg(feature = "tenancy")]
use crate::sql::{PoolRole, TenantPlace};
#[cfg(feature = "tenancy")]
use crate::tenancy::pools_handle::ErasedPools;

/// How long a change waits for a migration or another change to end.
const LOCK_WAIT: Duration = Duration::from_secs(10);

/// Whose objects a change may touch.
#[derive(Clone)]
pub struct DdlTarget {
    rows: Pool,
    #[cfg(feature = "tenancy")]
    tenant: Option<(Arc<dyn ErasedPools>, Arc<Org>)>,
}

/// What can be changed.
pub enum ObjectChange {
    Table(TableChange),
}

/// `changes` move one table from `before` to `after`.
pub struct TableChange {
    pub before: SchemaSnapshot,
    pub after: SchemaSnapshot,
    pub changes: Vec<SchemaChange>,
}

/// A live table, and what in the database uses it.
pub struct Found {
    pub table: LiveTable,
    pub views: Vec<String>,
    /// Tables with a foreign key to it.
    pub tables: Vec<String>,
}

/// Why a change did not run, or not to its end.
#[derive(Debug)]
pub enum ChangeError {
    /// Another run holds the migrate lock, or a lock on the table.
    Busy,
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
        crate::sql::inline_condition(self.rows.dialect(), expr, slots(), columns)
    }

    /// `expr` over [`column_slot`]s of `columns`, for a generated column.
    ///
    /// # Errors
    /// As [`Self::condition`].
    pub fn expr(&self, expr: &Expr, columns: &[&str]) -> Result<String, String> {
        crate::sql::inline_expr(self.rows.dialect(), expr, slots(), columns)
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

/// One model for every table's DDL: the ORM wants names that last, and those of
/// each new spec would fill the memory.
fn slots() -> &'static ModelSchema {
    static MODEL: Interner = Interner::new("dynmodels ddl", 2 << 20);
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
    let model = MODEL.model(&[b"slots"], |leak| {
        let all = (0..SLOTS).flat_map(|i| types.iter().map(move |ty| (i, *ty)));
        let fields = all.map(|(i, ty)| {
            let name = leak.str(&slot_name(i, ty));
            FieldSchema::new(name, name, ty)
        });
        let fields = fields.collect();
        let mut model = ModelSchema::new("__dyn_columns", "__dyn_columns");
        model.fields = leak.slice(fields);
        model
    });
    model.unwrap_or_else(|_| unreachable!("one model of a fixed size"))
}

fn slot_name(place: usize, ty: FieldType) -> String {
    format!("{}{place}:{ty:?}", crate::sql::COLUMN_SLOT)
}

/// What [`DdlTarget::expr`] writes as the name at `place` of its `columns`.
#[must_use]
pub fn column_slot(place: usize, ty: FieldType) -> Option<&'static str> {
    let field = slots().field_by_column(&slot_name(place, ty))?;
    Some(field.column)
}

/// The two halves of a change, both run under the migrate lock.
pub trait Changer: Send {
    type Out: Send;
    type Error: Send;

    /// What to run, given the live tables, one per name.
    fn decide(
        &mut self,
        live: Vec<Option<Found>>,
    ) -> impl Future<Output = Result<ObjectChange, Self::Error>> + Send;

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
        Ok(ObjectChange::Table(change)) => change,
        Err(e) => return Ok(Err(e)),
    };
    let TableChange {
        before,
        after,
        changes,
    } = change;
    let ran = match changes.is_empty() {
        true => Ok(()),
        false => crate::migrate::change_table(pool, names[0], changes, &before, after).await,
    };
    let live = read(pool, schema, names).await?;
    Ok(by.done(live, ran.err().map(failed)).await)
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
        let used = catalog::used_by(pool, &at).await.map_err(error)?;
        let live = read_table(pool, at).await.map_err(error)?;
        out.push(live.map(|t| Found {
            table: LiveTable::of(pool.dialect().kind(), t),
            views: used.views,
            tables: used.tables,
        }));
    }
    Ok(out)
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
