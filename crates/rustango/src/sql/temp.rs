//! Temporary tables: a `#[rustango(temporary)]` model created on one owned
//! connection, a [`TempConn`], and gone when it finishes.
//!
//! The writer records every temp table a statement names on its
//! [`BindParams`](crate::sql::BindParams); the binders refuse the statement
//! unless the connection running it holds all of them ([`admit`]). So a
//! temp query on a pool, another connection or a transaction fails before
//! it is sent, whatever path it takes there.

/// Why a temporary-table operation was refused.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum TempTableError {
    /// A statement naming a temp table ran on a connection that is not a
    /// [`TempConn`]: a pool, another connection or a transaction.
    #[error("temporary table `{table}` exists only on its `TempConn`; run the query on it")]
    OnWrongConnection { table: &'static str },
    /// The statement ran on a [`TempConn`] that never created the table.
    #[error("temporary table `{table}` was not created on this `TempConn`; call `create` first")]
    NotCreated { table: &'static str },
    /// [`TempConn::create`] for a table this connection already has.
    #[error("temporary table `{table}` already exists on this `TempConn`")]
    Exists { table: &'static str },
    /// A real table of the same name would be hidden by the temp table.
    #[error("temporary table `{table}` would hide a real table of the same name")]
    ShadowsTable { table: &'static str },
    /// The login may not create temp tables in this database.
    #[error(
        "this login may not create temporary table `{table}`: grant it TEMPORARY \
         (PostgreSQL) or CREATE TEMPORARY TABLES (MySQL); schema tenancy revokes it from PUBLIC"
    )]
    NotPermitted {
        table: &'static str,
        #[source]
        source: sqlx::Error,
    },
    /// MySQL cannot name a temp table twice in one statement (error 1137):
    /// a self-join, or a subquery over the table it reads or writes.
    #[error("MySQL cannot name temporary table `{table}` twice in one statement")]
    Reopened { table: &'static str },
    /// A failed statement aborted the PostgreSQL transaction a [`TempConn`]
    /// runs in, so `finish` rolled it back, writes on it included.
    #[error("a failed statement aborted the `TempConn` transaction; it was rolled back")]
    Aborted,
}

use std::marker::PhantomData;

use crate::core::Model;
use crate::sql::{Dialect, ExecError, PoolConn};

/// A `#[rustango(temporary)]` model, which only a [`TempConn`] can create.
/// The derive implements it; do not implement it by hand.
///
/// ```
/// #[derive(rustango::Model)]
/// #[rustango(temporary, table = "tmp_doc_row")]
/// pub struct Row {
///     #[rustango(primary_key)]
///     pub id: i64,
/// }
/// # fn main() {}
/// ```
///
/// Its table starts with `tmp_`, so it cannot clash with a real one:
///
/// ```compile_fail
/// #[derive(rustango::Model)]
/// #[rustango(temporary, table = "doc_row")]
/// pub struct Row {
///     #[rustango(primary_key)]
///     pub id: i64,
/// }
/// # fn main() {}
/// ```
///
/// That prefix is theirs alone; a registered model may not use it:
///
/// ```compile_fail
/// #[derive(rustango::Model)]
/// #[rustango(table = "tmp_doc_real")]
/// pub struct Real {
///     #[rustango(primary_key)]
///     pub id: i64,
/// }
/// # fn main() {}
/// ```
///
/// and fits PostgreSQL's 63-byte names:
///
/// ```compile_fail
/// #[derive(rustango::Model)]
/// #[rustango(temporary, table = "tmp_a_name_that_runs_well_past_what_postgres_keeps_of_an_identifier")]
/// pub struct Row {
///     #[rustango(primary_key)]
///     pub id: i64,
/// }
/// # fn main() {}
/// ```
///
/// It takes no part in auditing, tenancy scopes, M2M, views and the like:
///
/// ```compile_fail
/// #[derive(rustango::Model)]
/// #[rustango(temporary, table = "tmp_doc_row", audit)]
/// pub struct Row {
///     #[rustango(primary_key)]
///     pub id: i64,
/// }
/// # fn main() {}
/// ```
///
/// nor another database or schema:
///
/// ```compile_fail
/// #[derive(rustango::Model)]
/// #[rustango(temporary, table = "tmp_doc_row", schema = "warehouse")]
/// pub struct Row {
///     #[rustango(primary_key)]
///     pub id: i64,
/// }
/// # fn main() {}
/// ```
///
/// A real table cannot hold a foreign key to it:
///
/// ```compile_fail
/// #[derive(rustango::Model)]
/// #[rustango(temporary, table = "tmp_doc_row")]
/// pub struct Row {
///     #[rustango(primary_key)]
///     pub id: i64,
/// }
/// #[derive(rustango::Model)]
/// #[rustango(table = "doc_real")]
/// pub struct Real {
///     #[rustango(primary_key)]
///     pub id: i64,
///     pub row: rustango::sql::ForeignKey<Row, i64>,
/// }
/// # fn main() {}
/// ```
///
/// And only a temp model can be created on a [`TempConn`]:
///
/// ```compile_fail
/// #[derive(rustango::Model)]
/// #[rustango(table = "doc_real")]
/// pub struct Real {
///     #[rustango(primary_key)]
///     pub id: i64,
/// }
/// async fn f(t: &mut rustango::sql::TempConn) {
///     t.create::<Real>().await.unwrap();
/// }
/// # fn main() {}
/// ```
pub trait TempModel: Model {
    #[doc(hidden)]
    const IS_TEMPORARY: () = assert!(
        Self::SCHEMA.temporary,
        "`TempModel` is for `#[rustango(temporary)]` models"
    );
}

mod host {
    pub trait Sealed {}
}

/// A connection a [`TempConn`] can own: a [`PoolConn`], or a MySQL / SQLite
/// tenant's held `TenantConn`. Sealed.
pub trait TempHost: host::Sealed + Send + Sized {
    #[doc(hidden)]
    fn into_pool_conn(self) -> PoolConn;
    #[doc(hidden)]
    fn from_pool_conn(conn: PoolConn) -> Self;
}

impl host::Sealed for PoolConn {}
impl TempHost for PoolConn {
    fn into_pool_conn(self) -> PoolConn {
        self
    }
    fn from_pool_conn(conn: PoolConn) -> Self {
        conn
    }
}

// A held MySQL / SQLite tenant connection carries no session state, so it
// can host temp tables; a Postgres schema connection must keep its reset.
macro_rules! tenant_conn_host {
    ($feature:literal, $db:ty, $variant:ident) => {
        #[cfg(all(feature = "tenancy", feature = $feature))]
        impl host::Sealed for crate::sql::tenant_conn::TenantConn<$db> {}
        #[cfg(all(feature = "tenancy", feature = $feature))]
        impl TempHost for crate::sql::tenant_conn::TenantConn<$db> {
            fn into_pool_conn(self) -> PoolConn {
                let (inner, pool) = self.into_parts();
                PoolConn::from_parts(crate::sql::PooledConn::$variant(inner), pool)
            }
            fn from_pool_conn(conn: PoolConn) -> Self {
                match conn.into_parts() {
                    (crate::sql::PooledConn::$variant(inner), pool) => Self::database(inner, pool),
                    #[allow(unreachable_patterns)]
                    _ => unreachable!("a TempConn gives back the connection it was opened on"),
                }
            }
        }
    };
}
tenant_conn_host!("mysql", sqlx::MySql, Mysql);
tenant_conn_host!("sqlite", sqlx::Sqlite, Sqlite);

/// One connection that owns temporary tables for its lifetime.
///
/// ```no_run
/// use rustango::prelude::*;
/// use rustango::query::QuerySet;
/// use rustango::sql::{Pool, TempConn};
///
/// #[derive(rustango::Model)]
/// #[rustango(table = "product")]
/// pub struct Product {
///     #[rustango(primary_key)]
///     pub id: i64,
///     #[rustango(max_length = 32)]
///     pub sku: String,
/// }
///
/// #[derive(rustango::Model)]
/// #[rustango(temporary, table = "tmp_import_row")]
/// pub struct ImportRow {
///     #[rustango(primary_key)]
///     pub id: i64,
///     #[rustango(max_length = 32)]
///     pub sku: String,
/// }
///
/// async fn run(pool: &Pool, rows: &mut [ImportRow]) -> Result<(), rustango::sql::ExecError> {
///     let mut t = TempConn::open(pool.acquire().await?).await?;
///     t.create::<ImportRow>().await?;
///     ImportRow::bulk_insert_on(rows, &mut t).await?;
///     let skus = QuerySet::<ImportRow>::new().values_list_flat("sku").compile()?;
///     let hits = Product::objects()
///         .where_in_subquery("sku", skus)
///         .fetch_on(&mut t)
///         .await?;
///     # let _ = hits;
///     let _conn = t.finish().await?;
///     Ok(())
/// }
/// # fn main() {}
/// ```
///
/// Every `_on` query runs on it; a statement naming a temp table anywhere
/// else is refused before it is sent ([`TempTableError::OnWrongConnection`]).
/// On PostgreSQL it is one transaction and the tables are `ON COMMIT DROP`,
/// so they never outlive it, even behind a transaction-mode pooler: writes
/// to real tables made on it commit at [`Self::finish`]. MySQL and SQLite
/// keep the tables for the connection, and `finish` drops them.
///
/// Dropped unfinished (an early `?`, a panic, a cancelled future), it
/// cleans up on a background task, or closes the connection rather than
/// return a dirty one to its pool.
pub struct TempConn<C: TempHost = PoolConn> {
    /// `None` only once [`Self::finish`] or `Drop` took it.
    conn: Option<PoolConn>,
    host: PhantomData<fn() -> C>,
}

impl<C: TempHost> TempConn<C> {
    /// Take `conn` to hold temp tables. On PostgreSQL this begins the
    /// transaction they live in.
    ///
    /// # Errors
    /// [`ExecError::InAtomic`] inside an `atomic` block on the same pool: its
    /// queries would miss the block's uncommitted writes, and a one-connection
    /// pool would deadlock. [`ExecError::InMigrationStep`]; driver errors.
    pub async fn open(conn: C) -> Result<Self, ExecError> {
        if crate::sql::in_migration_step() {
            return Err(ExecError::InMigrationStep);
        }
        let mut conn = conn.into_pool_conn();
        if crate::sql::in_block(conn.pool_id().pool()) {
            return Err(ExecError::InAtomic {
                op: "TempConn::open",
                reason: "its queries would not see the block's uncommitted writes",
            });
        }
        conn.temps = Held(Some(Vec::new()));
        // Built before BEGIN, so a cancelled BEGIN is rolled back on drop.
        let mut this = Self {
            conn: Some(conn),
            host: PhantomData,
        };
        if this.dialect().temp_tables_end_with_transaction() {
            this.conn_mut().begin_held().await?;
        }
        Ok(this)
    }

    /// Create `M`'s table on this connection, with its indexes; no foreign
    /// keys. Returns once it exists.
    ///
    /// # Errors
    /// [`TempTableError::Exists`] when it already does;
    /// [`TempTableError::ShadowsTable`] when, on MySQL or PostgreSQL, a real
    /// table in the database has its name (registered models may not use `tmp_`); [`TempTableError::NotPermitted`]
    /// when the login may not create temp tables; driver errors.
    pub async fn create<M: TempModel>(&mut self) -> Result<(), ExecError> {
        let () = M::IS_TEMPORARY;
        let table = M::SCHEMA.table;
        if self.list().contains(&table) {
            return Err(TempTableError::Exists { table }.into());
        }
        let d = self.dialect();
        let ddl = temp_table_ddl(M::SCHEMA, d)?;
        if let Some(probe) = d.real_table_exists_sql(table) {
            if crate::sql::count_stmt_on(self.conn_mut(), probe).await? > 0 {
                return Err(TempTableError::ShadowsTable { table }.into());
            }
        }
        // Listed before any DDL is sent: a create cancelled or failed half
        // way still gets its table dropped.
        self.list_mut().push(table);
        for sql in &ddl {
            self.conn_mut()
                .execute_unprepared(sql)
                .await
                .map_err(|e| denied(e, table))?;
        }
        Ok(())
    }

    /// Refresh the planner's statistics for `M`'s table after loading it,
    /// for better join plans. PostgreSQL only (autovacuum skips temp
    /// tables); a no-op elsewhere.
    ///
    /// # Errors
    /// [`TempTableError::NotCreated`]; driver errors.
    pub async fn analyze<M: TempModel>(&mut self) -> Result<(), ExecError> {
        let table = M::SCHEMA.table;
        if !self.list().contains(&table) {
            return Err(TempTableError::NotCreated { table }.into());
        }
        if let Some(sql) = self.dialect().analyze_temp_table_sql(table) {
            self.conn_mut().execute_unprepared(&sql).await?;
        }
        Ok(())
    }

    /// Drop every temp table and give the connection back, clean. On
    /// PostgreSQL this commits, writes to real tables on it included.
    ///
    /// # Errors
    /// [`TempTableError::Aborted`] when a failed statement aborted the
    /// PostgreSQL transaction (it is rolled back); driver errors. The
    /// connection is cleaned up as on drop then.
    pub async fn finish(mut self) -> Result<C, ExecError> {
        let d = self.dialect();
        let conn = self.conn_mut();
        if d.temp_tables_end_with_transaction() {
            if conn.held_tx_failed().await {
                conn.rollback_all().await?;
                return Err(TempTableError::Aborted.into());
            }
            conn.commit_held().await?;
        } else {
            let tables = conn.temps.0.clone().unwrap_or_default();
            for sql in d.drop_temp_tables_sql(&tables) {
                conn.execute_unprepared(&sql).await?;
            }
        }
        let mut conn = self.take_conn();
        conn.temps = Held::default();
        Ok(C::from_pool_conn(conn))
    }

    pub(crate) fn dialect(&self) -> &'static dyn Dialect {
        self.conn_ref().dialect()
    }

    /// The owned connection, read only.
    pub(crate) fn conn_ref(&self) -> &PoolConn {
        self.conn
            .as_ref()
            .expect("a live TempConn holds its connection")
    }

    /// The owned connection, which the executor impls run statements on.
    pub(crate) fn conn_mut(&mut self) -> &mut PoolConn {
        self.conn
            .as_mut()
            .expect("a live TempConn holds its connection")
    }

    fn take_conn(&mut self) -> PoolConn {
        self.conn
            .take()
            .expect("a live TempConn holds its connection")
    }

    /// The tables this connection holds: the one list the binder checks.
    fn list(&self) -> &[&'static str] {
        self.conn_ref().temps.0.as_deref().unwrap_or_default()
    }

    fn list_mut(&mut self) -> &mut Vec<&'static str> {
        self.conn_mut().temps.0.get_or_insert_with(Vec::new)
    }
}

