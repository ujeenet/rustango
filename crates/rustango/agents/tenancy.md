# Tenancy (multi-tenant apps)

Tenancy lets one app serve many customers (*tenants*) and keeps the data of each one apart, in its own database or its own PostgreSQL schema. Cargo feature: `tenancy`; other names: multi-tenant, SaaS, organizations, workspaces, database per tenant, schema per tenant.

## When to use

- Use it when customers must never see each other's rows.
- Don't add an `org_id` column and filter by hand: one forgotten filter shows data to the wrong customer.
- Don't use it for one company with teams: use [permissions](permissions.md).

## Cargo feature

`tenancy` (not in `batteries`).

## Example

```rust
use axum::http::StatusCode;
use rustango::prelude::*;
use rustango::tenancy::extractors::TenantScope;

// No scope = `tenant`: every tenant has its own table.
#[derive(Model, Debug, Clone)]
#[rustango(table = "invoices")]
pub struct Invoice {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub total_cents: i64,
}

// One table for the whole app, in the shared registry database.
#[derive(Model, Debug, Clone)]
#[rustango(table = "plans", scope = "registry")]
pub struct Plan {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
}

async fn count(t: TenantScope) -> Result<String, StatusCode> {
    // `t.pool()` is this tenant's pool; `t.org` is its row in the registry.
    match Invoice::count(t.pool()).await {
        Ok(n) => Ok(format!("{}: {n} invoices", t.org.slug)),
        Err(_) => Err(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

pub fn app() -> rustango::manage::Cli {
    let api = axum::Router::new().route("/invoices/count", axum::routing::get(count));
    rustango::manage::Cli::new().tenancy().api(api)
}

fn main() {} // in an app: `app().run().await`
```

```bash
cargo run -- create-tenant acme --mode database --database-url "postgres://..."
cargo run -- create-tenant "Acme Corp"   # only a name: slug, server and database name are made for you
```

## Options

- Storage: a database per tenant (all backends) or `--mode schema` (PostgreSQL only). A request finds its tenant by host (`acme.app.com`) or by path (`app.com/acme`).
- `t.pool()` for queries; the `Tenant` extractor also holds one connection for the request.
- Background loop: `Cli::tenant_tasks(|pools| ..)` and `pools.for_each_tenant(..)`. Pool sizes: `[tenancy] max_cached_database_pools` and three more, or `Cli::with_tenant_pools(TenantPoolsConfig::default()..)`; code wins.
- Your own setup for each new tenant: `TenantPools::on_tenant_provisioned(|ctx| ..)`. In it, `ctx.create_database("{own}_extra")` makes one more database for the tenant; a purge drops it again.

## Errors

- 404: no active tenant fits the host or the path. `TenancyError` for wrong setup; `TenancyError::Naming` when a name-only tenant gets no free slug, no free database name, or no default server (two servers saved and none picked).

## Traps

- Never keep a tenant's pool in a global or in app state. Take it from the request.
- Use `TenantJobs` for jobs and `CacheScope::for_tenant` for caches, see [jobs](jobs.md) and [cache](cache.md): a shared key or a shared table leaks data.
- `JwtBackend`, sessions and API keys belong to one tenant; a key of `acme` does not work on `other`.
- `scope = "registry"` tables are migrated once; tenant tables are migrated in every tenant by the same `dbmigrate apply`.

## Full guide

[Tenancy](https://github.com/ujeenet/rustango/blob/main/docs/tenancy.md)
