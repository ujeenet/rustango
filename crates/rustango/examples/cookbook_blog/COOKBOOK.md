# rustango Cookbook

A feature-by-feature tour of `rustango`. Every section follows the
same shape:

```text
N.M Feature name
────────────────
What:         one-line summary
When:         trigger / use case
API:          file:line citation in rustango
Recipe:       minimal code from cookbook_blog
Verified by:  the test that exercises the recipe
```

The blog app under [src/](src/) is the source of truth: every recipe
quotes from a real, compiling, test-covered file.

Two honest caveats about that shape, so the console blocks below are not
read for more than they say:

- **A green run without `DATABASE_URL` proves almost nothing.** Fourteen
  chapter suites open with `let Some(pool) = pool().await else { return };`,
  so with no database their tests return immediately and libtest counts them
  *passed*. The pass count is the same either way.
  [`tests/a_green_run_without_a_database_proves_little.rs`](tests/a_green_run_without_a_database_proves_little.rs)
  is the difference: it fails and names those suites when `DATABASE_URL` is
  unset, so the two runs no longer look alike. Run the book's recipes the way
  CI does: `docker compose up -d postgres`, export `DATABASE_URL`, then
  `cargo test -- --test-threads=1`.
- **`Verified by` is per-section only through Chapter 14.** Chapters 15–21
  either cite their tests in the shorter `→ \`fn\`` form or, for 15–17, cite
  none. Absence of a citation there means the citation was never written, not
  that the chapter is unverified.

## Table of contents

