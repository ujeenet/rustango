//! The `Tenant<DB>` extractor: it finds the request's tenant and
//! gives the handler a connection scoped to it.
//!
//! `DB` has no default: name the backend (`Tenant<sqlx::Postgres>`), or take
//! `TenantScope`, which holds no connection and fits any backend.
//!
//! **Schema mode is Postgres-only**, because it relies on
//! `SET search_path`. `Tenant<sqlx::Postgres>` handles both schema
//! and database mode; `Tenant<sqlx::Sqlite>` and
//! `Tenant<sqlx::MySql>` handle database mode only.

use std::sync::Arc;

use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

use crate::core::tenant::Org;
use crate::sql::{sqlx, Pool};
use crate::tenancy::secrets::SecretsError;
use crate::tenancy::TenantDb;
use crate::tenancy::{
    session::SessionSecret, ChainResolver, TenancyError, TenantConn, TenantPools,
};

/// What the [`Tenant`] extractor reads from request extensions.
/// [`crate::server::Builder`] builds it once and clones the `Arc`
/// into every request.
#[non_exhaustive]
pub struct TenantContext<DB: TenantDb> {
    pub pools: Arc<TenantPools<DB>>,
    pub resolver: ChainResolver,
    /// Key that signs tenant session cookies. Set by
    /// [`crate::server::Builder`] so `SessionUser` can check a cookie
    /// on a public route, without the admin router.
    pub session_secret: SessionSecret,
    /// Key that signs operator session cookies.
    pub operator_secret: SessionSecret,
    /// Spent SSO handoff ids. One store per context: its prune limit is
    /// per store, so a new one per request would prune on every write.
    #[cfg(feature = "sso")]
    pub(crate) jti: Arc<dyn crate::auth::jti_store::JtiStore>,
}

impl<DB: TenantDb> TenantContext<DB> {
    /// The context `server::Builder` builds; for a hand-assembled stack.
    #[must_use]
    pub fn new(
        pools: Arc<TenantPools<DB>>,
        resolver: ChainResolver,
        session_secret: SessionSecret,
        operator_secret: SessionSecret,
    ) -> Self {
        Self {
            #[cfg(feature = "sso")]
            jti: crate::tenancy::used_jti::default_store(pools.registry_pool()),
            pools,
            resolver,
            session_secret,
            operator_secret,
        }
    }
}

/// Takes the tenant's connection when a handler first asks for one.
type ConnSource<DB> = Arc<
    dyn Fn() -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<TenantConn<DB>, TenancyError>> + Send>,
        > + Send
        + Sync,
>;

/// Where a [`Tenant`] keeps its connection.
///
/// Every backend starts with no connection and takes one only when a
/// handler asks, through [`Tenant::conn`], [`Tenant::pool_conn`] or
/// [`Tenant::into_conn`]. A handler that queries only through
/// [`Tenant::pool`] then holds no connection at all, so a request
/// cannot pin a pool slot it never uses, which would deadlock the
/// pool once concurrency reached `max_conn`.
struct TenantConnCell<DB: TenantDb> {
    source: ConnSource<DB>,
    /// Held after the first ask.
    held: Option<TenantConn<DB>>,
}

impl<DB: TenantDb> TenantConnCell<DB> {
    fn new(source: ConnSource<DB>) -> Self {
        Self { source, held: None }
    }

    /// The held connection, taken from the source first if none is held.
    async fn ready(&mut self) -> Result<&mut TenantConn<DB>, TenancyError> {
        let conn = match self.held.take() {
            Some(conn) => conn,
            None => (self.source)().await?,
        };
        Ok(self.held.insert(conn))
    }

    /// [`Self::ready`], handing the connection out.
    async fn into_ready(self) -> Result<TenantConn<DB>, TenancyError> {
        match self.held {
            Some(conn) => Ok(conn),
            None => (self.source)().await,
        }
    }
}

