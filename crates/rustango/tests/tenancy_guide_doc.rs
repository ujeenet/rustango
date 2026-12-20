//! Backing test for `docs/tenancy.md` — the multi-tenancy guide. Compiles the
//! page's Rust examples and checks the `TenantSlug` binding it describes. No DB.
//!
//! Run: `cargo test -p rustango --test tenancy_guide_doc`

#![cfg(all(feature = "tenancy", feature = "cache"))]
#![allow(dead_code)]

use std::sync::Arc;

use axum::http::StatusCode;
use rustango::cache::{BoxedCache, CacheScope, InMemoryCache};
use rustango::core::tenant::TenantSlug;
use rustango::sql::Auto;
use rustango::sql::CounterPool as _;
use rustango::tenancy::extractors::TenantScope;
use rustango::tenancy::{TenantDb, TenantPoolsConfig};
use rustango::Model;

// --- "Registry and tenant" example.

// One shared table, in the registry.
#[derive(Model)]
#[rustango(table = "billing_plans", scope = "registry")]
pub struct BillingPlan {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 64)]
    pub name: String,
}

// No scope: `tenant` is the default. Each tenant has its own table.
#[derive(Model)]
#[rustango(table = "invoices")]
pub struct Invoice {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub total_cents: i64,
}

// --- "Tenant pools in a background task" example.

#[cfg(feature = "manage")]
async fn count_invoices_every_hour(pools: rustango::tenancy::TenantPoolsHandle) {
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(3600));
    loop {
        tick.tick().await;
        let sweep = pools
            .for_each_tenant(|org, pool| async move {
                let n = Invoice::objects().count(&pool).await?;
                println!("{}: {n} invoices", org.slug);
                Ok::<_, rustango::sql::ExecError>(())
            })
            .await;
        match sweep {
            Ok(s) => println!("{} done, {} failed", s.succeeded(), s.failed()),
            Err(e) => eprintln!("could not list the tenants: {e}"),
        }
    }
}

#[cfg(feature = "manage")]
fn with_tasks(cli: rustango::manage::Cli) -> rustango::manage::Cli {
    cli.tenancy().tenant_tasks(|pools| async move {
        tokio::spawn(count_invoices_every_hour(pools)); // start it, do not wait for it
        Ok(())
    })
}

// --- "Do something after a tenant migrates" example.

#[derive(Model)]
#[rustango(table = "guide_plans")]
pub struct Plan {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 64)]
    pub name: String,
}

type HookError = Box<dyn std::error::Error + Send + Sync>;

/// Every tenant starts with one free plan.
async fn add_free_plan(tenant: rustango::tenancy::TenantMigrated) -> Result<(), HookError> {
    let free = Plan::objects().filter("name", "free".to_owned());
    if free.count(tenant.pool()).await? > 0 {
        return Ok(()); // an earlier run added it
    }
    let mut plan = Plan {
        id: Auto::default(),
        name: "free".into(),
    };
    plan.insert(tenant.pool()).await?;
    println!("{}: free plan added", tenant.org().slug);
    Ok(())
}

#[cfg(feature = "manage")]
fn with_hook(cli: rustango::manage::Cli) -> rustango::manage::Cli {
    cli.tenancy().on_tenant_migrated(add_free_plan)
}

// --- "How a request finds its tenant" example.

async fn invoice_count(t: TenantScope) -> Result<String, StatusCode> {
    // `t.org` is the Org the resolver found. `t.pool()` is its pool.
    let n = Invoice::objects()
        .count(t.pool())
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(format!("{}: {n} invoices", t.org.slug))
}

// --- "Pools" example.

fn sized<DB: TenantDb>(b: rustango::server::Builder<DB>) -> rustango::server::Builder<DB> {
    b.tenant_pools(
        TenantPoolsConfig::default()
            .with_max_cached_database_pools(200)
            .with_database_pool_max_connections(4),
    )
}

// --- "Credentials and caches bind to the org id" example.

fn tenant_cache(cache: BoxedCache, t: &TenantScope) -> Option<BoxedCache> {
    // `None` only for an Org that was not read from the registry.
    let tenant = TenantSlug::of(&t.org)?;
    Some(CacheScope::for_tenant(cache, &tenant).app())
}

#[tokio::test]
async fn a_reused_slug_gets_a_new_cache_namespace() {
    let cache: BoxedCache = Arc::new(InMemoryCache::new());
    let old = CacheScope::for_tenant(cache.clone(), &TenantSlug::new(7, "acme")).app();
    let new = CacheScope::for_tenant(cache.clone(), &TenantSlug::new(8, "acme")).app();
    old.set("k", "old", None).await.unwrap();
    assert!(cache.exists("tenant:#org:7:acme:app:k").await.unwrap());
    assert_eq!(new.get("k").await.unwrap(), None);
}

#[test]
fn model_scopes_are_as_the_page_says() {
    use rustango::core::{Model as _, ModelScope};
    assert_eq!(BillingPlan::SCHEMA.scope, ModelScope::Registry);
    assert_eq!(Invoice::SCHEMA.scope, ModelScope::Tenant);
    assert_eq!(
        rustango::core::tenant::Org::SCHEMA.scope,
        ModelScope::Registry
    );
}