impl<C: TempHost> Drop for TempConn<C> {
    fn drop(&mut self) {
        let Some(mut conn) = self.conn.take() else {
            return;
        };
        let pg = conn.dialect().temp_tables_end_with_transaction();
        if !pg && conn.temps.0.as_ref().is_none_or(Vec::is_empty) {
            conn.temps = Held::default();
            return;
        }
        // No runtime to clean it on: close it rather than return it dirty.
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            conn.close_on_drop();
            return;
        };
        rt.spawn(async move {
            if let Err(error) = clean(&mut conn).await {
                tracing::warn!(
                    target: "rustango::sql::temp",
                    %error,
                    "could not drop an unfinished TempConn's tables; closing the connection",
                );
                conn.close_on_drop();
            }
            // Reset before the connection goes back to the pool.
            drop(std::mem::take(&mut conn.temps));
        });
    }
}

/// Undo an unfinished [`TempConn`]: roll back what is open (on PostgreSQL
/// that drops its tables), then drop the tables still listed.
async fn clean(conn: &mut PoolConn) -> Result<(), sqlx::Error> {
    conn.rollback_all().await?;
    let d = conn.dialect();
    if d.temp_tables_end_with_transaction() {
        return Ok(());
    }
    let tables = conn.temps.0.clone().unwrap_or_default();
    for sql in d.drop_temp_tables_sql(&tables) {
        conn.execute_unprepared(&sql).await?;
    }
    Ok(())
}