/// Finds the request's tenant and gives the handler a connection
/// scoped to it. `DB` has no default: write `Tenant<sqlx::Postgres>` (or
/// `Sqlite` / `MySql`), or take `TenantScope` to stay backend-free.
/// Borrow the connection with [`Tenant::conn`] for ORM calls.
///
/// ```ignore
/// pub async fn my_handler(mut t: Tenant<sqlx::Postgres>) -> Result<Json<Vec<Post>>, StatusCode> {
///     let posts = Post::objects().fetch_on(t.conn().await?).await?;
///     Ok(Json(posts))
/// }
/// ```
pub struct Tenant<DB: TenantDb> {
    pub org: Org,
    /// The tenant as resolved, apart from the caller-mutable `org`.
    bound: Option<crate::core::tenant::TenantSlug>,
    conn: TenantConnCell<DB>,
    /// The tenant's pool, with the backend type erased. It is always
    /// tenant-scoped. In PG schema mode
    /// [`TenantPools::scoped_pool`] builds a dedicated pool with
    /// `search_path` in its connect options, so every checkout is
    /// scoped with no per-query `SET`. Everywhere else it is the
    /// tenant's own pool. Either way a handler can run
    /// `Model::objects().fetch(&t.pool)`.
    pool: Pool,
    origin: Origin,
    /// The `atomic` block's transaction [`Tenant::conn`] lent, held until
    /// the next call, [`Tenant::pool`] or the drop.
    lent: std::sync::Mutex<Option<crate::sql::TxGuard<'static>>>,
}

/// The registry a tenant was resolved from and its context's session key.
#[derive(Clone)]
struct Origin {
    registry: Pool,
    session_secret: SessionSecret,
}

impl Origin {
    fn of(keys: crate::tenancy::middleware::SessionKeys<'_>) -> Self {
        Self {
            registry: keys.registry,
            session_secret: keys.session.clone(),
        }
    }

    /// A test tenant's: no context, so a key of its own.
    #[cfg(any(test, feature = "test_utils"))]
    fn for_test(registry: Pool) -> Self {
        Self {
            registry,
            session_secret: SessionSecret::random(),
        }
    }
}

impl<DB: TenantDb> Tenant<DB> {
    /// The registry the tenant was resolved from.
    pub(crate) fn registry(&self) -> &Pool {
        &self.origin.registry
    }

    /// Borrow the tenant's connection, taking one from the pool on
    /// first use in database mode. Use it with the sqlx query macros
    /// when the code must work on any backend. PG-only code can use
    /// [`Tenant::conn`], which derefs to `&mut PgConnection` and so
    /// works with the `_on` helpers directly.
    ///
    /// # Errors
    /// The pool acquire can fail when the connection was deferred. Inside an
    /// `atomic` block on [`Tenant::pool`] it is refused with
    /// [`ExecError::InAtomic`](crate::sql::ExecError::InAtomic): use
    /// `Tenant::conn`, which lends the block's connection.
    pub async fn pool_conn(&mut self) -> Result<&mut crate::sql::DbConn<DB>, TenancyError> {
        self.refuse_in_block(
            "Tenant::pool_conn",
            "use `Tenant::conn`: it lends the block's connection",
        )?;
        let conn = self.conn.ready().await?;
        Ok(conn)
    }

    /// Take the connection out, so the pool gets it back when it is
    /// dropped. Use it in a handler that is done with the database
    /// but still has slow work to do. Takes a connection first if the
    /// extractor deferred one.
    ///
    /// # Errors
    /// The pool acquire can fail when the connection was deferred. Inside an
    /// `atomic` block on [`Tenant::pool`] it is refused with
    /// [`ExecError::InAtomic`](crate::sql::ExecError::InAtomic).
    pub async fn into_conn(self) -> Result<TenantConn<DB>, TenancyError> {
        self.refuse_in_block(
            "Tenant::into_conn",
            "its writes would leave the block's transaction",
        )?;
        self.conn.into_ready().await
    }

    /// Borrow the tenant's [`crate::sql::Pool`]. Use it for ORM calls
    /// such as `fetch` or `save`, which work the same on every
    /// backend.
    ///
    /// The pool is tenant-scoped in both storage modes. In schema
    /// mode [`TenantPools::scoped_pool`] puts `search_path` in the
    /// connect options of a dedicated pool, so it never borrows from
    /// the shared registry pool and cannot pick up another tenant's
    /// session state. Use [`Tenant::conn`] instead when you want the
    /// request's one pinned connection. A handler that only uses the
    /// pool should take [`TenantScope`], which holds no connection.
    ///
    /// **Cost in schema mode:** one pool build on the first miss,
    /// then free. `scoped_pool` caches per tenant slug up to
    /// `max_cached_scoped_pools`, 16 by default; past that it evicts the
    /// least recently used tenant's pool, which rebuilds on its next
    /// request. Raise the cap if many tenants are busy at once. Database
    /// mode reuses the tenant's own pool throughout.
    ///
    /// It gives back a block connection `Tenant::conn` lent, so ORM calls
    /// on the pool can run on the block again.
    #[must_use]
    pub fn pool(&self) -> &Pool {
        *self
            .lent
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        &self.pool
    }

