//! The tenancy path `docs/caching.md` gives for `DatabaseCache`: one table on
//! the registry pool, a `CacheScope` view per tenant. A schema tenant's login
//! role creates nothing, so `ensure_table` on its own pool is refused; database
//! tenants (MySQL, SQLite) share the same path.

#![cfg(all(
    feature = "tenancy",
    feature = "testkit",
    feature = "cache",
    feature = "sqlite"
))]

use std::path::Path;
use std::sync::Arc;

use rustango::cache::{BoxedCache, CacheScope, DatabaseCache};
use rustango::sql::Pool;
use rustango::tenancy::manage::api::{create_tenant, CreateTenantOpts};
use rustango::tenancy::{BackendKind, Org, StorageMode, TenantPools, TenantSlug};
use rustango::tri_dialect_test;

#[cfg(any(feature = "postgres", feature = "mysql"))]
#[path = "support/scratch_db.rs"]
mod scratch_db;

/// Run `$body` with `$p` bound to a typed `TenantPools` over `$pool`.
macro_rules! typed {
    ($pool:expr, $p:ident => $body:expr) => {
        match $pool.clone() {
            #[cfg(feature = "postgres")]
            Pool::Postgres(x) => {
                let $p = TenantPools::new(x);
                $body
            }
            #[cfg(feature = "mysql")]
            Pool::Mysql(x) => {
                let $p = TenantPools::new(x);
                $body
            }
            Pool::Sqlite(x) => {
                let $p = TenantPools::new(x);
                $body
            }
            _ => unreachable!("unhandled variant"),
        }
    };
}

async fn setup(_: &Pool) {}

struct Env {
    url: String,
    registry: Pool,
    tmp: tempfile::TempDir,
    // Dropped last: each removes a scratch database.
    #[allow(dead_code)]
    guards: Vec<Box<dyn std::any::Any>>,
}

impl Env {
    async fn new(backend: &Pool) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        #[cfg_attr(not(any(feature = "postgres", feature = "mysql")), allow(unused_mut))]
        let mut guards: Vec<Box<dyn std::any::Any>> = Vec::new();
        let url = match backend {
            #[cfg(feature = "postgres")]
            Pool::Postgres(_) => scratch(&mut guards, "DATABASE_URL").await,
            #[cfg(feature = "mysql")]
            Pool::Mysql(_) => scratch(&mut guards, "MYSQL_TEST_URL").await,
            Pool::Sqlite(_) => format!("sqlite://{}?mode=rwc", tmp.path().join("reg.db").display()),
            _ => unreachable!("unhandled variant"),
        };
        let registry = Pool::connect(&url).await.expect("registry");
        rustango::testkit::migrate_framework(&registry)
            .await
            .expect("framework tables");
        Self {
            url,
            registry,
            tmp,
            guards,
        }
    }

    fn backend(&self) -> BackendKind {
        match &self.registry {
            #[cfg(feature = "postgres")]
            Pool::Postgres(_) => BackendKind::Postgres,
            #[cfg(feature = "mysql")]
            Pool::Mysql(_) => BackendKind::MySql,
            Pool::Sqlite(_) => BackendKind::Sqlite,
            _ => unreachable!("unhandled variant"),
        }
    }

    /// A tenant with storage of its own: a PG schema (with its login role),
    /// a MySQL scratch database, a SQLite file.
    async fn tenant(&mut self, tag: &str) -> Org {
        let mut opts = CreateTenantOpts {
            mode: StorageMode::Database,
            backend: Some(self.backend()),
            ..CreateTenantOpts::default()
        };
        match self.backend() {
            BackendKind::Postgres => {
                opts.mode = StorageMode::Schema;
                opts.schema_name = Some(format!("rc_{tag}"));
            }
            #[cfg(feature = "mysql")]
            BackendKind::MySql => {
                opts.database_url = Some(scratch(&mut self.guards, "MYSQL_TEST_URL").await);
            }
            _ => {
                let path = self.tmp.path().join(format!("{tag}.db"));
                opts.database_url = Some(format!("sqlite://{}?mode=rwc", path.display()));
            }
        }
        let dir = self.tmp.path().join("migrations");
        std::fs::create_dir_all(&dir).unwrap();
        let slug = format!("rc-{tag}");
        self.create(&dir, &slug, opts).await
    }

    async fn create(&self, dir: &Path, slug: &str, opts: CreateTenantOpts) -> Org {
        let opts = rustango::testkit::routed_opts(slug, opts);
        typed!(self.registry, p => create_tenant(&p, &self.url, dir, slug, opts).await)
            .expect("create tenant")
    }

    async fn tenant_pool(&self, org: &Org) -> Pool {
        typed!(self.registry, p => p.scoped_pool_dyn(org).await.expect("tenant pool"))
    }
}

#[cfg(any(feature = "postgres", feature = "mysql"))]
async fn scratch(guards: &mut Vec<Box<dyn std::any::Any>>, var: &str) -> String {
    let db = scratch_db::ScratchDb::create(&std::env::var(var).unwrap(), "rustango_rc").await;
    let url = db.url().to_owned();
    guards.push(Box::new(db));
    url
}

/// One cache table on the registry serves every tenant, each in its own keys.
async fn a_registry_cache_serves_every_tenant(pool: &Pool) {
    let mut env = Env::new(pool).await;
    let a = env.tenant("a").await;
    let b = env.tenant("b").await;

    // A schema tenant's role has no CREATE right: the table cannot come from its pool.
    let own = DatabaseCache::new(env.tenant_pool(&a).await, "rustango_cache");
    let created = own.ensure_table().await;
    let schema = a.storage_mode == StorageMode::Schema;
    assert_eq!(schema, env.backend() == BackendKind::Postgres);
    if schema {
        assert!(created.is_err(), "a schema tenant role created a table");
    }

    let shared = DatabaseCache::new(env.registry.clone(), "rustango_cache");
    shared.ensure_table().await.expect("registry cache table");
    let shared: BoxedCache = Arc::new(shared);
    let view = |org: &Org| {
        CacheScope::for_tenant(shared.clone(), &TenantSlug::of(org).expect("saved org")).app()
    };
    let (ca, cb) = (view(&a), view(&b));
    ca.set("stats", "a", None).await.expect("a sets");
    cb.set("stats", "b", None).await.expect("b sets");
    assert_eq!(ca.get("stats").await.unwrap().as_deref(), Some("a"));
    assert_eq!(cb.get("stats").await.unwrap().as_deref(), Some("b"));
    assert_eq!(ca.incr("hits", 2, None).await.unwrap(), 2);
    assert_eq!(cb.incr("hits", 1, None).await.unwrap(), 1);

    ca.clear().await.expect("a clears");
    assert_eq!(ca.get("stats").await.unwrap(), None);
    assert_eq!(cb.get("stats").await.unwrap().as_deref(), Some("b"));
}

tri_dialect_test! {
    setup: setup,
    sqlite: file,
    scenarios: [
        a_registry_cache_serves_every_tenant,
    ],
}
