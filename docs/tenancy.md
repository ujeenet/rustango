# Multi-tenancy

One rustango app can serve many customers. Each customer is a **tenant**: an
`Org` row in the **registry** database. A request is matched to its tenant,
and the tenant's data lives in its own schema or its own database.

This page explains how the parts fit together. For the steps, see
[the operator console](operator-console.md), [the `manage` CLI](manage.md#tenancy-commands)
and [tenant databases on a saved server](tenant-databases.md).

[![A request goes through the resolver chain (host, extra hosts, path prefix, optional header) to an Org row in the registry, and the Org picks the tenant pool, which reaches a Postgres schema or the tenant's own database](img/tenancy.png)](img/tenancy.png)

## Table of contents

- [Registry and tenant](#registry-and-tenant)
- [How a request finds its tenant](#how-a-request-finds-its-tenant)
- [Two ways to reach a tenant](#two-ways-to-reach-a-tenant)
- [Storage modes](#storage-modes)
- [Pools](#pools)
- [Migrations](#migrations)
- [Credentials and caches bind to the org id](#credentials-and-caches-bind-to-the-org-id)
- [Lifecycle](#lifecycle)

## Registry and tenant

The **registry** is the one database the app knows at boot (`DB_*` or `DATABASE_URL`).
It holds what is shared by the whole deployment:

- `rustango_orgs`: one row per tenant, with its slug, storage mode,
  database URL, host, path prefix, port and active flag;
- `rustango_org_hosts`: extra hostnames bound to a tenant;
- `rustango_operators`: the people who run the deployment;
- `rustango_db_servers` and `rustango_tenant_databases`: saved servers and
  the databases rustango made on them;
- `rustango_provisioning_runs` and their events, shared SSO providers,
  operator TOTP devices.

Everything else lives **per tenant**: `rustango_users`, roles and
permissions, `rustango_api_keys`, the audit log, and your own models.

A model says where it lives with `scope`. `tenant` is the default, so you
only write `scope = "registry"` for shared tables:

```rust
use rustango::sql::Auto;
use rustango::Model;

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
```

Operators and tenant users never mix. Operators live in the registry and
sign in on the apex domain. Tenant users live in their tenant and never see
the console.

[![Registry tables with scope registry, migrated by migrate-registry; tenant tables (users, roles, API keys, audit log, your models) with scope tenant, migrated by migrate-tenants; migrate runs both in order](img/tenancy-registry.png)](img/tenancy-registry.png)

## How a request finds its tenant

A **resolver** turns a request into an `Org`. The server tries a chain of
resolvers in order, and the first match wins:

1. **Host.** The `Host` header equals the tenant's `host_pattern`, for
   example `acme.app.com`. The match is exact. When you give no host,
   `create-tenant` sets `<slug>.<apex>`, but only when there is no
   `--path-prefix` and the apex is set.
2. **Extra hosts.** A hostname bound to the tenant in
   `rustango_org_hosts`. It never beats another tenant's own host.
3. **Path prefix, on the apex only.** `app.com/acme/...` matches the tenant
   whose `path_prefix` is `/acme`, in the same letter case. On any other
   host the path picks no tenant.
4. **Header (opt-in).** `Builder::header_resolver` adds an `X-Org` style
   header after the others. Pair it with `HeaderResolver::allow_only`: the
   client chooses the header value. On the prod tier the server refuses to
   boot without it (`TenancyError::OpenHeaderResolver`), and
   `ChainResolver::push` and `TenantAdminBuilder::build` panic, unless you call
   `.allow_any_tenant("reason")` because every credential is tenant-scoped.

Only **active** tenants match. The bare apex (`RUSTANGO_APEX_DOMAIN`)
resolves to no tenant: it serves the operator console. The apex plus a path
prefix does resolve, and so does an apex request with the `X-Org` header when
`HeaderResolver` is on. A request that
matches no tenant gets a 404 from the tenant routes, or goes to
[`unresolved_tenant`](operator-console.md#unknown-hosts) if you set one.

**Port.** The built-in server (`Builder::serve`, `run-server`) has no port
routing, and no way to add `PortResolver` to its chain. A tenant reachable
only by its port is not reached there. `PortResolver` (it reads the
listener's port, never the client's URI) works only in a chain you build and
serve yourself.

A tenant with no host, no path prefix and no port is **unroutable**, and it
is refused: by `create-tenant`, by the console, and by an edit that changes
routing.

Resolutions are cached for 30 seconds. Another server sees a tenant added,
removed, suspended or reactivated within two fingerprint polls
(`RUSTANGO_HOST_GEN_CHECK_SECS`, default 5 seconds). An in-place edit of
`host_pattern`, `database_url` or `schema_name` does not move the
fingerprint; it shows within the 30-second cache.

In a handler, take `TenantScope` (holds no connection) or `Tenant` (holds
one connection for the request):

```rust
use axum::http::StatusCode;
use rustango::tenancy::extractors::TenantScope;
use rustango::sql::CounterPool as _;

async fn invoice_count(t: TenantScope) -> Result<String, StatusCode> {
    // `t.org` is the Org the resolver found. `t.pool()` is its pool.
    let n = Invoice::objects()
        .count(t.pool())
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(format!("{}: {n} invoices", t.org.slug))
}
```

## Two ways to reach a tenant

| Reach | Example | Cookie `Path` |
|---|---|---|
| The tenant's own host | `acme.app.com/admin` | `/` |
| The apex plus its path prefix | `app.com/acme/admin` | `/acme` |

On its own host a tenant has the host to itself, so cookies use `Path=/`.
Browsers keep cookies apart by host.

Under a path prefix many tenants share the apex host. So the tenant's
cookies use `Path=/<prefix>`, and `/acme`'s cookies are not sent to
`/acmecorp`. Links and redirects in the tenant admin carry the prefix too.

Host routing is the stronger choice for production. Path prefixes are handy
in development, where you have one host.

Path-prefix tenants also share the apex origin with the operator console. A
script on a tenant page then runs on the console's origin and can act there as
a signed-in operator, or in another prefix tenant's admin. The server warns at
boot when it serves both. In production, give tenants their own hosts, or keep
operators off tenant pages in the browser they use for the console.

## Storage modes

Each tenant has a `storage_mode`: `schema` or `database`. In Rust,
`Org.storage_mode` is a `StorageMode` and `Org.backend_kind` a `BackendKind`,
both stored as text (see [enum fields](models.md#enum-fields-stored-as-text)).

[![Schema mode: one Postgres database with a schema per tenant, search_path is the tenant schema plus extension-only schemas, and the pool refuses a missing schema, a role-named schema, or public holding a tenant table the schema lacks. Database mode: each tenant has its own database on the same backend as the registry](img/tenancy-storage-modes.png)](img/tenancy-storage-modes.png)

### Schema mode (Postgres only)

All tenants share the registry's Postgres database. Each tenant has its own
schema, named after the slug unless you set `schema_name`. A tenant
connection's `search_path` is:

1. the tenant's schema;
2. then each schema that holds only extensions, so extension types and
   functions still work.

`public` is on the path only when an extension lives there. Any other schema
joins only when it holds nothing but extension objects and no org names it,
so other tenants' schemas never appear on the path.

With engine v1, `public` with an extension stays on tenant paths (migrations
always add it), so a table missing in the tenant schema reads `public`'s. Engine v2 keeps `public`
off unless it holds nothing but extension objects, and a missing table fails.

A tenant pool **refuses to open** when:

- the schema is missing (run `migrate-tenants` for it);
- the schema has the name of a database role, whose sessions would see it
  first;
- an extension schema on the path, such as `public`, holds a tenant table
  the tenant's schema lacks. Queries would read that table instead;
- a schema name on the path holds a tab or line break. Rename the schema.

**Each schema tenant logs in as its own role.** Tenant pools connect as a
role (`rgo_t_<hash>`) that can use the tenant's schema and, with
[`[tenancy.schema_aliases]`](schema-aliases.md#per-tenant-names-tenancyschema_aliases),
its own sibling schemas (shared ones read-only), and nothing else, so
tenant SQL that names another tenant's schema, or a registry table, gets
`permission denied`, even after a `SET ROLE` or `set_config('role', …)`.
Migrations, provisioning, manage verbs and the operator console keep the
registry login. A tenant pool reads and writes rows, but creates nothing: no
table, trigger, function or temporary object. For DDL at runtime, such as a
jobs table, use `pools.ddl_pool(&org)`: the registry login on the tenant's
schema. The tenant role can use what any login makes there or in the
tenant's sibling schemas: each login grants it its own tables, now and later,
on its first pool for the tenant. Migration ledgers stay read-only to it,
whichever login makes them.

- The registry login needs `CREATEROLE`
  (`ALTER ROLE <login> CREATEROLE`); the CLI and the server refuse to start
  without it once a schema tenant exists.
- Role passwords are an HMAC under `RUSTANGO_TENANT_ROLE_SECRET` (base64,
  32+ bytes: `openssl rand -base64 32`). Set it on the prod tier, the same
  on every process; dev keeps one in `./var/.rustango_tenant_role.key`.
  The server only ever receives a SCRAM verifier, never the password.
- Provisioning creates the role and its grants, and migrations refresh the
  grants. A tenant from before 0.66.0 gets its role on its first login;
  `cargo run -- ensure-tenant-roles` does it for all of them at once.
  Purging a tenant drops its role.
- The registry login takes TEMP on the database and CREATE on every schema
  from PUBLIC, where it may. Where it cannot (on Postgres 14 and older
  `public` belongs to the bootstrap superuser), boot refuses and names the
  `REVOKE` to run as the owner. Other roles that need temporary tables
  need their own `GRANT TEMPORARY`.
- To rotate the secret, set the new value in `RUSTANGO_TENANT_ROLE_SECRET`
  and the old one in `RUSTANGO_TENANT_ROLE_SECRET_PREVIOUS` on every process.
  Pools log in with whichever the role has. Then run `ensure-tenant-roles`
  and, once it is done, drop the old value. A pool never resets a password
  itself, so two processes on different secrets never undo each other.
  Cost: while the old value is set, each pool on a derived login is rebuilt
  once per `org_change_settles_within` (one connect per tenant and pool).
  Database-mode tenants have their own logins too, on PostgreSQL and MySQL;
  SQLite tenants have none, only a file. See
  [a tenant's own login](tenant-databases.md#5-a-tenants-own-login).
- `pg_hba.conf` must let these roles log in like the registry login. Behind
  PgBouncer, give it an `auth_query` so it can authenticate them. PgBouncer
  keeps one server pool per user, so each active tenant gets its own:
  budget `max_db_connections` (or a per-user `pool_size`), not
  `default_pool_size` times the tenant count.
- `max_cached_scoped_pools = 0` is refused at boot: each request would
  open a new login.
- `TenantPoolsConfig::default().with_schema_tenant_roles(false)` turns this
  off and shares the registry login, as before 0.66.0.

An extension in the tenant's own schema is fine: that schema is first on
the path. An extension in another tenant's schema, or in a schema with
objects of its own, stays off the path, with a warning. Move it with
`ALTER EXTENSION <name> SET SCHEMA public`.

On MySQL and SQLite, schema mode is refused with a message that points to
database mode.

### Database mode (Postgres, MySQL, SQLite)

Each tenant has its own database. `database_url` holds the connection: a
literal URL, an `env://VAR` reference, or a sealed `enc:v1:` value. There
are two ways to get one:

- bring an existing database URL;
- let rustango create the database and a login of its own on a saved
  server. See [tenant databases on a saved server](tenant-databases.md).

A tenant uses the registry's backend.

The `env://` reference can also name a group of variables. Store
`env://ACME_DB_*` and the tenant is found by `ACME_DB_HOST`, `ACME_DB_USER`,
`ACME_DB_PASSWORD` (or `ACME_DB_PASSWORD_FILE`), `ACME_DB_NAME` and so on, with
[the same rule](database-tuning.md#where-the-database-is) as the app's own
address. `ACME_DATABASE_URL` works there too. For a database server
`ACME_DB_HOST` is required: Rustango does not guess `localhost` for a tenant.

### Which one to choose

| | Schema mode | Database mode |
|---|---|---|
| Backends | Postgres | Postgres, MySQL, SQLite |
| Isolation | schemas in one database, a login role each | a database each, and its own login on a saved server |
| Connections | to the registry server | per tenant database |
| Backup and restore | the whole database | per tenant |
| Good for | many small tenants | fewer, larger or regulated tenants |

You choose per tenant, so one deployment can have both.

```bash
cargo run -- create-tenant acme                                  # schema mode, on a Postgres registry
cargo run -- create-tenant globex --server main                  # database mode, created on a saved server
cargo run -- create-tenant initech --mode database --database-url "postgres://..."
```

## Pools

`TenantPools` hands out a pool per tenant. What it does:

- **Built on first use.** The first request for a tenant resolves its URL
  and connects. Many requests for a cold tenant share one build.
- **Cached and capped.** Up to 64 database-mode pools and 16 schema-mode
  tenants, counted apart. Past the cap the least recently used tenant is
  evicted and reconnects on its next request.
- **Two per tenant on Postgres.** One for queries (`t.pool()`), one for the
  connection a `Tenant` extractor holds, so a held connection never waits on
  the queries.
- **Rebuilt on change.** A pool remembers the URL or schema it was built
  from. When the `Org` names another one, the next request builds a new pool.
- **Tagged.** A database-mode Postgres connection carries
  `application_name=rustango-tenant:<org id>`, so a purge can end its
  sessions. Schema-mode pools are not tagged.

Defaults: 16 connections per database-mode pool; per schema-mode tenant 3 in the
queries pool and 1 in the held pool, 16 tenants cached;
no idle connections kept warm, idle timeout 10 minutes, max lifetime
30 minutes, acquire timeout 30 seconds.

Connections multiply by tenant and by process. Size them in the settings
([all keys](manage.md#tenant-pool-tuning)):

```toml
[tenancy]
max_cached_database_pools     = 200
database_pool_max_connections = 4
```

or in code, with `Cli::with_tenant_pools` or `Builder::tenant_pools`; code wins:

```rust
use rustango::tenancy::{TenantDb, TenantPoolsConfig};

fn sized<DB: TenantDb>(b: rustango::server::Builder<DB>) -> rustango::server::Builder<DB> {
    b.tenant_pools(TenantPoolsConfig::default()
        .with_max_cached_database_pools(200)
        .with_database_pool_max_connections(4))
}
```

To open every active database-mode tenant's pool up front, run
[`prewarm-pools`](manage.md#prewarm-pools), use the console button, or set
`.with_prewarm_active_tenants(true)`.

Cold pool builds are bounded: at most 16 at once (`max_concurrent_pool_builds`)
and 600 a minute (`max_pool_builds_per_minute`); past either a request gets a
503 with `Retry-After`. `0` lifts a limit. With the default, job workers have
600 builds a minute of their own, so busy requests cannot starve them. A limit
you set is one total for both.

A tenant lookup ends with a 503 when the registry does not answer within the
pool's acquire timeout plus 5 seconds.

Generic tenancy code takes `DB: TenantDb`, a sealed trait for Postgres, MySQL
and SQLite (as `sized` above does). `DB::into_pool(p)` turns a `rustango::sql::DbPool<DB>`
into a `rustango::sql::Pool`. `pools.scoped_pool(&org)` returns a tenant's
pool, `pools.acquire(&org)` holds one of its connections and `pools.ddl_pool(&org)`
can change its tables; all three refuse a tenant in maintenance. The DDL pool is
a small new one on each call, so take it for a table change and then
`close().await` it: requests keep their own pool. A database
tenant with no `database_url` opens `TenantPools::url_template`'s URL, `{slug}`
replaced by its slug. A template without `{slug}` is refused, since every tenant
would open one database. `TenantPools::<DB>::with_registry(pool)` takes a registry on
another backend than the tenants, such as SQLite tenants listed in Postgres.
A tenant pool opens a SQLite file and never creates one, even with `mode=rwc`
in the URL or template: provisioning and the tenant's migrations create it. A
missing file (such as a purged tenant's) fails with `TenancyError::DatabaseMissing`.

A database tenant whose `backend_kind` is not the backend of the pools is refused with `TenancyError::BackendMismatch`. Migrating the tenants corrects a row whose own database URL says otherwise, and so does `repair-tenant <slug>`. Else route the tenant to a matching server. A pool that cannot connect fails with `PoolError::Connect`, which carries a `ConnectDiagnosis`: it names what to change and never shows the password. A SQLite tenant file that stays busy or locked past the acquire timeout gets that diagnosis.

### Tenant pools in a background task

A request knows its tenant. A loop you start yourself does not: it has no
request, so nobody hands it a pool. `Cli::tenant_tasks` gives your code a
`TenantPoolsHandle`. Think of the caretaker's key ring: one ring, and it opens
every flat.

```rust
use std::time::Duration;
use rustango::manage::Cli;
use rustango::tenancy::TenantPoolsHandle;

async fn count_invoices_every_hour(pools: TenantPoolsHandle) {
    let mut tick = tokio::time::interval(Duration::from_secs(3600));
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

fn with_tasks(cli: Cli) -> Cli {
    cli.tenancy().tenant_tasks(|pools| async move {
        tokio::spawn(count_invoices_every_hour(pools)); // start it, do not wait for it
        Ok(())
    })
}
```

The handle points at the pools the server itself uses. Your task opens no second
set of connections, and the limits above count it too. Cloning it is cheap.

| Call | What you get |
|---|---|
| `pools.for_each_tenant(f)` | Runs `f` for every active tenant, one at a time; a failure does not stop the others. Read the report it returns |
| `pools.with_tenant(&org, f)` | Runs `f` on one tenant's pool |
| `pools.active_tenants()` | The `Org` rows of the active tenants |
| `pools.typed::<DB>()` | The `TenantPools<DB>` behind it, for calls that need it, such as `TenantJobs::for_org` |

Good to know:

- Your function runs after the migrations and before the server answers. Start
  the work with `tokio::spawn` and return. An `Err` stops the start.
- It runs in every `run-server` **and** every `run-workers` process. If only one
  of them may do the work, guard it with a lock
  ([jobs](jobs.md#scheduled-sweeps-under-multi-tenancy)).
- `for_each_tenant` gives you the tenants' pools. Do not write to the registry
  from a task.
- Without `Cli::tenancy()` the server refuses to start and says so.
- In an app command, `ctx.tenant_pools()` returns the same kind of handle. If
  you build the server yourself, use `TenantPoolsHandle::new(builder.pools().clone())`
  after your last setter on the builder: a later `tenant_pools(..)` call makes new pools.

## Migrations

Each migration file targets the registry or the tenants. In a tenancy project `dbmigrate make` writes the two kinds
into separate files. See [engine v2](migrations-v2.md).

| Command | What it runs |
|---|---|
| `dbmigrate apply` | the registry chain, then every tenant's, inactive tenants too (`--active-only` leaves them out) |
| `dbmigrate down` | needs `--registry`, `--tenant <slug>` or `--all-tenants`; the tenants roll back before the registry |
| `dbmigrate status` / `dbmigrate check --drift` | the registry, then each tenant |

```bash
cargo run -- dbmigrate make
cargo run -- dbmigrate apply
```

An engine v1 project (MariaDB, or not yet switched) uses these instead; there `makemigrations --scope` picks one
kind. See [migrations](migrations.md).

| Command | What it runs |
|---|---|
| `migrate` | registry migrations, then tenant migrations on every active tenant |
| [`migrate-registry`](manage.md#migrate-registry) | registry migrations, on the registry only |
| [`migrate-tenants`](manage.md#migrate-tenants) | tenant migrations, on every active tenant |

Each tenant has its own migration ledger, in its schema or database. A
tenant that fails does not stop the others; the command reports each
tenant at the end. In schema mode `public` is added at the end of the path
while the tenant migrates, and the strict path checks run after. With
`[tenancy.schema_aliases]`, each `TenantMigrationOutcome::databases` names
what that tenant's run writes: its own database (schema), then its
per-tenant siblings; shared siblings are read-only and not listed.

An engine v2 tenancy server migrates the registry and every tenant at boot
(`[server] migrate_on_boot = false` turns it off). An engine v1 one never
migrates on boot: run `migrate` as a deploy step. The console can migrate
one tenant; `migrate-tenants` takes no slug.

### Running the fleet from code

`rustango::tenancy::migrate_tenants(&pools, dir, MigrateOptions::new())` is the one fleet entry point. It migrates the
registry, then every tenant, with the engine the project in `dir` uses (engine v2's fleet run, or engine v1's
registry and tenant passes). The `migrate_tenants_*` variants are hidden; use this one.

- It returns a `TenantMigrationReport`: `registry` lists the registry migrations applied, and `tenants` holds one
  `TenantMigrationOutcome` per tenant (`slug`, `applied`, `error`, `databases`).
- A tenant that fails is reported in its outcome's `error`, not returned; the others still run.
- It returns `Err` for the registry chain, for a refusal before any write (engine v2: a blocker, or another unfinished
  fleet plan), for a registry whose name the `[tenancy.schema_aliases]` pattern matches, and when the orgs cannot be read.
- `MigrateOptions::new().registry_url(url)` gives the registry's URL. Only schema-mode tenants need it: their migration
  pools log in as the registry.
- `MigrateOptions::new().observer(&obs)` takes an `Fn(TenantMigrationEvent)` or a `TenantMigrationObserver`. Engine v1
  streams every event; engine v2 reports the plan and each tenant's result once the fleet run ends. The observer must
  not block.

### Do something after a tenant migrates

A new tenant often needs a few rows to start with: a free plan, a default role,
a welcome page. `Cli::on_tenant_migrated` runs your function on a tenant once its
migrations are in. It is like putting the furniture in after the walls are up.

```rust
use rustango::manage::Cli;
use rustango::tenancy::TenantMigrated;

type HookError = Box<dyn std::error::Error + Send + Sync>;

/// Every tenant starts with one free plan.
async fn add_free_plan(tenant: TenantMigrated) -> Result<(), HookError> {
    let free = Plan::objects().filter("name", "free".to_owned());
    if free.count(tenant.pool()).await? > 0 {
        return Ok(()); // an earlier run added it
    }
    let mut plan = Plan { id: Auto::default(), name: "free".into() };
    plan.insert(tenant.pool()).await?;
    println!("{}: free plan added", tenant.org().slug);
    Ok(())
}

fn with_hook(cli: Cli) -> Cli {
    cli.tenancy().on_tenant_migrated(add_free_plan)
}
```

`tenant.pool()` is the tenant's own pool, `tenant.org()` its registry row, and
`tenant.applied()` the names of the migrations this run applied.

It runs for schema and database tenants, on engine v1 and v2.

| What happens | Does the hook run? |
|---|---|
| A new tenant is created (command, console, webhook) | Yes, before the tenant goes live |
| `dbmigrate apply`, `migrate`, `migrate-tenants`, the boot run | Yes, for each tenant |
| The same command again, with nothing to migrate | **Yes, again.** `applied()` is empty |
| A run after the hook failed | Yes, again |
| The tenant's migrations failed | No |
| `dbmigrate apply --phase expand` | No, the next full run does it |
| A rollback (`down`, `downgrade`) | No |

So write it so that a second run changes nothing: look first, then add, as above.
Do not skip the work when `applied()` is empty. After a failed hook it is empty too.

**When it fails.** An error or a panic counts as that tenant's failure. The
command names the tenant and exits with an error, and the other tenants go on.
The tenant's migrations stay applied. On engine v2 the tenant answers 503 until a
later run succeeds, as after a failed migration; a new tenant stays inactive.

```text
tenant `acme`: 3 migration(s) were applied, but the on_tenant_migrated hook failed: no plan table
```

In code the error is `TenancyError::MigratedHook`.

Good to know:

- Keep it short. The migration run waits for it, one tenant after another (or
  `--parallel` at once). For long work, queue a job.
- Do not start a migration inside it: the run holds the lock, so it would wait
  for itself.
- With a hook set, every engine v2 run opens every tenant, also those with
  nothing to migrate.
- Call it more than once to add more hooks; they run in that order, and the first
  failure stops the rest for that tenant.
- Without `Cli`, use `Builder::on_tenant_migrated` or `TenantPools::on_tenant_migrated`.
- A single-database app has `Cli::seed` for this; `on_tenant_migrated` without
  `Cli::tenancy()` is refused.

### Per-tenant sibling databases

A model with `#[rustango(schema = "data_warehouse")]` can live in a database
next to each tenant's own, named per tenant by `[tenancy.schema_aliases]`:

```toml
[tenancy.schema_aliases]
pattern = '^(?P<prefix>app_[0-9a-f]{12})_web$'
no_tenant = "error"                       # or "logical"
[tenancy.schema_aliases.map]
data_warehouse = "{prefix}_dw"           # per tenant: uses every capture
reference = "shared_reference"           # shared: no capture
```

Tenant database `app_0123456789ab_web` reads `app_0123456789ab_dw`. The
keys are in [schema aliases](schema-aliases.md#per-tenant-names-tenancyschema_aliases).
Every query through a tenant pool, transaction or connection uses that
tenant's names; so do `with_tenant`, `for_each_tenant`, jobs and the
scheduler, and handlers given a bare connection by the `Tenant` extractor
(the server opens one slot per request for them). The registry gets the
`no_tenant` names. MySQL uses sibling databases, Postgres schemas; SQLite is
not supported.

- **Per-tenant siblings** (a template with a capture) hold managed or
  unmanaged models. Migrations create them and their tables (see
  [migrations](migrations.md#tables-in-another-database) and
  [engine v2](migrations-v2.md#tables-in-another-database)); a purge drops
  them (see [tenant databases](tenant-databases.md#6-purge-a-tenant)).
- **Shared siblings** (a name with no capture) are one database for every
  tenant, so every tenant sees the same rows. They hold unmanaged models
  only (`managed = false`): nothing migrates, creates or drops them, the ORM
  refuses writes to them, and both engines refuse an FK into one.
- **Claims.** The registry table `rustango_tenant_siblings` records which
  tenant owns each name (its own database too) on each server, one owner
  per name by unique index; on MySQL one owner per name across every
  spelling of the server (`localhost`, `127.0.0.1`). Purge, grants and the
  rule check act on these claims, never on what the rule renders today. A
  new tenant whose own name another tenant's rule renders is refused, even
  before that tenant claimed it. A tenant's claims are made
  by its first migration run, or by the first fleet run for every tenant.
  Sibling names are lowercase letters, digits and `_`.
- **Grants on Postgres.** A tenant's role gets `USAGE` on each of its
  claimed per-tenant sibling schemas, rows (`SELECT`, `INSERT`, `UPDATE`, `DELETE`)
  on their tables and the sequences, and default privileges for tables made
  later. A shared schema gets `USAGE` and `SELECT` only. Migrations refresh
  these with the role's other grants. MySQL grants are in
  [tenant databases](tenant-databases.md#mysql-notes).
- **Changing the rule** for existing tenants is not supported: the operator
  must not do it. The claims check refuses a run whose names differ from the
  claimed ones. There is no command to accept new names.

## Credentials and caches bind to the org id

A slug can come back. Purge `acme`, then create a new `acme`: it gets a new
row, so a new `id`. rustango binds tenant state to a `TenantSlug`, which is
the org id **plus** the slug. So the new `acme` gets none of the old one's
state.

[![TenantSlug holds the org id and the slug, namespace #org:7:acme; it binds the tenant session cookie, the impersonation handoff token, JWT claims, HMAC and MCP agent keys, scoped and page caches, idempotency keys, locks and reset links; after a purge a new acme gets id 8, so the old cookie and JWT are refused and old cache entries never hit](img/tenancy-identity.png)](img/tenancy-identity.png)

What carries it:

- the tenant session cookie and the impersonation handoff token;
- JWTs: the `tenant` and `org_id` claims must both match;
- HMAC signing keys and MCP agent keys bound to a tenant;
- `CacheScope::for_tenant`, the page cache, idempotency keys and
  `CacheScope::locks`, all keyed `#org:<id>:<slug>`;
- password-reset and verify links.

Tenant API keys and users live in the tenant's own storage, which a purge
drops. An `Org` with no id (one not read from the registry) has no
`TenantSlug`, and authentication refuses it.

```rust
use rustango::cache::{BoxedCache, CacheScope};
use rustango::tenancy::extractors::TenantScope;
use rustango::core::tenant::TenantSlug;

fn tenant_cache(cache: BoxedCache, t: &TenantScope) -> Option<BoxedCache> {
    // `None` only for an Org that was not read from the registry.
    let tenant = TenantSlug::of(&t.org)?;
    Some(CacheScope::for_tenant(cache, &tenant).app())
}
```

More in [caching under multi-tenancy](caching.md#caching-under-multi-tenancy).

## Lifecycle

| Step | Console | CLI |
|---|---|---|
| Create | **Organizations → New tenant** | `create-tenant <slug>` |
| Edit routing, URL, branding | **Organizations → Edit** | `edit-tenant <slug>` |
| Suspend (keeps the data) | **Deactivate** on the tenant's page | `drop-tenant <slug>` or `edit-tenant <slug> --deactivate` |
| Bring back | the tenant's edit page | `edit-tenant <slug> --activate` |
| Purge (no undo) | **Purge** | `purge-tenant <slug>`, plus `--purge-database` in database mode |

A suspended tenant does not resolve, so its hosts get no tenant. Its slug
stays taken until a purge. A purge drops the schema or database, then the
`Org` row. On a saved server it also drops the tenant's login; see
[purge a tenant](tenant-databases.md#6-purge-a-tenant).

Details: [the operator console](operator-console.md) and
[tenancy commands](manage.md#tenancy-commands).

### A row that cannot be read

If a tenant's stored `storage_mode` or `backend_kind` is not a value this
version knows (a typo written by hand, say `Schema`), that tenant fails to
resolve with a clear error. Other tenants keep working, and a bad row never
opens the registry's fail-fast breaker. Sweeps (migrate all tenants, pre-warm,
the tenant list in the console and the CLI, the per-tenant job fan-out,
`ensure-tenant-roles`, `reseal-tenant-secrets`) skip the row and report it.
With [schema aliases](schema-aliases.md), a new tenant cannot take a name that
the bad row may own. The error says to repair the row first.

```bash
cargo run -- check-tenants                                # lists bad rows (fails) and old spellings
cargo run -- repair-tenant acme --storage-mode schema     # rewrites the bad value
cargo run -- repair-tenant globex                         # rewrites an old spelling such as `pg`
```

`repair-tenant` reads the row as raw text and only fixes a value that cannot
be read, is an old spelling, or names another backend than the tenant's own
database URL. It never moves a tenant to another mode or backend.

On Postgres it also compares the mode you give with the row. `schema` is
refused when the row has a `database_url`, and `database` is refused when it
has none. The message names the mode that fits.