    fn refuse_in_block(&self, op: &'static str, reason: &'static str) -> Result<(), TenancyError> {
        Ok(crate::sql::refuse_in_block(&self.pool, op, reason)?)
    }

    /// Lock the open `atomic` block on the tenant's pool for `Tenant::conn`;
    /// `None` outside one.
    async fn lend(&mut self) -> Result<bool, TenancyError> {
        let lent = self
            .lent
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *lent = None;
        match crate::sql::lock_on(&self.pool).await {
            None => Ok(false),
            Some(guard) => {
                *lent = Some(guard?);
                Ok(true)
            }
        }
    }

    /// No connection yet, taken from `pool` when asked: the SQLite /
    /// MySQL extractor's shape.
    #[cfg(any(feature = "sqlite", feature = "mysql"))]
    fn deferred(org: Org, pool: crate::sql::DbPool<DB>, origin: Origin) -> Self {
        let erased = DB::into_pool(pool.clone());
        let id = crate::sql::PoolId::of(&erased);
        let source: ConnSource<DB> = Arc::new(move || {
            let (pool, id) = (pool.clone(), id.clone());
            Box::pin(async move { Ok(TenantConn::database(pool.acquire().await?, id)) })
        });
        Self {
            bound: crate::core::tenant::TenantSlug::of(&org),
            org,
            pool: erased,
            origin,
            conn: TenantConnCell::new(source),
            lent: std::sync::Mutex::new(None),
        }
    }
}

#[cfg(all(feature = "sqlite", any(test, feature = "test_utils")))]
impl Tenant<sqlx::Sqlite> {
    /// **For tests only.** `org`'s `Tenant` over its own `pool`, built
    /// as the extractor does, so its connection and `pool()` agree.
    #[must_use]
    pub fn for_test_sqlite(org: Org, pool: crate::sql::SqlitePool) -> Self {
        let origin = Origin::for_test(pool.clone().into());
        Self::deferred(org, pool, origin)
    }
}

#[cfg(all(feature = "mysql", any(test, feature = "test_utils")))]
impl Tenant<sqlx::MySql> {
    /// **For tests only.** As [`Tenant::for_test_sqlite`], on MySQL.
    #[must_use]
    pub fn for_test_mysql(org: Org, pool: crate::sql::MySqlPool) -> Self {
        let origin = Origin::for_test(pool.clone().into());
        Self::deferred(org, pool, origin)
    }
}

#[cfg(any(test, feature = "test_utils"))]
impl<DB: TenantDb> Tenant<DB> {
    /// **For tests only.** `org`'s `Tenant` from `pools`, built as the
    /// extractor does, so its connection and `pool()` cannot disagree.
    ///
    /// ```ignore
    /// let mut t = Tenant::for_test_pools(org, &pools).await?;
    /// my_function_under_test(&mut t).await?;
    /// ```
    ///
    /// # Errors
    /// The pool lookup or acquire failing.
    pub async fn for_test_pools(
        org: Org,
        pools: &Arc<TenantPools<DB>>,
    ) -> Result<Self, TenancyError> {
        let pool = pools.scoped_pool(&org).await?;
        let origin = Origin::for_test(pools.registry_pool());
        Ok(Self::with_pool(org, pool, pools, origin))
    }
}

impl<DB: TenantDb> Tenant<DB> {
    /// `org`'s `Tenant` over `pool`, its scoped pool; the held connection
    /// comes from `pools`, the context `origin` names.
    #[cfg_attr(
        not(any(feature = "postgres", test, feature = "test_utils")),
        allow(dead_code)
    )]
    fn with_pool(org: Org, pool: Pool, pools: &Arc<TenantPools<DB>>, origin: Origin) -> Self {
        // Taken on first use from the tenant's own held pool, in both
        // modes, never the registry's or the one `t.pool()` uses: a busy
        // tenant would block the others, or deadlock at max size.
        let (pools, held_org) = (Arc::clone(pools), org.clone());
        let source: ConnSource<DB> = Arc::new(move || {
            let (pools, org) = (Arc::clone(&pools), held_org.clone());
            Box::pin(async move { pools.acquire(&org).await })
        });
        Self {
            bound: crate::core::tenant::TenantSlug::of(&org),
            org,
            conn: TenantConnCell::new(source),
            pool,
            origin,
            lent: std::sync::Mutex::new(None),
        }
    }
}

