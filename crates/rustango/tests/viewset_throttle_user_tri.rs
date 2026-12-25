//! A ViewSet throttle counts per signed-in user inside their tenant, else
//! per IP, on every backend and in both tenant modes.
//!
//! Both tenants use the registry's database: only the throttle and the auth
//! layer in front of it are under test, not the storage split. On a server
//! that is a scratch database: an extension another suite left in `public`
//! puts the registry's tables on a schema tenant's path, which is refused.

#![cfg(all(feature = "admin", feature = "tenancy"))]

use std::net::SocketAddr;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{request::Parts, Method, Request};
use axum::Router;
use rustango::api::viewset::{
    HookError, ListCtx, RouteAction, ThrottleKey, ThrottleRule, ViewSet, ViewSetThrottle,
};
use rustango::auth::{AuthenticatedUser, UserId};
use rustango::core::tenant::{Org, StorageMode};
use rustango::core::Model as _;
use rustango::sql::{Auto, Pool};
use rustango::tenancy::extractors::TenantContext;
use rustango::tenancy::middleware::RouterAuthExt as _;
use rustango::tenancy::{
    session::SessionSecret, AuthBackend, AuthError, BoxedBackend, ChainResolver, HeaderResolver,
    TenantDb, TenantPools, TenantPoolsConfig,
};
use rustango::testkit::matrix::{drop_table, fresh_table, live_lock};
#[cfg(any(feature = "mysql", feature = "postgres"))]
use rustango::testkit::matrix::{Backend, ScratchDb};
use rustango::testkit::CaptureWriter;
use rustango::Model;
use tower::ServiceExt as _;

#[derive(Model, Debug, Clone)]
#[rustango(table = "vtu_item", app = "vs_throttle_user_tri")]
pub struct Item {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 40)]
    pub title: String,
}

/// `Authorization: Bearer good-<id>` is that user; any other token is nobody.
struct Tokens;

#[async_trait::async_trait]
impl AuthBackend for Tokens {
    async fn authenticate(
        &self,
        parts: &Parts,
        _: &Pool,
    ) -> Result<Option<AuthenticatedUser>, AuthError> {
        Ok(parts
            .headers
            .get("authorization")
            .and_then(|v| v.to_str().ok()?.strip_prefix("Bearer good-")?.parse().ok())
            .map(|id| AuthenticatedUser::new(UserId::new(id), format!("user{id}"))))
    }
}

fn tokens() -> Vec<BoxedBackend> {
    vec![Arc::new(Tokens)]
}

/// The two tenants' slugs, and what serves them.
struct Fixture<DB: TenantDb> {
    ctx: Arc<TenantContext<DB>>,
    slugs: [String; 2],
    registry: Pool,
}

impl<DB: TenantDb> Fixture<DB> {
    async fn new(url: &str, mode: StorageMode) -> Self {
        let raw = DB::connect_registry(url).await.expect("registry");
        let registry = DB::into_pool(raw.clone());
        rustango::testkit::migrate_framework(&registry)
            .await
            .expect("framework tables");
        fresh_table::<Item>(&registry).await;
        let slugs = ["a", "b"].map(|s| format!("vtu{}{s}", std::process::id()));
        for slug in &slugs {
            let mut org = rustango::testkit::org_with(|o| {
                o.slug = slug.clone();
                o.storage_mode = mode;
                o.database_url = (mode == StorageMode::Database).then(|| url.to_owned());
                o.schema_name = (mode == StorageMode::Schema).then(|| slug.clone());
                o.host_pattern = Some(format!("{slug}.app.test"));
                o.backend_kind = DB::BACKEND;
            });
            org.insert(&registry).await.expect("org");
            if mode == StorageMode::Schema {
                raw_sql(&registry, &format!("CREATE SCHEMA {slug}")).await;
            }
        }
        // The registry's own login: no roles are left on the server.
        let config = TenantPoolsConfig::default().with_schema_tenant_roles(false);
        let ctx = Arc::new(TenantContext::new(
            Arc::new(TenantPools::new(raw).config(config)),
            ChainResolver::new().push(HeaderResolver::default()),
            SessionSecret::from_bytes(vec![3; 32]),
            SessionSecret::from_bytes(vec![4; 32]),
        ));
        Self {
            ctx,
            slugs,
            registry,
        }
    }

    fn app(&self, vs: ViewSet) -> Router {
        vs.tenant_router("/items")
            .optional_auth(tokens())
            .layer(axum::Extension(Arc::clone(&self.ctx)))
    }

    async fn cleanup(self, mode: StorageMode) {
        use rustango::core::Column as _;
        for slug in &self.slugs {
            if mode == StorageMode::Schema {
                raw_sql(&self.registry, &format!("DROP SCHEMA {slug} CASCADE")).await;
            }
            Org::objects()
                .where_(Org::slug.eq(slug.clone()))
                .delete_on(&self.registry)
                .await
                .expect("delete org");
        }
        drop_table(&self.registry, Item::SCHEMA.table).await;
    }
}

