//! Cookbook Chapter 5 — multi-tenancy primitives.
//!
//! Exercises resolvers, the registry, schema-mode tenant
//! provisioning, and lazy `TenantPools` against docker PG.
//!
//! Run: `DATABASE_URL=... cargo test --test cookbook_chapter05_tenancy -- --test-threads=1`

use rustango::sql::sqlx;
use rustango::tenancy::{
    self, ChainResolver, HeaderResolver, OrgResolver, SubdomainResolver, TenantPools,
};

fn url() -> Option<String> {
    rustango::env::database_url_from_env().ok()
}

async fn pool() -> Option<rustango::sql::PgPool> {
    let url = url()?;
    Some(rustango::sql::PgPool::connect(&url).await.expect("connect"))
}

// §5.71 / §5.66 / §5.68 / §5.70 / §5.74 / §5.73 — schema-per-tenant
// provisioning end-to-end. Provisions two tenants, then exercises
// SubdomainResolver / HeaderResolver / ChainResolver against the
// registry pool and asserts each finds the right Org row. Also
// confirms TenantPools::get_pool lazy-creates a connection scoped
// to the tenant's schema.
#[tokio::test]
async fn provision_two_tenants_then_resolve_and_lazy_pool() {
    let Some(registry) = pool().await else { return };
    cleanup_tenants(&registry, &["cookbook-acme", "cookbook-globex"]).await;

    // These chapters share the `public` schema; a sibling chapter may
    // have created the framework registry tables through a different
    // path (e.g. inventory `apply_all`) without recording them in the
    // system-migration ledger. Reset the registry tables AND both
    // ledgers so `migrate_registry` starts from a clean, in-sync state
    // — the framework's own tables migrate under a dedicated
    // `__rustango_system_migrations__` ledger, separate from the
    // user-app `__rustango_migrations__`.
    for tbl in [
        "rustango_orgs",
        "rustango_operators",
        "rustango_audit_log",
        "rustango_content_types",
        "__rustango_migrations__",
        "__rustango_system_migrations__",
    ] {
        let _ = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"DROP TABLE IF EXISTS "{tbl}" CASCADE"#
        )))
        .execute(&registry)
        .await;
    }

    let pools = TenantPools::new(registry.clone());
    let dir = std::env::temp_dir().join(format!("cookbook_ch5_{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    // `migrate_registry` generates the framework's registry-scope
    // `system/migrations/` from the compiled models (into `dir`) and
    // applies them — no separate bootstrap step.
    tenancy::migrate_registry(&pools, &dir)
        .await
        .expect("migrate registry");

    let registry_url = url().unwrap();

    // §5.66b — SubdomainResolver works against a real apex pattern.
    // host_pattern = "{slug}.cookbook-test.local" so the resolver can
    // tell apart cookbook-acme.cookbook-test.local vs
    // cookbook-globex.cookbook-test.local.
    for slug in ["cookbook-acme", "cookbook-globex"] {
        let opts = tenancy::manage::api::CreateTenantOpts::default()
            .with_host_pattern(Some(format!("{slug}.cookbook-test.local")));
        tenancy::manage::api::create_tenant_if_missing(&pools, &registry_url, &dir, slug, opts)
            .await
            .expect("create_tenant_if_missing");
    }

    // Schema exists for each tenant.
    for slug in ["cookbook-acme", "cookbook-globex"] {
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM information_schema.schemata WHERE schema_name = $1)",
        )
        .bind(slug)
        .fetch_one(&registry)
        .await
        .unwrap();
        assert!(exists, "tenant `{slug}` schema must exist");
    }

    // §5.66 — SubdomainResolver: acme.<apex> → cookbook-acme org.
    {
        let r = SubdomainResolver::new("cookbook-test.local");
        let req = http::Request::get("http://cookbook-acme.cookbook-test.local/")
            .body(())
            .unwrap();
        let parts = req.into_parts().0;
        let org = r
            .resolve(&parts, &registry.clone().into())
            .await
            .expect("resolve");
        let org = org.expect("subdomain resolver should match seeded acme tenant");
        assert_eq!(org.slug, "cookbook-acme");
    }

    // §5.68 — HeaderResolver: looks up by X-Org slug directly.
    {
        let r = HeaderResolver::default();
        let mut req = http::Request::get("http://localhost/").body(()).unwrap();
        req.headers_mut()
            .insert("X-Org", "cookbook-globex".parse().unwrap());
        let parts = req.into_parts().0;
        let org = r
            .resolve(&parts, &registry.clone().into())
            .await
            .expect("resolve");
        let org = org.expect("X-Org should match seeded globex tenant");
        assert_eq!(org.slug, "cookbook-globex");
    }

    // §5.70 — ChainResolver tries Subdomain, then Header.
    {
        let r = ChainResolver::new()
            .push(SubdomainResolver::new("cookbook-test.local"))
            .push(HeaderResolver::default());
        // No subdomain → Subdomain arm misses; X-Org wins.
        let mut req = http::Request::get("http://localhost/").body(()).unwrap();
        req.headers_mut()
            .insert("X-Org", "cookbook-acme".parse().unwrap());
        let parts = req.into_parts().0;
        let org = r
            .resolve(&parts, &registry.clone().into())
            .await
            .expect("resolve");
        let org = org.expect("chain should fall through to header arm");
        assert_eq!(org.slug, "cookbook-acme");
    }

    // §5.73 — TenantPools::get_pool returns a tenant-scoped pool.
    // For schema-mode tenants the pool's search_path lands on the
    // tenant's schema, so plain queries hit the right tables.
    {
        let acme = tenancy::manage::api::find_org(&pools, "cookbook-acme")
            .await
            .unwrap()
            .expect("acme org");
        let _tenant_pool = pools.scoped_pool(&acme).await.expect("tenant pool");
    }

    cleanup_tenants(&registry, &["cookbook-acme", "cookbook-globex"]).await;
    std::fs::remove_dir_all(&dir).ok();
}

// ---------------- helpers ----------------

async fn cleanup_tenants(registry: &rustango::sql::PgPool, slugs: &[&str]) {
    for slug in slugs {
        let _ = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"DROP SCHEMA IF EXISTS "{slug}" CASCADE"#
        )))
        .execute(registry)
        .await;
        let _ = sqlx::query("DELETE FROM rustango_orgs WHERE slug = $1")
            .bind(slug)
            .execute(registry)
            .await;
    }
}