/// The request's tenant and its pool, holding no connection. Prefer it
/// over [`Tenant`] when a handler only uses the ORM's pool methods: it
/// works on every backend and cannot pin a pool slot it never uses.
///
/// The pool's connections are not reset on release, so do not run a
/// session `SET` (such as `search_path`) on them: the next borrower
/// would inherit it.
///
/// ```ignore
/// pub async fn posts(t: TenantScope) -> Result<Json<Vec<Post>>, StatusCode> {
///     Ok(Json(Post::objects().fetch(t.pool()).await?))
/// }
/// ```
pub struct TenantScope {
    pub org: Org,
    /// The tenant as resolved, apart from the caller-mutable `org`.
    bound: Option<crate::core::tenant::TenantSlug>,
    pool: Pool,
    origin: Origin,
}

impl<DB: TenantDb> Tenant<DB> {
    /// The tenant as it was resolved, whatever `org` holds now.
    #[cfg_attr(not(feature = "jobs-postgres"), allow(dead_code))]
    pub(crate) fn bound(&self) -> Option<&crate::core::tenant::TenantSlug> {
        self.bound.as_ref()
    }
}

impl TenantScope {
    /// The tenant as it was resolved, whatever `org` holds now.
    #[cfg_attr(not(feature = "jobs-postgres"), allow(dead_code))]
    pub(crate) fn bound(&self) -> Option<&crate::core::tenant::TenantSlug> {
        self.bound.as_ref()
    }

    /// The tenant's pool, as [`Tenant::pool`].
    #[must_use]
    pub fn pool(&self) -> &Pool {
        &self.pool
    }

    /// The registry pool the tenant was resolved from, on any backend.
    #[must_use]
    pub fn registry(&self) -> &Pool {
        &self.origin.registry
    }

    /// The key that signs this tenant context's session cookies and
    /// member tokens.
    #[must_use]
    pub fn session_secret(&self) -> &SessionSecret {
        &self.origin.session_secret
    }

    #[cfg(all(test, feature = "sqlite"))]
    pub(crate) fn for_test(org: Org, pool: Pool) -> Self {
        let origin = Origin::for_test(pool.clone());
        let bound = crate::core::tenant::TenantSlug::of(&org);
        Self {
            org,
            bound,
            pool,
            origin,
        }
    }
}

/// The tenant argument a framework router's handlers take: `Tenant<DB>`
/// serves one backend's context (the `_for::<DB>` routers), `TenantScope`
/// any mounted one (the default routers).
pub(crate) trait TenantArg<S>:
    FromRequestParts<S> + Into<TenantScope> + Send + 'static
{
}

impl<S, T> TenantArg<S> for T where T: FromRequestParts<S> + Into<TenantScope> + Send + 'static {}

impl<DB: TenantDb> From<Tenant<DB>> for TenantScope {
    fn from(t: Tenant<DB>) -> Self {
        let Tenant {
            org,
            bound,
            pool,
            origin,
            ..
        } = t;
        Self {
            org,
            bound,
            pool,
            origin,
        }
    }
}

// `tenant_schema("dw", &t)` for raw SQL in a handler.
impl<DB: TenantDb> crate::sql::schema_alias::sealed::Sealed for Tenant<DB> {}
impl<DB: TenantDb> crate::sql::SchemaSource for Tenant<DB> {
    fn schema_names(&self) -> crate::sql::SchemaNames {
        crate::sql::schema_alias::for_pool(&self.pool)
    }
    fn own_name(&self) -> Option<String> {
        crate::sql::schema_alias::tagged_tenant(&self.pool)
    }
    fn dialect_kind(&self) -> Option<crate::sql::DialectKind> {
        Some(self.pool.dialect().kind())
    }
}

impl crate::sql::schema_alias::sealed::Sealed for TenantScope {}
impl crate::sql::SchemaSource for TenantScope {
    fn schema_names(&self) -> crate::sql::SchemaNames {
        crate::sql::schema_alias::for_pool(&self.pool)
    }
    fn own_name(&self) -> Option<String> {
        crate::sql::schema_alias::tagged_tenant(&self.pool)
    }
    fn dialect_kind(&self) -> Option<crate::sql::DialectKind> {
        Some(self.pool.dialect().kind())
    }
}