/// `CREATE TEMPORARY TABLE` and indexes for `schema`, rendered by the
/// migration engine from the same table state a migration would build.
fn temp_table_ddl(
    schema: &'static crate::core::ModelSchema,
    d: &dyn Dialect,
) -> Result<Vec<String>, ExecError> {
    use crate::migrate::v2::state::Backend;
    let b = Backend::of(d.kind());
    let unsupported = |op| {
        ExecError::Sql(crate::sql::SqlError::FeatureNotSupportedInDialect {
            feature: op,
            dialect: d.name(),
        })
    };
    let snap = crate::migrate::SchemaSnapshot::from_models_forced(&[schema]);
    let t = snap
        .tables
        .first()
        .ok_or_else(|| unsupported("a temporary table with no columns"))?;
    let ts = crate::migrate::v2::make::table_of(t, &snap, &[b], schema.table)
        .map_err(|_| unsupported("this temporary table's columns"))?;
    crate::migrate::v2::render::create_temp_table(b, &ts).map_err(unsupported)
}

/// A refused CREATE as [`TempTableError::NotPermitted`]: PostgreSQL 42501,
/// MySQL 1044. Schema tenancy revokes TEMPORARY from PUBLIC.
fn denied(e: sqlx::Error, table: &'static str) -> ExecError {
    let refused = match &e {
        sqlx::Error::Database(db) => {
            let pg = db.code().as_deref() == Some("42501");
            #[cfg(feature = "mysql")]
            let my = db
                .try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>()
                .is_some_and(|my| my.number() == 1044);
            #[cfg(not(feature = "mysql"))]
            let my = false;
            pg || my
        }
        _ => false,
    };
    if refused {
        TempTableError::NotPermitted { table, source: e }.into()
    } else {
        e.into()
    }
}

