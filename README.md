<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/ujeenet/rustango/main/docs/rustango_dark.png">
    <img src="https://raw.githubusercontent.com/ujeenet/rustango/main/docs/rustango_light.png" alt="Rustango — the batteries-included web framework for Rust" width="640">
  </picture>
</p>

# Rustango

**A batteries-included web framework for Rust: declare a model once, and get an ORM, auto-migrations, an auto-admin, multi-tenancy, and a REST API out of it.**

**Runs on [axum](https://github.com/tokio-rs/axum) and [tokio](https://tokio.rs).** Handlers are plain axum handlers and everything Rustango adds is a `tower` layer or an `axum::Router`, so any axum extractor, middleware or crate from that ecosystem drops straight in.

One `#[derive(Model)]` is the whole contract — from it Rustango emits typed queries, migration diffs, admin screens, serializers, and CRUD endpoints. A tri-dialect ORM, first-class auth, and every standard middleware ship in the box: all opt-out via cargo features, and all working on **Postgres, MySQL, and SQLite** from the same source.

🗺️ **Roadmap:** [roadmap and feature status](https://github.com/ujeenet/rustango/blob/main/docs/roadmap.md) — what is done, partial and planned, before 1.0.
🤖 **For AI agents:** [`llms.txt`](https://github.com/ujeenet/rustango/blob/main/llms.txt) is the index. One short [card per feature](https://github.com/ujeenet/rustango/tree/main/crates/rustango/agents/) ships inside the crate. [How to set up your agent](https://github.com/ujeenet/rustango/blob/main/docs/ai-agents.md).
📚 **Docs:** [rustango.com](https://rustango.com) · [in-repo guides](https://github.com/ujeenet/rustango/tree/main/docs/) · [API reference](https://docs.rs/rustango)
🌍 **Also in:** [Deutsch](https://github.com/ujeenet/rustango/tree/main/docs/de/) · [Español](https://github.com/ujeenet/rustango/tree/main/docs/es/) · [Français](https://github.com/ujeenet/rustango/tree/main/docs/fr/) — every published guide, not a subset.
🍳 **Cookbook:** [`cookbook_blog/COOKBOOK.md`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/examples/cookbook_blog/COOKBOOK.md) — a runnable, test-backed recipe for every feature below.
🧱 **Rustango CMS:** [cms.rustango.com](https://cms.rustango.com) — the page-tree content management system built on Rustango: an editor-friendly admin with live preview, typed page types and a headless API ([GitHub](https://github.com/ujeenet/rustango-cms) · [crates.io](https://crates.io/crates/rustango-cms)).
🧩 **Add-on crates:** [crates that extend Rustango](#crates-that-extend-rustango) — schedules, telemetry, sign-in for your other apps, and a CMS.

---

## Install

```toml
[dependencies]
# Postgres (default)
rustango = "0.99"

# SQLite — file-backed or in-memory
rustango = { version = "0.99", default-features = false, features = ["sqlite", "tenancy", "admin", "manage"] }

# MySQL 8+
rustango = { version = "0.99", default-features = false, features = ["mysql", "tenancy", "admin", "manage"] }
```

Every capability is a cargo feature you can turn off. Renaming the dep works too — `#[derive(Model)]` resolves the crate root via `proc-macro-crate`, so `orm = { package = "rustango", version = "0.99" }` needs no extra wiring.

**Moving between versions?** Rustango is `0.x`, so a minor bump is allowed to break things and several have. [UPGRADING.md](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md) has the per-version notes and a checklist — including the two that bite regardless of version: a session secret that can stop a booting app, and a generated system migration that has to reach production.

## An app on SQLite in 30 lines

```rust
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
    AppBuilder::from_env().await?            // reads DB_* or DATABASE_URL
        .bootstrap(&[User::SCHEMA]).await?   // CREATE TABLE IF NOT EXISTS
        .api(Router::new().route("/users", get(list)))
        .serve("0.0.0.0:8080").await
}

async fn list(Extension(pool): Extension<Arc<Pool>>) -> Json<Vec<User>> {
    Json(User::objects().fetch(&pool).await.unwrap())
}
```

```sh
# Backend selection lives in your Cargo.toml — see Install above.
# `cargo run --features sqlite` would name a feature of *your* crate, not rustango's.
DB_DRIVER=sqlite DB_NAME=./app.db DB_PARAMS=mode=rwc cargo run
```

The **same code** boots on Postgres or MySQL with `DB_DRIVER`, `DB_HOST`, `DB_USER`, `DB_PASSWORD` and `DB_NAME`, or with one `DATABASE_URL` — no changes. Every SQLite connection turns on sensible defaults automatically (`PRAGMA foreign_keys = ON`, `journal_mode = WAL` for file-backed DBs, `busy_timeout = 5s`).

## Why Rustango

- **One ORM, three backends.** Models, queries, migrations, relations, and aggregates emit correct SQL for Postgres, MySQL 8+, and SQLite from the same code.
- **Batteries included.** Auth (sessions + JWT + OAuth2/OIDC + HMAC + API keys + TOTP), an auto-admin, multi-tenancy, caching, background jobs, email, file storage, signals, i18n, an MCP server, and OpenAPI — not add-ons, in the box.
- **Declare it, don't wire it.** A project scaffolder (`cargo rustango new`), `make:*` generators, a `manage` CLI, `#[derive(Model)]` / `#[derive(ViewSet)]` / `#[derive(Serializer)]`, and admin config blocks — an app is described in attributes, not assembled by hand.
- **Opt-out, not opt-in.** Everything is a cargo feature. A JSON-only API binary compiles out the admin, templates, and tenancy entirely.

---

## Table of contents

- [Quick start](#quick-start)
- [The ORM](#the-orm)
- [Migrations](#migrations)
- [Auto-admin](#auto-admin)
- [APIs — ViewSets, Serializers, JWT, OpenAPI](#apis--viewsets-serializers-jwt-openapi)
- [HTML views & forms](#html-views--forms)
- [Multi-tenancy](#multi-tenancy)
- [Authentication & permissions](#authentication--permissions)
- [Security middleware](#security-middleware)
- [Caching, email, storage, jobs](#caching-email-storage-jobs)
- [Signals, i18n, MCP](#signals-i18n-mcp)
- [Crates that extend Rustango](#crates-that-extend-rustango)
- [The `manage` CLI](#the-manage-cli)
- [Configuration](#configuration)
- [Testing](#testing)
- [Features](#features)
- [Documentation](#documentation)

---

## Quick start

```bash
cargo install cargo-rustango

cargo rustango new myblog                   # default: ORM + admin
cargo rustango new myapi --template api      # JSON-only, no admin
cargo rustango new shop --template tenant    # multi-tenancy + operator console
```

```bash
cd myblog
cp .env.example .env                         # edit the DB_* lines
docker compose up -d postgres                # starts Postgres only
cargo run -- dbmigrate apply                 # apply migrations (the project ships 0001_initial)
cargo run -- create-admin admin --superuser  # your login for /admin; asks for a password
cargo run                                    # http://localhost:8080
```

For autoreload during development: `cargo watch -x run` (or [`bacon`](https://github.com/dtolnay/bacon) `run`).

Add an app and a model:

```bash
cargo run -- startapp blog                   # scaffolds src/blog/ with a starter model + admin block + smoke test
```

```rust
use rustango::{Auto, Model};
use chrono::{DateTime, Utc};

#[derive(Model, Clone)]
#[rustango(
    table = "posts",
    display = "title",
    admin(list_display = "id, title, published_at", search_fields = "title, body"),
    audit(track = "title, body"),
    index("published_at, author_id"),
)]
pub struct Post {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 200)]
    pub title: String,
    pub body: String,
    pub author_id: i64,
    #[rustango(auto_now_add)]
    pub published_at: Auto<DateTime<Utc>>,
}
```

```bash
cargo run -- dbmigrate make                  # generates migration JSON from the model diff
cargo run -- dbmigrate apply                 # applies it
cargo run -- make:viewset PostViewSet --model Post
cargo run -- make:serializer PostSerializer --model Post
```

Full walkthrough: [getting started](https://github.com/ujeenet/rustango/blob/main/docs/getting-started.md) · [scaffolding](https://github.com/ujeenet/rustango/blob/main/docs/scaffolding.md).

---

## The ORM

> **Watch:** [ORM basics in 10 minutes](https://www.youtube.com/watch?v=a9NGnQnMP3U) — models, migrations, queries, prefetch and transactions, start to finish.

`#[derive(Model)]` registers a struct in a global inventory and emits typed query, save, and `FromRow` code. The query builder is lazy and chainable (`.filter()`, `.exclude()`, `.order_by()`, `.annotate()`, `.select_related()`) — nothing hits the database until you `.fetch()` — reverse relations batch through `sql::fetch_with_prefetch(qs, "fk_col", &pool)`, and the **same code runs on all three backends** through the `Pool` enum.

```rust
// Filter, order, paginate
let recent = Post::objects()
    .filter("published_at__lt", Utc::now())
    .exclude("status", "draft")
    .order_by(&[("published_at", true)])   // true = DESC
    .limit(20)
    .fetch(&pool).await?;

// Aggregate (scalar): .values(&[]) → one row, no GROUP BY
let stats = Post::objects()
    .values(&[])
    .annotate("total", AggregateExpr::Count(None))
    .annotate("avg_views", AggregateExpr::Avg("view_count"))
    .compile()?;
```

Supported: every field type (ints, floats, `String`, `bool`, `DateTime`/`Date`, `Uuid`, `Json`, `Decimal`, plus PG-only `Array`/`Range`/`HStore`/`Vector`/`Geometry`), nullable `Option<T>`, `Auto<T>` primary keys, `ForeignKey<T>` / one-to-one / many-to-many, generic FKs + composite-key FKs (ContentTypes), soft-delete, `unique_together` / `index_together`, container-level default scopes, subquery/`EXISTS` filters, bulk insert/update, transactions, and raw SQL escape hatches. `EXPLAIN` works on any queryset.

📖 [ORM guide](https://github.com/ujeenet/rustango/blob/main/docs/orm.md) · [models](https://github.com/ujeenet/rustango/blob/main/docs/models.md) · [dynamic models for tables known only at run time](https://github.com/ujeenet/rustango/blob/main/docs/runtime-models.md) · [runnable ORM recipes](https://github.com/ujeenet/rustango/blob/main/crates/rustango/examples/cookbook_blog/COOKBOOK.md)

## Migrations

New projects run on migrations engine v2: `dbmigrate make` diffs your models against the files and writes JSON operations, `dbmigrate apply` applies pending ones, and `dbmigrate down` rolls back with a planned, probed rollback ([engine v2 guide](https://github.com/ujeenet/rustango/blob/main/docs/migrations-v2.md)). MariaDB projects stay on engine v1: `makemigrations`, `migrate`, `downgrade`. Schema changes (create/alter/drop tables, columns, indexes, constraints, composite FKs) are auto-detected; data steps are hand-written (`data_sql`, `data_rust`). `embed_migrations!("migrations")` bakes them into the binary. Engine v2 was led by [Aleksandr Pastukhanov](https://github.com/apastukhanov).

```bash
cargo run -- dbmigrate make
cargo run -- dbmigrate apply
cargo run -- dbmigrate down 1                # roll back the last migration
```

📖 [Adopt an existing schema](https://github.com/ujeenet/rustango/blob/main/docs/manage.md) with `manage inspectdb` — it emits `#[derive(Model)]` source for every table.

## Auto-admin

> **Watch:** [The admin in 8 minutes](https://www.youtube.com/watch?v=JYdRTRmiBA0) — models, sign-in, filters, forms, bulk actions and a staff admin, start to finish.

An `admin(...)` block on a model gives you a full CRUD admin — `list_display`, `list_filter`, `search_fields`, `date_hierarchy`, `fieldsets`, ordering, pagination, and bulk actions — with zero hand-written views:

<p align="center">
  <img src="https://raw.githubusercontent.com/ujeenet/rustango/main/docs/img/admin.png" alt="The auto-admin: a Posts list with filter facets, search, bulk actions, and pagination — all from one admin(...) block" width="760">
</p>

Also included: a token-driven **theme system** with dark mode and per-tenant branding (logo/colors via the pluggable `Storage` trait — S3/R2/B2/MinIO/local), inline child editing (`register_admin_inline!`), a per-write **audit trail** with JSON diffs, a users/roles/permissions RBAC surface, a self-serve change-password page, and session invalidation on password rotation.

📖 [Admin guide](https://github.com/ujeenet/rustango/blob/main/docs/admin.md)

## APIs — ViewSets, Serializers, JWT, OpenAPI

> **Watch:** [A REST API in 9 minutes](https://www.youtube.com/watch?v=hYv0H3bJNDs) — serializer, ViewSet, filters, pages, errors and token-protected writes, start to finish.

`#[derive(ViewSet)]` gives you full REST CRUD — list (page or cursor pagination), retrieve, create (one row or a whole array in a single POST), update, partial update, destroy (soft when the model opts in) — with per-action permission gates:

```rust
#[derive(ViewSet)]
#[viewset(
    model = Post,
    fields = "id, title, body, author_id, published_at",
    filter_fields = "author_id, status",
    search_fields = "title, body",
    ordering = "-published_at",
    page_size = 20,
    permissions(list = "post.view", retrieve = "post.view", create = "post.add", update = "post.change", destroy = "post.delete"),
)]
pub struct PostViewSet;

let app = Router::new().merge(PostViewSet::router("/api/posts", pool.clone()));
```

`#[derive(Serializer)]` is a declarative JSON façade over a model (read-only / write-only / renamed / computed `method` fields, per-field `validate`, nested FK serialization, and `many` collections). JWT ships a full lifecycle (issue with custom claims, verify without a DB hit, refresh, re-check permissions, revoke/blacklist). OpenAPI 3.1 auto-derives from your serializers + viewsets. ViewSets answer in rustango's own shape (a `{count, page, results, …}` list envelope and `{error, message, status}` errors); `jsonapi` and `problem_details` are adapters you apply in your own handlers. The HTTP `QUERY` method (RFC 10008) is supported for body-carrying reads.

The `ViewSet::for_model` builder goes further: a serializer per action, write hooks inside the row's transaction, your own actions, rows nested under a parent, all-or-nothing bulk delete, a slug in the URL, `PUT` that creates, one settings row per user, and many-to-many links in the body.

📖 [ViewSets](https://github.com/ujeenet/rustango/blob/main/docs/viewsets.md) · [serializers](https://github.com/ujeenet/rustango/blob/main/docs/serializers.md) · [JWT](https://github.com/ujeenet/rustango/blob/main/docs/auth-jwt-api.md) · [OpenAPI](https://github.com/ujeenet/rustango/blob/main/docs/openapi.md) · [QUERY method](https://github.com/ujeenet/rustango/blob/main/docs/query-method.md)

## HTML views & forms

Class-based views (`ListView`, `DetailView`, `CreateView`, `UpdateView`, `DeleteView`) render Tera templates with pagination, filters, bulk actions, FK-display, and business-validation hooks. `ModelForm`-style forms parse and validate against a model (auto-skipping DB-populated fields), aggregate per-field errors, and emit an insert query. Every view router with a POST route checks the CSRF token.

📖 [HTML views](https://github.com/ujeenet/rustango/blob/main/docs/html-views.md)

## Multi-tenancy

`Cli::tenancy().run()` boots an operator console, a per-tenant admin, and host-based request dispatch on **any backend**. Tenants resolve from subdomain, header, path, or port via a resolver chain; each `Org` picks its isolation strategy:

| Mode | Backends | What it does | When |
|---|---|---|---|
| **`database`** (default) | PG, MySQL, SQLite | A dedicated database (or SQLite file) per tenant, one cached pool each. | Enterprise B2B, compliance, sharding — anything on MySQL/SQLite. |
| **`schema`** | **Postgres only** | All tenants share one DB, one per PG schema, one shared pool with `SET search_path` per request. | High-N SaaS on PG (500+ small tenants) where connection counts bite. |

Database-mode is the default and works identically everywhere; schema-mode is a Postgres-only pool optimization. Set `schema` on MySQL/SQLite and the framework returns a clear error pointing you back to database-mode.

A name is enough to make a tenant: `create-tenant "Acme Corp"` makes the slug, picks the saved database server and names the database. Your app can add its own setup steps for each new tenant with `on_tenant_provisioned`. 📖 [Tenant databases](https://github.com/ujeenet/rustango/blob/main/docs/tenant-databases.md)

📖 Runnable walkthrough: [cookbook Ch. 5 — Multi-tenancy](https://github.com/ujeenet/rustango/blob/main/crates/rustango/examples/cookbook_blog/COOKBOOK.md#chapter-5--multi-tenancy)

## Authentication & permissions

Pluggable auth backends (model / API-key / JWT — first to recognize the credential wins), argon2id password hashing, typed permission helpers (codename-based, superuser bypass), sessions, TOTP/2FA, API keys, and signed URLs (magic links / time-bounded file downloads).

📖 [passwords](https://github.com/ujeenet/rustango/blob/main/docs/auth-passwords.md) · [sessions](https://github.com/ujeenet/rustango/blob/main/docs/auth-sessions.md) · [backends](https://github.com/ujeenet/rustango/blob/main/docs/auth-backends.md) · [API keys](https://github.com/ujeenet/rustango/blob/main/docs/auth-api-keys.md) · [decorators](https://github.com/ujeenet/rustango/blob/main/docs/auth-decorators.md) · [flows](https://github.com/ujeenet/rustango/blob/main/docs/auth-flows.md)

## Security middleware

One hardened middleware chain: request IDs, access logging, rate limiting (in-process or distributed via cache), CORS presets, security-header presets + custom/staged CSP, CSP report endpoint, IP allow/block, CSRF, and per-account lockout. `manage check --deploy` runs an automated pre-ship audit.

📖 [Security guide](https://github.com/ujeenet/rustango/blob/main/docs/security.md) · [middleware catalog](https://github.com/ujeenet/rustango/blob/main/docs/middleware.md)

## Caching, email, storage, jobs

- **Caching** — in-memory / Redis backends, `get_or_set` memoization, and per-view response caching (`CachePageLayer`). [caching](https://github.com/ujeenet/rustango/blob/main/docs/caching.md)
- **Email** — a renderer + `Mailable` + job-backed delivery pipeline with pluggable backends. [email](https://github.com/ujeenet/rustango/blob/main/docs/email.md)
- **Storage & media** — pluggable `Storage` (S3/R2/B2/MinIO/local), `Media` rows, presigned uploads, collections, and tags. [files](https://github.com/ujeenet/rustango/blob/main/docs/files.md)
- **Background jobs** — in-memory or DB queue (`FOR UPDATE SKIP LOCKED` on PG/MySQL 8+, transaction-bounded `UPDATE … RETURNING` on SQLite) plus scheduled tasks, and an opt-in run history: when each job started, finished and how long it took. [jobs](https://github.com/ujeenet/rustango/blob/main/docs/jobs.md)

## Signals, i18n, MCP

- **Signals** — model lifecycle (`pre_save` / `post_save` / `pre_delete` / `post_delete`) and request lifecycle (`request_started` / `request_finished` / `got_request_exception`).
- **i18n** — `Translator` is a `gettext`-style translation API: per-locale catalogs, base-language fallback, `{name}` placeholders, CLDR pluralization, plus a DB-override layer and live admin translation editor. [i18n](https://github.com/ujeenet/rustango/blob/main/docs/i18n.md)
- **MCP server** — the `mcp` feature turns an app into a Model Context Protocol server: AI agents authenticate as tenant-scoped identities and call your framework-exposed tools over JSON-RPC 2.0. [mcp](https://github.com/ujeenet/rustango/blob/main/docs/mcp.md)

## Crates that extend Rustango

Some features live in their own crate, so your app carries only what it uses. Add one line to `Cargo.toml`.

| Crate | What it adds | Works with rustango | Guide |
|---|---|---|---|
| [`rustango-schedules`](https://crates.io/crates/rustango-schedules) | Jobs at set times, kept in the database and changed in the admin | 0.98 | [schedules](https://github.com/ujeenet/rustango/blob/main/docs/schedules.md) |
| [`rustango-dynmodels`](https://crates.io/crates/rustango-dynmodels) | Dynamic (runtime) models: query, write and serve tables your code does not know in advance, and let users make and change their own tables | 0.99 | [runtime models](https://github.com/ujeenet/rustango/blob/main/docs/runtime-models.md) · [build a data warehouse](https://github.com/ujeenet/rustango/blob/main/docs/data-warehouse.md) |
| [`rustango-telemetry`](https://github.com/ujeenet/rustango/tree/main/crates/rustango-telemetry) | Traces, metrics and logs, sent to an OpenTelemetry collector. Not released yet | 0.99 | [telemetry](https://github.com/ujeenet/rustango/blob/main/docs/telemetry.md) |
| [`rustango-oidc-provider`](https://crates.io/crates/rustango-oidc-provider) | "Sign in with *Your App*": your other apps use this app's accounts | 0.97 | [guide](https://github.com/ujeenet/rustango-oidc-provider/blob/main/docs/guide.md) |
| [`rustango-cms`](https://crates.io/crates/rustango-cms) | A page editor for content sites: page tree, live preview, headless API | 0.69 | [cms.rustango.com](https://cms.rustango.com) |

**Check the "Works with" column first.** An add-on must be built for the rustango version your app uses.

📖 [How to choose and add a crate](https://github.com/ujeenet/rustango/blob/main/docs/addon-crates.md)

## The `manage` CLI

Your app's binary doubles as its admin CLI — `cargo run -- <cmd>`. Migrations (`dbmigrate make` / `apply` / `down`; `inspectdb`), scaffolders (`startapp` / `make:viewset` / `make:serializer`), system commands (`check` / `check --deploy` / `dbshell`), and — with the `tenancy` feature — operator/tenant/superuser provisioning and recovery verbs.

📖 [manage reference](https://github.com/ujeenet/rustango/blob/main/docs/manage.md)

## Configuration

Layered config: a `<env>_settings.toml` pipeline (`default.toml` → `<env>_settings.toml` → `RUSTANGO__*` environment variables), typed sections, compile-time feature reflection, and a deploy audit. Everything has a sensible default; override only what you need.

## Testing

A `TestClient` drives the router as a tower service (no socket), a `RequestFactory` builds requests, and fixtures seed data. The cookbook's ~150 tests run against live Postgres, MySQL, and SQLite.

📖 [testing](https://github.com/ujeenet/rustango/blob/main/docs/testing.md)

---

## Features

Always on: the ORM, the query builder, the SQL layer and migrations.
Everything else is a cargo feature.

`default` is `postgres` plus the ORM, admin, config, serializers, `manage`,
`runserver`, template views and email. `features = ["batteries"]` turns on
the rest of the list below except the ones you opt into by name: `mysql`, `sqlite`, `tenancy`,
`sso`, `admin-sso`, `admin-staff`, `passkey`, `jwt-asym`, `jwt-jwks`, `cache-redis`, `cache-page`,
`mcp`, `http2`, `testkit` and `test_utils`.

**Backends** — pick one; every framework surface works the same on all three.

| Feature | |
|---|---|
| `postgres` | PostgreSQL, TLS included. The default. |
| `mysql` | MySQL 8.0+. |
| `sqlite` | SQLite 3.35+, with WAL and foreign keys on. |

**Data & storage**

| Feature | |
|---|---|
| `casts` | Typed field conversions. |
| `media` | Media library with collections and tags. |
| `storage` | File storage abstraction. |
| `storage-s3` | S3-compatible backend. |
| `storage-azure` | Azure Blob Storage backend. |
| `azure-identity` | Entra ID access tokens for Azure services. |
| `uploads` | Multipart upload handling. |
| `signed_url` | Expiring signed URLs. |

**Web**

| Feature | |
|---|---|
| `runserver` | The development server. |
| `http2` | HTTP/2 without TLS (h2c) on the built-in server. |
| `manage` | `cargo run -- <verb>` CLI dispatcher. |
| `template_views` | Generic CRUD view handlers. |
| `forms` | Forms framework with multi-error validation. |
| `sessions` | Server-side sessions. |
| `compression` | Response compression. |
| `sse` | Server-sent events. |
| `websocket` | WebSocket support. |
| `http-client` | Outbound HTTP client. |

**APIs**

| Feature | |
|---|---|
| `serializer` | Typed JSON serializers. |
| `openapi` | OpenAPI schemas generated from serializers. |
| `jwt` | JWT with refresh, blacklist and custom claims. |
| `jwt-asym` | RS256 / ES256 JWTs with PEM keys. |
| `jwt-jwks` | JWT verification against a JWKS URL. |
| `api_keys` | API key authentication. |
| `hmac-auth` | HMAC request signing. |
| `oauth2` | OAuth2 provider. |
| `webhook` | Webhook registration. |
| `webhook-delivery` | Delivery with retries. |

**Admin**

| Feature | |
|---|---|
| `admin` | The auto-admin site. |
| `admin-sso` | OIDC single sign-on for admins. |
| `admin-staff` | Admin logins for staff, limited by roles. |

**Auth & security**

| Feature | |
|---|---|
| `auth_flows` | Login, logout, password reset. |
| `passwords` | Password hashing and validators. |
| `totp` | TOTP two-factor authentication. |
| `passkey` | WebAuthn / passkeys. |
| `sso` | OIDC single sign-on for app users. |
| `csrf` | CSRF middleware for form POSTs. |
| `csp-nonce` | Per-response CSP nonces. |
| `secrets` | Secret management and rotation. |

**Operations**

| Feature | |
|---|---|
| `cache` | Cache framework. |
| `cache-redis` | Redis backend. |
| `cache-page` | Whole-page response caching. |
| `jobs` | In-process background job queue. |
| `jobs-postgres` | Database-backed queue, surviving restarts, with an opt-in run history. |
| `scheduler` | Fixed-interval tasks. |
| `signals` | Model lifecycle signals. |
| `email` | Email framework. |
| `email-smtp` | SMTP transport. |
| `notifications` | User notifications. |
| `config` | Layered settings and deploy audit. |

**Multi-tenancy**

| Feature | |
|---|---|
| `tenancy` | Tenant registry, per-tenant databases, operator console. Schema mode is PostgreSQL only. |

**Tooling**

| Feature | |
|---|---|
| `mcp` | Model Context Protocol server for AI agents. |
| `testkit` | Schema builders and model factories for tests. |
| `test_utils` | Test-only constructors for downstream crates. |

Internationalisation, signals, content types, permissions and the audit
log need no feature flag. `cargo rustango new --help` prints the opt-in
list as the scaffolder sees it.

---

## Documentation

- **Guides & tutorials**: <https://rustango.com>
- **Videos**: [walkthroughs](https://github.com/ujeenet/rustango/blob/main/docs/videos.md) — the admin, the ORM and a REST API, start to finish.
- **Runnable cookbook**: [`cookbook_blog/COOKBOOK.md`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/examples/cookbook_blog/COOKBOOK.md) — a test-backed recipe for every feature, on all three backends.
- **In-repo guides** ([`docs/`](https://github.com/ujeenet/rustango/tree/main/docs/)): [getting started](https://github.com/ujeenet/rustango/blob/main/docs/getting-started.md) · [architecture](https://github.com/ujeenet/rustango/blob/main/docs/architecture.md) · [common tasks](https://github.com/ujeenet/rustango/blob/main/docs/common-tasks.md) · [models](https://github.com/ujeenet/rustango/blob/main/docs/models.md) · [ORM](https://github.com/ujeenet/rustango/blob/main/docs/orm.md) · [dynamic models](https://github.com/ujeenet/rustango/blob/main/docs/runtime-models.md) · [migrations & CLI](https://github.com/ujeenet/rustango/blob/main/docs/manage.md) · [admin](https://github.com/ujeenet/rustango/blob/main/docs/admin.md) · [viewsets](https://github.com/ujeenet/rustango/blob/main/docs/viewsets.md) · [serializers](https://github.com/ujeenet/rustango/blob/main/docs/serializers.md) · [auth](https://github.com/ujeenet/rustango/blob/main/docs/auth-flows.md) · [security](https://github.com/ujeenet/rustango/blob/main/docs/security.md) · [middleware](https://github.com/ujeenet/rustango/blob/main/docs/middleware.md) · [caching](https://github.com/ujeenet/rustango/blob/main/docs/caching.md) · [email](https://github.com/ujeenet/rustango/blob/main/docs/email.md) · [files](https://github.com/ujeenet/rustango/blob/main/docs/files.md) · [jobs](https://github.com/ujeenet/rustango/blob/main/docs/jobs.md) · [i18n](https://github.com/ujeenet/rustango/blob/main/docs/i18n.md) · [MCP](https://github.com/ujeenet/rustango/blob/main/docs/mcp.md) · [testing](https://github.com/ujeenet/rustango/blob/main/docs/testing.md) · [AI agents](https://github.com/ujeenet/rustango/blob/main/docs/ai-agents.md) · [glossary](https://github.com/ujeenet/rustango/blob/main/docs/glossary.md)
- **API reference**: <https://docs.rs/rustango>
- **Changelog**: [`CHANGELOG.md`](https://github.com/ujeenet/rustango/blob/main/CHANGELOG.md)

## Contributing

Git hooks (fmt + secret/debris scan on pre-commit; `cargo check --all-features` + clippy + lib tests on pre-push) install with `bin/install-hooks.sh` (sets `git config core.hooksPath .githooks`). Please run `cargo fmt` and `cargo clippy --all-targets` before opening a PR.

## Credits

[Aleksandr Pastukhanov](https://github.com/apastukhanov) led the creation of migrations engine v2: resumable runs, expand/contract phases, data steps, planned rollbacks and drift checks on PostgreSQL, MySQL and SQLite. Thank you, Aleksandr.

## License

Licensed under either of

- Apache License, Version 2.0 ([`LICENSE-APACHE`](https://github.com/ujeenet/rustango/blob/main/LICENSE-APACHE) or <http://www.apache.org/licenses/LICENSE-2.0>)
- MIT license ([`LICENSE-MIT`](https://github.com/ujeenet/rustango/blob/main/LICENSE-MIT) or <http://opensource.org/licenses/MIT>)

at your option.

### Contribution

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in the work by you, as defined in the Apache-2.0 license, shall be
dual licensed as above, without any additional terms or conditions.