/// `Tenant::conn` for one backend.
macro_rules! tenant_conn {
    ($feature:literal, $db:ty, $conn:ty, $variant:ident) => {
        #[cfg(feature = $feature)]
        impl Tenant<$db> {
            /// Borrow the connection, the type sqlx and the `fetch_on` /
            /// `get_on` helpers want, taking it from the tenant's pool on
            /// first use.
            ///
            /// Inside an `atomic` block on [`Tenant::pool`] (the request
            /// layer's, or your own) it lends the block's connection
            /// instead, so its statements commit or roll back with the
            /// block. ORM calls on the pool are refused meanwhile: call
            /// [`Tenant::pool`] again, or drop `self`, before them.
            ///
            /// # Errors
            /// The pool acquire, on the first call; inside a block, as
            /// [`AtomicTx::lock`](crate::sql::AtomicTx::lock).
            pub async fn conn(&mut self) -> Result<&mut $conn, TenancyError> {
                if self.lend().await? {
                    let lent = self
                        .lent
                        .get_mut()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let tx = lent.as_mut().expect("just lent").conn();
                    #[allow(unreachable_patterns)]
                    return match tx {
                        crate::sql::TxConn::$variant(tx) => Ok(&mut **tx),
                        _ => unreachable!("a tenant's pool is its backend's"),
                    };
                }
                let conn = self.conn.ready().await?;
                Ok(conn)
            }
        }
    };
}
tenant_conn!("postgres", sqlx::Postgres, sqlx::PgConnection, Postgres);
tenant_conn!("mysql", sqlx::MySql, sqlx::MySqlConnection, Mysql);
tenant_conn!("sqlite", sqlx::Sqlite, sqlx::SqliteConnection, Sqlite);

/// Why a request has no tenant, or not its pool. The one answer for it: every
/// extractor, gate and layer that needs the tenant sends this.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum TenantRejection {
    /// No `TenantContext` extension, so the server was not built with
    /// `rustango::server::Builder`. Also when the context the request
    /// uses is another backend's.
    MissingContext,
    /// No tenant matches the request's host, header or path.
    NotFound,
    /// The tenant or the server is set up wrong: a logged 500.
    Internal(String),
    /// The registry, the tenant's database or the secrets store did not
    /// answer: a logged 503 with `Retry-After`.
    Unavailable(String),
    /// Too many tenant pools are being built: a 503 with `Retry-After`.
    Busy,
    /// The tenant's migrations failed: a 503 maintenance answer (8.3).
    Maintenance,
}

impl From<TenancyError> for TenantRejection {
    fn from(e: TenancyError) -> Self {
        match e {
            TenancyError::PoolBusy | TenancyError::TenantConnBusy { .. } => Self::Busy,
            TenancyError::Maintenance { .. } => Self::Maintenance,
            // A resolver's "no such tenant" with a reason, for the log only.
            TenancyError::Resolution(why) => {
                tracing::warn!(target: "rustango::tenancy", reason = %why, "no tenant");
                Self::NotFound
            }
            // The tenant's row does not decode: retrying does not help.
            TenancyError::Driver(sqlx::Error::ColumnDecode { .. } | sqlx::Error::Decode(_)) => {
                Self::Internal(e.to_string())
            }
            TenancyError::Exec(ref x) if x.is_row_decode() => Self::Internal(e.to_string()),
            TenancyError::Driver(_)
            | TenancyError::Exec(_)
            | TenancyError::Secrets(SecretsError::Backend(_)) => Self::Unavailable(e.to_string()),
            e => Self::Internal(e.to_string()),
        }
    }
}

impl TenantRejection {
    /// The answer of a tenant page whose tenant or pool lookup failed: the
    /// extractors' `503` for an outage, else a `500`. The cause is logged:
    /// it can name the tenant's database host.
    pub(crate) fn page(context: &str, e: TenancyError) -> Response {
        let text = e.to_string();
        match Self::from(e) {
            r @ (Self::Unavailable(_) | Self::Busy | Self::Maintenance) => {
                crate::http::error_pages::with_page_words(r.into_response())
            }
            _ => (
                StatusCode::INTERNAL_SERVER_ERROR,
                crate::error::body::server_error_body(context, &text),
            )
                .into_response(),
        }
    }
}

impl IntoResponse for TenantRejection {
    fn into_response(self) -> Response {
        use crate::http::api_errors::ApiError;
        match self {
            Self::MissingContext => ApiError::logged(
                StatusCode::INTERNAL_SERVER_ERROR,
                "extractors::tenant",
                "rustango::server::Builder did not run — Tenant extractor cannot find \
                 TenantContext for its backend",
            ),
            Self::NotFound => ApiError::not_found("unknown tenant"),
            Self::Internal(msg) => {
                ApiError::logged(StatusCode::INTERNAL_SERVER_ERROR, "extractors::tenant", msg)
            }
            // One line per request while it lasts, so a warning.
            Self::Unavailable(cause) => {
                tracing::warn!(target: "rustango::tenancy", error = %cause, "tenant lookup failed");
                ApiError::unavailable(
                    "tenant could not be resolved, try again",
                    crate::tenancy::resolver::REGISTRY_RETRY_AFTER.as_secs(),
                )
            }
            Self::Busy => return TenancyError::pool_busy_response(),
            Self::Maintenance => return TenancyError::maintenance_response(),
        }
        .into_response()
    }
}