/// The temp tables a connection holds: `None` on every connection but a
/// [`TempConn`]'s.
#[derive(Debug, Clone, Default)]
pub(crate) struct Held(Option<Vec<&'static str>>);

/// What a pool, a plain connection or a transaction holds: no temp table.
pub(crate) static NO_TEMPS: Held = Held(None);

/// Refuse a statement naming temp tables `refs` unless `held` has every
/// one; with `reopen` (MySQL), also one that names a temp table twice.
pub(crate) fn admit(
    refs: &[&'static str],
    held: &Held,
    reopen: bool,
) -> Result<(), TempTableError> {
    let Some(&first) = refs.first() else {
        return Ok(());
    };
    let Some(list) = &held.0 else {
        return Err(TempTableError::OnWrongConnection { table: first });
    };
    if let Some(&table) = refs.iter().find(|t| !list.contains(t)) {
        return Err(TempTableError::NotCreated { table });
    }
    if reopen {
        let twice = refs
            .iter()
            .enumerate()
            .find(|(i, t)| refs[..*i].contains(t));
        if let Some((_, &table)) = twice {
            return Err(TempTableError::Reopened { table });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admit_checks_connection_list_and_repeats() {
        let held = Held(Some(vec!["tmp_a"]));
        assert!(admit(&[], &NO_TEMPS, true).is_ok());
        assert!(matches!(
            admit(&["tmp_a"], &NO_TEMPS, false),
            Err(TempTableError::OnWrongConnection { table: "tmp_a" })
        ));
        assert!(matches!(
            admit(&["tmp_b"], &held, false),
            Err(TempTableError::NotCreated { table: "tmp_b" })
        ));
        assert!(admit(&["tmp_a", "tmp_a"], &held, false).is_ok());
        assert!(matches!(
            admit(&["tmp_a", "tmp_a"], &held, true),
            Err(TempTableError::Reopened { table: "tmp_a" })
        ));
    }
}
