//! Live SQLite tests exercising the **file-per-tenant** template path.
//!
//! `database_pools_sqlite_live.rs` runs against `:memory:` for speed;
//! these tests use a `TempDir` so we can verify file persistence,
//! `{slug}` expansion against the real filesystem, and that two
//! tenants get genuinely separate databases (not just cache keys
//! against one shared in-memory DB).

#![cfg(all(feature = "tenancy", feature = "sqlite"))]

use rustango::core::tenant::Org;
use rustango::sql::sqlx::{self, Row};
use rustango::tenancy::TenantPools;
use tempfile::TempDir;

fn pools() -> TenantPools<sqlx::Sqlite> {
    TenantPools::new(
        rustango::sql::SqlitePool::connect_lazy("sqlite::memory:").expect("lazy registry"),
    )
}

/// An empty `<slug>.db` in `dir`, as provisioning leaves it: a tenant pool never creates one.
fn provisioned(dir: &TempDir, slug: &str) {
    std::fs::File::create(dir.path().join(format!("{slug}.db"))).expect("create the file");
}

fn fake_sqlite_org(slug: &str) -> Org {
    rustango::testkit::org_with(|o| {
        o.id = rustango::sql::Auto::default();
        o.slug = slug.to_owned();
        o.display_name = slug.to_owned();
        o.storage_mode = rustango::core::tenant::StorageMode::Database;
        o.backend_kind = rustango::core::tenant::BackendKind::Sqlite;
        o.database_url = None;
    })
}

#[tokio::test]
async fn template_opens_a_per_tenant_file_on_disk() {
    let dir = TempDir::new().expect("tempdir");
    let template = format!(
        "sqlite:{}/{{slug}}.db?mode=rwc",
        dir.path().to_string_lossy()
    );
    let pools = pools().url_template(&template);

    let acme = fake_sqlite_org("acme");
    let beta = fake_sqlite_org("beta");
    provisioned(&dir, "acme");
    provisioned(&dir, "beta");

    // Acquire + write a marker row in each tenant's DB.
    for org in [&acme, &beta] {
        let pool = pools.scoped_pool(org).await.expect("acquire");
        sqlx::query("CREATE TABLE marker (slug TEXT NOT NULL)")
            .execute(pool.as_sqlite().unwrap())
            .await
            .expect("create table");
        sqlx::query("INSERT INTO marker (slug) VALUES (?)")
            .bind(&org.slug)
            .execute(pool.as_sqlite().unwrap())
            .await
            .expect("insert");
    }

    // Re-acquire and confirm each tenant sees only its own data.
    // Drop and rebuild via `invalidate` to force a fresh open of
    // the file (so we know the data persisted, not just the
    // in-memory pool's view of it).
    pools.invalidate("acme").await;
    pools.invalidate("beta").await;

    let acme_pool = pools.scoped_pool(&acme).await.expect("re-acquire acme");
    let row = sqlx::query("SELECT slug FROM marker")
        .fetch_one(acme_pool.as_sqlite().unwrap())
        .await
        .expect("read acme marker");
    let slug: String = row.try_get("slug").expect("slug");
    assert_eq!(slug, "acme");

    let beta_pool = pools.scoped_pool(&beta).await.expect("re-acquire beta");
    let row = sqlx::query("SELECT slug FROM marker")
        .fetch_one(beta_pool.as_sqlite().unwrap())
        .await
        .expect("read beta marker");
    let slug: String = row.try_get("slug").expect("slug");
    assert_eq!(slug, "beta");
}

/// File tenants evict past the cap instead of refusing (#1527).
#[tokio::test]
async fn cache_evicts_the_idle_tenant_instead_of_refusing() {
    let dir = TempDir::new().expect("tempdir");
    let template = format!(
        "sqlite:{}/{{slug}}.db?mode=rwc",
        dir.path().to_string_lossy()
    );
    let cfg = rustango::tenancy::TenantPoolsConfig::default().with_max_cached_database_pools(2);
    let pools = pools().url_template(&template).config(cfg);
    for slug in ["t0", "t1", "t2"] {
        provisioned(&dir, slug);
    }

    for n in 0..2 {
        pools
            .scoped_pool(&fake_sqlite_org(&format!("t{n}")))
            .await
            .expect("fill to cap");
    }
    // Touch t0 so t1 is the idle one.
    pools
        .scoped_pool(&fake_sqlite_org("t0"))
        .await
        .expect("touch t0");

    // The over-cap tenant must be served, repeatedly — the old bug
    // returned the same error forever.
    for _ in 0..3 {
        pools
            .scoped_pool(&fake_sqlite_org("t2"))
            .await
            .expect("tenant past the cap must still be served");
    }
}

/// A fresh Org with a new `database_url` is a cache miss, not the old pool (#1882).
#[tokio::test]
async fn cached_pool_follows_a_database_url_change() {
    let dir = TempDir::new().expect("tempdir");
    let url = |name: &str| format!("sqlite:{}/{name}.db?mode=rwc", dir.path().to_string_lossy());
    let pools = pools();
    let mut org = fake_sqlite_org("moved");
    for name in ["old", "new"] {
        provisioned(&dir, name);
        org.database_url = Some(url(name));
        let pool = pools.scoped_pool(&org).await.expect("pool");
        sqlx::query("CREATE TABLE IF NOT EXISTS marker (name TEXT NOT NULL)")
            .execute(pool.as_sqlite().unwrap())
            .await
            .unwrap();
        sqlx::query("INSERT INTO marker (name) VALUES (?)")
            .bind(name)
            .execute(pool.as_sqlite().unwrap())
            .await
            .unwrap();
    }
    let pool = pools.scoped_pool(&org).await.expect("pool");
    let rows = sqlx::query("SELECT name FROM marker")
        .fetch_all(pool.as_sqlite().unwrap())
        .await
        .unwrap();
    let names: Vec<String> = rows.iter().map(|r| r.get("name")).collect();
    assert_eq!(names, ["new"], "the new URL was served the old database");
}