#[cfg(test)]
mod rejection_tests {
    use super::*;

    /// A refused cold pool build is a 503 the client can retry.
    #[test]
    fn a_busy_pool_build_is_a_503() {
        let r = TenantRejection::from(TenancyError::PoolBusy).into_response();
        assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(r.headers().contains_key(axum::http::header::RETRY_AFTER));
    }

    /// An outage is a 503 to try again; a tenant that is set up wrong a 500.
    #[tokio::test]
    async fn an_outage_is_a_503_and_a_wrong_setup_a_500() {
        let _env = crate::error::test_env::lock();
        let down = || sqlx::Error::Io(std::io::Error::other("registry-db:5432 refused"));
        for (e, status) in [
            (TenancyError::Driver(down()), 503),
            (TenancyError::Exec(down().into()), 503),
            (
                TenancyError::Secrets(SecretsError::Backend("registry-db vault".into())),
                503,
            ),
            (
                TenancyError::Driver(sqlx::Error::Decode("registry-db".into())),
                500,
            ),
            (TenancyError::Validation("registry-db".into()), 500),
            (TenancyError::Resolution("registry-db".into()), 404),
            (
                TenancyError::MissingDatabaseUrl {
                    slug: "registry-db".into(),
                },
                500,
            ),
        ] {
            let r = TenantRejection::from(e).into_response();
            assert_eq!(r.status().as_u16(), status);
            let retry = r.headers().contains_key(axum::http::header::RETRY_AFTER);
            assert_eq!(retry, status == 503);
            let b = axum::body::to_bytes(r.into_body(), 1 << 16).await.unwrap();
            assert!(!String::from_utf8_lossy(&b).contains("registry-db"));
        }
    }

    /// A wrong setup is a 500 that withholds its cause.
    #[tokio::test]
    async fn an_internal_rejection_withholds_its_cause() {
        let _env = crate::error::test_env::lock();
        let r =
            TenantRejection::Internal("pool timed out on registry-db:5432".into()).into_response();
        assert_eq!(r.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let b = axum::body::to_bytes(r.into_body(), 1 << 16).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["error"], "internal_error");
        assert!(!v.to_string().contains("registry-db"), "{v}");
    }
}

/// With two contexts mounted, an extractor serves the tenant
/// that `request_org` (auth, sessions) resolved, or rejects.
#[cfg(all(test, feature = "sqlite"))]
mod one_context_tests {
    use super::*;
    use crate::tenancy::OrgResolver;

    struct Fixed(Org);

    #[async_trait::async_trait]
    impl OrgResolver for Fixed {
        async fn resolve(
            &self,
            _: &Parts,
            _: &crate::sql::Pool,
        ) -> Result<Option<Org>, TenancyError> {
            Ok(Some(self.0.clone()))
        }
    }

    fn org(slug: &str) -> Org {
        crate::testkit::org_with(|o| {
            o.slug = slug.into();
            o.storage_mode = crate::core::tenant::StorageMode::Database;
            o.backend_kind = crate::core::tenant::BackendKind::Sqlite;
            o.database_url = Some("sqlite::memory:".into());
        })
    }

    fn secret() -> SessionSecret {
        SessionSecret::from_bytes(vec![7u8; 32])
    }

    async fn sqlite_ctx(slug: &str) -> Arc<TenantContext<sqlx::Sqlite>> {
        let reg = crate::sql::SqlitePool::connect("sqlite::memory:")
            .await
            .unwrap();
        Arc::new(TenantContext::new(
            Arc::new(TenantPools::new(reg)),
            ChainResolver::new().push(Fixed(org(slug))),
            secret(),
            secret(),
        ))
    }

    fn parts() -> Parts {
        axum::http::Request::new(()).into_parts().0
    }

    /// What `request_org` resolved, i.e. the tenant auth checks against.
    async fn auth_slug(p: &Parts) -> String {
        crate::tenancy::middleware::request_org(p, &p.extensions)
            .await
            .expect("a context is mounted")
            .unwrap()
            .expect("an org")
            .slug
            .clone()
    }

