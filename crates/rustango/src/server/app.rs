//! `rustango::server::AppBuilder` — single-pool bi-dialect bootstrap.
//!
//! The multi-tenant [`super::Builder`] is hardcoded to
//! `PgPool` (it owns a `TenantPools` registry whose connections are
//! Postgres). For apps that don't need tenancy and want to run on
//! SQLite (or MySQL), this is a parallel, simpler builder that takes
//! any [`Pool`] and skips the tenant-resolver / operator-console /
//! tenant-admin stack.
//!
//! ```ignore
//! use rustango::server::AppBuilder;
//!
//! #[tokio::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     AppBuilder::from_env().await?
//!         .bootstrap(&[my_app::Author::SCHEMA, my_app::Post::SCHEMA])
//!         .await?
//!         .api(my_app::routes())
//!         .serve("0.0.0.0:8080").await
//! }
//! ```
//!
//! With `DATABASE_URL=sqlite:./var/app.db?mode=rwc` the app boots
//! against a file-backed SQLite database, creating tables on first
//! run. The same code with `DATABASE_URL=postgres://...` boots
//! against Postgres unchanged.

use std::sync::Arc;

use axum::Router;

use crate::core::ModelSchema;
use crate::sql::{raw_execute_pool, Pool};

/// Single-pool builder. Use [`Self::from_env`] (reads `DATABASE_URL`)
/// or [`Self::from_pool`] (you supply the pool) to construct.
pub struct AppBuilder {
    pool: Pool,
    api: Option<Router>,
    schemas: Vec<&'static ModelSchema>,
    #[cfg(feature = "template_views")]
    error_pages: Option<crate::http::error_pages::ErrorPagesLayer>,
    atomic_requests: Option<crate::middleware::atomic_request::AtomicRequests>,
    error_format: crate::http::error_format::ErrorFormat,
}

impl AppBuilder {
    /// Connect via [`Pool::connect`] using the `DB_*` vars, or
    /// `DATABASE_URL` ([`crate::env::database_url_from_env`]). Recognized
    /// URL schemes (each gated on the matching feature):
    ///
    /// - `postgres://` / `postgresql://`  (feature `postgres`)
    /// - `mysql://`                        (feature `mysql`)
    /// - `sqlite:` / `sqlite://`           (feature `sqlite`)
    ///
    /// SQLite forms accepted by sqlx: `sqlite::memory:`,
    /// `sqlite:./relative.db?mode=rwc`, `sqlite:///abs/path.db`.
    ///
    /// # Errors
    /// No database configured, unsupported scheme for the active
    /// feature set, or driver connect failure.
    pub async fn from_env() -> Result<Self, Box<dyn std::error::Error>> {
        // `bootstrap` may run before `serve` reads it.
        crate::server::shutdown::ServeRuntime::default().or_env()?;
        let url = crate::env::database_url_from_env().map_err(|e| {
            format!(
                "{e}. Examples:\n  \
                 DATABASE_URL=sqlite:./var/app.db?mode=rwc\n  \
                 DATABASE_URL=postgres://user:pass@localhost:5432/dbname\n  \
                 DB_DRIVER=mysql DB_HOST=db DB_USER=app DB_PASSWORD=… DB_NAME=app"
            )
        })?;
        let pool = Pool::connect(&url).await?;
        Ok(Self::from_pool(pool))
    }

    /// Construct from an existing pool — useful for tests that want
    /// to inject a `sqlite::memory:` pool, or for apps that need
    /// custom `SqlitePoolOptions` (e.g. `max_connections(1)` for
    /// in-memory sharing).
    #[must_use]
    pub fn from_pool(pool: Pool) -> Self {
        Self {
            pool,
            api: None,
            schemas: Vec::new(),
            #[cfg(feature = "template_views")]
            error_pages: Some(crate::http::error_pages::ErrorPagesLayer::new().navigation_only()),
            atomic_requests: None,
            error_format: crate::http::error_format::ErrorFormat::default(),
        }
    }

    /// Borrow the connected pool. Pre-`serve` access lets seed code
    /// or one-shot setup run without rebuilding the pool.
    #[must_use]
    pub fn pool(&self) -> &Pool {
        &self.pool
    }

