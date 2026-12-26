# Rustango

**The Rust web framework for SaaS. Write one struct, get an admin panel, a REST API and the database table.**

[![crates.io](https://img.shields.io/crates/v/rustango.svg)](https://crates.io/crates/rustango) [![docs.rs](https://img.shields.io/docsrs/rustango)](https://docs.rs/rustango) [![CI](https://github.com/ujeenet/rustango/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/ujeenet/rustango/actions/workflows/ci.yml?query=branch%3Amain) [![axum 0.8](https://img.shields.io/badge/axum-0.8-blue)](https://github.com/tokio-rs/axum) [![tokio 1](https://img.shields.io/badge/tokio-1-blue)](https://tokio.rs) [![Rust 1.94+](https://img.shields.io/badge/rust-1.94%2B-orange)](https://www.rust-lang.org) [![PostgreSQL, MySQL, SQLite](https://img.shields.io/badge/database-PostgreSQL%20%7C%20MySQL%20%7C%20SQLite-blue)](https://github.com/ujeenet/rustango/blob/main/docs/orm.md) [![License: MIT or Apache-2.0](https://img.shields.io/badge/license-MIT%20or%20Apache--2.0-blue)](https://github.com/ujeenet/rustango#license)

[Docs](https://rustango.com) · [Getting started](https://github.com/ujeenet/rustango/blob/main/docs/getting-started.md) · [Videos](https://github.com/ujeenet/rustango/blob/main/docs/videos.md) · [Cookbook](https://github.com/ujeenet/rustango/blob/main/crates/rustango/examples/cookbook_blog/COOKBOOK.md) · [Roadmap](https://github.com/ujeenet/rustango/blob/main/docs/roadmap.md)

![One Rust struct becomes a table, an admin page and a JSON API](https://raw.githubusercontent.com/ujeenet/rustango/main/docs/img/demo.gif)

It runs on [axum](https://github.com/tokio-rs/axum) and [tokio](https://tokio.rs), with PostgreSQL, MySQL or SQLite. Your handlers stay plain axum handlers. Already on [actix-web](https://actix.rs)? The ORM and migrations work there too; the admin and sign-in need axum. [Rustango with actix-web](https://github.com/ujeenet/rustango/blob/main/docs/actix-web.md).

Rustango comes from years of building products with Laravel and Django. It brings that way of working to Rust: an ORM, migrations, an admin and sign-in that fit together from the first day, for a single app or a multi-tenant SaaS.

## Try it in two minutes

You need Rust 1.94 or newer. No database server: SQLite is a file.

```bash
cargo install cargo-rustango
cargo rustango new myblog --backend sqlite
cd myblog
cp .env.example .env

cargo run -- dbmigrate apply                 # makes the tables (the first build takes a minute or two)
cargo run -- create-admin admin --superuser  # your login; the password needs 12 characters or more
cargo run
```

Open <http://localhost:8080/admin> and sign in. For PostgreSQL or MySQL, use `--backend postgres` or `--backend mysql`.

## One struct

Add this to `src/models.rs`:

```rust
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "posts",
    admin(list_display = "title, status, published_at",
          list_filter = "status", search_fields = "title, body"),
)]
pub struct Post {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 200)]
    pub title: String,
    pub body: String,
    #[rustango(max_length = 20, choices = "draft, published")]
    pub status: String,
    #[rustango(auto_now_add)]
    pub published_at: Auto<chrono::DateTime<chrono::Utc>>,
}
```

```bash
cargo run -- dbmigrate make    # writes the migration
cargo run -- dbmigrate apply   # runs it
cargo run                      # Posts is in the admin: list, search, filter, form
```

**Query it.** The same code runs on all three databases:

```rust
let latest = Post::objects()
    .filter("status", "published")
    .order_by(&[("published_at", true)])   // true = newest first
    .limit(20)
    .fetch(&pool)
    .await?;
```

**Serve it as JSON**, with pages and search:

```rust
#[derive(rustango::ViewSet)]
#[viewset(model = Post, fields = "id, title, status, published_at", search_fields = "title", read_only)]
pub struct PostApi;

// in src/main.rs
.nest_with("/api", |pool| myblog::models::PostApi::router("/posts", pool))
```

## Made for SaaS

Most apps with paying customers need the same things. They are built in:

- **Many customers, one app.** Give each customer their own database, or their own schema on PostgreSQL. `create-tenant "Acme Corp"` makes the database, the tables and the address. Start with `cargo rustango new shop --template tenant`. [Tenant databases](https://github.com/ujeenet/rustango/blob/main/docs/tenant-databases.md)
- **Sign-in.** Passwords, sessions, two-factor codes, passkeys, company accounts (OIDC), API keys and JWT, with roles and permissions. [Auth](https://github.com/ujeenet/rustango/blob/main/docs/auth-flows.md)
- **Background jobs.** The queue lives in your database, so there is no Redis to run. [Jobs](https://github.com/ujeenet/rustango/blob/main/docs/jobs.md)
- **An admin your support team can use.** Search, filters, bulk actions, an audit log of who changed what, dark mode and each customer's own logo. [Admin](https://github.com/ujeenet/rustango/blob/main/docs/admin.md)

<p align="center">
  <img src="https://raw.githubusercontent.com/ujeenet/rustango/main/docs/img/admin.png" alt="The admin's list page with filters, search and bulk actions" width="760">
</p>

## Everything in the box

| You need | You get | Guide |
|---|---|---|
| Data | Typed models, relations, totals, transactions, raw SQL when you want it | [ORM](https://github.com/ujeenet/rustango/blob/main/docs/orm.md) · [models](https://github.com/ujeenet/rustango/blob/main/docs/models.md) |
| Schema changes | Migrations written from your structs, with a planned way back. MariaDB uses the older engine | [migrations](https://github.com/ujeenet/rustango/blob/main/docs/migrations-v2.md) |
| An API | List, create, update, delete, filters, pages, permissions, OpenAPI | [ViewSets](https://github.com/ujeenet/rustango/blob/main/docs/viewsets.md) · [OpenAPI](https://github.com/ujeenet/rustango/blob/main/docs/openapi.md) |
| HTML pages | List, detail and form views, templates, CSRF protection | [HTML views](https://github.com/ujeenet/rustango/blob/main/docs/html-views.md) |
| Safety | Rate limits, security headers, lockout, and `check --deploy` before you ship | [security](https://github.com/ujeenet/rustango/blob/main/docs/security.md) · [middleware](https://github.com/ujeenet/rustango/blob/main/docs/middleware.md) |
| Files and email | S3, R2, B2, MinIO, Azure or a local folder; email through the job queue | [files](https://github.com/ujeenet/rustango/blob/main/docs/files.md) · [email](https://github.com/ujeenet/rustango/blob/main/docs/email.md) |
| Speed | Memory or Redis cache, for values and whole pages | [caching](https://github.com/ujeenet/rustango/blob/main/docs/caching.md) |
| Languages | Translations with plurals, editable in the admin | [i18n](https://github.com/ujeenet/rustango/blob/main/docs/i18n.md) |
| AI agents | Your app as an MCP server, with its own keys and permissions | [MCP](https://github.com/ujeenet/rustango/blob/main/docs/mcp.md) |
| Tests | A test client, fixtures and model factories | [testing](https://github.com/ujeenet/rustango/blob/main/docs/testing.md) |

Every part is a cargo feature. Turn off what you do not use, and it is not in your binary.

## Is it for you?

**A good fit:** a SaaS product, an internal tool, or an API with an admin, by a team that likes Rust and wants one set of parts that work together.

**Not the best fit:** a single small endpoint (plain axum is enough), or an app whose whole interface runs in the browser as Rust (look at Leptos or Dioxus; rustango can still be the API behind it).

**How stable is it?** Version 0.99 is the last step before 1.0, and minor versions could still break code until now. [What 1.0 promises](https://github.com/ujeenet/rustango/blob/main/docs/stability.md) · [Upgrade notes](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md) · [Benchmarks](https://github.com/ujeenet/rustango/blob/main/docs/benchmarks.md)

## Crates that extend Rustango

Some features live in their own crate, so your app carries only what it uses. Add one line to `Cargo.toml`.

| Crate | What it adds | Works with rustango | Guide |
|---|---|---|---|
| [`rustango-schedules`](https://crates.io/crates/rustango-schedules) | Jobs at set times, kept in the database and changed in the admin | 0.98 | [schedules](https://github.com/ujeenet/rustango/blob/main/docs/schedules.md) |
| [`rustango-dynmodels`](https://crates.io/crates/rustango-dynmodels) | Dynamic (runtime) models: query, write and serve tables your code does not know in advance, and let users make and change their own tables | 0.99 | [runtime models](https://github.com/ujeenet/rustango/blob/main/docs/runtime-models.md) · [build a data warehouse](https://github.com/ujeenet/rustango/blob/main/docs/data-warehouse.md) |
| [`rustango-telemetry`](https://crates.io/crates/rustango-telemetry) | Traces, metrics and logs, sent to an OpenTelemetry collector | 0.99 | [telemetry](https://github.com/ujeenet/rustango/blob/main/docs/telemetry.md) |
| [`rustango-oidc-provider`](https://crates.io/crates/rustango-oidc-provider) | "Sign in with *Your App*": your other apps use this app's accounts | 0.97 | [guide](https://github.com/ujeenet/rustango-oidc-provider/blob/main/docs/guide.md) |
| [`rustango-cms`](https://crates.io/crates/rustango-cms) | A page editor for content sites: page tree, live preview, headless API | 0.69 | [cms.rustango.com](https://cms.rustango.com) |

**Check the "Works with" column first.** An add-on must be built for the rustango version your app uses.

📖 [How to choose and add a crate](https://github.com/ujeenet/rustango/blob/main/docs/addon-crates.md)

## Learn more

- **Start here:** [build a blog, step by step](https://github.com/ujeenet/rustango/blob/main/docs/getting-started.md) · [common tasks](https://github.com/ujeenet/rustango/blob/main/docs/common-tasks.md) · [glossary](https://github.com/ujeenet/rustango/blob/main/docs/glossary.md)
- **Watch:** [the admin, the ORM and a REST API](https://github.com/ujeenet/rustango/blob/main/docs/videos.md), about ten minutes each.
- **Copy from:** the [cookbook](https://github.com/ujeenet/rustango/blob/main/crates/rustango/examples/cookbook_blog/COOKBOOK.md), with a tested recipe for each part.
- **All guides:** [rustango.com](https://rustango.com), also in [German](https://github.com/ujeenet/rustango/tree/main/docs/de/), [Spanish](https://github.com/ujeenet/rustango/tree/main/docs/es/) and [French](https://github.com/ujeenet/rustango/tree/main/docs/fr/). [API reference](https://docs.rs/rustango) · [Changelog](https://github.com/ujeenet/rustango/blob/main/CHANGELOG.md)
- **For AI agents:** [`llms.txt`](https://github.com/ujeenet/rustango/blob/main/llms.txt), one short [card per feature](https://github.com/ujeenet/rustango/tree/main/crates/rustango/agents/), and [how to set up your agent](https://github.com/ujeenet/rustango/blob/main/docs/ai-agents.md).

## All cargo features

<details>
<summary>Show the list</summary>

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

</details>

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