    /// The dispatcher's org wins: under a stripped prefix the path names no tenant.
    #[tokio::test]
    async fn the_dispatched_org_wins_without_resolving_again() {
        let mut p = parts();
        p.extensions.insert(sqlite_ctx("from-the-path").await);
        let dispatched = Arc::new(org("dispatched"));
        p.extensions
            .insert(crate::core::tenant::DispatchedOrg(dispatched.clone()));
        assert_eq!(auth_slug(&p).await, "dispatched");
        // Layers share the dispatched org, they do not copy it.
        let shared = crate::tenancy::middleware::request_org(&p, &p.extensions)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(Arc::ptr_eq(&shared, &dispatched));
        let got = TenantScope::from_request_parts(&mut p, &())
            .await
            .map(|t| t.org.slug);
        assert_eq!(got.ok().as_deref(), Some("dispatched"));
    }

    /// A second, non-default context (MySQL tenants beside SQLite ones)
    /// never serves a request auth resolved through the first.
    #[cfg(feature = "mysql")]
    #[tokio::test]
    async fn mysql_tenant_serves_the_tenant_auth_resolved() {
        let reg = crate::sql::MySqlPoolOptions::new()
            .connect_lazy("mysql://nobody@127.0.0.1:1/none")
            .unwrap();
        let mut p = parts();
        p.extensions.insert(sqlite_ctx("full").await);
        p.extensions
            .insert(Arc::new(TenantContext::<sqlx::MySql>::new(
                Arc::new(TenantPools::new(reg)),
                ChainResolver::new().push(Fixed(org("other"))),
                secret(),
                secret(),
            )));
        assert_eq!(auth_slug(&p).await, "full");
        let got = Tenant::<sqlx::MySql>::from_request_parts(&mut p, &())
            .await
            .map(|t| t.org.slug);
        assert!(
            matches!(got, Err(TenantRejection::MissingContext)),
            "auth resolved `full`, the handler got {got:?}"
        );
    }

    #[cfg(feature = "postgres")]
    #[tokio::test]
    async fn sqlite_tenant_serves_the_tenant_auth_resolved() {
        let reg = crate::sql::PgPoolOptions::new()
            .connect_lazy("postgres://nobody@127.0.0.1:1/none")
            .unwrap();
        let mut p = parts();
        p.extensions
            .insert(Arc::new(TenantContext::<sqlx::Postgres>::new(
                Arc::new(TenantPools::new(reg)),
                ChainResolver::new().push(Fixed(org("pg"))),
                secret(),
                secret(),
            )));
        p.extensions.insert(sqlite_ctx("sqlite").await);
        assert_eq!(auth_slug(&p).await, "pg");
        let got = Tenant::<sqlx::Sqlite>::from_request_parts(&mut p, &())
            .await
            .map(|t| t.org.slug);
        assert!(
            matches!(got, Err(TenantRejection::MissingContext)),
            "auth resolved `pg`, the handler got {got:?}"
        );
    }

    /// A mounted context's request reads as its tenant, never `Global`:
    /// cache keys, limits and permission checks stay per tenant.
    #[tokio::test]
    async fn a_mounted_context_never_reads_as_global() {
        use crate::core::tenant::{RequestTenant, TenantSlug};
        let mut acme = org("acme");
        acme.id = crate::sql::Auto::Set(7);
        let full = sqlite_ctx("acme").await;
        let full = Arc::new(TenantContext::new(
            full.pools.clone(),
            ChainResolver::new().push(Fixed(acme)),
            secret(),
            secret(),
        ));
        let mut p = parts();
        p.extensions.insert(full);
        assert!(!RequestTenant::unmounted(&p.extensions));
        assert_eq!(
            RequestTenant::resolve(&mut p).await,
            RequestTenant::Tenant(TenantSlug::new(7, "acme")),
        );
    }
}

/// The request's Org from the mounted context, as a rejection on failure.
async fn resolved_org(
    mounted: super::MountedTenantContext<'_>,
    parts: &Parts,
) -> Result<Org, TenantRejection> {
    let org = mounted
        .resolve(parts)
        .await
        .map_err(TenantRejection::from)?
        .ok_or(TenantRejection::NotFound)?;
    // The public extractors own their org: the one copy per request.
    Ok(std::sync::Arc::unwrap_or_clone(org))
}

impl<S> FromRequestParts<S> for TenantScope
where
    S: Send + Sync,
{
    type Rejection = TenantRejection;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let mounted = super::MountedTenantContext::of(&parts.extensions)
            .ok_or(TenantRejection::MissingContext)?;
        let org = resolved_org(mounted, parts).await?;
        let pool = mounted
            .pool_for(&parts.extensions, &org)
            .await
            .map_err(TenantRejection::from)?;
        let origin = Origin::of(mounted.session_keys());
        let bound = crate::core::tenant::TenantSlug::of(&org);
        Ok(Self {
            org,
            bound,
            pool,
            origin,
        })
    }
}