1. [Project shape & manage commands](#chapter-1-project-shape--manage-commands)
2. [Models & schema](#chapter-2-models--schema)
3. [ORM](#chapter-3-orm)
4. [Migrations](#chapter-4-migrations)
5. [Multi-tenancy](#chapter-5-multi-tenancy)
6. [Auth + permissions](#chapter-6-auth--permissions)
7. [Forms + serializer](#chapter-7-forms--serializer)
8. [Admin](#chapter-8-admin)
9. [ViewSets / REST APIs / OpenAPI](#chapter-9-viewsets--rest-apis--openapi)
10. [Templates + static](#chapter-10-templates--static)
11. [Async / IO / extensions](#chapter-11-async--io--extensions)
12. [Tri-dialect + cross-cutting](#chapter-12-tri-dialect--cross-cutting)
13. [SQLite backend](#chapter-13-sqlite-backend)
14. [Doing less work](#chapter-14-doing-less-work): `inspectdb`, `wizard`, ListView bulk + fk_display, admin COUNT skip, settings-driven logging
15. [Tenant admin URL scoping](#chapter-15-tenant-admin-url-scoping)
16. [Every feature on every backend](#chapter-16-every-feature-on-every-backend)
17. [MCP server](#chapter-17-mcp-server-expose-tools-to-ai-agents)
18. [Internationalization (i18n)](#chapter-18-internationalization-i18n)
19. [Rate limiting](#chapter-19-rate-limiting)
20. [Health checks](#chapter-20-health-checks)
21. [Secrets manager](#chapter-21-secrets-manager)

Sub-chapters (9b, 9d, 9e) are not listed separately; they sit under their parent
chapter's heading.

---

## Chapter 1: Project shape & manage commands

Start a Rust web project with Rustango: the folder layout, and the commands that make apps, migrations and users.

Everything a project needs (scaffolding, migrations, users, config) runs
through one CLI: `cargo run -- <verb>`. Here's the verb list (`cargo run -- --help`):

```console
$ cargo run -- --help
rustango manage CLI — tenancy-aware dispatcher

USAGE:
  cargo run -- <verb> [args]

TENANT MANAGEMENT:
  create-tenant <slug> [--display-name <s>] [--mode schema|database] …
  drop-tenant   <slug> [--confirm <slug>]        Soft-delete (data preserved).
  purge-tenant  <slug> [--confirm <slug>]        Hard-delete: drops schema/DB.
  list-tenants                                   Print every tenant.

USER / OPERATOR MANAGEMENT:
  create-operator <username> [--password <p> | --generate]
  create-user <slug> <username> [--password <p>] [--superuser]
  reset-password <slug> <username> [--password <p> | --generate]
  set-superuser <slug> <username> [--on|--off]
  …

QUICK START:
  wizard | init        Interactive setup — fresh project → working tenant +
                       operator + superuser, one opt-in prompt at a time.
```

The rest of this chapter walks the verbs you'll reach for most.

### 1.1 `cargo rustango startproject` / `manage startapp`

**What**: Scaffolder that emits the canonical project layout: one binary, an `apps/` tree, migrations, and config.

**When**: Brand-new project, or adding a new sub-app to an existing one.

**API**: [`cargo-rustango`](../../../cargo-rustango/src/main.rs) for `startproject`; [`migrate::scaffold::startapp`](../../src/migrate/scaffold.rs) for `startapp`.

**Recipe**: this project matches the layout `cargo rustango new --template tenant` produces. A single `Cli::new()` dispatcher means there's no separate `manage` binary: `cargo run` starts the server, and `cargo run -- <verb>` runs everything else.

**Generated starter app**: `manage startapp <name>` ships:

- A **singularized starter model**. `startapp posts` produces `pub struct Post` on table `"post"`. Conservative trailing-`s` strip on names of length ≥ 5 (`comments → comment`, `users → user`); `news` / `address` / `bus` / short names stay untouched. Rename the struct or table literal freely.
- An `admin(...)` config block (`list_display = "name, active, created_at"`, `search_fields = "name"`, `ordering = "-created_at"`) so the list view is usable out of the box.
- A `created_at: DateTime<Utc>` field with `#[rustango(auto_now_add)]`. The insert stamps it for you.
- A `starter_model_registered_in_inventory` smoke test in `tests.rs` asserting the model lands in `inventory::iter::<ModelEntry>` (the canonical signal that the auto-admin will pick it up).
- Doc comments calling out that `permissions = true` is the default and the four CRUD codenames (`{table}.add`, `.change`, `.delete`, `.view`) are auto-seeded by `auto_create_permissions` during the next `migrate`.

```text
cookbook_blog/
├── Cargo.toml                  -- one [package], one binary
├── src/
│   ├── main.rs                 // rustango::main + Cli::new().tenancy().api(...).run()
│   ├── settings.rs             // config/{default,test}.toml loader
│   └── apps/
│       ├── tenants/{models.rs, urls.rs, views.rs, admin.rs, mod.rs}
│       ├── auth/...
│       ├── blog/...
│       └── ...
├── migrations/0001_auto.json             // your app's migrations, from makemigrations
├── system/migrations/0001_*.json          // framework tables, generated by makemigrations
├── config/{default,test}.toml
└── tests/cookbook_chapter*.rs
```

**Verified by**: `tests/cookbook_chapter01_manage.rs::layout_matches_scaffolder_shape`

---

### 1.2 `cargo run -- migrate` / `migrate <target>` / `downgrade [N]`

**What**: Apply / rewind / point-target migrations against a `Pool`.

**When**: Boot, deploy, local dev, anywhere schema needs to track code.

**API**: [`manage::Cli`](../../src/manage.rs) wraps [`migrate::runner`](../../src/migrate/runner.rs).

**Recipe** ([src/main.rs](src/main.rs)):

```rust
#[rustango::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    rustango::manage::Cli::new()
        .tenancy()
        .api(apps::api())
        .run().await
}
```

* `cargo run -- migrate` applies pending; `cargo run -- migrate <target>` walks forward or back to a named target (`zero` unapplies everything); `cargo run -- downgrade [N]` rolls back N steps (default 1).

**Verified by**: `tests/cookbook_chapter01_manage.rs::cli_help_works_without_database_url`

---

### 1.3 `cargo run -- makemigrations [name] [--empty] [--merge]`

**What**: Diff the current model registry against the latest snapshot and emit a new migration JSON.

**When**: After a model change.

**API**: [`migrate::make`](../../src/migrate/make.rs)

**Recipe**: forwarded by `Cli::run()` to `manage::migrate::run`. `cargo run -- makemigrations [<name>]`. `--empty <name>` emits a stub for hand-written `Operation::Data` work (e.g. `RenameTable`).

**Not verified**: the `manage` dispatcher builds the pool *before* it dispatches, so a verb cannot be exercised without a live database: and `cargo run` with no args serves until killed. There is no in-process harness for either, so this recipe has no backing test. `cli_help_works_without_database_url` covers only that the verb is listed in `--help`.

---

### 1.4 `cargo run -- check`

**What**: Static configuration sanity check: model registry + settings + migration ledger.

**When**: CI gate before running tests.

**API**: [`manage::migrate::run`](../../src/manage/migrate/mod.rs) `check` arm.

**Recipe**: `cargo run -- check`. Runs the bundled checks (system warnings, unapplied migrations).

**Not verified**: the `manage` dispatcher builds the pool *before* it dispatches, so a verb cannot be exercised without a live database, and `cargo run` with no args serves until killed. There is no in-process harness for either, so this recipe has no backing test. `cli_help_works_without_database_url` covers only that the verb is listed in `--help`.

---

### 1.5 `cargo run` (no args): runserver via `Cli`

**What**: Default verb. Opens the pool, applies migrations, mounts the user's API router, serves on `RUSTANGO_BIND` (default `127.0.0.1:8080`, all interfaces on prod and staging). Tenancy variant defers to [`server::Builder`](../../src/server/mod.rs) which wires the apex/subdomain host split + operator console.

**When**: Always. This one entry point replaces hand-rolled axum wiring.

**API**: [`manage::Cli::run`](../../src/manage.rs)

**Recipe** ([src/main.rs](src/main.rs)): same one-liner as §1.2.

**Not verified**: the `manage` dispatcher builds the pool *before* it dispatches, so a verb cannot be exercised without a live database, and `cargo run` with no args serves until killed. There is no in-process harness for either, so this recipe has no backing test. `cli_help_works_without_database_url` covers only that the verb is listed in `--help`.

---

### 1.6 `cargo run -- create-operator` / `create-user` (tenancy)

**What**: Bootstrap an Operator (registry-side admin) or tenant User. Argon2-hashes the password and inserts into the right table.

**When**: First boot of a fresh database; new tenant onboarding.

**API**: [`tenancy::manage::run`](../../src/tenancy/manage/mod.rs) `create-operator` / `create-user` arms (forwarded by `Cli::tenancy().run()`).

**Recipe**: `cargo run -- create-operator admin --password Letmein-admin-1` then `cargo run -- create-user acme alice --password Hunter2-alice-pw --superuser`.

**First-user auto-superuser**: when `create-user <slug> <name>` runs and a tenant has no users yet, the new row is forced to `is_superuser = true` regardless of `--superuser`. This avoids the cold-start trap where the first user lands on an admin with an empty sidebar (no permissions or roles assigned yet). A `note: auto-promoted because first user of tenant` line is printed so onboarding scripts can detect it.

**Not verified**: the `manage` dispatcher builds the pool *before* it dispatches, so a verb cannot be exercised without a live database, and `cargo run` with no args serves until killed. There is no in-process harness for either, so this recipe has no backing test. `cli_help_works_without_database_url` covers only that the verb is listed in `--help`.

---

### 1.6b Recovery + setup CLI verbs

**What**: Six verbs for password / superuser / pool maintenance.

| Verb | Purpose |
|---|---|
| `create-superuser <slug> <username> --password <pw>` | Create user + force `is_superuser = true`. Sugar for `create-user <slug> <username> --password <pw> --superuser`. |
| `set-superuser <slug> <username> [--off]` | Flip an existing user's `is_superuser` flag. `--off` revokes. No password change. |
| `reset-password <slug> <username> --password <pw>` | Argon2-rehash + write to `rustango_users.password_hash`. |
| `reset-operator-password <username> --password <pw>` | Same, but for the registry-side `rustango_operators` table. |
| `migrate --fake <name>` | Insert a row into `__rustango_migrations__` without running the SQL. Drift-recovery for environments where the schema is already at that revision. |
| `prewarm-pools` | Iterate every active database-mode tenant in `rustango_orgs`, build its `PgPool` once, cache it. Optional warm-up that pays the TCP/TLS/auth cost up-front instead of on the first request. Bounded by [`TenantPoolsConfig::max_cached_database_pools`]. |

**API**: [`tenancy::manage::users::create_superuser_cmd`](../../src/tenancy/manage/users.rs) / `set_superuser_cmd` / `reset_password_cmd` / `reset_operator_password_cmd`; [`tenancy::manage::migrations::fake_apply_to_registry`](../../src/tenancy/manage/migrations.rs); [`TenantPools::prewarm_database_tenants`](../../src/tenancy/pools.rs).

**Recipe**:

```sh
# Recover a forgotten password without touching the DB:
cargo run -- reset-password acme alice --password rotated-password

# Promote without re-creating:
cargo run -- set-superuser acme alice

# Mark a manually-applied migration as ledgered (drift recovery):
cargo run -- migrate --fake 0007_add_audit_log

# Warm pools at boot (pair with TenantPoolsConfig { prewarm_active_tenants: true }):
cargo run -- prewarm-pools
```

**Verified by**: framework unit tests in `tenancy::manage::users::tests`; pool tests in `tests/pools_live.rs`.

---

### 1.6c Dev-iteration verbs

**What**: Four verbs that smooth the local dev loop. None of them
touch already-applied migrations; each is safe to run unattended and is
either idempotent or refuses on conflict.

| Verb | Purpose |
|---|---|
| `make:api_routes <app> [--tenant]` | Scaffold `src/<app>/api_routes.rs`, the per-app composer that `.merge(...)`-es every viewset's router into a single `Router<()>`. `--tenant` emits the no-arg shape (each viewset resolves its own per-request connection); default emits the `pool: Pool` shape (`rustango::sql::Pool`, any backend), with one commented `.merge(...)` per app model at its table's route. Refuses to overwrite existing files. |
| `forget-pending <name>` | Delete a single un-applied migration JSON so the next `makemigrations` regenerates against current models. Accepts exact name or unique substring; refuses if the named migration is already in the ledger. |
| `migrate --squash` | Delete every pending JSON and re-run `makemigrations` to produce a single fresh diff. Dev-iteration escape hatch when an evolving model produces a migration the validator rejects (e.g. `AddColumn NOT NULL no default`). Refuses with zero pending or only one pending (`forget-pending` is the right verb for the single-file case). |
| `seed-permissions [--slug <s>]` | Re-run `auto_create_permissions` against one (`--slug`) or every active tenant. Idempotent: `UNIQUE (content_type_id, codename)` makes re-running on a populated catalog a no-op. Useful after adding `#[rustango(permissions)]` to a model without a fresh migrate cycle. |

**API**:
[`manage::migrate::make_api_routes_cmd`](../../src/manage/migrate/generate.rs),
[`manage::migrate::forget_pending_cmd`](../../src/manage/migrate/showmigrations.rs),
[`manage::migrate::migrate_squash`](../../src/manage/migrate/migrate.rs),
[`tenancy::manage::roles::seed_permissions_cmd`](../../src/tenancy/manage/roles.rs).

**Recipe**:

```sh
# Drop a fresh per-app api_routes.rs + start adding viewsets:
cargo run -- startapp regions
cargo run -- make:api_routes regions --tenant
cargo run -- make:viewset CountryViewSet --model Country --tenant
# Add `pub mod api_routes;` to src/regions/mod.rs and `pub mod country_view_set;`
# to src/lib.rs, then in src/regions/api_routes.rs uncomment / add:
#   .merge(crate::country_view_set::router())

# Got an `AddColumn NOT NULL no default` rejection on a fresh table?
cargo run -- migrate --squash
# (deletes pending JSONs, regenerates one fresh diff via makemigrations)

# Or surgical: drop one named pending JSON and re-diff:
cargo run -- forget-pending 0003_auto_20260509
cargo run -- makemigrations

# Add `#[rustango(permissions)]` to an existing model without a
# fresh migrate cycle:
cargo run -- seed-permissions             # every active tenant
cargo run -- seed-permissions --slug acme # one tenant only
```

**Verified by**: scaffold/template tests in `crates/rustango/src/migrate/manage/gen_tests.rs`; `forget-pending` end-to-end via the validator-rejection recovery flow.

---

### 1.7 `embed_migrations!` macro

**What**: Compile-time embed of the `migrations/` JSON files as `&'static [Migration]` so binaries ship with no filesystem dependency.

**When**: Distributing a single static binary that owns its schema.

**API**: [`rustango_macros::embed_migrations!`](../../../rustango-macros/src/lib.rs)

**Recipe** ([src/main.rs](src/main.rs)):

```rust
const EMBEDDED: &[rustango::migrate::Migration] =
    rustango::embed_migrations!("migrations");
```

**Verified by**: `tests/cookbook_chapter01_manage.rs::embedded_migrations_are_nonempty`

---

### 1.8 Settings layering (`default.toml` → `<env>_settings.toml` → env vars)

**What**: Tiered TOML config loader. Three layers, last writer wins:

1. `config/default.toml`: required. Shared knobs across every environment.
2. `config/<RUSTANGO_ENV>_settings.toml`: tier overlay (`dev_settings.toml`,
   `staging_settings.toml`, `prod_settings.toml`). A plain `<env>.toml`
   (without the `_settings` suffix) also loads when no `_settings` variant
   exists; the `_settings` form wins when both are present.
3. `RUSTANGO__SECTION__KEY=value` env vars: final override. Double
   underscore is the path separator (`RUSTANGO__DATABASE__URL` overrides
   `[database] url`).

**When**: Per-environment differences (dev/staging/prod) without code changes,
or when secrets need to come from a secrets manager rather than version control.

**API**: [`config::Settings::load_from_env`](../../src/config/mod.rs),
[`Settings::load`](../../src/config/mod.rs),
[`Settings::current_env_tier`](../../src/config/mod.rs),
[`Settings::detected_features`](../../src/config/sections.rs).

**Recipe**:

```rust
// Reads RUSTANGO_ENV (defaults to "dev"), runs the layered load:
let cfg = rustango::config::Settings::load_from_env()?;

// Or explicit tier:
let cfg = rustango::config::Settings::load("prod")?;

// What tier did we land on?
let tier = rustango::config::Settings::current_env_tier();

// Compile-time feature reflection (telemetry, version pages):
let feats = rustango::config::Settings::detected_features();
// → ["postgres", "tenancy", "admin", "manage", "config", ...]
```

**Wiring into `Cli`**:

```rust
// One-liner that loads via load_from_env() and applies the entire
// stack — bind address, RouteConfig, plus the security_headers /
// CORS / access_log / body_limit layers — onto your API router at
// runserver time. Falls back to Cli defaults (with a tracing::warn)
// if config files are missing, so projects that don't use the
// layered loader still build cleanly.
rustango::manage::Cli::new()
    .api(urls::api())
    .with_settings_from_env()   // applies bind + routes + layered middleware
    .run().await

// Or explicit Settings handle (when you also want to read other sections):
let cfg = rustango::config::Settings::load_from_env()?;
my_setup(&cfg);
rustango::manage::Cli::new()
    .api(urls::api())
    .with_settings(&cfg)
    .run().await
```

Today `with_settings` consumes:

- **`Settings.server.bind`**: bind address. Resolution: explicit
  `.bind(...)` after `.with_settings(...)` → `RUSTANGO_BIND` env →
  `Settings.server.bind` → the tier fallback (`127.0.0.1:8080` off prod/staging).
- **`Settings.routes`** (tenancy projects): pick the preset
  (`legacy_preset = true` → `RouteConfig::legacy()`, otherwise the
  friendly `default()`), then layer per-field overrides
  (`login_url`, `admin_url`, …) on top. An explicit `.routes(rc)`
  call BEFORE `.with_settings(...)` is preserved as the base, so
  TOML overrides layer on top of any code-side construction.

**The `Cli::with_settings` path applies the security_headers + CORS
+ access_log + body_limit layers automatically** at `runserver` time
in this innermost-first order: `body_limit → access_log → CORS →
security_headers → handler`. So for the typical case, the one-liner
above is all you need. No per-layer wiring required.

For projects that build the server outside `Cli`, or want to swap
in custom layer construction, each section also exposes a typed
entry point so any subsystem can consume the relevant slice
without depending on the whole struct:

```rust
let cfg = rustango::config::Settings::load_from_env()?;

// auth_routes — access_ttl_secs / refresh_ttl_secs
let auth = rustango::tenancy::auth_routes::Config::default()
    .with_jwt_settings(&cfg.auth.jwt);
api.merge(rustango::tenancy::auth_routes::JwtAuth::new(auth).router());

// security_headers — preset + csp + hsts override
use rustango::middleware::security_headers::SecurityHeadersRouterExt as _;
let sec = rustango::middleware::security_headers::SecurityHeadersLayer::from_settings(&cfg.security);
let app = app.security_headers(sec);

// CORS — empty list = skip, "*" = permissive, otherwise allowlist
use rustango::middleware::cors::CorsRouterExt as _;
let app = match rustango::middleware::cors::CorsLayer::from_settings(&cfg.security) {
    Some(cors) => app.cors(cors),
    None => app,
};

// access_log — extends the redact list with project additions
let log = rustango::middleware::access_log::AccessLogLayer::default()
    .with_audit_settings(&cfg.audit);   // redact_query_params extras
let app = app.access_log(log);

// body_limit — opt-in (returns None when max_body_bytes is unset)
let app = match rustango::middleware::body_limit::BodyLimitLayer::from_settings(&cfg.server) {
    Some(layer) => app.body_limit(layer),
    None => app,
};

// cache backend selection — "memory" / "redis" / "null" / unset
let cache: rustango::cache::BoxedCache = rustango::cache::from_settings(&cfg.cache);

// mailer backend selection — "console" / "memory" / "null" / "smtp"
let mailer: rustango::email::BoxedMailer = rustango::email::from_settings(&cfg.mail)?;

// jobs queue (memory only — JobQueue isn't object-safe so the trait
// can't be a runtime backend picker; pg backend is wired manually):
let queue = rustango::jobs::inmemory_from_settings(&cfg.jobs);
```

`cache::from_settings` is sync, so it panics on `redis` and `db` (both
must connect) and on an unknown name. For redis use
`cache::from_settings_async(&cfg.cache).await?`, which returns those as
errors; build `DatabaseCache` where the pool is.

The operator console **automatically** picks up `[brand]` from the
loaded settings at boot. No wiring call needed. Resolution
priority: defaults → `Settings.brand.*` (TOML) → `RUSTANGO_OPERATOR_*`
env vars (which still win for deploy-time overrides). Empty strings
in TOML skip (so `name = ""` falls through to the default rather
than rendering as a blank brand name); invalid hex / theme_mode
values are dropped.

Future fields land here as the wiring catches up. Every
`Settings` field is `Option`-typed (missing keys fall through,
don't reset).

**Sections** (every field is `Option<T>` with sensible defaults):

```toml
[database]              # url, pool_min_size, pool_max_size
[admin]                 # allowed_tables, read_only_tables
[server]                # bind, request_timeout_secs, max_body_bytes
[auth]                  # argon2 cost, lockout threshold/duration
[auth.jwt]              # access_ttl_secs, refresh_ttl_secs
[brand]                 # name, tagline, logo_url, primary_color, theme_mode
[security]              # headers_preset, csp, hsts_max_age_secs, cors_allowed_origins
[routes]                # legacy_preset + per-field URL prefix overrides
[audit]                 # retention_days, redact_query_params
[tenancy]               # apex_domain
[cache]                 # backend, redis_url
[jobs]                  # backend, concurrency
[mail]                  # backend, smtp_host, from_address
```

The scaffolder writes all four files (`default.toml` + the three tier
overlays) when you run `cargo rustango new <name>`. A fresh
`cargo run` works without env vars (tier defaults to `dev`).

**Deploy audit**: `cargo run -- check --deploy` flags dev-defaults left
in the prod tier: `headers_preset = "dev"`, `hsts_max_age_secs = 0`,
`argon2_memory_kib < 19456`, `access_ttl_secs > 3600`, loopback bind, etc.

**Verified by**: `tests/cookbook_chapter01_manage.rs::settings_layer_resolves_env_overrides`

---

### 1.9 `rustango::main` macro

**What**: Tokio runtime boot + tracing-subscriber wire-up in one attribute.

**When**: Every `main`.

**API**: [`rustango::main`](../../../rustango-macros/src/lib.rs)

**Recipe** ([src/main.rs](src/main.rs)):

```rust
#[rustango::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> { ... }
```

**Verified by**: `tests/cookbook_chapter01_manage.rs::main_macro_compiles_and_boots`

---

### 1.10 Welcome page

**What**: Default `GET /` landing page when no route is registered.

**When**: First boot of a brand-new project: confirms the server is alive.

**API**: [`welcome`](../../src/server/welcome.rs)

**Recipe**: handled by `Builder::serve` automatically when no `/` route is mounted; replaced by the first user-defined `Router::route("/", ...)`.

**Verified by**: `tests/cookbook_chapter01_manage.rs::welcome_page_renders_on_fresh_router`

---

## Chapter 2: Models & schema

Define database models as Rust structs: fields, defaults, foreign keys, many-to-many links and indexes, each with a working example.

Models live in [src/apps/blog/models.rs](src/apps/blog/models.rs).
Live tests against docker PG in
[tests/cookbook_chapter02_models.rs](tests/cookbook_chapter02_models.rs).
Run with `DATABASE_URL=... cargo test --test cookbook_chapter02_models -- --test-threads=1`.

Every recipe below is a real, executable test. Running the chapter's two
suites against a live Postgres exercises each schema feature: auto PKs,
FKs, one-to-one, many-to-many, generic FKs, JSON columns, table/column
checks, soft-delete, and composite unique indexes:

```console
$ DATABASE_URL=postgres://…/blog \
    cargo test --test cookbook_chapter02_models \
               --test cookbook_chapter02c_unique_together -- --test-threads=1

running 15 tests
test save_assigns_auto_pk ... ok
test fk_column_round_trips ... ok
test o2o_unique_fk_rejects_duplicate ... ok
test m2m_through_junction_table_round_trips ... ok
test generic_fk_schema_and_content_type_lookup ... ok
test jsonb_field_round_trips_structured_data ... ok
test table_level_check_rejects_invalid_row ... ok
test soft_delete_column_round_trips_and_deleted_at_defaults_null ... ok
… (15 total)
test result: ok. 15 passed; 0 failed; 0 ignored

running 3 tests
test unique_together_emits_composite_unique_index_in_schema ... ok
test unique_together_explicit_name_lands_in_schema ... ok
test unique_together_rejects_duplicate_pair ... ok
test result: ok. 3 passed; 0 failed; 0 ignored
```

### 2.11 / 2.12 `#[derive(Model)]` + `Auto<i64>` / `Auto<i32>`

**What**: Derive macro registers the struct with the global inventory and emits `objects()` / typed save / FromRow impls. `Auto<T>` PKs translate to `BIGSERIAL` (i64) / `SERIAL` (i32); the macro skips them on INSERT and assigns the returning value.

**API**: [`rustango::Model`](../../src/lib.rs#L610) (re-exported from [`rustango_macros`](../../../rustango-macros/src/lib.rs)); [`rustango::sql::Auto`](../../src/sql/auto.rs).

**Recipe** ([models.rs](src/apps/blog/models.rs)):

```rust
#[derive(Model, Debug, Clone)]
#[rustango(table = "cookbook_author", display = "name")]
pub struct Author {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 80)]
    pub name: String,
    // ...
}
```

**Verified by**: `tests/cookbook_chapter02_models.rs::save_assigns_auto_pk`

---

### 2.13 `Option<T>` → nullable column

**What**: Wrap any field type in `Option<T>` and the column becomes `NULL`-able; `None` round-trips as SQL `NULL`.

**Recipe**: `pub bio: Option<String>` on `Author`.

**Verified by**: `option_field_round_trips_null`

---

### 2.14 `#[rustango(default = "...")]` + 2.29 `auto_now_add`

**What**: `default = "expr"` emits `DEFAULT <expr>` in DDL. The mixin `auto_now_add` is sugar for "wrap in `Auto<T>` + DB DEFAULT NOW()" so the column auto-fills on INSERT and the macro skips it.

**Recipe**: `#[rustango(auto_now_add)] pub joined_at: Auto<chrono::DateTime<chrono::Utc>>`.

**Verified by**: `auto_now_add_assigns_at_insert`

---

### 2.15 `#[rustango(unique)]`

**What**: Per-column UNIQUE constraint. Duplicate inserts fail with a SQL unique-violation error.

**Recipe**: `#[rustango(unique, max_length = 200)] pub email: String`.

**Verified by**: `unique_constraint_rejects_duplicates`

---

### 2.16 `#[rustango(min = N, max = M)]` → CHECK + client validation

**What**: Defense in depth: the macro adds a CHECK constraint to DDL **and** a client-side range validator. `save()` rejects out-of-range values before the round-trip with `ExecError::OutOfRange`.

**Recipe**: `#[rustango(min = 1, max = 5)] pub score: i64`.

**Verified by**: `min_max_check_rejects_out_of_range`

---

### 2.17 `#[rustango(max_length = N)]`

**What**: String columns become `VARCHAR(N)` instead of `TEXT`. Without it, plain `String` is `TEXT` (`LONGTEXT` on MySQL).

**Recipe**: `#[rustango(max_length = 80)] pub name: String`.

**Verified by**: implicit (every `cookbook_*` table uses VARCHAR for max_length fields).

---

### 2.18 `#[rustango(index)]` (field-level)

**What**: Single-column index on the field. `index(unique)` for unique-indexes, `index(name = "...")` to override the auto name.

**Recipe**: `#[rustango(fk = "cookbook_author", index)] pub author_id: i64`.

**Verified by**: `fk_column_round_trips`

---

### 2.18b `#[rustango(unique_together = "col1, col2")]`: composite UNIQUE

**What**: Container-level `unique_together`. Emits `CREATE UNIQUE INDEX <table>_<col1>_<col2>_uq ON <table> (col1, col2)` so the DB rejects duplicate pairs even though neither column on its own is unique. Sister attr `index_together = "..."` for non-unique composite indexes. Both auto-derive the index name from the column list **unless you pass `name =`**, see §2.18c.

**Recipe** ([models.rs](src/apps/blog/models.rs)):

```rust
#[derive(Model)]
#[rustango(
    table = "cookbook_membership",
    unique_together = "org_id, user_id",
)]
pub struct Membership {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub org_id: i64,
    pub user_id: i64,
    pub role: String,
}
```

**Verified by**: `unique_together_emits_composite_unique_index_in_schema`,
`unique_together_rejects_duplicate_pair`

**Caveat**: today the duplicate surfaces as the raw Postgres
`duplicate key value violates unique constraint "..."` message. For
friendly per-field errors at validation time instead, use the
serializer's `validate_unique_together` (see Chapter 7: Forms &
serializers).

> **Note**: `#[rustango(index = "col1, col2")]` declares a composite,
> *non-unique* index. For a unique composite constraint use
> `unique_together` (above), not trailing flags on `index`.

---

### 2.18c `unique_together(columns = "...", name = "...")`: explicit index name

**What**: The parenthesized form of §2.18b, which names the index yourself instead of
taking the auto-derived `<table>_<col1>_<col2>_uq`. Reach for it when the derived name
exceeds the backend's identifier limit (PostgreSQL truncates at 63 bytes) or when the
constraint has to match an index that already exists in a database you are adopting.

**Recipe** ([models.rs](src/apps/blog/models.rs)):

```rust
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "cookbook_explicit_uq",
    unique_together(columns = "a, b", name = "custom_uniqueness"),
)]
pub struct ExplicitlyNamedTogether {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub a: i64,
    pub b: i64,
}
```

The index is still `UNIQUE` over the same columns; only the name changes. `index_together`
takes the same parenthesized form.

**Verified by**: `tests/cookbook_chapter02c_unique_together.rs::unique_together_explicit_name_lands_in_schema`

---

### 2.20 `#[rustango(fk = "table")]`: basic foreign key

**What**: Adds a `BIGINT` FK column and a `REFERENCES <table>(id)` constraint. The `on = "..."` sub-attr overrides the target column name.

**Tree shapes.** `#[rustango(fk = "self")]` points a column at its own table: a
`parent_id` on a category or comment tree. The sentinel resolves to the model's own
table name at derive time, so you do not repeat it. No cookbook chapter covers it; the
framework's own [`tests/self_fk_live.rs`](../../tests/self_fk_live.rs) is the worked
example (`schema_self_fk_resolves_to_own_table`, `live_self_fk_round_trip`).

**Recipe**: `#[rustango(fk = "cookbook_author", index)] pub author_id: i64`.

**Verified by**: `fk_column_round_trips`

---

### 2.26 `serde_json::Value` → JSONB

**What**: Field of type `serde_json::Value` becomes a `JSONB` column. Nested structures round-trip without manual encoding.

**Recipe**: `pub metadata: serde_json::Value`.

**Verified by**: `jsonb_field_round_trips_structured_data`

---

### 2.28 `chrono::DateTime<Utc>` / `Option<DateTime>` → TIMESTAMPTZ

**What**: Maps to `TIMESTAMPTZ`. `Option<DateTime>` is nullable.

**Recipe**: `pub published_at: Option<chrono::DateTime<chrono::Utc>>`.

**Verified by**: `datetime_option_round_trips`

---

### 2.21 `#[rustango(o2o = "table")]`: one-to-one (UNIQUE FK)

**What**: Same shape as `fk` but enforces a UNIQUE constraint so the relation is 1:1. Duplicate inserts into the FK column fail.

**Recipe**: `#[rustango(o2o = "cookbook_author")] pub author_id: i64` on `AuthorProfile`.

**Verified by**: `o2o_unique_fk_rejects_duplicate`

---

### 2.22 `#[rustango(m2m(name, to, through, src, dst))]`: M2M through

**What**: Container-level attribute that emits a junction-table accessor `<name>_m2m()` returning an `M2MManager`. The macro doesn't auto-create the through table; you create it by adding a regular junction model + migration. Reads/writes go through the junction table directly.

**Recipe** ([models.rs](src/apps/blog/models.rs)):

```rust
#[rustango(
    table = "cookbook_post",
    m2m(name = "tags", to = "cookbook_tag",
        through = "cookbook_post_tag",
        src = "post_id", dst = "tag_id"),
)]
pub struct Post { ... }

// CRUD on the junction — bare-name methods:
post.tags_m2m().all::<i64>(&pool).await?;           // the target's key type
post.tags_m2m().add(42, &pool).await?;
post.tags_m2m().remove(42, &pool).await?;
post.tags_m2m().set(&[1, 2, 3], &pool).await?;
post.tags_m2m().clear(&pool).await?;
let has = post.tags_m2m().contains(42, &pool).await?;
```

**Verified by**: `m2m_through_junction_table_round_trips`

---

### 2.22b `#[rustango(through(name, far, far_fk_column, intermediate, intermediate_fk_column))]`: rows through an intermediate table

**What**: Container-level attribute that emits **three** items per relation traversing the source → intermediate → far chain:

| Method | Type | Use it to |
|---|---|---|
| `<name>_through(&self) -> QuerySet<Far>` | chainable accessor | add filters, order or a limit first |
| `<name>_through_fetch(&self, &pool) -> Vec<Far>` | bare-name hot path | load the related rows |
| `<name>_through_count(&self, &pool) -> i64` | scalar | count the related rows |

Generated SQL shape:

```sql
SELECT <far>.* FROM <far>
WHERE <far_fk_column> IN (
    SELECT id FROM <intermediate> WHERE <intermediate_fk_column> = <my_pk>
)
```

Built via `WhereExpr::InSubquery`, portable across PG / MySQL / SQLite, no LATERAL or backend-specific syntax.

**Recipe** (a `Country` reaches its `Post` rows through `User`):

```rust
#[derive(Model)]
#[rustango(
    table = "country",
    through(
        name                   = "posts",
        far                    = "Post",
        far_fk_column          = "author_id",
        intermediate           = "User",
        intermediate_fk_column = "country_id",
    ),
)]
pub struct Country { ... }

// Bare-name hot path — no _pool in user-visible code:
let posts: Vec<Post> = country.posts_through_fetch(&pool).await?;
let n: i64 = country.posts_through_count(&pool).await?;

// Chainable when composition is needed:
country.posts_through()
    .filter("title__startswith", "Hello ")
    .order_by(&[("id", true)])
    .limit(10)
    .fetch(&pool).await?;
```

Identifiers are **SQL column / table names**, not Rust field names. Optional `intermediate_pk_column = "..."` defaults to `"id"`.

**Verified by**: [`tests/model_through_relation_sqlite_live.rs`](../../tests/model_through_relation_sqlite_live.rs)

---

### 2.22c `#[rustango(reverse_has(name, child, child_fk_column))]`: has-child filters and a relation accessor

**What**: Container-level attribute that emits **five** items per relation, covering the reverse side of a foreign key:

| Method | Type | Use it to |
|---|---|---|
| `<name>(&self) -> QuerySet<Child>` | bare chainable accessor | add filters, order or a limit first |
| `<name>_fetch(&self, &pool) -> Vec<Child>` | bare hot path | load the children |
| `<name>_count(&self, &pool) -> i64` | scalar | count the children |
| `<name>_exists_expr()` | `WhereExpr` | keep parents that have a child |
| `<name>_not_exists_expr()` | `WhereExpr` | keep parents that have no child |

Built via `WhereExpr::Exists` + `Expr::OuterRef` (the exists filters) and `QuerySet::filter` (accessor / count / fetch branch), both portable across PG / MySQL / SQLite. The writer's scope-stack resolves `OuterRef(col)` to the outer queryset's table at SQL-emit time.

**Recipe** (a `Post` has many `Comment` rows):

```rust
#[derive(Model)]
#[rustango(
    table = "post",
    reverse_has(name = "comments", child = "Comment",
                child_fk_column = "post_id"),
)]
pub struct Post { ... }

// Bare-name hot paths — no _pool in user-visible code:
let all: Vec<Comment> = post.comments_fetch(&pool).await?;
let n: i64           = post.comments_count(&pool).await?;

// Chainable when composition is needed:
post.comments()
    .filter("body__startswith", "hello")
    .order_by(&[("id", true)])
    .limit(10)
    .fetch(&pool).await?;

// Posts with at least one comment:
Post::objects()
    .where_raw(Post::comments_exists_expr())
    .fetch(&pool).await?;

// Posts with no comments:
Post::objects()
    .where_raw(Post::comments_not_exists_expr())
    .fetch(&pool).await?;
```

Identifiers follow the same SQL-column-name convention as `through(...)`. Optional `self_pk_column = "..."` defaults to the primary-key column.

**Status**: reverse foreign keys only. M2M and GFK relations, sub-predicate closures, count comparisons such as "more than N children", and annotating a count per relation are not supported.

**Verified by**: [`tests/model_reverse_has_sqlite_live.rs`](../../tests/model_reverse_has_sqlite_live.rs)

---

### 2.22d `#[rustango(global_scope(name, apply))]`: global scopes

**What**: Container-level attribute that declares an auto-applied filter: every `QuerySet` built for that model implicitly carries the scope's `WHERE` without the caller chaining `.filter(...)`. Use it for soft-delete hiding, tenant isolation, "published only" lenses and the like.

Scopes fold in at **every compile entry**: SELECT (`fetch` / `Model::all`), DELETE (`compile_delete`), aggregate (`count` / `Model::count`), UPDATE. `ValuesQuerySet` / dates / etc. inherit via their delegating `compile()`.

**Recipe**:

```rust
use rustango::core::{Filter, Op, SqlValue, WhereExpr};

fn active_only() -> WhereExpr {
    WhereExpr::Predicate(Filter::new("is_active", Op::Eq, SqlValue::Bool(true)))
}

#[derive(Model)]
#[rustango(
    table = "post",
    global_scope(name = "active", apply = active_only),
)]
pub struct Post { … }

// Auto-applied — emits `WHERE is_active = true`:
Post::objects().fetch(&pool).await?;
Post::all(&pool).await?;     // bare-name shortcut, also scoped
Post::count(&pool).await?;   // aggregate also scoped

// Opt out of one scope by name:
Post::objects().without_global_scope("active").fetch(&pool).await?;

// Opt out of all scopes:
Post::objects().without_global_scopes().fetch(&pool).await?;
```

Repeated `#[rustango(global_scope(...))]` attributes accumulate; duplicate names are rejected at macro-parse time. The `apply` value is a function path (resolves in the consumer's scope at macro expansion).

**Verified by**: [`tests/model_global_scope_sqlite_live.rs`](../../tests/model_global_scope_sqlite_live.rs)

---

### 2.27 `Auto<uuid::Uuid>` + `auto_uuid`: UUID PKs

**What**: `#[rustango(auto_uuid)]` is sugar for `primary_key + auto + DEFAULT gen_random_uuid()`. Postgres' `pgcrypto` extension supplies the v4. Macro skips the column on INSERT; the returning value lands in `Auto<Uuid>`.

**Recipe**:

```rust
#[derive(Model)]
#[rustango(table = "cookbook_session")]
pub struct Session {
    #[rustango(auto_uuid)]
    pub id: Auto<Uuid>,
    pub user_token: String,
}
```

**Verified by**: `auto_uuid_assigns_server_side_uuid`

---

### 2.30 `#[rustango(soft_delete)]`: tombstone deletes

**What**: Mark an `Option<DateTime<Utc>>` field as the soft-delete tombstone. `soft_delete(&pool)` stamps it (once; a second call changes nothing), `restore(&pool)` clears it, and `QuerySet::active()` filters on it. `delete()` still runs a real `DELETE FROM`.

**Recipe**:

```rust
#[derive(Model)]
pub struct ArchiveNote {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub note: String,
    #[rustango(soft_delete)]
    pub deleted_at: Option<chrono::DateTime<chrono::Utc>>,
}
```

**Verified by**: `soft_delete_column_round_trips_and_deleted_at_defaults_null`

---

### 2.19 `#[rustango(check(name, expr))]`: table-level CHECK

**What**: Container-level CHECK constraint with a chosen name and a raw SQL boolean expression. Rejects inserts that violate the predicate at the DB.

**Recipe** ([models.rs](src/apps/blog/models.rs)):

```rust
#[derive(Model)]
#[rustango(
    table = "cookbook_inventory_item",
    check(name = "cookbook_inventory_item_qty_chk",
          expr = "qty >= 0 AND price_cents > 0"),
)]
pub struct InventoryItem { ... }
```

**Verified by**: `table_level_check_rejects_invalid_row`

---

### 2.23 `#[rustango(fk_composite(name, to, from, on))]`: composite FK

**What**: Multi-column foreign key. The `from = (...)` columns on this model reference the `on = (...)` columns on the target table. The DDL emits a single `CONSTRAINT … FOREIGN KEY (a, b) REFERENCES tgt (x, y)` so the DB rejects unmatched pairs.

**Recipe**:

```rust
#[derive(Model)]
#[rustango(
    table = "cookbook_pair_link",
    fk_composite(
        name = "pair_target_fk",
        to = "cookbook_pair_target",
        from = ("left_ref", "right_ref"),
        on = ("a_id", "b_id"),
    ),
)]
pub struct PairLink { ... }
```

**Verified by**: `fk_composite_rejects_unmatched_pair`

---

### 2.24 / 2.25 `#[rustango(generic_fk(name, ct_column, pk_column))]` + ContentType lookup

**What**: Generic foreign key: pairs a `target_content_type_id BIGINT` column with a `target_object_pk BIGINT` column. The framework knows the pair logically points at "any registered model's row." `Model::SCHEMA.generic_relations` exposes the metadata; admin uses it to render clickable links via `render_generic_fk_link`.

`ContentType::for_model::<T>()` looks up the ContentType row for any registered model after `ensure_seeded(&pool)` populates the registry.

**Recipe**:

```rust
#[derive(Model)]
#[rustango(
    table = "cookbook_activity",
    generic_fk(
        name = "target",
        ct_column = "target_content_type_id",
        pk_column = "target_object_pk",
    ),
)]
pub struct Activity { ... }
```

```rust
ensure_seeded(&pool).await?;
let ct = ContentType::for_model::<Author>(&pool).await?.unwrap();
let mut act = Activity {
    target_content_type_id: *ct.id.get().expect("a saved content type has an id"),
    target_object_pk: author_id,
    action: "viewed".into(), ..
};
act.save(&pool).await?;
```

> **`save` runs on every backend.** It takes `rustango::sql::Pool`;
> `save_pool` is its deprecated old name.

**Verified by**: `generic_fk_schema_and_content_type_lookup`

### 2.24b Typed `<name>_pool` accessor on the GFK target
**What**: The `Model` derive emits one `<name>_pool(&pool)` async method per `#[rustango(generic_fk(name = "..."))]` declaration. Reads `self.<ct_column>` + `self.<pk_column>`, calls `ContentType::by_id`, and fetches the target row as a `serde_json::Value`, one lazy `activity.target` read, whatever type the row turns out to be.

**Recipe**:

```rust
#[derive(Model)]
#[rustango(generic_fk(name = "target", ct_column = "...", pk_column = "..."))]
pub struct Activity { /* ... */ }

if let Some(target_json) = activity.target_pool(&pool).await? {
    println!("{}", target_json["title"]);
}
```

Returns `Ok(None)` gracefully when the ContentType is stale or the target row was deleted; never panics on a dangling polymorphic pointer.

**Verified by**: `tests/gfk_typed_accessors.rs::typed_accessor_resolves_to_target_row_as_json`. Live in [`examples/gfk_demo`](../gfk_demo/).

### 2.24c Typed `set_<name>_for::<T>` setter
**What**: Companion to 2.24b: `Model` derive emits `set_<name>_for::<T: Model>(&pool, target_pk)` per declaration. Resolves the ContentType for `T` via the cached registry and assigns both columns on `self`: `activity.set_target_for::<Post>(&pool, pk)` in place of writing the two columns by hand.

**Recipe**:

```rust
let mut act = Activity {
    id: Auto::Unset,
    target_content_type_id: 0,
    target_object_pk: 0,
    action: "tagged".into(),
    ..
};
act.set_target_for::<Post>(&pool, post_pk).await?;
act.insert(&pool).await?;
```

Two columns assigned in one call; caller never deals with the integer CT id by hand.

**Verified by**: `tests/gfk_typed_accessors.rs::typed_setter_assigns_ct_and_pk_for_target_model`. Live in [`examples/gfk_demo`](../gfk_demo/).

### 2.24d Admin list view collapses GFK pair into one link
**What**: When `list_display` names a `generic_fk` relation by its `name`, the admin renders a single column whose cells are `<a href="/{target_table}/{pk}">{app_label}.{model_name} #{pk}</a>`, same shape `contenttypes::render_generic_fk_link` emits on the detail page.

**Recipe**:

```rust
#[derive(Model)]
#[rustango(
    generic_fk(
        name = "target",
        ct_column = "target_content_type_id",
        pk_column = "target_object_pk",
    ),
    admin(list_display = "action, target, created_at"),
)]
pub struct Activity {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub target_content_type_id: i64,
    pub target_object_pk: i64,
    pub action: String,
    #[rustango(auto_now_add)]
    pub created_at: Auto<chrono::DateTime<chrono::Utc>>,
}
```

The admin list view at `/admin/cookbook_activity` shows `action | target | created_at`, where `target` is one clickable link per row. Raw `ct_column` / `pk_column` integers stay hidden.

Implementation prefetches the page's distinct CT ids once before the row loop (usually 1 round-trip per distinct target type), so the cell render is hot-path.

**Verified by**: `tests/admin_gfk_list_render_live.rs`.

### 2.25 Model metadata attributes
One recipe per attr: a set of container-level metadata attributes that say something about the *table* rather than a column. Every one is parsed by `#[derive(Model)]`, validated at compile time, and exposed on `ModelSchema::<field>` so codegen / admin / API surfaces can read the metadata without re-parsing.

#### 2.25.1 `#[rustango(managed = false)]`
**What**: `makemigrations` skips the model entirely (the operator owns the table's DDL). Useful for views, partitioned tables, foreign tables, or any schema the framework shouldn't touch.

**Recipe**: `#[rustango(table = "external_view", managed = false)]`. The model still gets ORM read access; nothing emits CREATE / ALTER / DROP.

#### 2.25.2 `#[rustango(db_table_comment = "...")]`
**What**: A one-line description of the table, attached to the DB catalog so ops tooling (data-lineage docs, schema explorers) sees it.

**Render shape**:
- Postgres: post-table `COMMENT ON TABLE "<t>" IS '...'`
- MySQL: inline `) COMMENT='...'` trailer
- SQLite: no-op (no native table comments)

```rust
#[rustango(table = "orders", db_table_comment = "Customer purchase records — see /docs/orders.md")]
```

#### 2.25.3 `#[rustango(get_latest_by = "col" | "-col")]`
**What**: Default sort column for `QuerySet::latest_default(&pool)` / `earliest_default(&pool)` when the caller doesn't pass a field name explicitly. `-col` reverses (descending).

**Recipe**:

```rust
#[rustango(table = "post", get_latest_by = "-created_at")]
pub struct Post { /* ... */ }

// Now:
let newest = Post::objects().latest_default(&pool).await?;
let oldest = Post::objects().earliest_default(&pool).await?;
```

#### 2.25.4 `#[rustango(citext)]`
**What**: Case-insensitive comparisons without query-side `LOWER(...)` wrapping. Field-level (lives on a `String` column).

**Render shape**:
- Postgres: column type becomes `CITEXT` (the dialect auto-emits `CREATE EXTENSION IF NOT EXISTS citext;` prelude)
- SQLite: `TEXT COLLATE NOCASE`
- MySQL: `VARCHAR(N)/LONGTEXT COLLATE utf8mb4_0900_as_ci` (MariaDB 10.10+: `utf8mb4_uca1400_nopad_as_ci`)

```rust
#[rustango(max_length = 200, citext)] pub email: String,
```

#### 2.25.5 `#[rustango(fk = "...", on_delete = "...")]`
**What**: The referential-integrity action to take when the parent row is deleted.

**Accepted values** (case-insensitive): `cascade` / `restrict` / `set_null` / `set_default` / `no_action`. Omitting falls back to the dialect default (`NO ACTION` everywhere). Macro errors at compile time if `on_delete` is set without `fk` / `o2o`, or if the action name is unknown.

```rust
#[rustango(fk = "post", on = "id", on_delete = "cascade")]
pub post_id: i64,    // delete the parent post → comment goes too
```

#### 2.25.6 `#[rustango(extra_permissions = "code:Label, ...")]`
**What**: Extra permission codenames, each with a human label, seeded alongside the auto-generated `add` / `change` / `delete` / `view`. `auto_create_permissions` writes one row per pair under `<table>.<codename>`.

```rust
#[rustango(table = "post", permissions, extra_permissions = "approve:Can approve posts, archive:Can archive posts")]
```

Granted via the usual `set_user_perm` / role machinery.

#### 2.25.7 `#[rustango(default_permissions = "view,change")]`
**What**: Opt out of the full CRUD permission set. Empty (the default) seeds all four; `"view,change"` seeds only view + change. Useful for read-mostly reference tables where `add` / `delete` are operator-only.

```rust
#[rustango(table = "country", permissions, default_permissions = "view")]
```

#### 2.25.8 `#[rustango(exclude(...))]`
**What**: "No two rows of group X may overlap in column Y", via PG `EXCLUDE USING gist (...)`. Container-level, multi-instance.

```rust
#[rustango(
    table = "booking",
    exclude(
        name = "no_overlap",
        using = "gist",
        elements = "room_id WITH =, during WITH &&",
    ),
    exclude(
        name = "active_only",
        elements = "room_id WITH =",
        where = "cancelled_at IS NULL",
    ),
)]
```

**PG-only**: MySQL/SQLite have no equivalent; the migration writer skips emission with a `tracing::warn!` so the rest of the migration applies cleanly.

#### 2.25.9 `#[rustango(index_when(...))]`
**What**: A non-unique partial index: indexes only the rows matching a condition. Sibling of `unique_when` (UNIQUE variant). Container-level.

```rust
#[rustango(
    table = "post",
    index_when(
        columns = "status, created_at",
        condition = "deleted_at IS NULL",
        name = "active_recent_posts_idx",
    ),
)]
```

**Render shape**:
- PG + SQLite: `CREATE INDEX ... WHERE <expr>` (native partial-index support)
- MySQL: plain `CREATE INDEX` with the condition dropped + a tracing warning

#### 2.25.10 `#[rustango(default_related_name = "...")]`
**What**: The accessor name reverse-relation managers use when an FK / M2M field doesn't override it. Validated at compile time as snake_case ASCII.

**Recipe**: `#[rustango(table = "post", default_related_name = "posts")]`. Stored on `ModelSchema::default_related_name`. Declarative-only today (rustango doesn't auto-emit reverse managers yet). The metadata is the foundation for that work.

#### 2.25.11 `#[rustango(base_manager_name = "...")]`
**What**: The manager type `<instance>.<relation>_set` uses when resolving reverse-relation managers. Distinct from `default_manager_name` (what `Model.objects` returns at the class level).

**Recipe**: `#[rustango(base_manager_name = "PostManagerExt")]`. Validated as a Rust identifier so it's safe to re-emit as code later. Same declarative-only posture as `default_related_name`.

#### 2.25.12 `#[rustango(required_db_vendor = "...")]`
**What**: Declares which DB backend the model is intended to run against. `manage check --deploy` walks every model and warns when the declared vendor doesn't match the active `pool.dialect().name()`: catches "I forgot to switch DATABASE_URL" at deploy time rather than the first runtime hit on a backend-specific feature.

**Accepted values**: `postgres` (aliases: `postgresql`, `pg`) / `mysql` (alias: `mariadb`) / `sqlite` (alias: `sqlite3`). Macro normalizes to the canonical dialect name.

```rust
#[rustango(table = "geo_audit", required_db_vendor = "postgres")]
pub struct GeoAudit { /* uses PG-only GiST + array ops */ }
```

Run `manage check --deploy` against a SQLite pool:

```
[warning] model `GeoAudit` declares `required_db_vendor = "postgres"` but the
          active database backend is `sqlite` — queries that depend on
          backend-specific features may fail
```

#### 2.25.13 `#[rustango(required_db_features = "...")]`
**What**: Finer-grained sibling of `required_db_vendor`. Lists capability tokens the model depends on (e.g. `"json_path"`, `"listen_notify"`, `"hstore"`, `"gist_index"`, `"window_functions"`). `manage check --deploy` walks every model and warns when the active `Dialect::supports(token)` returns `false`.

**Tokens advertised by default impl** (portable across all three backends): `window_functions`, `recursive_cte`, `cte`, `json_extract`, `expression_index`, plus dialect-conditional `partial_index` + `returning`.

**PG-only tokens** (advertised by `Postgres::supports`): `array_type`, `range_type`, `hstore`, `citext`, `listen_notify` / `notify`, `row_security`, `gin_index`, `gist_index`, `spgist_index`, `brin_index`, `unique_constraint_deferred`, `exclusion_constraint`, `tablespaces`, `json_path`, `json_query`.

**Unknown tokens** → returns `false` so the deploy check fires (safe default for aspirational declarations).

```rust
#[rustango(
    table = "event_outbox",
    required_db_features = "listen_notify, json_path",
)]
pub struct EventOutbox { /* PG `LISTEN` channel + JSON path queries */ }
```

Composes with `required_db_vendor`. Set both for fail-fast deploy validation:

```rust
#[rustango(
    table = "spatial_audit",
    required_db_vendor = "postgres",
    required_db_features = "gist_index, exclusion_constraint",
)]
```

`manage check --deploy` on a SQLite pool produces one warning per unsupported token + one for the vendor mismatch.

#### 2.25.14 `include = "..."` on `index_when` / `unique_when`
**What**: Turns the index into a covering index. Optional sub-attr on both `index_when(...)` and `unique_when(...)`. Lists non-key columns that travel along with the index leaf so PG can serve queries entirely from the index without a heap visit (index-only scans).

**Render shape**:
- **PG 11+**: `CREATE INDEX <name> ON <table> (key_cols) INCLUDE (non_key_cols)`, emitted before the WHERE-suffix.
- **MySQL / SQLite**: clause dropped with a `tracing::warn!`. Operators wanting covers on those backends should add a redundant non-key column to the key tuple.

```rust
#[rustango(
    table = "post",
    index_when(
        columns = "status",
        condition = "deleted_at IS NULL",
        name = "active_post_cover_idx",
        include = "title, created_at",
    ),
    unique_when(
        columns = "tenant_id, slug",
        condition = "deleted_at IS NULL",
        name = "active_post_slug_unique",
        include = "title",
    ),
)]
```

Reads `SELECT title, created_at FROM post WHERE status = 'published' AND deleted_at IS NULL` get index-only scans without touching the heap.

#### 2.25.15 `#[rustango(order_with_respect_to = "...")]`
**What**: Names the FK field this model's instances are ordered relative to: rows are sequenced within their parent, not globally.

```rust
#[derive(Model)]
#[rustango(table = "section_item", order_with_respect_to = "section_id")]
pub struct SectionItem {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(fk = "section", on = "id")]
    pub section_id: i64,
    pub title: String,
}
```

Stored on `ModelSchema::order_with_respect_to: Option<&'static str>`. Macro validates Rust-identifier shape so typos surface at derive time.

**Behavior today**: declarative-only. The migration writer + admin surfaces still treat every model identically. Future codegen will key off the metadata to auto-emit the `_order` column and reorder helpers (`set_<rel>_order(&[pk1, pk2, ...])`).

---

## Chapter 3: ORM

Query the database from Rust: filter, sort, join, count, and load related rows without extra queries. Every recipe runs in the tests.

13 live recipes against the Author / Post fixture from Chapter 2.
Run with `DATABASE_URL=... cargo test --test cookbook_chapter03_orm -- --test-threads=1`.

Every query below runs against a live database in the test suite:

```console
$ DATABASE_URL=postgres://…/blog \
    cargo test --test cookbook_chapter03_orm -- --test-threads=1

test filter_eq_fetch_returns_matching_rows ... ok
test order_by_view_count_desc ... ok
test limit_offset_paginates ... ok
test aggregate_count_and_sum ... ok
test manual_transaction_rolls_back_on_error ... ok
test json_operator_on_jsonb_column ... ok
test raw_sql_escape_via_sqlx ... ok
… (17 total)
test result: ok. 17 passed; 0 failed; 0 ignored
```

* §3.31 `Post::objects().filter_op("published", Op::Eq, true).fetch_on(&pool)` →
  `filter_eq_fetch_returns_matching_rows`
* §3.34 `Op::Gt` / `Op::Lt` / `Op::ILike` / `Op::In` / `Op::Between` /
  `Op::IsNull`: six tests covering the full Op surface.
* §3.35 `.order_by(&[("col", desc)])` (`true = DESC`, `false = ASC`) →
  `order_by_view_count_desc`
* §3.36 `.limit(N).offset(M)` for pagination → `limit_offset_paginates`
* §3.37 `.aggregate().annotate("alias", AggregateExpr::Count|Sum|Avg|...)`
  + `rustango::sql::fetch_aggregate_on(&q, &pool)` →
  `Vec<HashMap<String, SqlValue>>` → `aggregate_count_and_sum`.
  Note the order: `fetch_aggregate_on` is **query-first** and takes any
  `SqlExecutor` (a `&Pool`, a held `PoolConn`, a `PoolTx`). The pool
  form `rustango::sql::fetch_aggregate_dict(&q, &pool)` is
  **pool-first**; that is what [`docs/orm.md`](../../../../docs/orm.md)
  uses. Reach for `_on` only when you need the aggregate on a specific
  connection or open transaction.
* §3.42 `model.save(&pool)` does INSERT (PK Unset) or UPDATE (PK Set) →
  `save_inserts_then_updates_in_place`. `save`, `insert` and `delete`
  take `rustango::sql::Pool` and run on all three backends.
* §3.46 raw `sqlx::query_scalar / query_as` for SQL the QuerySet
  doesn't cover → `raw_sql_escape_via_sqlx`
* §3.47 manual `pool.begin() ... tx.rollback()`: atomic rollback on
  UNIQUE violation → `manual_transaction_rolls_back_on_error`
* §3.48 PG JSONB `@>` containment operator on the `metadata` column →
  `json_operator_on_jsonb_column`

> **Note**: aggregates over big-integer columns (`SUM` / `AVG` of a
> `BIGINT`) are cast to a decodable type on every dialect, so
> `fetch_aggregate_on` returns the computed number rather than a
> surprise `NULL`.

### 3.50 QuerySet inspection + introspection
Builder helpers covering the common
"inspect or branch a queryset" patterns:

```rust
// .when(cond, |qs| ...) / .unless(cond, |qs| ...) / .tap(|&qs| ...)
let qs = Post::objects()
    .when(only_active, |q| q.filter("active", true))
    .unless(is_admin, |q| q.filter("public", true))
    .tap(|q| tracing::debug!(?q, "before fetch"));

// .reorder(&[(col, asc)]) — replace ORDER BY instead of appending
let qs = Post::objects()
    .with_default_order()
    .reorder(&[("views", true)]);

// QuerySet: Clone — divergent branches from a shared base
let base    = Post::objects().filter("status__ne", "archived");
let drafts  = base.clone().filter("status", "draft");
let pub_now = base.filter("status", "published");

// .pluck::<U>(col, &pool) — single-column projection on a filtered qs
let titles: Vec<String> = Post::objects()
    .filter("published", true)
    .pluck::<String>("title", &pool).await?;

// .is_empty(&pool) — inverse of exists_pool
if Post::objects().filter("category_id", 7).is_empty(&pool).await? {
    return Ok(Response::empty());
}

// .to_sql(&pool) / .to_compiled(&pool) — render SQL without executing
let sql = Post::objects().filter("published", true).to_sql(&pool)?;
// -> "SELECT … FROM \"post\" WHERE \"published\" = $1"
```

**Verified by**: `tests/queryset_when_unless_tap.rs`,
`tests/queryset_reorder_sqlite_live.rs`,
`tests/queryset_clone_sqlite_live.rs`,
`tests/queryset_pluck_sqlite_live.rs`,
`tests/queryset_is_empty_sqlite_live.rs`,
`tests/queryset_to_sql_sqlite_live.rs`.

### 3.51 Queryset shortcuts: find_or_new / find_many_or_fail / insert_or_ignore / aggregates / locking
```rust
// Find-or-default in one call. Returns (row, exists: bool) so
// edit-or-create form handlers know which path was taken.
let form = submitted_form(); // the edit form: { id, title }
let (mut post, exists) = Post::find_or_new(form.id, &pool, || Post {
    id: Auto::default(),
    title: form.title.clone(),
}).await?;

// Find by multiple PKs, error if any missing. Dedups duplicate
// PKs before counting.
let posts: Vec<Post> = Post::find_many_or_fail([1, 2, 3], &pool).await?;

// INSERT or silently skip on unique-constraint violation.
// PG/SQLite: `ON CONFLICT DO NOTHING`. MySQL: `INSERT IGNORE`.
let inserted: bool = post.insert_or_ignore(&pool).await?;

// Aggregate scalars on a filtered queryset (table-wide versions
// are `Model::sum` / `Model::avg` / etc.):
let total: Option<i64> = Post::objects()
    .filter("published", true)
    .sum::<i64>("views", &pool).await?;
let avg: Option<f64>  = Post::objects().avg::<f64>("views", &pool).await?;

// Row locking:
let row = Post::objects()
    .filter("id", 42)
    .select_for_update()
    .first(&pool).await?;
```

**Verified by**: [`tests/model_find_or_new_sqlite_live.rs`](../../tests/model_find_or_new_sqlite_live.rs),
[`tests/model_find_many_or_fail_sqlite_live.rs`](../../tests/model_find_many_or_fail_sqlite_live.rs),
[`tests/model_insert_or_ignore_sqlite_live.rs`](../../tests/model_insert_or_ignore_sqlite_live.rs),
[`tests/queryset_aggregates_sqlite_live.rs`](../../tests/queryset_aggregates_sqlite_live.rs),
[`tests/queryset_lock_for_update_emission.rs`](../../tests/queryset_lock_for_update_emission.rs).

### 3.52 Pagination + find-or-insert + single-value reach
```rust
// Model::paginate(page, per_page, &pool) -> (rows, total) —
// Pages through the whole table.
let (posts, total) = Post::paginate(2, 10, &pool).await?;

// QuerySet::paginate — filtered counterpart. `total` reflects
// matching rows.
let (drafts, total_drafts) = Post::objects()
    .filter("status", "draft")
    .paginate(1, 10, &pool).await?;

// Model::find_or_insert(pk, &pool, fallback)
// Persists the fallback if not found. Returns
// (row, exists: bool).
let (post, found) = Post::find_or_insert(
    pk,
    &pool,
    || Post { id: Auto::default(), title: "new".into() },
).await?;

// QuerySet::value<U>(col, &pool)
// Single column from the first row of a filtered queryset.
let email: Option<String> = User::objects()
    .filter("id", 1_i64)
    .value::<String>("email", &pool).await?;
```

**Verified by**: [`tests/model_paginate_sqlite_live.rs`](../../tests/model_paginate_sqlite_live.rs),
[`tests/queryset_paginate_sqlite_live.rs`](../../tests/queryset_paginate_sqlite_live.rs),
[`tests/model_find_or_insert_sqlite_live.rs`](../../tests/model_find_or_insert_sqlite_live.rs),
[`tests/queryset_value_sqlite_live.rs`](../../tests/queryset_value_sqlite_live.rs).

## Chapter 4: Migrations

Change your database tables from Rust: make migration files from your models, apply them, look at their state and roll them back.

5 live recipes against a live database verifying the migration lifecycle.
Run with `DATABASE_URL=... cargo test --test cookbook_chapter04_migrations -- --test-threads=1`.

The suite applies migrations, rolls them back, and round-trips every
operation shape through JSON:

```console
$ DATABASE_URL=postgres://…/blog \
    cargo test --test cookbook_chapter04_migrations -- --test-threads=1

running 5 tests
test apply_then_unapply_round_trip ... ok
test migration_serde_round_trips_schema_and_data_ops ... ok
test embedded_migrations_const_is_loaded ... ok
test alter_column_ops_serialize_with_external_tag ... ok
test composite_fk_ops_serialize_round_trip ... ok
test result: ok. 5 passed; 0 failed; 0 ignored
```

* §4.51 / 4.53 / 4.54 / 4.61: `migrate(&pool, &dir)` applies pending,
  `unapply(&pool, &dir, name)` rolls back. Verifies schema catalog
  before + after. → `apply_then_unapply_round_trip`
* §4.55 / 4.57 / 4.58: `Migration { name, prev, scope, atomic, snapshot,
  forward: Vec<Operation> }` with `Operation::Schema(SchemaChange)` +
  `Operation::Data(DataOp { sql, reverse_sql, reversible })`.
  Externally-tagged JSON: `{"schema": {"CreateTable": "..."}}` /
  `{"data": {"sql": "...", "reverse_sql": "...", "reversible": true}}`.
  → `migration_serde_round_trips_schema_and_data_ops`
* §4.56: `embed_migrations!("migrations")` baked into the binary at
  compile time; `EMBEDDED.iter()` enumerates the migrations the
  current cookbook ships with. → `embedded_migrations_const_is_loaded`
* §4.59: `AlterColumnType` / `AlterColumnNullable` /
  `AlterColumnDefault` (and friends) round-trip via the same
  externally-tagged JSON. → `alter_column_ops_serialize_with_external_tag`
* §4.64: `AddCompositeFk { table, name, to, from, on }` /
  `DropCompositeFk { table, name }` round-trip.
  → `composite_fk_ops_serialize_round_trip`

## Chapter 5: Multi-tenancy

Serve many customers from one Rust app: give each tenant its own database or schema, and find the tenant from the request.

One comprehensive live test that provisions two tenants in schema
mode, then exercises every resolver against the seeded registry.
Run with `DATABASE_URL=... cargo test --test cookbook_chapter05_tenancy -- --test-threads=1`.

```console
$ DATABASE_URL=postgres://…/blog \
    cargo test --test cookbook_chapter05_tenancy -- --test-threads=1

running 1 test
test provision_two_tenants_then_resolve_and_lazy_pool ... ok
test result: ok. 1 passed; 0 failed; 0 ignored
```

The admin RBAC and change-password recipes (§5.83–§5.84) are each
covered by their own live browser test, see the **Verified by**
pointers on those sections.

* §5.66 `SubdomainResolver::new(apex)`: extracts `acme` from
  `acme.cookbook-test.local` then DB-loads the matching `Org`.
* §5.68 `HeaderResolver::default()`: reads `X-Org` header slug.
* §5.70 `ChainResolver::new().push(...).push(...)`: first hit wins
  (Subdomain → Header fallback when no subdomain present).
* §5.71 schema-per-tenant: `create_tenant_if_missing(...)` creates a
  PG schema named after the slug + INSERTs the `Org` row + applies
  tenant-scoped migrations.
* §5.73 `TenantPools::scoped_pool(&org)`: returns a tenant-scoped
  pool whose `search_path` lands on the tenant's schema.
* §5.74 `tenancy::migrate_registry / migrate_tenants`: registry-
  scoped vs tenant-scoped migration passes.

→ `provision_two_tenants_then_resolve_and_lazy_pool`

The tenant Builder + apex/subdomain HTTP host split is exercised
implicitly by the `Cli::new().tenancy().run()` runserver path:
covered by Chapter 1 §1.5 and the framework's own `tenant_admin_live`
test.

* §5.77 **Extras on tenant users**: three escalating options when the
  framework's seven `rustango_users` columns aren't enough:
  1. **JSONB `data` column**: stuff sparse attributes into
     `user.data["display_name"]`. Zero migration, no override. Right
     answer for preferences / onboarding flags.
  2. **Sibling `UserProfile` model with FK**: typed, indexable extras
     without touching `rustango_users`. Define a regular
     `#[derive(Model)]` with `#[rustango(fk = "rustango_users")]`,
     then `cargo run -- makemigrations && cargo run -- migrate`. Works
     on any project, including ones already in production.
  3. **`Cli::user_model::<AppUser>()`**: extras inline on
     `rustango_users` itself (greenfield only).
     `impl rustango::tenancy::TenantUserModel for AppUser {}` on a
     `#[derive(Model)] #[rustango(table = "rustango_users")]` struct
     that mirrors all seven required columns plus your extras, then
     chain `.user_model::<AppUser>()` on `Cli` (or `Builder`). Because
     your `AppUser` *is* the `rustango_users` model, its columns flow
     through the same `makemigrations`/`migrate` engine as everything
     else: the framework's own tables are generated into the project's
     `system/migrations/` folder from the compiled models (there is no
     hand-shipped bootstrap JSON), so `AppUser`'s extra columns land in
     the generated `CREATE TABLE rustango_users`. Caveats:
     - Only one model may claim `table = "rustango_users"`. Register
       `AppUser` *instead of* the framework `User` (don't register
       both): two models on the same table make `makemigrations`
       ambiguous.
     - Validation (`validate_tenant_user_schema`) rejects a wrong
       table name or a missing required column.
  → option 3 covered by `tenancy::auth::tests::validate_*` in the
    framework crate.
  → see [docs/manage.md "Custom user model"](../../../../docs/manage.md#custom-user-model-extra-columns-on-rustango_users)
    for the full step-by-step recipe.

### 5.78 `TenantPoolsConfig`: pool tuning
**What**: Knobs on the database-mode pool builder. Pre-0.27.7 every tenant pool was `PgPoolOptions::new().max_connections(N)` and nothing else, leaving sqlx defaults to drive timeouts / lifetimes. Apps hitting slow upstreams (vault-resolved DSNs, distant databases) had no way to tune them without bypassing `TenantPools` entirely.

**When**: Production tenants that get regular traffic and want sub-second first-request latency; deployments behind PG load balancers with `idle_in_transaction_session_timeout`; clouds with rotating IAM credentials.

**API**: [`tenancy::pools::TenantPoolsConfig`](../../src/tenancy/pools.rs).

**Recipe**:

```rust
use rustango::sql::sqlx;
use rustango::tenancy::{TenantDb, TenantPools, TenantPoolsConfig};
use std::time::Duration;

fn tuned_pools<DB: TenantDb>(registry_pool: rustango::sql::DbPool<DB>) -> TenantPools<DB> {
    let cfg = TenantPoolsConfig::default()
        .with_max_cached_database_pools(64)
        .with_database_pool_max_connections(8)
        .with_database_pool_min_connections(1)
        .with_database_pool_acquire_timeout(Duration::from_secs(10))
        .with_database_pool_idle_timeout(Some(Duration::from_secs(10 * 60)))
        .with_database_pool_max_lifetime(Some(Duration::from_secs(30 * 60)))
        .with_prewarm_active_tenants(true);
    TenantPools::new(registry_pool).config(cfg)
}
```

Defaults are conservative: `min_connections = 0`, `prewarm_active_tenants = false`. The `prewarm-pools` manage verb (§1.6b) runs the same warm-up loop one-shot.

**Verified by**: `tests/pools_live.rs` + `pools::tests::*` unit tests.

---

### 5.79 `RouteConfig`: configurable URL prefixes
**What**: One struct that drives every framework-mounted URL prefix on the tenant admin (login, logout, admin, audit, static, brand). The default is `/login`, `/admin`, `/audit`, `/_static`, `/_brand` (`RouteConfig::friendly()` is the same); `RouteConfig::legacy()` switches to the old `__login` / `__admin` / `__static__` / `__brand__` paths.

**When**: Apps whose own routes already use `/admin/...` or `/login`, or deployments that keep the pre-0.29 `__` URLs for bookmarks and integrations.

**API**: [`tenancy::routes::RouteConfig`](../../src/tenancy/routes.rs); [`server::Builder::routes`](../../src/server/builder.rs).

**Recipe**:

```rust
use rustango::tenancy::RouteConfig;

let routes = RouteConfig::legacy();     // /__login, /__admin, /__static__, /__brand__
// or pick individually:
// let routes = RouteConfig {
//     login_url: "/sign-in".into(),
//     admin_url: "/control".into(),
//     ..RouteConfig::default()
// };

let registry = rustango::sql::SqlitePool::connect("sqlite://registry.db?mode=rwc").await?;
rustango::server::Builder::from_pool(registry, "sqlite://registry.db?mode=rwc", "localhost")
    .routes(routes)
    .serve("0.0.0.0:8080")
    .await?;
```

Also exposes session TTLs (`tenant_session_ttl`, `operator_session_ttl` (at most 12 h), `impersonation_ttl`). The full URL builder `audit_full_url()` joins admin + audit prefixes for callers (`/admin/audit` with the friendly default, `/__admin/__audit` with `RouteConfig::legacy()`).

**Verified by**: `routes::tests::*` (4 unit tests covering defaults, friendly preset, joined audit URL, TTL defaults).

---

### 5.80 Operator-as-superuser tenant impersonation
**What**: From the operator console org-edit page (`/orgs/{slug}/edit`), an operator can click "Open admin as superuser →" to get an HMAC-signed, single-use handoff token in the redirect URL, which the tenant admin redeems for a host-scoped cookie that logs them into that tenant's admin with implicit superuser rights. No password reset, no shadow account. The tenant admin renders a sticky warning banner ("You are impersonating tenant `acme` as operator `admin`", with an "End impersonation" button) on every page so the privileged context is visible at all times.

**When**: Customer support. An operator can reproduce a tenant-side bug, fix a malformed model row in a tenant DB, or sanity-check a freshly provisioned tenant before handing it over.

**API**: [`tenancy::tenant_console::TenantSessionPayload::impersonation`](../../src/tenancy/tenant_console.rs); [`operator_console::OperatorConsole::impersonation`](../../src/tenancy/operator_console/mod.rs); [`admin::Builder::impersonated_by`](../../src/admin/urls.rs).

**Recipe**: enabled automatically by `server::Builder` when both an operator session secret and a tenant session secret are configured. The operator-side form posts to `/orgs/{slug}/impersonate`; the response sets a slug-pinned tenant cookie with TTL `RouteConfig::impersonation_ttl` (default 1h), which `RUSTANGO_OPERATOR_IMPERSONATION_TTL_SECS` overrides; a value that is not a whole number of seconds of at least 1 stops the server at boot. The cookie payload carries an `imp` field (operator user id), distinguishable from native tenant sessions and audit-logged into `rustango_audit_log` on issue. Clicking "End impersonation" in the banner clears the cookie.

```env
# Optional — override the 1h impersonation cookie TTL:
RUSTANGO_OPERATOR_IMPERSONATION_TTL_SECS=900   # 15 min
```

**Verified by**: framework unit tests in `tenant_console::tests` (5 tests covering the `imp` claim round-trip + `is_impersonation()` accessor + TTL defaults); the env override in `server::builder::secrets_tests`.

---

### 5.81 Registry-scope filter on tenant admin
**What**: A `tenant_mode()` Builder flag on `admin::Builder` that filters out registry-scoped models (Org, Operator, Permission registry, etc.) from the tenant-side admin sidebar and request resolver. Without it, a tenant superuser would see, and could route to, `Org` / `Operator` rows that live in the registry DB; the request would actually resolve those rows out of the tenant pool's `search_path` fallback, leaking cross-tenant data.

**When**: Always. `server::Builder` sets it for you. Only call manually if you're hand-rolling the inner admin router (e.g. mounting the admin alongside an unusual host shape).

**API**: [`admin::Builder::tenant_mode`](../../src/admin/urls.rs); [`admin::AppState::is_visible`](../../src/admin/urls.rs); [`ModelScope::Registry` / `Tenant`](../../src/core/schema.rs).

**Recipe**: opt-out only. Most apps don't touch this. The check fires both on inventory-walk (sidebar enumeration) and on URL resolution (`lookup_model`), so a hand-typed `/admin/rustango_orgs` URL on the tenant side returns 404 instead of leaking registry rows.

**Verified by**: `admin::urls::tests::*` (6 unit tests covering scope filter + `admin_prefix` Builder variants).

---

### 5.82 `admin_prefix` template variable
**What**: Every admin Tera template gets `{{ admin_prefix }}` injected (default `/admin`) so links inside `_sidebar.html` / `index.html` / `form.html` / `detail.html` / `list.html` / `audit_log.html` follow the admin URL chosen by `RouteConfig`. Pre-0.27.9 the templates had hardcoded `/__admin/...` strings that would 404 if the admin was mounted under a different prefix.

**When**: Anyone using `RouteConfig::legacy()` (`/__admin`) or any custom `admin_url`; with the default the prefix is `/admin`.

**API**: [`admin::Builder::admin_prefix`](../../src/admin/urls.rs); [`admin::helpers::chrome_context`](../../src/admin/helpers.rs).

**Recipe**: handled automatically when `server::Builder::routes(...)` flows the prefix through to the inner admin Builder. Custom templates can read `{{ admin_prefix }}/<slug>` directly.

**Verified by**: `admin::urls::tests::*` admin_prefix variants.

---

### 5.83 Users / roles / permissions admin pages
**What**: Five framework auth + RBAC tables exposed in the tenant admin: `rustango_users` (already had admin config), `rustango_roles` (already), `rustango_role_permissions`, `rustango_user_roles`, `rustango_user_permissions`. The three junction models carry `admin(...)` config so list pages show useful columns instead of every field raw.

**When**: Operators want to inspect or edit role memberships, role-level codename grants, and per-user overrides without reaching for SQL or the `assign_role` / `grant_role_perm` / `set_user_perm` Rust APIs.

**API**: [`auth::permissions`](../../src/auth/permissions.rs): Models `Role`, `RolePermission`, `UserRole`, `UserPermission` plus the `User` model from [`auth::user`](../../src/auth/user.rs).

Plus a **Roles & permissions panel** rendered on the user detail page (`/{admin_url}/rustango_users/{id}`):

- Lists each assigned role with a link to its detail page.
- Lists the user's effective codenames: union of role grants + direct grants minus explicit denials. Computed by the same SQL the runtime [`has_perm`](../../src/auth/permissions.rs) check uses, so what you see is what `has_perm` enforces.
- Quick links to the four manage-able junction tables for inline editing of memberships, role-level grants, and per-user overrides.
- Hides itself silently when the permission tables haven't been seeded, same posture as the audit-trail panel.

```sh
# Bootstrap the perm tables on a fresh tenant (idempotent):
cargo run -- create-user acme alice --password Hunter2-alice-pw

# Then visit the user detail page; the panel is automatically there.
# Edit role memberships at /admin/rustango_user_roles
# Edit role-level grants at /admin/rustango_role_permissions
```

**Verified by**: `tests/admin_user_roles_panel_live.rs::user_detail_page_renders_roles_and_effective_perms` (provisions a user with one role granting two codenames, one direct grant, one explicit denial; asserts the panel renders the role + effective grants and that the denial suppresses the role-granted codename); plus `auth::permissions::admin_config_tests` (asserts every junction model carries `admin(...)` and stays in `ModelScope::Tenant`).

**Out of scope**: inline assign/revoke buttons on the user detail panel (currently read-only; manage via junction tables); `rustango_permissions` catalog as an admin page (it has no Rust `Model` today; adding one would diff against existing tenants' bootstrap snapshots; needs a schema-aware migration).

---

### 5.84 Self-serve change-password page + `--generate`
**What**: A self-serve change-password flow on the tenant admin (`/change-password`). The user enters their current password plus a new one and the framework verifies + rotates without operator involvement. Plus a `change-password` / `change-operator-password` CLI counterpart and a `--generate` flag on every password verb.

**When**: Whenever the user remembers their current password (rotation, periodic refresh, switching from a generated bootstrap password). Operator-driven recovery for locked-out users still uses `reset-password` / `reset-operator-password`.

**API**:
- [`tenancy::routes::RouteConfig::change_password_url`](../../src/tenancy/routes.rs) (default `/change-password`; `legacy()` → `/__change-password`).
- [`admin::Builder::change_password_url`](../../src/admin/urls.rs): surfaces the link in the standalone admin sidebar; tenant admin Builder threads it through automatically.
- [`auth::passwords::generate(length)`](../../src/auth/passwords.rs): `OsRng`-backed generator over a 58-character unambiguous alphabet (no `0/O`, `1/l/I`).

**Recipe** (tenant admin):

The form is auto-mounted when `TenantAdminBuilder::with_session(secret)` is wired. The "Change password" link appears in the admin sidebar; the page lives outside the admin URL prefix so it stays a distinct namespace from per-table admin routes.

**Recipe** (CLI):

```sh
# Symmetric — current password verified before rotating:
cargo run -- change-password acme alice
cargo run -- change-operator-password admin

# Operator-driven recovery (no current pw needed):
cargo run -- reset-password acme alice
cargo run -- reset-operator-password admin

# Generate a secure random password — printed once, stored hashed:
cargo run -- create-superuser acme alice --generate
cargo run -- reset-password acme alice --generate
```

`--password` and `--generate` are mutually exclusive on every verb that accepts both.

**Verified by**:
- 3 unit tests in `tenancy::password::tests` (generator length / charset / hash round-trip / uniqueness).
- 3 live tests in `tests/manage_change_password_live.rs` (CLI round-trip, `--generate` prints + verifies, mutually-exclusive flags rejected).
- 4 live tests in `tests/admin_change_password_ui_live.rs` (anonymous → 303 to login; authenticated GET renders form; POST with correct current rotates the hash; POST with wrong current shows error and leaves hash unchanged).

**Out of scope**: operator-driven password reset on a tenant user via the operator console UI (the `reset-password` CLI verb already covers this path; UI sugar deferred); password strength enforcement at the form layer (the `passwords::strength_score` helper exists but isn't wired in).

**Password rotation invalidates older sessions**: a `password_changed_at` column on `User` / `Operator` is stamped to `NOW()` on every password change. Session cookies carry an issued-at (`iat`) claim, and `validate_session` / `require_session` reject any cookie whose `iat` predates `password_changed_at`, so changing a password logs out every session minted before the change.

**Verified by**: `tenant_console::tests::new_payload_stamps_iat_at_construction_time` and the live test `admin_change_password_ui_live::session_minted_before_password_rotation_is_rejected`.

## Chapter 6: Auth + permissions

Hash passwords, make API keys, sign JWTs and check permissions in a Rust web app. These recipes need no database.

7 live tests on the password / API-key / JWT / permission primitives.
No DB needed: pure crypto. Run with `cargo test --test cookbook_chapter06_auth`.

```console
$ cargo test --test cookbook_chapter06_auth
test result: ok. 7 passed; 0 failed; 0 ignored
```

* §6.83 `passwords::hash` (Argon2 with random salt) +
  `passwords::verify` round-trip + `strength_score` issue list.
  → `passwords_hash_and_verify_round_trip`,
  `passwords_strength_score_flags_weak`
* §6.84 `api_keys::generate_key()` → `NewApiKey { token, prefix, hash }`.
  `split_token(token)` → `(prefix, secret)`. `verify_key(secret, hash)`.
  → `api_keys_issue_then_verify`
* §6.85 `jwt::Claims::new(sub).issuer(...).audience(...).ttl(...)` →
  `encode(&claims, secret)` → token. `decode(&token, secret)` rejects
  wrong-secret + tampered tokens; `decode_at(&token, secret, now)`
  rejects expired tokens.
  → `jwt_round_trips_with_ttl_and_subject`,
  `jwt_rejects_wrong_secret_and_tampered_token`,
  `jwt_decode_at_rejects_expired_token`
* §6.78 / 6.79 `permissions::codename_for::<T>("view"|"add"|"change"|"delete")`
  → `<table>.<action>` codename strings (`cookbook_author.view`).
  → `permission_codename_for_model_resolves_app_action_model`

## Chapter 7: Forms + serializer

Check form input and turn models into JSON in Rust: model forms, error messages for each field, and serializers.

6 tests covering `ModelFormFor<T>` parse/from_json/error aggregation/
bound-validation/null handling/insert-query emission. No DB needed.
Run with `cargo test --test cookbook_chapter07_forms`.

The forms core, the serializer derive, and each serializer extension
(nested / method / many / validators / ViewSet wiring) all ship with
passing tests:

```console
$ cargo test --test cookbook_chapter07_forms \
             --test cookbook_chapter07b_serializer \
             --test cookbook_chapter07f_serializer_method_and_validators \
             --test cookbook_chapter07g_nested_serializer \
             --test cookbook_chapter07h_many_serializer

cookbook_chapter07_forms .................................. ok (6)
cookbook_chapter07b_serializer ............................ ok (6)
cookbook_chapter07f_serializer_method_and_validators ...... ok (4)
cookbook_chapter07g_nested_serializer ..................... ok (4)
cookbook_chapter07h_many_serializer ....................... ok (4)
```

Three further Chapter 7 suites need a live database, so they are not in the block
above; run them with `DATABASE_URL` set and `--test-threads=1`.

### 7c / 7d: the non-admin, user-facing form route

`/authors/new` and its edit counterpart are tenant-aware form routes outside the admin:
they boot a real server, submit real form bodies over HTTP, and assert the redirect and
the persisted row. This is the path an end user walks, as opposed to the admin's generated
form. Both need a signed-in tenant user (`SessionUser`) and the form's `_csrf` token
(`csrf::layer()` on the blog router), and a failed save shows a plain message, not the
database error.

**Verified by**: [`tests/cookbook_chapter07c_browser_form.rs`](tests/cookbook_chapter07c_browser_form.rs)
(create), [`tests/cookbook_chapter07d_edit_form.rs`](tests/cookbook_chapter07d_edit_form.rs)
(open + edit an existing record).

### 7e `validate_unique_together`: friendly errors for a composite UNIQUE

**What**: The composite UNIQUE index from §2.18b rejects a duplicate `(org_id, user_id)`
pair at the database, and without a pre-check the form re-render carries the raw
`duplicate key value violates unique constraint "…"` string.
`ModelFormFor::validate_unique_together(&pool, pk_value)` walks every composite-unique
index on the model and SELECTs the conflicting tuple *before* the INSERT/UPDATE, turning a
hit into per-field `FormErrors` keyed by every column in the conflict.

**When**: Any form over a model carrying `unique_together`. This is the call §2.18b's
caveat sends you here for.

`pk_value` is what excludes the row being edited from its own conflict check. Pass the
current PK on update, and `None` on create.

**Verified by**: [`tests/cookbook_chapter07e_unique_together_validator.rs`](tests/cookbook_chapter07e_unique_together_validator.rs):
`validator_accepts_when_no_existing_pair`,
`validator_rejects_with_per_field_errors_on_create`, `validator_accepts_different_pair`,
`validator_excludes_own_row_on_update`.

* §7.95 `ModelFormFor::<T>::parse(&HashMap<String,String>)`: form-
  encoded payload → `(columns, values)` with per-field bound
  validation. Auto<T> PK and `auto_now_add` columns are skipped
  (DB fills them). → `modelform_parses_form_encoded_into_typed_values`
* §7.95 missing required fields aggregate into `FormErrors`, one
  entry per field. → `modelform_missing_required_fields_aggregate_errors`
* §7.96 `ModelFormFor::<T>::from_json(&serde_json::Value)`: JSON
  request body. Null values on `Option<T>` write explicit
  `SqlValue::Null`. → `modelform_from_json_parses_object`,
  `modelform_from_json_null_writes_explicit_null`
* §7.98 `min`/`max` bounds run at parse time. Out-of-range values
  land in `FormErrors` keyed by field. →
  `modelform_bound_violation_lands_in_form_errors`
* §7.99 `into_insert_query()` emits an `InsertQuery` against the
  model's table. → `modelform_into_insert_query_targets_model_table`

> **Note**: `ModelFormFor::parse` skips every auto-populated field
> (`auto_now_add` timestamps like `joined_at: Auto<DateTime<Utc>>` and
> `Auto<T>` primary keys, generated columns) and `into_insert_query` fills
> the timestamps and `default_uuid_v7` keys itself.
> Your form only has to carry the fields a user actually enters.

### 7.99b `#[derive(Serializer)]`: a JSON façade over a model

6 tests in `tests/cookbook_chapter07b_serializer.rs` exercise the
serializer derive against the cookbook's `Author` model. Run with
`cargo test --test cookbook_chapter07b_serializer`.

* `from_model` + `to_value` round-trip: every field maps from the
  model and lands in the JSON output. → `serializer_from_model_then_to_value_round_trip`
* `#[serializer(read_only)]`: excluded from `writable_fields()`,
  still appears in JSON output. → `read_only_field_omitted_from_writable_fields`
* `#[serializer(write_only)]`: excluded from JSON output, accepted
  on input. → `write_only_field_excluded_from_json_output`
* `#[serializer(source = "x")]`: renames the JSON key to a
  different model field. → `source_attribute_renames_json_key`
* `#[serializer(skip)]`: uses `Default::default()`, leaves the field
  in JSON but excludes it from `writable_fields()`. →
  `skip_field_uses_default_and_appears_in_json_unchanged`
* `many_to_value`: batches a `Vec<Model>` into a JSON array. →
  `many_to_value_batches_into_json_array`

**Beyond the core derive**, `#[derive(Serializer)]` also supports:

1. **Nested FK**: `#[serializer(nested)]` on a field whose type is
   itself a serializer and whose model source is a `ForeignKey<Parent>`
   emits the nesting glue. The FK must be loaded first (`.get(&pool)`
   or `.select_related(...)`).
   → `tests/cookbook_chapter07g_nested_serializer.rs`
2. **Computed fields**: `#[serializer(method = "fn_name")]` calls an
   inherent `fn(model: &T) -> FieldType` during `from_model`.
   → `tests/cookbook_chapter07f_serializer_method_and_validators.rs`
3. **ViewSet ↔ Serializer wiring**:
   `ViewSet::for_model(...).serializer::<S>()` runs list/detail output
   through the serializer instead of the bare model.
   → `tests/cookbook_chapter09b_viewset_serializer.rs`
4. **Collections (M2M / one-to-many)**:
   `#[serializer(many = ChildSerializer)]` emits a typed
   `set_<field>(&mut self, &[ChildModel])` setter; fetch the children
   (accessors are async), call the setter, then serialize.
   → `tests/cookbook_chapter07h_many_serializer.rs`
5. **Per-field validators**: `#[serializer(validate = "fn_name")]`
   runs a per-field validator, on top of model-level
   `min`/`max`/`max_length`.
   → `tests/cookbook_chapter07f_serializer_method_and_validators.rs`

## Chapter 8: Admin

Get an admin panel for your Rust models: lists with filters and search, edit forms and bulk actions, without writing HTML.

Two parts: in-process router smoke + a real-browser playwright session.

**What it looks like.** These are live captures of the auto-admin
served by the [`admin_demo`](../admin_demo) companion (a plain,
non-tenanted admin so the pages render without tenant host-routing,
see [screenshots/README.md](screenshots/README.md)). The same widgets
back the cookbook's own admin.

The model index groups every registered model by app and lists a
recent-actions log:

![Admin dashboard: models grouped by app, recent actions](screenshots/ch08-admin-dashboard.png)

A model's `admin(...)` block drives the list view: `list_display`
columns, a `list_filter` sidebar, `search_fields` with help text, bulk
actions, and pagination:

![Post list view: columns, filters, search, bulk actions, pagination](screenshots/ch08-post-list.png)

The detail page renders the record, an inline child table
(`register_admin_inline!`: the post's comments), and an audit trail
with a per-write JSON diff:

![Post detail: inline comments and audit trail](screenshots/ch08-post-edit.png)

### Part A: in-process smoke (no socket, no browser)

`tests/cookbook_chapter08_admin.rs` boots `admin::Builder::new(pool)
.build()` and hits routes via `tower::ServiceExt::oneshot`. 2 tests:

* §8.100 / 8.101 `admin_builder_serves_list_page_for_registered_model`:
  `GET /cookbook_author` returns 200 with the table name in the body.
* §8.103 `admin_create_form_renders_input_for_each_writable_field`:
  `GET /cookbook_author/new` returns 200; HTML contains `name="name"`,
  `name="email"`, `name="bio"`; does NOT contain `name="id"` (Auto<i64>
  PK is server-assigned and hidden from the create form).

Run: `DATABASE_URL=... cargo test --test cookbook_chapter08_admin -- --test-threads=1`.

### Part B/C: real-binary HTTP loop (Chapter 8b)

`tests/cookbook_chapter08b_browser_forms.rs` boots the actual
`cookbook_blog` binary against an isolated DB and drives the full
admin form + ViewSet flow over HTTP, the closest a Rust integration
test comes to a real browser session without playwright in the loop.
1 test:

* `admin_form_creates_then_viewset_isolates_per_tenant`:
  - migrate registry → create operator → create acme + globex →
    create alice/Tenant-pw-2026 on acme.
  - spawn `cookbook_blog` on `127.0.0.1:8867`.
  - `POST /login` as alice (acme tenant).
  - `POST /admin/cookbook_author` with `name=ada lovelace` etc.
  - `GET /api/authors` (acme) → returns `[{id:1, name:"ada lovelace"}]`.
  - `GET /api/authors` (globex) → returns `[]`.
  - `GET /api/authors` (apex `localhost`) → `404` (no tenant route).

Run: `DATABASE_URL=... cargo test --test cookbook_chapter08b_browser_forms -- --test-threads=1`.

> **Note**: the admin's create/edit handler skips auto-populated
> fields server-side: `auto_now_add` timestamps and `Auto<T>` PKs
> are filled by the database, so posting a new Author through the
> admin never asks for `joined_at`. (Same rule as `ModelForm::parse`
> in Chapter 7.)

### Part D: real-browser session (playwright MCP)

Reproducible by hand:

```sh
# Terminal 1 — fresh DB + boot
# Container-agnostic: talks to whatever DATABASE_URL points at. (An
# earlier revision shelled into `shop-postgres-1`, a container this
# repo never creates.)
psql "${DATABASE_URL:-postgres://rustango:rustango@localhost:5432/postgres}" \
  -c "CREATE DATABASE cookbook_browser_dev"
# One signing key for every command below.
export RUSTANGO_SESSION_SECRET="$(openssl rand -base64 32)"
DATABASE_URL=postgres://rustango:rustango@localhost:5432/cookbook_browser_dev \
RUSTANGO_APEX_DOMAIN=localhost \
RUSTANGO_BIND=127.0.0.1:8765 \
cargo run -- migrate
# `migrate` generates the framework's `system/migrations/` from the
# compiled models on first run and applies them (no `init-tenancy`
# step — the framework ships no hardcoded bootstrap migrations).
# (then `create-operator admin --password Letmein-admin-1`,
#  `create-tenant acme --display-name "Acme Inc" --host-pattern acme.localhost`,
#  `create-user acme alice --password Tenant-pw-2026 --superuser`,
#  finally `cargo run`)
```

Verified browser-side via playwright MCP:

* §8.0 `http://localhost:8765/login`: operator login form renders
  with username/password/Sign in. Logging in as `admin / Letmein-admin-1`
  lands on the operator console (sidebar nav: Home, Operators,
  Organizations).
* §8.0 `http://acme.localhost:8765/login`: tenant login form
  renders titled "Sign in to **acme**". Logging in as `alice /
  Tenant-pw-2026` lands on the tenant admin index showing every registered
  model split by app group: `apps` (the cookbook's blog/auth/etc.
  models), `contenttypes` (rustango_content_types), `tenancy`
  (rustango_users + friends).

**Caveat**: the tenant admin returns a JSON 500 (`relation
"cookbook_author" does not exist`) when a tenant-scoped model's table
isn't materialized in the tenant's schema. The cookbook's models live
in inventory but no `make-migrations` has been run for them, so the
admin lists them on the index then errors on browse; run
`migrate-tenants` first to materialize the tables.

### 8.112 `register_admin_inline!`: read-only inline display
**What**: Render N child rows under a parent's admin detail page,
keyed on a single FK column. Each row links into the child's admin
detail. Foundation for the editable variant in 8.113.

**Recipe**:

```rust
rustango::register_admin_inline!(
    parent = "blog_post",     // ModelSchema::table of the parent
    child  = "blog_comment",  // ModelSchema::table of the child
    fk     = "post_id",       // child column pointing back at the parent
    kind   = rustango::admin::InlineKind::Tabular,  // or Stacked
    label  = "Comments",
    fields = &["body", "created_at"],
);
```

The parent's `/admin/blog_post/<pk>` page renders a "Comments"
panel below the parent fields. Multiple inlines per parent are
supported; each registration produces a separate panel.

**Verified by**: `tests/admin_inlines_live.rs`.

### 8.113 `register_admin_inline!`: editable inlines + FormSet POST
**What**: Same registration shape as 8.112; rows on the **edit** page
become editable inputs. `extra` blank rows let the operator add new
children, each existing row gets a hidden PK + a `DELETE` checkbox.
On POST the handler dispatches per row: PK+DELETE → `delete_pool`;
PK → `update_pool` (FK column skipped, no reparenting); no PK +
non-empty → `insert_pool` with FK pinned to the parent.

```rust
rustango::register_admin_inline!(
    parent = "blog_post",
    child  = "blog_comment",
    fk     = "post_id",
    extra  = 2,                 // two blank rows for adding new children
    max_num = Some(20),         // upper bound (rendered to mgmt form)
);
```

The full management-form shape is rendered: `<prefix>-TOTAL_FORMS`,
`<prefix>-INITIAL_FORMS`, `<prefix>-MAX_NUM_FORMS`, prefix-mangled
`<prefix>-N-<field>` inputs.

**Verified by**: `tests/admin_inlines_edit_live.rs`.

### 8.114 `register_admin_inline_generic!`: generic admin inlines
**What**: Generic variant of 8.112/8.113. Keys on a
`(content_type_id, object_pk)` pair instead of a single FK column, so
one inline serves children that can hang off any parent model.

**Recipe**:

```rust
rustango::register_admin_inline_generic!(
    parent = "blog_post",
    child  = "blog_tag",
    ct     = "content_type_id",  // child's CT column
    pk     = "object_pk",        // child's PK column
    kind   = rustango::admin::InlineKind::Tabular,
    label  = "Tags",
    fields = &["name"],
    extra  = 1,
);
```

The same `Tag` model can register inlines under multiple parents
(e.g. one under `blog_post`, another under `blog_article`). The
INSERT path pins BOTH polymorphic columns to the parent's CT id +
PK; UPDATE skips both columns so a malicious POST can't reparent a
row to a different parent.

**Verified by**: `tests/admin_inline_generic_live.rs` (read-only) +
`tests/admin_inline_generic_edit_live.rs` (editable + reparenting-
attack pin).

### 8.115 GFK `<select>` picker on the standalone create/edit form
**What**: When a model carries `#[rustango(generic_fk(...))]`, its
standalone `/admin/<table>/new` and `/admin/<table>/<pk>/edit`
pages render the `ct_column` as a `<select>` populated from
`rustango_content_types`. Each option is labeled
`<app_label>.<model_name>`; the row's current CT is pre-selected
on edit.

No extra wiring required. The picker is automatic when the schema
declares a `generic_fk`. Operators no longer have to memorize
integer CT ids.

**Verified by**: `tests/admin_gfk_picker_live.rs`.

### 8.116 Full GFK demo
The complete polymorphic-relations surface (declaration, accessor,
setter, list-view link, both inline variants, and the picker) is
exercised end-to-end in [`examples/gfk_demo`](../gfk_demo/). Run
locally with:

```sh
mkdir -p var
DATABASE_URL='sqlite:./var/gfk_demo.db?mode=rwc' \
  cargo run -p rustango --example gfk_demo \
  --features sqlite,admin,runserver
```

Visit `http://localhost:8080/` and click through:
- `/gfkdemo_post/1`: Tags + Comments inline panels (read-only display)
- `/gfkdemo_post/1/edit`: editable inlines with `extra` blank rows
- `/gfkdemo_tag`: list view with the `target` column as one clickable link
- `/gfkdemo_tag/new`: create form with the CT `<select>` picker

One sqlite file, no tenancy, ~150 LOC across `main.rs` + `models.rs` + `seed.rs`.

## Chapter 9b: Template views (class-based views)

Show database rows as HTML pages in Rust: list, detail, create, update and delete views with your own templates.

**Verified by**: [`tests/cookbook_chapter09c_template_views.rs`](tests/cookbook_chapter09c_template_views.rs):
`list_paginates_and_renders_search_context`, `detail_renders_object_context`,
`create_view_inserts_then_redirects_to_pk_url`, `delete_view_two_step_flow`. Note the
file is numbered **09c**, not 09b; `cookbook_chapter09b_viewset_serializer.rs` is a
different subject (Chapter 9's serializer marriage).

**API**: [`templates::views::ListView`](../../src/templates/views.rs),
[`templates::views::DetailView`](../../src/templates/views.rs),
[`templates::views::CreateView`](../../src/templates/views.rs),
[`templates::views::UpdateView`](../../src/templates/views.rs),
[`templates::views::DeleteView`](../../src/templates/views.rs).

The `template_views` module is the HTML-side sibling of `viewset`:
generic class-based views that build a Tera-rendered `axum::Router`
over any `#[derive(Model)]` schema. The full CRUD surface ships:
`ListView`, `DetailView`, `CreateView`, `UpdateView`, `DeleteView`.

```rust
use rustango::templates::views::{ListView, DetailView};
use std::sync::Arc;

let mut tera = rustango::templates::extensions::html_tera();
tera.add_raw_template("posts_list.html", r#"
    {% for post in object_list %}<h2>{{ post.title }}</h2>{% endfor %}
    {% if has_prev %}<a href="?page={{ page - 1 }}">prev</a>{% endif %}
    {% if has_next %}<a href="?page={{ page + 1 }}">next</a>{% endif %}
"#).unwrap();
tera.add_raw_template("posts_detail.html", r#"
    <h1>{{ object.title }}</h1>
"#).unwrap();
let tera = Arc::new(tera);

use rustango::templates::views::{CreateView, UpdateView, DeleteView};

let app = axum::Router::new()
    .merge(ListView::for_model(Post::SCHEMA).allow_anonymous()
        .page_size(20)
        .max_page_size(100)                         // cap for ?page_size= overrides
        .order_by("created_at", true)
        .filter_fields(&["author_id", "status"])    // ?author_id=42&status=published
        .search_fields(&["title", "body"])          // ?search=rustango → ILIKE %rustango%
        .ordering_fields(&["title", "created_at"])  // ?ordering=title / ?ordering=-created_at
        .router("/posts", tera.clone(), pool.clone()))
    .merge(DetailView::for_model(Post::SCHEMA).allow_anonymous()
        .router("/posts", tera.clone(), pool.clone()))
    .merge(CreateView::for_model(Post::SCHEMA, &["title", "slug", "body", "published"]).permissions_for_model()
        .success_url("/posts/{pk}/{slug}")  // any column from the new row
        .router("/posts", tera.clone(), pool.clone()))
    .merge(UpdateView::for_model(Post::SCHEMA, &["title", "slug", "body", "published"]).permissions_for_model()
        .success_url("/posts")
        .router("/posts", tera.clone(), pool.clone()))
    .merge(DeleteView::for_model(Post::SCHEMA).permissions_for_model()
        .success_url("/posts")
        .router("/posts", tera.clone(), pool.clone()));
```

The field list on `CreateView` / `UpdateView` is the write allow-list: a POST
sets only those columns.

Tera context (consistent across views so templates port cleanly):

| view | context vars |
|------|--------------|
| `ListView` | `object_list` (Vec of row-as-JSON), `page`, `page_size`, `total`, `total_pages`, `has_next`, `has_prev`, `filters` (Map), `search` (String), `ordering` (String: active spec or `""`), `next_page_url` / `prev_page_url` (Option<String>, query strings preserving filter/search/ordering across pagination) |
| `DetailView` | `object` (single row as JSON) |
| `CreateView` (GET) | `form: { fields, errors }`, `is_create=true`, `is_update=false` |
| `UpdateView` (GET) | `form: { fields, errors }`, `object`, `pk`, `is_create=false`, `is_update=true` |
| `DeleteView` (GET confirm) | `object` (single row as JSON) |

`form.fields` is a list of `{name, column, ty, required, max_length, value}`
records; branch on `ty` (`"string" | "i16" | "i32" | "i64" | "f32" |
"f64" | "bool" | "datetime" | "date" | "uuid" | "json"`) to pick
`<input type=…>` markup. The PK and `Auto<T>` columns are skipped
automatically (DB-assigned). Validation failures re-render the form
with `form.errors` populated and a 422 status code, preserving what
the user typed:

- **Required-missing**: empty value on a NOT NULL non-bool field
- **Type coercion**: `"abc"` submitted for an `i64` column
- **Bounds**: `max_length` exceeded on a string, `min`/`max`
  violated on an integer (uses `core::validate_value` so the
  error matches what the SQL layer would have caught on insert,
  but surfaced server-side without a round-trip)

Default template names are derived from the table:
`<table>_list.html` / `<table>_detail.html` / `<table>_form.html`
(shared by Create + Update) / `<table>_confirm_delete.html`. Override
via `.template("custom.html")`. Restrict columns rendered into the
context via `.fields(&["id", "title"])`.

`DeleteView` is two-step: `GET <prefix>/{pk}/delete` renders a
confirmation page (so the user can change their mind), `POST
<prefix>/{pk}/delete` executes the delete and 303s to `success_url`
(default `/`; typically the list URL).

CSRF protection: every form GET (`CreateView`, `UpdateView`,
`DeleteView`) stamps `csrf_token` into the Tera context and sets
the `rustango_csrf` cookie when missing, so templates can render:

```html
<form method="post">
  <input type="hidden" name="_csrf" value="{{ csrf_token }}">
  <!-- {% for field in form.fields %} … {% endfor %} -->
  <button type="submit">Save</button>
</form>
```

Every view router with a POST route checks the token itself: a POST
whose `_csrf` field does not match the cookie gets `403`.

### Bulk actions on `ListView`
Row checkboxes + an action `<select>` that applies the same
operation to every selected row. Opt in with
`.bulk_actions(true)`:

```rust,ignore
use rustango::templates::views::{BulkActionFn, ListView};
use std::sync::Arc;

let publish: BulkActionFn = Arc::new(|pool, pks| {
    let pool = pool.clone();
    let pks = pks.to_vec();
    Box::pin(async move {
        use rustango::sql::UpdaterPool as _;
        Post::objects()
            .filter("id__in", SqlValue::List(pks))
            .update()
            .set("status", "published")
            .execute(&pool)
            .await
            .map(drop)
            .map_err(|e| e.to_string())
    })
});

ListView::for_model(Post::SCHEMA).allow_anonymous()
    .bulk_actions(true)                              // built-in delete_selected
    .action("publish_selected", "Publish selected", publish)
    .router("/posts", tera, pool)
```

Template glue:

```html
<form method="post">
  <input type="hidden" name="_csrf" value="{{ csrf_token }}">
  <select name="action">
    {% for a in bulk_actions %}
      <option value="{{ a.name }}">{{ a.label }}</option>
    {% endfor %}
  </select>
  <button type="submit">Apply</button>

  {% for row in object_list %}
    <input type="checkbox" name="_selected_action" value="{{ row.id }}">
    {{ row.title }}
  {% endfor %}
</form>
```

Tenancy projects use `.tenant_action(name, label, handler)` (the
handler takes `&mut PgConnection` from `Tenant::conn()` instead of
a captured pool) and mount via `.tenant_router(...)` instead of
`.router(...)`. Mixing kinds (registering a `.action()` then
mounting via `.tenant_router()`) surfaces a clear runtime error
on dispatch.

#### FK display in list rows
Admin-shape lists usually want to show the FK target's name, not
its raw integer ID. Opt in with `.with_fk_display(true)`:

```rust,ignore
ListView::for_model(Post::SCHEMA).allow_anonymous()
    .with_fk_display(true)               // adds `<col>_display` siblings
    .router("/posts", tera, pool)
```

Each row's JSON now carries `<column>_display` for every FK on
the schema, resolved via a batch `SELECT pk, display FROM
<target> WHERE pk = ANY(...)` (one extra query per FK column per
page). Templates render the display value with a graceful
fallback:

```html
<td>{{ row.author_id_display | default(value=row.author_id) }}</td>
```

The `default(value=...)` keeps the template robust when the FK
target is unregistered, lacks a `display` field, or points at a
deleted row.

#### Confirmation step for destructive actions
`delete_selected` is a hard-to-undo operation; opt into an
interstitial confirmation page with `.with_delete_confirmation(true)`:

```rust,ignore
ListView::for_model(Post::SCHEMA).allow_anonymous()
    .bulk_actions(true)
    .with_delete_confirmation(true)        // two-step flow
    .router("/posts", tera, pool)
```

The first POST renders `<table>_confirm_bulk_delete.html` (override
via `.with_delete_confirmation_template("…")`) with `action`,
`pks`, `objects` (full row data), and `csrf_token` in the Tera
context. The confirm button submits the same form with
`confirmed=true` added; the handler then runs the DELETE and 303s
back to the list.

Custom actions registered via `.action(...)` are NOT gated by the
flag; only `delete_selected` is confirmed. Build your own
confirm-then-submit shape if a custom action needs it.

### Business validation: `.validator(...)` and `.form::<T>()`
Schema-level checks (`max_length`, `min`, `max`) ship for free.
Business validation (`min_length`, `regex`, custom validator fns,
cross-field checks) hooks in via two builder methods on
`CreateView` / `UpdateView`:

```rust,ignore
// Closure shape — no new types, just `data: &HashMap<String,String>`.
CreateView::for_model(Post::SCHEMA, &["title", "slug", "body", "published"]).permissions_for_model()
    .validator(|data| {
        let mut errs = rustango::forms::FormErrors::default();
        if data.get("title").map_or(true, |s| s.len() < 5) {
            errs.add("title", "must be at least 5 characters");
        }
        if errs.is_empty() { Ok(()) } else { Err(errs) }
    })
    .router("/posts", tera, pool)

// Typed Form — wires #[derive(Form)] validators automatically.
#[derive(rustango::Form)]
pub struct PostForm {
    #[form(min_length = 5)] title: String,
    #[form(min_length = 1)] body: String,
}
CreateView::for_model(Post::SCHEMA, &["title", "slug", "body", "published"]).permissions_for_model()
    .form::<PostForm>()
    .router("/posts", tera, pool)
```

Both work the same on `tenant_router(...)`. Errors merge with the
schema-level error map via `"; "` joining; non-field errors land
under `form.errors.__all__` for top-of-form rendering.

### Tenancy projects: `tenant_router(...)`

For multi-tenant projects (subdomain / schema / per-tenant database)
every CBV ships a `tenant_router(prefix, tera)` variant that drops
the `pool` argument. Each request resolves its own connection via
the [`crate::tenancy::extractors::Tenant`] extractor instead of capturing a
single pool at mount time. Mirrors `viewset::ViewSet::tenant_router`.

```rust
use rustango::templates::views::{ListView, DetailView, CreateView, UpdateView, DeleteView};

let app = axum::Router::new()
    .merge(ListView::for_model(Post::SCHEMA).allow_anonymous()
        .page_size(20)
        .tenant_router("/posts", tera.clone()))    // no pool!
    .merge(DetailView::for_model(Post::SCHEMA).allow_anonymous()
        .tenant_router("/posts", tera.clone()))
    .merge(CreateView::for_model(Post::SCHEMA, &["title", "slug", "body", "published"]).permissions_for_model()
        .success_url("/posts")
        .tenant_router("/posts", tera.clone()))
    .merge(UpdateView::for_model(Post::SCHEMA, &["title", "slug", "body", "published"]).permissions_for_model()
        .success_url("/posts")
        .tenant_router("/posts", tera.clone()))
    .merge(DeleteView::for_model(Post::SCHEMA).permissions_for_model()
        .success_url("/posts")
        .tenant_router("/posts", tera));
```

Every other knob (template name, page size, ordering, fields,
success_url) carries through unchanged. The Tera context shape is
identical between `router` and `tenant_router` so templates port
across without edits. Available behind the combined `template_views`
+ `tenancy` features.

---

## Chapter 9: ViewSets / REST APIs / OpenAPI

Build a REST API from a Rust struct: list, create, update and delete with filters, pages and an OpenAPI description.

4 live tests against `ViewSet::for_model(...).router(...)` mounted
in-process. Run with
`DATABASE_URL=... cargo test --test cookbook_chapter09_viewsets -- --test-threads=1`.

* §9.112 / 9.113: `GET /authors` returns paginated list payload;
  `POST /authors` with JSON body creates a row and returns the
  serialized object with the assigned id.
  → `viewset_list_create_round_trip`
* §9.113: `GET /authors/{id}` returns the single object;
  `PUT /authors/{id}` updates it; `DELETE /authors/{id}` removes it
  and a subsequent GET 404s. → `viewset_retrieve_returns_single_object_by_pk`,
  `viewset_update_then_destroy`
* §9.115: `?name=bob` query param narrows the list to matching rows
  when `filter_fields(&["name", ...])` is configured.
  → `viewset_filter_query_param_narrows_list`

The ViewSet builder also exposes `.search_fields` (?search=…),
`.ordering` (default ORDER BY), `.page_size`, `.cursor_pagination`,
`.pagination(PaginationStyle)`, and `.permissions_for_model::<T>()`
(which derives the four `{app}.{action}_{model}` codenames from the
model; Chapter 6 §6.78 / 6.79 covers `permissions::codename_for::<T>`,
the same derivation used one call at a time). All exercised
live in rustango's own viewset / order_by_annotate_live tests.

## Chapter 9d: `tenant_router` for tenancy projects

Build a REST API for a multi-tenant Rust app: one router serves every tenant, and each request sees only its own data.
5 live tests against `ViewSet::for_model(...).tenant_router(...)`
mounted under a real `TenantContext` extension with header-based
tenant resolution. Run with
`DATABASE_URL=... cargo test --test cookbook_chapter09d_viewset_tenant_router -- --test-threads=1`.

* §9.116: paginated list against the per-request tenant connection.
  → `tenant_router_lists_paginated_payload`
* §9.116: `?search=…` ILIKE narrowing matches `count` to results
  (the paginated `count` reflects the search filter, not the whole table).
  → `tenant_router_search_param_narrows_count_and_results`
* §9.116: `?{field}=…` exact filter via `filter_fields`.
  → `tenant_router_filter_param_exact_match`
* §9.116: full CRUD round-trip (POST → GET → PUT → DELETE → GET 404).
  → `tenant_router_full_crud_round_trip`
* §9.116: missing `x-org` header → 404 from the `Tenant`
  extractor before any SQL runs.
  → `tenant_router_missing_header_yields_404_not_500`

### Why a separate router builder

`router(prefix, pool)` bakes a single pool at mount time: fine for
single-tenant projects, broken for multi-tenant ones. Schema-mode
tenants share the registry pool but rely on a per-checkout `SET
search_path`, and database-mode tenants live in entirely separate
Postgres databases. Mounting a normal ViewSet against `&pool` from
inside a tenant project hits the wrong schema/database on every
request.

`tenant_router(prefix)` solves this by resolving the connection per
request via the `Tenant` extractor:

```rust,ignore
// The field list is required: the only fields the API renders and writes.
let posts_router = ViewSet::for_model(Post::SCHEMA, &["id", "title", "body", "published_at"])
    .filter_fields(&["author_id"])
    .search_fields(&["title", "body"])
    .ordering(&[("published_at", true)])
    .page_size(20)
    .permissions_for_model::<Post>()
    .tenant_router("/api/posts");        // no pool!

axum::Router::new().merge(posts_router)
```

Every builder knob that works for `router(...)` works identically for
`tenant_router(...)`, including permissions (the `has_perm` check
runs against the same per-request connection, with no second pool
acquire).

## Chapter 9e: Searching with the HTTP `QUERY` method (RFC 10008)

Send a long search in a request body and still keep it safe to repeat: one Rust handler for both `GET` and `QUERY`.

3 tests, **no DB**: one product-search handler serving both `GET` and
`QUERY` from the same code. Run with
`cargo test --test cookbook_chapter09e_query_search`.

`QUERY` is the "safe GET with a body": safe + idempotent like `GET`, but
the search criteria travel in the request body, so a search too big or
too structured for a querystring (long filter lists, arrays, nested
criteria) doesn't have to masquerade as a `POST`. Two pieces combine:
`QueryRouterExt::query` routes `QUERY` alongside `GET` on one path, and
the `Params<T>` extractor reads `T` from the querystring on `GET` and
from the body on `QUERY`.

```rust,ignore
use rustango::http::params::Params;
use rustango::http::query_string::QueryRouterExt;
use axum::routing::get;

async fn search(Params(q): Params<ProductQuery>) -> Json<Value> { /* filter */ }

Router::new().route("/products", get(search).query(search));
```

* §9.119: `GET /products?q=cable&max_price=15` and the same criteria in
  a urlencoded `QUERY` body return identical results.
  → `get_and_query_urlencoded_agree`
* §9.119: a `QUERY` JSON body carries a real array (`{"tags":["usb","hdmi"]}`),
  awkward in a querystring, natural in a body. → `query_json_body_matches_multiple_tags`
* §9.119: an empty `QUERY` body returns the whole catalog.
  → `empty_query_returns_everything`

See the [QUERY method guide](../../../../docs/query-method.md) for the
full framework surface (routing, CSRF/CORS, caching, ViewSet `query`
action, OpenAPI 3.2).

## Chapter 10: Templates + static

Render HTML templates and serve static files from a Rust web app: safe escaping, shared layouts, and CSS, JS and images.

3 tests on the Tera template surface that the admin (Chapter 8) +
operator console use. No DB needed.
Run with `cargo test --test cookbook_chapter10_templates`.

```console
$ cargo test --test cookbook_chapter10_templates
test result: ok. 3 passed; 0 failed; 0 ignored
```

* §10.119 `tera::Tera::default() + add_raw_template + render(name, ctx)`
  → `tera_template_renders_with_context`
* §10.119 `t.autoescape_on(vec!["html"])`: HTML special chars in
  context get escaped. → `tera_template_autoescapes_html`
* §10.122 `{% extends %} + {% block %}` template inheritance: child
  blocks override parent fallbacks. → `tera_extends_inherits_blocks_from_base`

The `render_generic_fk_link` helper (§10.121) is exercised live in
Chapter 2's `generic_fk_schema_and_content_type_lookup`.

### Auto-mounting `/static`: no boilerplate
Same builder shape as `with_health()`:

```rust,ignore
rustango::manage::Cli::new()
    .api(urls::api())
    .with_static("/static", "./assets")        // CSS, JS, images
    .with_uploads("/uploads", "./var/uploads") // user uploads: HTML/SVG download
    .run().await
```

Repeating `with_static` mounts more than one directory. Mount order is
preserved: the first registered prefix is checked first when paths
overlap. Defaults from `StaticFiles::new` apply: `Cache-Control:
public, max-age=3600`, dotfiles 404, symlink escapes blocked, traversal
rejected.

For finer control (immutable hash-named bundles, `.well-known`
whitelisting), keep mounting `static_router` directly on your own
router and skip the shortcut.

### Auto-mounting CSRF: for hand-written form handlers
The `template_views` routers check the token themselves. Your own
form-posting handlers need the layer on the API router:

```rust,ignore
rustango::manage::Cli::new()
    .api(urls::api())
    .with_csrf()                                // default config
    .run().await

// Or with overrides for production HTTPS / cross-framework hosting:
rustango::manage::Cli::new()
    .api(urls::api())
    .with_csrf_config(rustango::forms::csrf::CsrfConfig {
        secure: true,
        ..Default::default()
    })
    .run().await
```

Pure JSON APIs that authenticate via `Authorization: Bearer ...`
don't need this; `with_csrf()` is opt-in for that reason.

## Chapter 11: Async / IO / extensions

Use the parts around your Rust web app: a cache, signed webhooks, links that expire, and jobs that run on a timer.

7 tests on the most-used extension surfaces. No DB / network needed.
Run with `cargo test --test cookbook_chapter11_extensions`.

```console
$ cargo test --test cookbook_chapter11_extensions
test result: ok. 7 passed; 0 failed; 0 ignored
```

* §11.135 `cache::get_or_set(&dyn Cache, key, factory, ttl)`:
  loader runs once; subsequent reads hit the cached value.
  → `cache_get_or_set_memoizes_loader`,
  `cache_set_get_json_round_trips`
* §11.128 `webhook::sign(format, secret, body)` +
  `verify_signature(...)` round-trip. `HexSha256` produces a raw hex
  digest; `HexSha256WithPrefix` produces GitHub's `sha256=<hex>`
  shape; `Base64Sha256` for Stripe-style headers.
  → `webhook_sign_then_verify_round_trip`,
  `webhook_github_prefix_format`
* §11.92 `signed_url::sign[_at](url, secret, ttl|None)` +
  `verify[_at](signed, secret[, now_secs])` for one-time / time-bounded
  URLs. → `signed_url_sign_then_verify_at_respects_expiry`,
  `signed_url_no_expiry_always_verifies`
* §11.126 `Scheduler::new().every(name, period, job).start()` runs
  jobs at the given period; `Handle::shutdown()` stops further fires.
  → `scheduler_every_fires_periodic_job`

**Also available in the framework** (no dedicated cookbook recipe yet,
but each has live tests under `rustango/tests`): the WebSocket hub and
SSE, the background jobs queue, the retrying HTTP client, email
backends, filesystem + S3 storage, media uploads, notifications,
signals (wiring receivers to model save/delete events), compression
middleware, and CSP-nonce injection.

## Chapter 12: Tri-dialect + cross-cutting

Run the same Rust models on MySQL: one connection pool type and one ORM for PostgreSQL, MySQL and SQLite.

3 live tests against a docker MySQL 8.0 container, exercising the
same cookbook model that PG tests use through the dialect-agnostic
`Pool` + `save` / `fetch` ORM API. Run with:

```sh
docker run -d --name rustango-mysql \
  -e MYSQL_ROOT_PASSWORD=rustango -e MYSQL_DATABASE=cookbook_blog_my \
  -e MYSQL_USER=rustango -e MYSQL_PASSWORD=rustango \
  -p 3406:3306 mysql:8.0

MYSQL_TEST_URL=mysql://rustango:rustango@127.0.0.1:3406/cookbook_blog_my \
  cargo test --test cookbook_chapter12_bidialect
```

The same model code that runs on Postgres round-trips on MySQL:

```console
$ MYSQL_TEST_URL=mysql://…/cookbook_blog_my \
    cargo test --test cookbook_chapter12_bidialect

running 3 tests
test cookbook_rating_round_trips_against_mysql ... ok
test mysql_multi_auto_inserts_then_refetches_for_remaining_fields ... ok
test mysql_decodes_multi_row_select ... ok
test result: ok. 3 passed; 0 failed; 0 ignored
```

* §12.140 / §12.141: `Rating` model save + fetch + multi-row decode
  via `Pool::Mysql` and `save` / `fetch`. Exercises
  AUTO_INCREMENT for `Auto<i64>`, BIGINT round-trip, and per-backend
  trait dispatch.
  → `cookbook_rating_round_trips_against_mysql`,
  `mysql_decodes_multi_row_select`

**Dialect note: multi-`Auto` models on MySQL**: the cookbook's
`Author` has two `Auto<T>` columns (`id: Auto<i64>` PK + `joined_at:
Auto<DateTime>` from `auto_now_add`). Postgres fills both in one
`INSERT ... RETURNING`; MySQL has only single-column
`LAST_INSERT_ID()`, so `save` fills the PK and leaves the other
`Auto` fields `Unset`. Re-fetch the row by PK to materialize the
DB-defaulted timestamp, the usual move whenever you need a
server-set value right after the save.
(This succeeds on both backends.)

---

## Chapter 13: SQLite backend

Run a Rust web app on SQLite, with no database server to install: the same models, queries and migrations in one file.

SQLite is a third dialect alongside Postgres and MySQL. Same `Pool`
enum, same ORM surface; the macro emits `FromRow<SqliteRow>` +
`LoadRelatedSqlite` + a SQLite arm in `AssignAutoPkPool` so every
existing model with an `Auto<T>` PK or `ForeignKey<T>` works against
`Pool::Sqlite` with no change to the model itself, only a flip of the
rustango feature set.

Cookbook-grade smoke test for the dialect lives at
[crates/rustango/examples/sqlite_orm_demo.rs](../sqlite_orm_demo.rs),
a single-file, runnable example that bootstraps an in-memory DB
and exercises 12 ORM features end-to-end. No docker, no env vars,
no setup:

```sh
PATH="$HOME/.cargo/bin:$PATH" \
  cargo run -p rustango --example sqlite_orm_demo --features sqlite
```

### 13.151 `Pool::connect("sqlite::memory:")`: opening an in-memory pool

What:        Construct a `Pool::Sqlite` from a sqlite URL.
When:        Anywhere a `Pool` works: tests, dev bootstrap, CLI
             tools, embedded systems where shipping a sqlx
             postgres binary is awkward.
API:         [`crates/rustango/src/sql/pool.rs`](../../src/sql/pool.rs)
Recipe:
```rust,ignore
let pool = rustango::sql::Pool::connect("sqlite::memory:").await?;
assert_eq!(pool.backend_name(), "sqlite");
```
Accepted URL forms (sqlx-sqlite):
- `sqlite::memory:`: anonymous in-memory DB
- `sqlite:./relative.db` / `sqlite:///abs/path.db`: file-backed
- `sqlite:?mode=memory&cache=shared`: query-string options
Verified by:  [`tests/sqlite_live.rs`](../../tests/sqlite_live.rs)
              `pool_connect_sqlite_in_memory`

### 13.152 Auto<T> PK round-trip via `INSERT … RETURNING`

What:        SQLite ≥ 3.35 supports `INSERT … RETURNING <cols>` with
             the same shape as Postgres. The macro emits
             `__rustango_assign_from_sqlite_row` mirroring the PG
             arm; `insert` populates every `Auto<T>` field
             from the returned row in one round trip.
API:         [`crates/rustango/src/sql/backend.rs`](../../src/sql/backend.rs)
Recipe:
```rust,ignore
let mut alice = Author { id: Auto::Unset, name: "Alice".into(), age: 32 };
alice.insert(&pool).await?;
assert!(alice.id.is_set());  // populated from RETURNING
```
Verified by:  [`tests/sqlite_live.rs`](../../tests/sqlite_live.rs)
              `auto_pk_insert_pool_round_trips`

### 13.153 Bi-dialect `_pool` ORM API on SQLite

Every `_pool` executor function has a SQLite arm now. The
[`sqlite_orm_demo`](../sqlite_orm_demo.rs) example exercises:

| Feature                       | API                                          |
|-------------------------------|----------------------------------------------|
| `INSERT … RETURNING`          | `Model::insert`                              |
| `UPDATE` single row           | `Model::save`                                |
| `DELETE` single row           | `Model::delete`                              |
| `SELECT *`                    | `QuerySet::fetch` (`FetcherPool`)            |
| `SELECT COUNT(*)`             | `QuerySet::count` (`CounterPool`)            |
| `WHERE col <op> v`            | `QuerySet::filter` (Eq/Gt/In/Like/ILike/Between) |
| `ORDER BY` / `LIMIT`/ `OFFSET`| `QuerySet::order_by/limit/offset`            |
| `INSERT …, …, …` batch        | `bulk_insert_pool(&BulkInsertQuery, &pool)`  |
| FK join (`select_related`)    | `QuerySet::select_related` (`LoadRelatedSqlite`) |
| Parents + children prefetch   | `fetch_with_prefetch`                   |
| Filtered/ordered prefetch     | `fetch_with_prefetch_filtered` (prefetch a narrowed child set) |
| `BEGIN` / `COMMIT`            | `transaction_pool` → `TxConn::Sqlite(tx)`    |
| `GROUP BY` + `MIN/MAX/AVG/SUM/COUNT` | `QuerySet::aggregate().compile()` + `fetch_aggregate_pool` |
| Raw SQL (typed)               | `raw_query_pool::<T>(sql, binds, &pool)`     |
| Raw SQL (rows affected)       | `raw_execute_pool(sql, binds, &pool)`        |

> **Tip**: for a table-wide *scalar* aggregate (one row, `MIN(age)` over
> the whole table) call `.values(&[])` before `.annotate(...)`.
> `.annotate(...)` on its own groups by every model column, giving you
> each row plus a derived aggregate instead.

### 13.154 ILIKE → `LOWER(col) LIKE LOWER(?)` translation

What:        SQLite has no native `ILIKE`. The dialect rewrites
             `Op::ILike` to `LOWER(col) LIKE LOWER(?)` so the same
             cookbook recipes that ship Postgres-flavored
             case-insensitive matching work unchanged on SQLite.
API:         [`crates/rustango/src/sql/sqlite.rs`](../../src/sql/sqlite.rs)
Recipe:
```rust,ignore
Post::objects()
    .filter_op("title", Op::ILike, "%hello%")
    .fetch(&pool).await?;  // emits: WHERE LOWER(title) LIKE LOWER(?)
```

### 13.155 SQLite-specific gotchas the demo had to dance around

Three frictions surface when running on SQLite:

1. **No `ALTER TABLE … ADD CONSTRAINT FOREIGN KEY`.** SQLite only
   accepts FK constraints declared inline at CREATE TABLE time.
   `ddl::create_constraints_sql_with_dialect` emits ALTER-style
   SQL that PG/MySQL accept; for SQLite the demo skips this loop.
   FK referential integrity is enforced anyway by manual ordering
   (insert parents before children) when `PRAGMA foreign_keys = ON`
   is off (the sqlx-sqlite default).

2. **`sqlite_*` table names are reserved.** SQLite treats any
   identifier starting with `sqlite_` as internal-use only. The
   first attempt at the live test used `sqlite_live_users` and
   hit `object name reserved for internal use`. Stick to neutral
   prefixes (`live_users_sqlite`, `demo_…`).

3. **No advisory-lock primitive.** PG has `pg_advisory_lock`,
   MySQL has `GET_LOCK`, SQLite has nothing comparable. The
   migrate runner's `with_migrate_lock_pool` is a no-op on SQLite,
   adequate because SQLite's single-writer file-lock semantics
   already serialize concurrent migrations.

### 13.156 In-memory SQLite as a unit-test database

What:        Anonymous `sqlite::memory:` is the fastest way to spin
             up a real DB inside a `#[tokio::test]`, sub-millisecond
             pool open, no docker, no port conflicts, parallel
             tests get isolated DBs by default. Pin
             `max_connections = 1` if you want one DB per pool
             (default sqlx behavior would open multiple anonymous
             DBs as connections come up).
API:         `rustango::sql::SqlitePoolOptions::new().max_connections(1).connect("sqlite::memory:")`
Recipe (cookbook test pattern):
```rust,ignore
async fn fresh_pool() -> Pool {
    let sqlite = rustango::sql::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:").await.unwrap();
    let pool: Pool = sqlite.into();
    let dialect = pool.dialect();
    let sql = ddl::create_table_sql_with_dialect(dialect, MyModel::SCHEMA);
    raw_execute_pool(&sql, vec![], &pool).await.unwrap();
    pool
}
```
Verified by:  [`tests/sqlite_live.rs`](../../tests/sqlite_live.rs):
              5 live tests using exactly this harness.

### 13.157 `AppBuilder::from_env()`: bootstrap the app on SQLite

What:        Single-pool bi-dialect builder. Reads `DATABASE_URL`,
             constructs a `Pool` (sqlite / postgres / mysql), runs
             your model schemas as `CREATE TABLE IF NOT EXISTS`,
             mounts an axum router, serves. The multi-tenant
             `Builder` is `PgPool`-bound; this is the non-tenancy
             alternative.
When:        You want the rustango framework to bootstrap your app
             on SQLite (or any backend) without rolling your own
             axum + pool wiring.
API:         [`crates/rustango/src/server/app.rs`](../../src/server/app.rs):
             gated on the `runserver` feature (in defaults).
Recipe (full app, runs and serves):
```rust,ignore
use std::sync::Arc;
use axum::{routing::get, Extension, Json, Router};
use rustango::core::Model as _;
use rustango::server::AppBuilder;
use rustango::sql::{Auto, FetcherPool, Pool};
use rustango::Model;

#[derive(Model, Debug, Clone, serde::Serialize)]
#[rustango(table = "demo_user")]
pub struct User {
    #[rustango(primary_key)] pub id: Auto<i64>,
    #[rustango(max_length = 80)] pub name: String,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    AppBuilder::from_env().await?       // reads DATABASE_URL
        .bootstrap(&[User::SCHEMA]).await?  // CREATE TABLE IF NOT EXISTS
        .api(Router::new().route("/users", get(list_users)))
        .serve("127.0.0.1:8080").await
}

async fn list_users(Extension(pool): Extension<Arc<Pool>>) -> Json<Vec<User>> {
    Json(User::objects().fetch(&pool).await.unwrap())
}
```
Run:
```sh
DATABASE_URL='sqlite:./var/app.db?mode=rwc' \
  cargo run --features sqlite,runserver
# Switch backends without touching code:
DATABASE_URL='postgres://…' cargo run --features postgres,runserver
DATABASE_URL='mysql://…'    cargo run --features mysql,runserver
```
Verified by:  [`examples/sqlite_app_demo.rs`](../sqlite_app_demo.rs) +
              `cargo test --features tenancy,sqlite --lib server::app`

What `AppBuilder` does NOT include (compared to the multi-tenant
`Builder`): operator console, tenant admin, tenant resolver chain,
session middleware. For a multi-tenant app on any of the three
backends, use `server::Builder::from_pool` with a registry pool instead.

The pool is injected as `Extension<Arc<Pool>>` into every request,
so handlers extract it directly, no per-app `with_state(...)`
ceremony.

### 13.158 `AppBuilder::from_pool`: inject any `Pool`

When `from_env` is too rigid (custom `SqlitePoolOptions`,
`max_connections(1)` for in-memory tests, dependency injection in
tests):

```rust,ignore
let sqlx_pool = rustango::sql::SqlitePoolOptions::new()
    .max_connections(1).connect("sqlite::memory:").await?;
let pool: rustango::sql::Pool = sqlx_pool.into();
let app = AppBuilder::from_pool(pool).bootstrap(&[…]).await?;
```

### 13.159 Building rustango with the `sqlite` feature

Add `features = ["sqlite"]` to your `Cargo.toml` rustango dep, or
combine with the existing dialect features:

```toml
[dependencies]
rustango = { version = "0.99", features = ["sqlite"] }
# or both at once:
rustango = { version = "0.99", features = ["postgres", "sqlite"] }
```

The macro emits per-backend trait impls only when the feature is
on: `MaybeSqliteFromRow` / `MaybeSqliteLoadRelated` are blanket-
implemented for every `T` when `sqlite` is off, so existing
PG-only consumers compile unchanged. Verified by the macro
hygiene regression test:
[`tests/macro_no_backend_cfg.rs`](../../tests/macro_no_backend_cfg.rs).

---

## Chapter 14: Doing less work

This chapter collects the shortcuts that collapse a multi-step setup
or config write into a single call. Each recipe below maps a 4–5 step
chain to one line.

### 14.1 `manage inspectdb`: adopt rustango against an existing DB

> Does the table change, or is it made by your users at run time? Then skip the
> generated structs and use a **dynamic model** (`DynModel::reflect`, in the
> crate `rustango-dynmodels`): see [Runtime models](../../../../docs/runtime-models.md).

**What**: Connects to `DATABASE_URL`, walks `information_schema`,
emits `#[derive(Model)]` source for every base table. Pipes to a
file the user reviews + edits.

**When**: You have an existing Postgres schema (legacy app,
hand-rolled migrations from another framework, prod DB you want
to read into a new admin) and don't want to retype every model
by hand.

**API**: [`migrate::inspectdb`](../../src/migrate/inspectdb.rs).

```sh
# Every public-schema table to stdout
cargo run -- inspectdb

# Single table
cargo run -- inspectdb --table users

# Different schema
cargo run -- inspectdb --schema reporting

# Pipe to a reviewable file
cargo run -- inspectdb > src/legacy/models.rs
```

**Coverage**: PRIMARY KEY → `primary_key`; SERIAL/IDENTITY →
`Auto<T>`; NOT NULL → required, nullable → `Option<T>`;
`varchar(N)` → `max_length = N`; FK references → `fk = "..."`;
DEFAULT values echoed (typecast suffix stripped).

**Verified by**: `tests/inspectdb_live.rs`: full Author/Post
fixture round-trip, FK + uuid + jsonb, unknown-schema friendly
empty comment.

---

### 14.2 `manage wizard`: interactive one-call setup
**What**: Five opt-in prompts: scaffold app → init tenancy →
migrate registry → create operator → create tenant + first
superuser. Each step is `[Y/n]`-skippable. Defaults echoed
in the prompt; pressing Enter accepts.

**When**: First-run setup. Replaces the chain new tenancy users
otherwise have to learn (`migrate-registry` → `create-operator`
→ `create-tenant` → `create-superuser`).

**API**: [`tenancy::manage::wizard`](../../src/tenancy/manage/wizard.rs).

```sh
$ cargo run -- wizard         # alias: cargo run -- init

rustango wizard — interactive setup
===================================
Scaffold a new app? [Y/n]
  App name (default: blog): blog
Initialize tenancy? [Y/n]
Apply registry migrations now? [Y/n]
Create an operator account? [Y/n]
  Operator username (default: admin): admin
  Operator password: Hunter2-op-pw
Create a tenant? [Y/n]
  Tenant slug (default: acme): acme
  ...
```

**Verified by**: 4 unit tests on the prompt helpers (with
`Cursor`-injected input) + `tests/wizard_live.rs` for the
dispatcher wiring.

---

### 14.3 HTML CBV: bulk actions + delete-confirmation + FK display

`template_views::ListView` has three admin-grade flags. They stack:

```rust,ignore
use rustango::templates::views::{DeleteView, ListView};

ListView::for_model(Item::SCHEMA).allow_anonymous()
    .bulk_actions(true)                    // built-in delete_selected
    .with_delete_confirmation(true)        // two-step confirm before bulk DELETE
    .with_fk_display(true)                 // FK columns auto-resolve to display
    .tenant_router("/items", tera.clone())
```

#### `bulk_actions(true)` + `tenant_action(...)`

Mounts `POST <prefix>` alongside the GET list. Built-in
`delete_selected` handler always available; user actions stack
via `.tenant_action("publish_selected", "Publish", handler)`.
Form posts `action=<name>` + repeated `_selected_action=<pk>`
fields.

**Template shape** (the form lives inside the list page):

```html
<form method="post" action="/items">
  <input type="hidden" name="_csrf" value="{{ csrf_token }}">
  <select name="action">
    {% for a in bulk_actions %}
    <option value="{{ a.name }}">{{ a.label }}</option>
    {% endfor %}
  </select>
  {% for row in object_list %}
    <input type="checkbox" name="_selected_action" value="{{ row.id }}">
  {% endfor %}
  <button>Apply</button>
</form>
```

> **Note**: `handle_list` / `handle_list_tenant` stamp the CSRF token
> into the Tera context, so the bulk-action form carries a valid
> `_csrf` and POSTs aren't rejected under CSRF-protected setups.
> Verified by
> `tests/template_views_bulk_actions_live::list_get_stamps_csrf_token_into_context`.

#### `with_delete_confirmation(true)`: bulk-confirm page

When on, the first POST with `action=delete_selected` renders
`<table>_confirm_bulk_delete.html` instead of running the
DELETE. Context: `pks` (list of strings), `objects` (full row
data so the template can show *what* will be deleted),
`csrf_token`. The confirm form re-submits with `confirmed=true`
which short-circuits the render and runs the DELETE → 303 to
the list.

#### `with_fk_display(true)`: resolve FK ints to display

For every FK column on the schema, runs one batched
`SELECT pk, <display_field> FROM <target> WHERE pk = ANY(...)`
per page and stamps `<column>_display` into each row's JSON.
Templates then render:

```html
<td>{{ row.region_id_display | default(value=row.region_id) }}</td>
```

→ shows `"americas"` instead of `1`.

**Verified by**: 6 live tests in
`tests/template_views_bulk_actions_live.rs` (built-in delete +
custom action + 303 redirect + 400 on empty-selection +
confirm-page renders).

---

### 14.4 Admin pager `SELECT COUNT(*)` skip
**What**: On tables in the millions of rows, the admin's
`SELECT COUNT(*) FROM <table> WHERE <filters>` runs every page
render and takes seconds even with indexes. Two opt-outs:

```rust,ignore
admin::Builder::new(pool)
    .skip_count_for(["audit_log", "events"])  // per-table opt-in
    .build()
```

Or per-request: `?count=skip` (also `0` / `false` / `no`) on
any list URL. Pager renders "Page N" + prev/next driven by
has-next-page detection (we fetch `page_size + 1` and trim).

**API**: [`admin::Builder::skip_count_for`](../../src/admin/urls.rs).

---

### 14.5 Settings-driven logging
**What**: `Cli::with_logging()` drives `tracing-subscriber`
from a `[logging]` TOML section.

```toml
# config/dev_settings.toml
[logging]
level = "info,sqlx=warn"
format = "pretty"
with_line_numbers = true

# config/prod_settings.toml
[logging]
level = "info"
format = "json"
file_dir = "/var/log/myapp"
file_prefix = "app"
file_rotation = "daily"
```

```rust,ignore
rustango::manage::Cli::new()
    .with_settings_from_env()
    .with_logging()
    .api(urls::api())
    .run().await
```

`access_log` middleware emits per-request lines like
`method=GET path=/items status=200 duration_ms=43 ip=192.168.65.1`.

The client IP is captured via `ConnectInfo`; both `manage.rs` and
`server/builder.rs` serve with
`into_make_service_with_connect_info::<SocketAddr>()`, so the access
log records the real peer address rather than `"-"`.

For projects behind a reverse proxy:
```rust,ignore
AccessLogLayer::default().use_real_ip(true)
```
logs the `TrustedRealIp` that `RealIpLayer::trust_proxies` resolved,
else ConnectInfo. Raw forwarding headers are never read: a direct
client can forge them.

**API**: [`config::LoggingSettings`](../../src/config/sections.rs),
[`logging::Setup::from_settings`](../../src/logging.rs),
[`access_log::AccessLogLayer::use_real_ip`](../../src/middleware/access_log.rs).

---

### 14.6 `make:viewset` auto-detects tenancy
**What**: `cargo run -- make:viewset Foo --model Bar` reads the
project's `Cargo.toml`. If the `tenancy` feature is enabled on
the `rustango` dep, emits a `tenant_router(...)` scaffold;
otherwise the static-pool `#[derive(ViewSet)]` shape. Override
with `--no-tenant`.

```text
$ cargo run -- make:viewset NewProductViewSet --model Product
make:viewset: auto-detected tenancy mode from Cargo.toml (pass `--no-tenant` to override)
wrote src/new_product_view_set.rs
  add `pub mod new_product_view_set;` to src/lib.rs
  answers at /api/product after you mount it as the end of the file shows
```

---

### 14.7 Other niceties worth knowing

- `Cli::with_welcome()` skips (with a `tracing::warn!`) instead of
  panicking when your `urls::api()` already routes `GET /`. The
  page shows your first model as code, wired to its table, admin page
  and API, and the next commands. In production it says only that the
  app is running.
- Admin `AdminError::Internal` redacts DB errors before responding;
  the raw text goes to `tracing::error!` with a `correlation_id` the
  user can quote in a bug report.
- The admin pager total matches the visible rows when `?q=...` is set;
  the count honors the search filter.

---

## Chapter 15: Tenant admin URL scoping

Put the admin and your own pages on the same tenant address: which paths the admin takes, and what is left for you.

The tenant admin claims only an explicit set of routes; every other
URL falls through to your API router's `.fallback()`. That is what
lets a CMS-style public site live at `/` on the same tenant subdomain
as the admin.

The admin is not attached with `Router::fallback_service(...)`. Under axum's semantics a fallback service **overrides** any `.fallback()` in your API router, so every unmatched URL would hit the admin's `/{table}` catch-all.

### How the admin is mounted

The framework mounts the admin via **explicit routes** (see
[`build_admin_routes`](../../src/server/builder.rs)).
Routes claimed by the admin:

- `routes.admin_url` + `routes.admin_url/` + `routes.admin_url/{*rest}`: admin proper
- `routes.login_url`, `routes.logout_url`, `routes.change_password_url`, `routes.impersonation_handoff_url`
- `routes.static_url/{*rest}`, `routes.brand_url/{*rest}`
- `/__end-impersonation` (hardcoded fallback inside `handle_request`)
- Legacy `/__admin*` mounts for back-compat with `RouteConfig::legacy()` apps

Everything else falls through to the user's `.fallback()` (or 404
if no fallback is set).

### What this enables

The headline use case is a CMS-style public site on the same
tenant subdomain as the admin. The companion `rustango-cms`
crate ships a working setup:

```rust
let mut tera = rustango::templates::extensions::html_tera_from_glob(&templates_glob)?;
rustango_cms::admin::register_templates(&mut tera)?;
let tera = std::sync::Arc::new(tera);

// CMS admin at /cms-admin/...; public pages at the site root.
let api = rustango_cms::admin::router(tera.clone())
    .merge(rustango_cms::router(tera));

rustango::manage::Cli::new()
    .tenancy()
    .api(api)
    .seed(|registry| async move {
        rustango_cms::ensure_seeded(&registry).await?;
        Ok(())
    })
    .run()
    .await
```

After this:
- `/` → CMS root page
- `/<slug>` → CMS resolver looks up the page
- `/admin/...` → tenant admin
- `/cms-admin/pages` → CMS-aware admin (path/depth/sort_order
  computed correctly, type whitelists enforced)
- `/random-thing` → CMS resolver returns `Page not found: …`
  (404, not the admin's `{"error":"table not found"}`)

### What each app sees

| App shape | Behaviour |
| --- | --- |
| Custom routes + `.fallback()` (CMS-style) | The fallback runs for unmatched URLs. No explicit `/{*path}` wildcard is needed. |
| Just rustango admin, no custom routes | `/random-url` returns `404`. |
| Custom routes, no `.fallback()` | Same as above: `404` for unclaimed URLs. |
| Hardcoded `/admin/*` or `/__admin/*` links | Served by the admin routes. |
| Apps that *intentionally* relied on the admin catching random URLs | Those URLs return `404`. Set a custom `.fallback()` on your API router to handle them. |

### Integrating a CMS-style site (`rustango-cms`)

A few things worth knowing when you wire `rustango-cms` (or any
template-driven site) alongside the tenant admin:

- **`Auto<T>` serializes as the bare value** (`1`), not an enum-tagged
  `{"Set": 1}`, so templates reference `{{ x.id }}`, not
  `{{ x.id.Set }}`.
- **CMS edit forms POST to `/cms-admin/pages/{id}/edit`**: the edit
  route carries the `/edit` suffix.
- **Root pages use an empty slug** (the resolver matches
  `WHERE slug = ''`), so the `slug` field's `required` attribute is
  conditional on having a `parent`; root creation submits an empty
  slug.
- **`AdminError` walks `Error::source()`** so Tera errors surface the
  actual cause line instead of a generic "Failed to render
  'template.html'".
- **`render(t, tera, page, url_prefix)`** injects `{{ url_prefix }}`
  into the Tera context, so templates build breadcrumb / sibling
  links without hardcoding the host's URL layout.
- **`router_at(prefix, tera)`** (alongside `router(tera)`) mounts the
  CMS at a non-root prefix (e.g. `/blog/` beside other content), with
  a 308 redirect for `{prefix}/` → `{prefix}`.
- **A "View live ↗" button** on every published row of the CMS admin's
  page list and on the edit-form header; URLs are pre-computed
  server-side via a single-pass `build_live_url_map` walk in tree
  order.

---

## Chapter 16: Every feature on every backend

See which features work on PostgreSQL, MySQL and SQLite, and the few that need one of them.

"Tri-dialect everywhere": every framework surface runs on
PostgreSQL, MySQL 8+, and SQLite out of the box, with one exception:
**schema-mode tenancy is Postgres-only**, because it dispatches on
Postgres schemas, which the other two do not have. 16.221 gives the
detail; `database` mode is the default and runs on all three.

Concretely:

### 16.220: Multi-tenant runserver on any backend

**What**: `Cli::tenancy().run().await` and `server::Builder` boot
the operator console + tenant admin + host-based dispatch on PG,
MySQL, or SQLite.

**Recipe**:
```rust,ignore
// Same code on every backend — only DATABASE_URL changes.
#[rustango::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    rustango::manage::Cli::new()
        .tenancy()
        .api(my_app::urls::router())
        .run().await
}
```

On PG: `DATABASE_URL=postgres://…`. On MySQL: `DATABASE_URL=mysql://…`.
On SQLite: `DATABASE_URL=sqlite:./var/registry.db?mode=rwc`.

`server::Builder<DB>` is generic over the registry backend.
`Builder::from_env()` is the PG-default constructor;
`Builder::<DB>::from_pool(pool, url, apex)` is the explicit-backend
constructor for non-PG.

### 16.221: Storage modes, pick the right one

| Mode | Backends | Use when |
|---|---|---|
| `database` (default) | PG, MySQL, SQLite | Enterprise B2B; compliance; geographic sharding; small-to-medium N |
| `schema` | **Postgres only** | High-N SaaS on PG (500+ tenants); shared connection pool matters |

On MySQL/SQLite, `Org.storage_mode = "schema"` returns a clear
runtime validation error pointing the user at `database` (semantics
equivalent on those backends: one DB / file per tenant).

### 16.222: Jobs queue, per-backend pickup

`PgJobQueue` runs on PG / MySQL 8+ /
SQLite. PG + MySQL 8+ use `FOR UPDATE SKIP LOCKED` for atomic
multi-worker pickup; SQLite uses a transaction-bounded
`UPDATE … WHERE id = (SELECT id … LIMIT 1) RETURNING …` (SQLite
serializes writers globally so the pickup is implicitly mutually-
exclusive).

```rust,ignore
let pool = rustango::sql::Pool::connect("sqlite:./var/jobs.db?mode=rwc").await?;
rustango::jobs::pg::PgJobQueue::ensure_table(&pool).await?;
let queue = std::sync::Arc::new(
    rustango::jobs::pg::PgJobQueue::with_workers(pool, 1)
);
queue.register::<SendWelcomeEmail>().await;
queue.start().await;
queue.dispatch(&SendWelcomeEmail { user_id: 42 }).await?;
```

`Cargo.toml`: `rustango = { features = ["sqlite", "jobs-postgres"] }`.
Despite the `postgres` in the feature name, the queue works on every
backend listed above.

### 16.223: `manage inspectdb` on any backend

PG/MySQL use `information_schema`; SQLite uses `PRAGMA table_info`
+ `sqlite_master`. Emits per-dialect type-mapped `#[derive(Model)]`
source.

```sh
# Postgres
cargo run -- inspectdb --schema public

# MySQL — `--schema` is the database name (DATABASE() default)
cargo run -- inspectdb

# SQLite — `--schema` is ignored
cargo run -- inspectdb --table users
```

### 16.224: Media on any backend

The `media` Cargo feature does not require `postgres`. Every
`MediaManager` method dispatches per-dialect; PG-specific SQL idioms
(`ANY($1)`, `NOW() - INTERVAL`, `DELETE … USING`, `ON CONFLICT DO
UPDATE`, `INSERT … RETURNING`) translated to portable equivalents.

```toml
# Tri-dialect media
rustango = { version = "0.99", default-features = false, features = ["sqlite", "media", "storage"] }
```

```rust,ignore
let pool = rustango::sql::Pool::connect("sqlite:./var/app.db?mode=rwc").await?;
// `cargo run -- migrate` has created the media tables.
let manager = MediaManager::new(pool, registry);
let m = manager.save_bytes(opts).await?;
let m = manager.get(m.id.get().copied().unwrap()).await?.unwrap();
```

### 16.225: Permissions facade, fixtures, auth

The top-level `rustango::auth::permissions::*_for_model_pool<T>` typed
helpers, `tenancy::auth::authenticate_user`, and `fixtures::
load_all` / `Fixture::load_into` all run on any backend.

### Tests covering this chapter

* PG live tests: the library suite plus the media, jobs and inspectdb
  live tests.
* SQLite live tests:
  * `media_sqlite_live`: save → get → delete → purge round-trip;
    collection CRUD; tag lifecycle (ON CONFLICT, IGNORE, subquery
    DELETE, popular_tags aggregate).
  * `jobs_sqlite_live`: dispatch persists + drains; pending_count
    sweep.
  * `inspectdb_sqlite_live`: `Auto<i64>` PK + max_length + FK +
    `Option<String>` nullable; `--table` filtering.

---

## SQLite schema notes

- **SQLite foreign keys.** `create_constraints_sql_with_dialect` returns
  nothing when the dialect inlines FKs, and `inline_fk_clauses` emits them
  inside `CREATE TABLE`.
- **SQLite `apply_all` and framework models.** It walks `bootstrap_models()`
  and emits the DDL per dialect, so the framework's own tables create cleanly
  on SQLite. This includes the managed framework models (`rustango_orgs`,
  `rustango_operators`, `rustango_audit_log`, …) with tenancy and batteries on.

---

## Chapter 17: MCP server: expose tools to AI agents

The `mcp` feature turns a rustango app into a **Model Context Protocol**
server: external AI agents authenticate as tenant-scoped identities, are
granted **skills** (bundles of tools + a prompt + resources), and call
your framework-exposed **tools** over JSON-RPC 2.0 / Streamable HTTP.

```toml
# Cargo.toml
rustango = { version = "0.99", features = ["mcp"] }
# mcp pulls tenancy + sse + serializer + openapi automatically.
```

### 1. Register a tool

A tool is a typed-input async handler registered at compile time. The
input type provides the MCP `inputSchema` (via `OpenApiSchema`) and is
used to validate arguments before the handler runs.

```rust
use rustango::mcp::{McpContext, McpError};
use rustango::api::openapi::{OpenApiSchema, Schema};

#[derive(serde::Deserialize)]
struct AddInput { a: i64, b: i64 }

impl OpenApiSchema for AddInput {
    fn openapi_schema() -> Schema {
        Schema::object()
            .property("a", Schema::integer())
            .property("b", Schema::integer())
            .required(["a", "b"])
    }
}

rustango::register_mcp_tool!(
    "math.add", "Add two integers", AddInput,
    |ctx: McpContext, input: AddInput| async move {
        // `ctx.pool` is the caller's tenant pool; `ctx.agent` the principal.
        let _ = &ctx.pool;
        Ok::<_, McpError>(serde_json::json!({ "sum": input.a + input.b }))
    },
);
```

A static, always-available resource:

```rust
rustango::register_mcp_resource!(
    "rustango://about", "About", "text/plain",
    || "This server is powered by rustango.".to_string(),
);
```

### 2. Mount the router (multi-tenant)

```rust
let api = axum::Router::new()
    .nest("/mcp", rustango::mcp::secure_tenant_router());  // agent-guarded
// or from settings: rustango::mcp::secure_tenant_router_from_settings(&settings.mcp)
```

`secure_tenant_router` adds `POST /mcp/token` (credential exchange) and
guards the JSON-RPC `POST /mcp` behind a tenant-pinned agent JWT, signed
with `RUSTANGO_SESSION_SECRET`.

#### MCP is an optional feature: its tables are plug-and-play

The agent/skill models (`rustango_agents`, `rustango_agent_skills`,
`…_skill_tools`, `…_agent_grants`, `…_skill_resources`) are gated behind the
`mcp` feature. A `#[cfg(feature = "mcp")]`-gated model is compiler-stripped
before the derive macro sees it, so it's simply absent from the model set when
`mcp` is off. This makes the tables **plug-and-play** through the ordinary
migration engine: the framework's own tables are generated into the project's
`system/migrations/` folder from the compiled models, so **enabling** `mcp`
makes the next `makemigrations` emit `CreateTable` for the agent/skill tables,
and **disabling** it emits `DropTable`, no hand-written DDL, no bootstrap
JSON. The same mechanism governs every framework table (`rustango_orgs`,
`rustango_users`, `content_types`, `audit_log`, `permissions`, …): they live
in `system/migrations/`, generated by `makemigrations`, applied by `migrate`.
Your app's own `makemigrations` never emits create/drop for `rustango_*`
tables; the framework owns that prefix and routes it to `system/migrations/`.

### 3. Provision agents + skills (CLI)

```sh
manage create-agent  acme ci-bot              # prints a one-time secret
manage create-skill  acme math --name "Math" --tools math.add \
                       --instructions "You can do arithmetic."
manage grant-skill   acme ci-bot math         # ci-bot can now call math.add
manage list-agents   acme
manage list-skills   acme
manage rotate-agent-secret acme ci-bot        # new secret; old one dies
manage revoke-skill  acme ci-bot math
```

### 4. The agent's flow

```text
POST /mcp/token  {"name":"ci-bot","secret":"<prefix.secret>"}
   → { "access_token": "<jwt>", "token_type": "Bearer", "expires_in": 900 }

POST /mcp   Authorization: Bearer <jwt>
   initialize → capabilities
   tools/list → only the tools the agent's skills grant
   tools/call {"name":"math.add","arguments":{"a":2,"b":3}} → {"sum":5}
   prompts/get {"name":"math"} → the skill's instructions
   resources/read {"uri":"rustango://about"} → the resource body
```

Authorization is **fail-closed**: a tool/prompt/resource outside the
agent's granted skills is never listed and never executed, and a token
minted for tenant A is refused on tenant B. Every `tools/call` is
audited. Configure the mount prefix, token TTL, SSE, CORS, and rate
limit under `[mcp]` in your settings file.

## Chapter 18: Internationalization (i18n)

Translate a Rust web app: translated messages, plurals and values inside the text, with a fallback language.

6 tests, **no DB**: `rustango::i18n::Translator`, a `gettext`-style
translation API. Run with `cargo test --test cookbook_chapter18_i18n`.

```console
$ cargo test --test cookbook_chapter18_i18n
test result: ok. 6 passed; 0 failed; 0 ignored
```

`Translator` holds per-locale message catalogs and resolves a key with
base-language fallback (`fr-CA` → `fr` → default), `{name}` placeholder
substitution, and CLDR-correct pluralization. Pair it with
`Accept-Language` negotiation and RTL detection for a fully localized UI.

```rust,ignore
use rustango::i18n::{Locale, Translator};

let t = Translator::new(Locale::new("en"))
    .add_locale(Locale::new("fr"), /* {"welcome": "Bienvenue, {name} !"} */);

t.translate("fr", "welcome", &[("name", "Ada")]); // "Bienvenue, Ada !"
```

* §18.140: `gettext` lookup + missing-key / unknown-locale / regional
  (`fr-CA` → `fr`) fallback. → `gettext_lookup_and_fallback`
* §18.141: `{name}` placeholder substitution via `translate`.
  → `placeholder_substitution`
* §18.142: `ngettext` (singular/plural) + CLDR `plural_category` +
  per-category `translate_plural` (Polish one/few/many).
  → `pluralization`
* §18.143: `Accept-Language` negotiation picks the best supported
  language (`negotiate_language`). → `accept_language_negotiation`
* §18.144: RTL detection + `text_direction` (`dir="rtl"`).
  → `rtl_and_direction`
* §18.145: the `{% translate %}` Tera tag (function form) renders through
  the same catalogs, driven by the active `LANG` locale.
  → `tera_translate_function`

The **DB-override layer + admin translation editor**: file-seeded
catalogs overridden per-tenant in the DB and edited live in the admin,
and `Accept-Language` middleware are documented in
[docs/i18n.md](../../../../docs/i18n.md); this chapter covers the
in-process `Translator` core.

## Chapter 19: Rate limiting

Limit how often someone may call your Rust web app: by address, by header, or one limit for everybody.

2 tests, **no DB**: `rustango::middleware::rate_limit::RateLimitLayer`, a token-bucket
middleware. Run with `cargo test --test cookbook_chapter19_rate_limit`.

Three keying strategies: `per_ip` (needs `ConnectInfo`; mount with
`into_make_service_with_connect_info`), `per_header` (e.g. `x-api-key`,
one bucket per value), and `global` (one bucket for the whole route).
Under the limit the request passes through with `X-RateLimit-Limit` /
`X-RateLimit-Remaining` headers; over it you get `429 Too Many Requests`
with `Retry-After` and a JSON body; the handler never runs.

```rust,ignore
use std::time::Duration;
use rustango::middleware::rate_limit::{RateLimitLayer, RateLimitRouterExt};

let app = Router::new()
    .route("/api", get(handler))
    .rate_limit(RateLimitLayer::per_ip(5, Duration::from_secs(60))); // 5 req/min/IP
```

* §19.146: a `global` bucket allows N then returns `429` + `Retry-After`;
  success responses carry the `X-RateLimit-*` budget headers.
  → `global_bucket_allows_then_blocks`
* §19.147: `per_header` buckets are independent: one client exhausting
  its quota doesn't block another (`x-api-key` = `alice` vs `bob`).
  → `per_header_buckets_are_independent`
## Chapter 20: Health checks

Tell your load balancer or Kubernetes that a Rust web app is alive and ready: `/health` and `/ready` with your own checks.

3 tests, **no DB**: `rustango::http::health::HealthRouter`. Run with
`cargo test --test cookbook_chapter20_health`.

`/health` is liveness (always `200 {"status":"ok"}`, probes nothing;
point your load balancer here). `/ready` is readiness: it pings the DB
(`SELECT 1`) and runs every registered check, returning `200` when all
pass and `503` (with the failing check named) when any fails, the shape
a rollout / deploy gate wants.

```rust,ignore
use rustango::http::health::HealthRouter;

let health = HealthRouter::new(pool)
    .tcp_probe("redis", "127.0.0.1:6379")
    .check("payments", || async { ping_gateway().await })
    .into_router();
app.merge(health);
```

* §20.148: `/health` liveness → 200 `{"status":"ok"}`. → `health_liveness_is_ok`
* §20.149: `/ready` with all checks passing → 200, each check reports
  `status` + `latency_ms`. → `ready_ok_when_all_checks_pass`
* §20.150: a failing check flips `/ready` to `503` and names the
  unhealthy downstream. → `ready_503_when_a_check_fails`

(`.tcp_probe` / `.cache_probe` / `.http_probe` add ready-probes for
downstreams; `.skip_db_probe()` drops the built-in `SELECT 1`.)
## Chapter 21: Secrets manager

Keep passwords and keys out of your Rust code: read secrets from the environment or from a secrets manager you connect.

2 tests, **no DB**: `rustango::crypto::secrets::Secrets`, a pluggable secrets
backend. Run with `cargo test --test cookbook_chapter21_secrets`.

Pull secrets out of code and config: `EnvSecrets` (env vars, optional
prefix), `InMemorySecrets` (tests / static config), or your own
`impl Secrets` (AWS Secrets Manager, Vault, …). `get` returns `Option`;
`require` errors on a missing key so you fail fast at startup, not at
first use. Store it as `BoxedSecrets` (`Arc<dyn Secrets>`) and the rest of
the app is backend-agnostic.

```rust,ignore
use rustango::crypto::secrets::{BoxedSecrets, EnvSecrets, Secrets};
use std::sync::Arc;

let secrets: BoxedSecrets = Arc::new(EnvSecrets::with_prefix("MYAPP_"));
let db_pw = secrets.require("DB_PASSWORD").await?; // reads MYAPP_DB_PASSWORD
```

* §21.151: pluggable backend: `get` is `Option`, `require` errors on a
  missing key. → `in_memory_backend_get_and_require`
* §21.152: the env backend applies its prefix
  (`with_prefix("COOKBOOK_")` + `get("DB_PASSWORD")` → `COOKBOOK_DB_PASSWORD`).
  → `env_backend_with_prefix`

A custom backend is just an `impl Secrets`; the app depends only on
`BoxedSecrets`, so swapping backends never touches call sites.
