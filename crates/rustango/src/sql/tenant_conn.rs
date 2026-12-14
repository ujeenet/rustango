//! The connection a tenant's request holds. `tenancy` hands it out and
//! re-exports it; it sits here so `SqlExecutor` and `TempHost` stay sealed in `sql`.

use crate::sql::sqlx::{self, Database};
use crate::sql::PoolId;

/// The role of the tenant whose schema is `schema` in `database`. Role names
/// are global to the server, so the database is part of the name.
#[cfg(all(feature = "tenancy", feature = "postgres"))]
pub(crate) fn role_name(database: &str, schema: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(format!("{database}\0{schema}").as_bytes());
    format!("rgo_t_{}", &crate::hex::hex_encode(&digest)[..24])
}

/// A connection scoped to a tenant. Generic over the backend, named
/// at every use (`TenantConn<sqlx::Postgres>`). For schema mode the connection comes from a per-tenant
/// pool with `search_path` set, and reset on drop (PG-only);
/// for database mode it comes from the tenant's dedicated pool.
///
/// Implements `Deref` to the inner [`sqlx::pool::PoolConnection`] for
/// use as a sqlx executor; `&mut TenantConn` runs the ORM's `_on` calls on
/// every backend and names its tenant's aliased schemas, which a bare
/// `&mut **conn` cannot.
pub struct TenantConn<DB: Database> {
    /// `Option` only so [`Drop`] can move the connection into the
    /// reset task. It is `Some` for the whole observable lifetime.
    pub(crate) inner: Option<sqlx::pool::PoolConnection<DB>>,
    pub(crate) schema: Option<String>,
    /// Session-state teardown, installed only by the schema-mode
    /// branch of `TenantPools::acquire`. `None` means "this
    /// connection carries no per-tenant session state" — the
    /// database-mode and non-PG paths, which need no reset.
    pub(crate) reset: Option<ResetFn<DB>>,
    /// The pool it came from, so audit rows written on it keep the tenant source.
    pub(crate) pool: PoolId,
}

/// Undo whatever session state the acquire path installed, then let the
/// connection fall back to its pool. Takes ownership so the pool cannot
/// hand the connection to anyone else until the reset has landed.
pub(crate) type ResetFn<DB> = fn(
    sqlx::pool::PoolConnection<DB>,
)
    -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

impl<DB: Database> TenantConn<DB> {
    /// A database-mode connection. Per-tenant pools carry no session
    /// state, so there is nothing to reset on drop.
    pub(crate) fn database(conn: sqlx::pool::PoolConnection<DB>, pool: PoolId) -> Self {
        Self {
            inner: Some(conn),
            schema: None,
            reset: None,
            pool,
        }
    }

    pub(crate) fn pool_id(&self) -> &PoolId {
        &self.pool
    }

    /// The names for `schema = "…"` on this connection: its schema's on a
    /// schema tenant (its pool may be the registry's), else its pool's.
    pub(crate) fn schema_names(&self) -> crate::sql::SchemaNames {
        if !crate::sql::schema_alias::schema_aliases_configured() {
            return crate::sql::SchemaNames::logical();
        }
        match &self.schema {
            Some(schema) => crate::sql::schema_alias::names_for_tenant(schema),
            None => crate::sql::schema_alias::for_pool(self.pool.pool()),
        }
    }

    /// The tenant's own schema, else its pool's tagged database.
    pub(crate) fn own_name(&self) -> Option<String> {
        self.schema
            .clone()
            .or_else(|| crate::sql::schema_alias::tagged_tenant(self.pool.pool()))
    }

    /// The driver connection and its pool, for a [`crate::sql::TempConn`].
    /// Only a connection with no session state to reset may leave.
    #[cfg(any(feature = "mysql", feature = "sqlite"))]
    pub(crate) fn into_parts(mut self) -> (sqlx::pool::PoolConnection<DB>, PoolId) {
        debug_assert!(self.reset.is_none(), "a scoped connection keeps its reset");
        let inner = self.inner.take().expect("connection taken only on drop");
        (inner, self.pool.clone())
    }

    /// `Some(schema)` for schema-mode connections, `None` for
    /// database-mode. Useful for diagnostics / logging.
    #[must_use]
    pub fn schema(&self) -> Option<&str> {
        self.schema.as_deref()
    }
}

// `tenant_schema("dw", &conn)` for raw SQL on a held connection.
impl<DB: Database> crate::sql::schema_alias::sealed::Sealed for TenantConn<DB> {}
impl<DB: Database> crate::sql::SchemaSource for TenantConn<DB> {
    fn schema_names(&self) -> crate::sql::SchemaNames {
        TenantConn::schema_names(self)
    }
    fn own_name(&self) -> Option<String> {
        TenantConn::own_name(self)
    }
    fn dialect_kind(&self) -> Option<crate::sql::DialectKind> {
        Some(self.pool.pool().dialect().kind())
    }
}

impl<DB: Database> std::ops::Deref for TenantConn<DB> {
    type Target = sqlx::pool::PoolConnection<DB>;
    fn deref(&self) -> &Self::Target {
        self.inner.as_ref().expect("connection taken only on drop")
    }
}

impl<DB: Database> std::ops::DerefMut for TenantConn<DB> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.inner.as_mut().expect("connection taken only on drop")
    }
}

/// A handler may run its own session-level `SET search_path` on a
/// schema-mode connection. sqlx does not reset session state on
/// release — it only pings — so without this the connection goes back
/// to the pool still pointing where the handler left it, and the next
/// request silently inherits it.
///
/// The reset runs in a spawned task because `Drop` cannot be async, but
/// it is not racy: the task owns the `PoolConnection`, so the pool
/// cannot hand it out again until the reset has completed and the task
/// drops it.
///
/// The one residual case is a reset task cancelled by a runtime that is
/// shutting down. That is benign in practice — the pool is being torn
/// down with the runtime, so there is no later borrower to leak to.
impl<DB: Database> Drop for TenantConn<DB> {
    fn drop(&mut self) {
        let (Some(reset), Some(mut conn)) = (self.reset, self.inner.take()) else {
            return;
        };
        // No runtime (a sync teardown, or the runtime is already gone)
        // means nothing can run the reset. Fail **closed**: mark the
        // connection to be closed on drop rather than returned, so a
        // connection with a handler's `search_path` can never rejoin
        // its pool. Losing one connection is cheap; handing the next
        // borrower another tenant's `search_path` is a cross-tenant read.
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            conn.close_on_drop();
            return;
        };
        handle.spawn(reset(conn));
    }
}