#[cfg(feature = "postgres")]
impl<S> FromRequestParts<S> for Tenant<sqlx::Postgres>
where
    S: Send + Sync,
{
    type Rejection = TenantRejection;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let mounted = super::MountedTenantContext::of(&parts.extensions)
            .ok_or(TenantRejection::MissingContext)?;
        let ctx = mounted
            .full::<sqlx::Postgres>()
            .ok_or(TenantRejection::MissingContext)?
            .clone();
        let org = resolved_org(mounted, parts).await?;
        let pool = mounted
            .pool_for(&parts.extensions, &org)
            .await
            .map_err(TenantRejection::from)?;
        let origin = Origin::of(mounted.session_keys());
        Ok(Tenant::with_pool(org, pool, &ctx.pools, origin))
    }
}

/// The SQLite / MySQL extractor. It reads `TenantContext<DB>`. Database mode only.
///
/// It takes no connection yet. A handler that only uses `t.pool()` then
/// holds none at all; `pool_conn()` and `into_conn()` take one when
/// asked. Otherwise every concurrent request pins a connection it may
/// never use, and at `max_conn` later acquires time out.
#[cfg(any(feature = "sqlite", feature = "mysql"))]
async fn deferred_tenant<DB>(parts: &mut Parts) -> Result<Tenant<DB>, TenantRejection>
where
    DB: TenantDb,
{
    let internal = TenantRejection::from;
    let mounted = super::MountedTenantContext::of(&parts.extensions)
        .ok_or(TenantRejection::MissingContext)?;
    if mounted.full::<DB>().is_none() {
        return Err(TenantRejection::MissingContext);
    }
    let org = resolved_org(mounted, parts).await?;
    // A schema-mode org, which needs Postgres, is refused here.
    let pool = mounted
        .pool_for(&parts.extensions, &org)
        .await
        .map_err(internal)?;
    let pool = typed::<DB>(pool).ok_or(TenantRejection::MissingContext)?;
    Ok(Tenant::deferred(
        org,
        pool,
        Origin::of(mounted.session_keys()),
    ))
}

/// The backend pool inside `pool`, if it is `DB`'s.
#[cfg(any(feature = "sqlite", feature = "mysql"))]
fn typed<DB: TenantDb>(pool: crate::sql::Pool) -> Option<crate::sql::DbPool<DB>> {
    let any: Box<dyn std::any::Any> = match pool {
        #[cfg(feature = "postgres")]
        crate::sql::Pool::Postgres(p) => Box::new(p),
        #[cfg(feature = "mysql")]
        crate::sql::Pool::Mysql(p) => Box::new(p),
        #[cfg(feature = "sqlite")]
        crate::sql::Pool::Sqlite(p) => Box::new(p),
    };
    any.downcast::<crate::sql::DbPool<DB>>().ok().map(|p| *p)
}

#[cfg(feature = "sqlite")]
impl<S> FromRequestParts<S> for Tenant<sqlx::Sqlite>
where
    S: Send + Sync,
{
    type Rejection = TenantRejection;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        deferred_tenant(parts).await
    }
}

#[cfg(feature = "mysql")]
impl<S> FromRequestParts<S> for Tenant<sqlx::MySql>
where
    S: Send + Sync,
{
    type Rejection = TenantRejection;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        deferred_tenant(parts).await
    }
}

#[cfg(all(test, feature = "sqlite"))]
mod tests {
    use super::*;

    /// The held connection and `pool()` reach the same database.
    #[tokio::test]
    async fn for_test_sqlite_conn_and_pool_agree() {
        let sq = crate::sql::SqlitePool::connect("sqlite:file:tft_agree?mode=memory&cache=shared")
            .await
            .unwrap();
        let mut t = Tenant::for_test_sqlite(crate::testkit::org(), sq);
        crate::sql::raw_execute_pool("CREATE TABLE t (id INTEGER)", Vec::new(), t.pool())
            .await
            .unwrap();
        sqlx::query("INSERT INTO t VALUES (1)")
            .execute(&mut **t.pool_conn().await.unwrap())
            .await
            .unwrap();
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM t")
            .fetch_one(t.pool().as_sqlite().unwrap())
            .await
            .unwrap();
        assert_eq!(n, 1);
    }
}