async fn raw_sql(pool: &Pool, sql: &str) {
    rustango::sql::raw_execute_pool(sql, Vec::new(), pool)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// A ViewSet with one action, `GET /items/ping`, that reads no table.
fn pinged() -> ViewSet {
    ViewSet::for_model(Item::SCHEMA, &["id", "title"])
        .allow_anonymous()
        .list_action(
            RouteAction::new("ping", Method::GET),
            |_: ListCtx<Item>| async move { Ok::<_, HookError>("pong") },
        )
}

/// The status of `line` (`GET /items`) sent to tenant `org` from `ip`. A 5xx
/// panics with its body and what was logged.
async fn hit(app: &Router, line: &str, org: &str, ip: &str, token: Option<&str>) -> u16 {
    let (method, uri) = line.split_once(' ').unwrap();
    let addr: SocketAddr = format!("{ip}:4000").parse().unwrap();
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("x-org", org)
        .extension(ConnectInfo(addr));
    if let Some(token) = token {
        req = req.header("authorization", format!("Bearer {token}"));
    }
    let logs = CaptureWriter::default();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(logs.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let resp = app
        .clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    if status.is_server_error() {
        let body = axum::body::to_bytes(resp.into_body(), 1 << 16).await;
        let body = String::from_utf8_lossy(&body.unwrap()).into_owned();
        panic!("{line} for {org}: {status} {body}\n{}", logs.contents());
    }
    status.as_u16()
}

const PING: &str = "GET /items/ping";

/// One user is one budget from any address, and in one tenant only.
async fn a_user_has_one_budget_per_tenant<DB: TenantDb>(f: &Fixture<DB>) {
    let app = f.app(pinged().throttle_all(2, 60));
    let [a, b] = &f.slugs;
    assert_eq!(hit(&app, PING, a, "10.0.0.1", Some("good-7")).await, 200);
    assert_eq!(hit(&app, PING, a, "10.0.0.2", Some("good-7")).await, 200);
    assert_eq!(
        hit(&app, PING, a, "10.0.0.3", Some("good-7")).await,
        429,
        "a new address does not reset a user's count"
    );
    assert_eq!(
        hit(&app, PING, a, "10.0.0.1", Some("good-8")).await,
        200,
        "another user behind the same address"
    );
    assert_eq!(
        hit(&app, PING, b, "10.0.0.1", Some("good-7")).await,
        200,
        "user 7 of the other tenant is someone else"
    );
}

/// A token the auth layer refused names nobody: every such request counts by IP.
async fn bad_credentials_count_by_ip<DB: TenantDb>(f: &Fixture<DB>) {
    let app = f.app(pinged().throttle_all(2, 60));
    let a = &f.slugs[0];
    assert_eq!(hit(&app, PING, a, "10.0.1.1", Some("bad-1")).await, 200);
    assert_eq!(hit(&app, PING, a, "10.0.1.1", Some("bad-2")).await, 200);
    assert_eq!(hit(&app, PING, a, "10.0.1.1", Some("bad-3")).await, 429);
    assert_eq!(hit(&app, PING, a, "10.0.1.1", None).await, 429);
    assert_eq!(hit(&app, PING, a, "10.0.1.2", None).await, 200);
}

/// `ThrottleKey::Ip` counts signed-in callers by address too.
async fn the_ip_key_ignores_the_user<DB: TenantDb>(f: &Fixture<DB>) {
    let rules = ViewSetThrottle::default()
        .with_actions(Some(ThrottleRule::new(1, 60)))
        .with_key(ThrottleKey::Ip);
    let app = f.app(pinged().throttle(rules));
    let a = &f.slugs[0];
    assert_eq!(hit(&app, PING, a, "10.0.2.1", Some("good-7")).await, 200);
    assert_eq!(hit(&app, PING, a, "10.0.2.1", Some("good-8")).await, 429);
    assert_eq!(hit(&app, PING, a, "10.0.2.2", Some("good-7")).await, 200);
}

/// A bulk delete charges its rows to the user, whatever the address.
async fn a_bulk_delete_spends_the_users_budget<DB: TenantDb>(f: &Fixture<DB>) {
    fresh_table::<Item>(&f.registry).await;
    for n in 1..=5 {
        let mut item = Item {
            id: Auto::Unset,
            title: format!("i{n}"),
        };
        item.insert(&f.registry).await.expect("insert");
    }
    let app = f.app(pinged().bulk_destroy(5).throttle_all(3, 60));
    let a = &f.slugs[0];
    let del = |ids: &str| format!("DELETE /items?id__in={ids}");
    assert_eq!(
        hit(&app, &del("1,2"), a, "10.0.3.1", Some("good-7")).await,
        204
    );
    assert_eq!(
        hit(&app, &del("3,4"), a, "10.0.3.2", Some("good-7")).await,
        429,
        "two of three spent"
    );
    assert_eq!(
        hit(&app, &del("3,4"), a, "10.0.3.1", Some("good-8")).await,
        204,
        "another user has a budget of their own"
    );
}

async fn run<DB: TenantDb>(url: &str, mode: StorageMode) {
    let _guard = live_lock().lock().await;
    let f = Fixture::<DB>::new(url, mode).await;
    a_user_has_one_budget_per_tenant(&f).await;
    bad_credentials_count_by_ip(&f).await;
    the_ip_key_ignores_the_user(&f).await;
    // Schema tenants have no table here, only a schema.
    if mode == StorageMode::Database {
        a_bulk_delete_spends_the_users_budget(&f).await;
    }
    f.cleanup(mode).await;
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_database_mode() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}?mode=rwc", dir.path().join("t.db").display());
    run::<rustango::sql::sqlx::Sqlite>(&url, StorageMode::Database).await;
}

#[cfg(feature = "mysql")]
#[tokio::test]
async fn mysql_database_mode() {
    if let Some(url) = Backend::MySql.admin_url("mysql_database_mode") {
        let db = ScratchDb::create(&url, "vtu").await;
        run::<rustango::sql::sqlx::MySql>(db.url(), StorageMode::Database).await;
    }
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_both_modes() {
    if let Some(url) = Backend::Postgres.admin_url("postgres_both_modes") {
        for mode in [StorageMode::Database, StorageMode::Schema] {
            let db = ScratchDb::create(&url, "vtu").await;
            run::<rustango::sql::sqlx::Postgres>(db.url(), mode).await;
        }
    }
}