    /// Run `CREATE TABLE IF NOT EXISTS` for each supplied model
    /// schema, using the dialect-aware DDL emitter. Idempotent.
    ///
    /// **Why explicit and not `apply_all`?** The latter walks
    /// every registered model in `inventory`, which on a default
    /// rustango build includes framework models (Org, Operator,
    /// Job, etc.) that emit Postgres-shape DDL. Passing the explicit
    /// list of *your* model schemas keeps SQLite happy.
    ///
    /// FK constraints land in the appropriate place per dialect:
    /// * PG / MySQL — post-hoc `ALTER TABLE … ADD CONSTRAINT
    ///   FOREIGN KEY` (so cross-table FK cycles within a batch
    ///   resolve cleanly).
    /// * SQLite — inline `CONSTRAINT … FOREIGN KEY` clauses inside
    ///   each `CREATE TABLE` statement (since SQLite has no
    ///   `ALTER TABLE ADD CONSTRAINT` syntax). Wired through
    ///   [`crate::sql::Dialect::inline_fks_in_create_table`].
    ///
    /// # Errors
    /// Driver / SQL failures from the CREATE TABLE / ALTER TABLE
    /// statements.
    pub async fn bootstrap(
        mut self,
        schemas: &[&'static ModelSchema],
    ) -> Result<Self, Box<dyn std::error::Error>> {
        use crate::migrate::ddl;
        let dialect = self.pool.dialect();
        for schema in schemas {
            let mut sql = ddl::create_table_sql_with_dialect(dialect, schema);
            // Make `bootstrap` idempotent so a second run
            // against the same SQLite file (the common dev-restart
            // shape) doesn't panic with "table already exists".
            // All three supported dialects (PG, MySQL, SQLite)
            // accept `CREATE TABLE IF NOT EXISTS`.
            if let Some(rest) = sql.strip_prefix("CREATE TABLE ") {
                sql = format!("CREATE TABLE IF NOT EXISTS {rest}");
            }
            // Two processes booting at once race on PG's catalog rows.
            crate::migrate::ensure::run_statements(&self.pool, std::slice::from_ref(&sql)).await?;
        }
        // PG / MySQL: post-hoc `ALTER TABLE ADD CONSTRAINT` statements.
        // Wrap each in a best-effort `let _ = …` so a redundant
        // bootstrap (idempotent re-run with constraints already in
        // place) doesn't fail; the migration path remains the source
        // of truth for schema correctness.
        //
        // SQLite: `create_constraints_sql_with_dialect` returns empty
        // on dialects where `inline_fks_in_create_table()` is true
        // (FKs were emitted inline above), so the loop is a no-op —
        // no special branch needed.
        for schema in schemas {
            for sql in ddl::create_constraints_sql_with_dialect(dialect, schema) {
                // Best effort, so a failure must not abort a caller's PG block.
                let _ = crate::sql::caught(&self.pool, raw_execute_pool(&sql, vec![], &self.pool))
                    .await;
            }
        }
        self.schemas.extend(schemas);
        Ok(self)
    }

    /// Mount user API routes. Inside handlers, extract the pool with
    /// `Extension<Arc<Pool>>`:
    ///
    /// ```ignore
    /// async fn list(Extension(pool): Extension<Arc<Pool>>) -> ... { ... }
    /// ```
    #[must_use]
    pub fn api(mut self, router: Router) -> Self {
        self.api = Some(crate::observe::routes(router));
        self
    }

    /// Run each write request to `api` in one `atomic` block on the pool: a
    /// response that is not 2xx/3xx, or a panic, rolls back every write it
    /// made there. See [`crate::middleware::atomic_request`].
    #[must_use]
    pub fn atomic_requests(
        mut self,
        requests: crate::middleware::atomic_request::AtomicRequests,
    ) -> Self {
        self.atomic_requests = Some(requests);
        self
    }

    /// The pages for 4xx/5xx, panics and unknown paths included. By default
    /// a page load in a browser gets the built-in page and nothing else
    /// changes. `ErrorPagesLayer::new()` dresses htmx errors too; `None`
    /// turns the pages off.
    #[cfg(feature = "template_views")]
    #[must_use]
    pub fn error_pages(
        mut self,
        layer: impl Into<Option<crate::http::error_pages::ErrorPagesLayer>>,
    ) -> Self {
        self.error_pages = layer.into();
        self
    }

    /// The body format of framework errors: unknown paths, wrong methods,
    /// rejected bodies, panics. Default
    /// [`ErrorFormat::Rustango`](crate::http::error_format::ErrorFormat::Rustango).
    #[must_use]
    pub fn error_format(mut self, format: crate::http::error_format::ErrorFormat) -> Self {
        self.error_format = format;
        self
    }

    /// Bind + serve. Injects `Extension<Arc<Pool>>` into every
    /// request so handlers can run ORM calls without a stateful
    /// router.
    ///
    /// A handler panic is a logged 500, caught outside `api`: layers you
    /// put on `api` (headers, request id) do not see that 500. To have
    /// them see it, wrap your routes in [`catch_panics`](super::catch_panics)
    /// before adding those layers.
    ///
    /// # Errors
    /// `bind` failure, or the underlying `axum::serve` returning
    /// an error.
    pub async fn serve(self, addr: &str) -> Result<(), Box<dyn std::error::Error>> {
        super::refuse_unsealed_key()?;
        // Its login routes were mounted when the app built its router.
        #[cfg(feature = "admin")]
        crate::auth::account_lockout::require_shared_if_mounted(&crate::env::Tier::current())
            .map_err(crate::weak_store::WeakStore::without_settings)?;
        let options = crate::server::shutdown::ServeOptions::from_env()?;
        crate::server::pool_fit::warn_small_pool(options, &self.pool);
        let app = self.into_service();
        crate::observe::announce();
        let listener =
            crate::server::bind_announced(addr, None, crate::server::shutdown::AddrFrom::Code)
                .await?;
        crate::server::shutdown::serve_app(
            options,
            listener,
            app,
            crate::server::shutdown::DEFAULT_DRAIN_TIMEOUT,
        )
        .await?;
        Ok(())
    }

    /// What `serve` runs, as a router.
    #[cfg(all(test, feature = "sqlite"))]
    fn into_app(self) -> Router {
        Router::new().fallback_service(self.into_service())
    }

    /// What `serve` runs. A handler panic is a logged 500.
    fn into_service(self) -> impl crate::server::shutdown::App {
        let (app, unmatched) = crate::http::error_format::mark_framework_fallbacks(
            self.api.unwrap_or_else(Router::new),
        );
        let atomic = self.atomic_requests.as_ref().map(|requests| {
            crate::middleware::atomic_request::AtomicRequestLayer::new(self.pool.clone())
                .with(requests)
        });
        #[cfg(feature = "template_views")]
        let pages = self
            .error_pages
            .map(crate::http::error_pages::layer::PagesStep::from);
        #[cfg(not(feature = "template_views"))]
        let pages = None::<tower::layer::util::Identity>;
        let pool = OwnPool(Arc::new(self.pool));
        // Around the whole router, not `Router::layer`: axum copies a layer and
        // all it wraps for every request. Outermost first. The format is
        // outside every layer that answers an error; the pages dress the panic
        // guard's 500.
        tower::ServiceBuilder::new()
            .layer(crate::http::error_format::RenderErrorsLayer::new(
                self.error_format,
            ))
            .option_layer(pages)
            .layer(crate::panic_guard::CatchPanicsLayer)
            .map_request(move |mut req: axum::extract::Request| {
                req.extensions_mut().insert(pool.get());
                req
            })
            .option_layer(atomic)
            .option_layer(unmatched)
            .service(crate::server::shutdown::BuiltRouter::new(app))
    }
}

/// The `Arc<Pool>` handlers extract, a new one per copy: each connection counts
/// its requests on its own, not on one counter all cores share.
struct OwnPool(Arc<Pool>);

impl OwnPool {
    fn get(&self) -> Arc<Pool> {
        self.0.clone()
    }
}

impl Clone for OwnPool {
    fn clone(&self) -> Self {
        Self(Arc::new(Pool::clone(&self.0)))
    }
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "sqlite")]
    use super::*;

    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn from_pool_sqlite_in_memory_smoke() {
        // Confirms `AppBuilder::from_pool` accepts `Pool::Sqlite`
        // and the dialect dispatch works end-to-end. We don't
        // bootstrap a model here (a Model derive inside a test mod
        // can't satisfy inventory's `super::` lookup); the live
        // round-trip check is in `tests/sqlite_live.rs`.
        let pool = Pool::connect("sqlite::memory:").await.unwrap();
        let builder = AppBuilder::from_pool(pool);
        assert_eq!(
            builder.pool().dialect().kind(),
            crate::sql::DialectKind::Sqlite
        );
        assert!(builder.pool().as_sqlite().is_some());
    }

    /// On by default for a page load: unknown paths and panics; `None` is off.
    #[cfg(all(feature = "sqlite", feature = "template_views"))]
    #[tokio::test]
    async fn page_loads_get_error_pages_by_default() {
        use tower::ServiceExt as _;
        let build = |pool: Pool| {
            AppBuilder::from_pool(pool).api(Router::new().route(
                "/boom",
                axum::routing::get(|| async {
                    if std::hint::black_box(true) {
                        panic!("boom password=hunter2");
                    }
                    "unreachable"
                }),
            ))
        };
        let get = |app: &Router, path: &str, accept: &str| {
            let (app, req) = (
                app.clone(),
                axum::http::Request::get(path)
                    .header("accept", accept)
                    .body(axum::body::Body::empty())
                    .unwrap(),
            );
            async move {
                let res = app.oneshot(req).await.unwrap();
                let body = axum::body::to_bytes(res.into_body(), usize::MAX)
                    .await
                    .unwrap();
                String::from_utf8(body.to_vec()).unwrap()
            }
        };
        let pool = Pool::connect("sqlite::memory:").await.unwrap();
        let app = build(pool.clone()).into_app();
        let off = build(pool).error_pages(None).into_app();
        for path in ["/nope", "/boom"] {
            let page = get(&app, path, "text/html").await;
            assert!(page.contains("<!doctype html>"), "{path}: {page}");
            assert!(!page.contains("hunter2"), "{path}: {page}");
            for (app, accept) in [(&app, "application/json"), (&off, "text/html")] {
                let body = get(app, path, accept).await;
                let json = serde_json::from_str::<serde_json::Value>(&body);
                assert!(json.is_ok(), "{path} {accept}: {body}");
            }
        }
    }

    /// A panicking handler is an opaque 500, not a dropped connection.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_panicking_handler_is_a_500() {
        use tower::ServiceExt as _;
        let pool = Pool::connect("sqlite::memory:").await.unwrap();
        let api = Router::new().route(
            "/boom",
            axum::routing::get(|| async {
                if std::hint::black_box(true) {
                    panic!("boom-2069");
                }
                "unreachable"
            }),
        );
        let app = AppBuilder::from_pool(pool).api(api).into_app();
        let req = axum::http::Request::builder()
            .uri("/boom")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::INTERNAL_SERVER_ERROR);
        let body = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["message"], crate::error::body::OPAQUE_SERVER_ERROR);
        assert!(!v.to_string().contains("boom-2069"), "{v}");
    }

    /// A handler extracts the pool, and each copy of the app counts its own.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn each_app_copy_hands_out_its_own_pool_handle() {
        use tower::ServiceExt as _;
        let pool = Pool::connect("sqlite::memory:").await.unwrap();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = seen.clone();
        let api = Router::new().route(
            "/",
            axum::routing::get(move |axum::Extension(pool): axum::Extension<Arc<Pool>>| {
                sink.lock().unwrap().push(pool);
                async { "ok" }
            }),
        );
        let app = AppBuilder::from_pool(pool).api(api).into_service();
        let get = || {
            axum::http::Request::get("/")
                .body(axum::body::Body::empty())
                .unwrap()
        };
        let mut one = app.clone();
        for _ in 0..2 {
            let resp = one.ready().await.unwrap();
            let resp = tower::Service::call(resp, get()).await.unwrap();
            assert_eq!(resp.status(), axum::http::StatusCode::OK);
        }
        app.clone().oneshot(get()).await.unwrap();
        let seen = seen.lock().unwrap();
        assert!(Arc::ptr_eq(&seen[0], &seen[1]), "same connection");
        assert!(!Arc::ptr_eq(&seen[0], &seen[2]), "another connection");
    }

    /// The builder answers its own errors in the chosen format.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn the_builder_renders_framework_errors() {
        use tower::ServiceExt as _;
        let pool = Pool::connect("sqlite::memory:").await.unwrap();
        let api = Router::new().route("/a", axum::routing::get(|| async { "a" }));
        let app = AppBuilder::from_pool(pool)
            .api(api)
            .error_format(crate::http::error_format::ErrorFormat::ProblemDetails)
            .into_app();
        let req = axum::http::Request::builder()
            .uri("/nope")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::NOT_FOUND);
        assert_eq!(
            resp.headers()[axum::http::header::CONTENT_TYPE],
            "application/problem+json"
        );
    }

    /// A user layer added after `catch_panics` sees the panic 500.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_user_layer_outside_catch_panics_sees_the_panic_500() {
        use tower::ServiceExt as _;
        let pool = Pool::connect("sqlite::memory:").await.unwrap();
        let routes = Router::new().route(
            "/boom",
            axum::routing::get(|| async {
                if std::hint::black_box(true) {
                    panic!("boom-2168");
                }
                "unreachable"
            }),
        );
        let api = crate::server::catch_panics(routes).layer(axum::middleware::map_response(
            |mut resp: axum::response::Response| async move {
                resp.headers_mut()
                    .insert("x-user-layer", axum::http::HeaderValue::from_static("1"));
                resp
            },
        ));
        let app = AppBuilder::from_pool(pool).api(api).into_app();
        let req = axum::http::Request::builder()
            .uri("/boom")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(resp.headers().get("x-user-layer").unwrap(), "1");
    }
}
