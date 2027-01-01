# Scaffolding

**Rustango** has two layers of code generation, so you rarely wire boilerplate by hand:

1. **The project generator**: `cargo rustango new` creates a whole new project from a template.
2. **In-project generators**: `manage startapp` and the `manage make:*` family add apps, views, serializers, jobs, and more inside an existing project.

[![`cargo rustango new` scaffolds a complete, ready-to-run project (Cargo manifest, config tiers, Docker, migrations, and src) in one command](img/scaffolding.png)](img/scaffolding.png)

## Table of contents

- [Install the generator](#install-the-generator)
- [Create a project: `cargo rustango new`](#create-a-project-cargo-rustango-new)
- [What gets generated](#what-gets-generated)
- [Add a feature module: `manage startapp`](#add-a-feature-module-manage-startapp)
- [Generate single files: the `make:*` commands](#generate-single-files-the-make-commands)
- [A typical flow](#a-typical-flow)

---

## Install the generator

`cargo rustango` is a Cargo subcommand. Install it once, globally:

```sh
cargo install cargo-rustango
```

That puts a `cargo-rustango` binary on your `PATH`; Cargo then exposes it as `cargo rustango`, one global command you can run from anywhere. The same install adds `cargo-rgo`, so `cargo rgo …` is a shorter way to type any `cargo rustango …` command.

### The generator's own version is the one your project gets

`cargo rustango new` writes `rustango = "MAJOR.MINOR"` into the generated `Cargo.toml`, taken from **the generator's version**, not from whatever is newest on crates.io. Whichever generator you install is the version your project pins.

That is almost always what you want, and it is why the install command above is unpinned: the newest generator writes the newest pin, and the two cannot drift apart.

It is worth knowing when you deliberately want an older release, to match a project already on it, or to reproduce a report. Pin the generator, not the project:

```sh
cargo install cargo-rustango --version 0.99.6
```

Check which one you have with `cargo rustango --version`. Upgrading later is the same command with `--force`, and it only affects projects you generate afterwards. An existing project's pin is a line in its own `Cargo.toml`, which you edit yourself.

---

## Create a project: `cargo rustango new`

```sh
cargo rustango new <name> [--template api|fullstack|tenant]
                          [--backend postgres|sqlite|mysql|mariadb]
                          [--features <list>] [--telemetry]
```

- **`<name>`**: the project (and crate) name. It must be a valid Cargo crate name (`[A-Za-z_][A-Za-z0-9_-]*`), and the target directory must not already exist.
- **`--template` / `-t`**: which starter to scaffold (default: **fullstack**).
- **`--backend` / `-b`**: which database the project runs on (default: **postgres**). `mariadb` builds with the `mysql` driver and runs a MariaDB dev server; a MariaDB project stays on migrations engine v1 (`makemigrations`, `migrate`), as engine v2 needs MySQL 8.0.16+.
- **`--features` / `-F`**: extra **Rustango** features, comma- or space-separated.
- **`--telemetry`**: send traces and metrics with the add-on crate `rustango-telemetry` (see [Traces and metrics](#traces-and-metrics---telemetry)).
- **`--alias rgo`**: name the dependency `rgo` instead of `rustango` (see [A shorter name](#a-shorter-name-rgo)).
- **`--interactive` / `-i`**: pick from menus instead. A bare `cargo rustango new` on a terminal does the same.
- **`--help` / `-h`**, **`--version`**: usage and version.

Run it with no arguments and it asks:

```text
  rustango — new project
  (enter accepts the default; ctrl-c aborts)

  Project name: shop

  Template
    1) fullstack  ORM + auto-admin + forms — the usual starting point  (default)
    2) api        bare ORM + axum, no admin UI — for JSON-only services
    3) tenant     multi-tenancy: tenant registry + operator console
  > 3

  Database
    1) postgres  every feature, including schema-mode tenancy  (default)
    2) sqlite    a file beside the project — no server to run
    3) mysql     MySQL 8.0+ / MariaDB
  > 1

  Extra features  (numbers, e.g. `1 3 4` — enter for none)
     1) csrf         CSRF protection middleware for form POSTs
     2) sso          OIDC single sign-on for application users
     …
  > 1 2

  Traces and metrics (rustango-telemetry)? [y/N]

  Same thing without the wizard:
    cargo rustango new shop --template tenant --backend postgres --features csrf,sso

  Create it? [Y/n]
```

The wizard sets exactly the fields the flags set and prints the equivalent command line before it writes anything. So using it once teaches the flags, and there is only one code path deciding what a project contains. Off a terminal (a script, a CI job) it fails with a message instead of waiting for an answer nobody is there to give.

### The three templates

Each maps to one of **Rustango**'s three app shapes:

| Template | What you get | Reach for it when |
|---|---|---|
| `api` | Bare ORM + Axum, **no admin** | JSON-only services and microservices |
| `fullstack` *(default)* | ORM + the **auto-admin** | A typical web app with a back-office |
| `tenant` | Multi-tenancy + operator console + per-tenant apps | SaaS hosting many isolated tenants |

**User accounts.** Only `--template tenant` has sign-in for your app's own users built in. With `api` or `fullstack`, the admin login is for staff only; build sign-up and login for your users as in [Getting started, Step 14](getting-started.md#step-14-add-sign-up-login-and-jwt-authentication).

```sh
cargo rustango new myblog                      # fullstack (the default)
cargo rustango new api_demo  --template api
cargo rustango new shop      --template tenant
```

### Choosing a database: `--backend`

```sh
cargo rustango new edge --backend sqlite
cargo rustango new shop --backend mysql
```

`--backend` decides what `cargo run` uses, and shapes the whole project to match: the `DB_*` lines in `.env.example`, the services in `docker-compose.yml`, the `[database]` section in the dev tier, and the README's run instructions. Pick `sqlite` and there is no database service at all: it is a file beside the project, created by the first `cargo run -- dbmigrate apply`.

All three backends stay wired up in the generated `[features]`, so the other two remain one flag away:

```sh
cargo run --no-default-features --features sqlite
```

### Turning on more of the framework: `--features`

```sh
cargo rustango new saas --template tenant --features csrf,sso,cache-redis
```

A template turns on a sensible set; `--features` adds the opt-ins none of them reach:

| Feature | What it adds |
|---|---|
| `csrf` | CSRF protection middleware for form POSTs |
| `sso` / `admin-sso` | OIDC single sign-on, for application users / for the admin site |
| `admin-staff` | Admin logins for staff, limited by roles |
| `passkey` | WebAuthn / passkey authentication |
| `jwt-asym` / `jwt-jwks` | RS256 / ES256 JWTs / verification against a cached JWKS URL |
| `cache-redis` / `cache-page` | Redis cache backend / whole-page response caching |
| `jobs` / `jobs-postgres` | Background job queue, in-process / database-backed so it survives restarts |
| `scheduler` | Fixed-interval background tasks (already in `fullstack` and `tenant`; for `api`) |
| `email-smtp` | SMTP transport for the email framework (already in `fullstack` and `tenant`; for `api`) |
| `mcp` | Model Context Protocol server for AI agents (tenant template only) |
| `http2` | Serve cleartext HTTP/2 (h2c) next to HTTP/1 |
| `azure-identity` | Microsoft Entra ID tokens for Azure services (already in `fullstack` and `tenant`; for `api`) |
| `static-files` / `security-headers` | Static file serving with hashed asset names / security headers and the CSP builder, without the admin |
| `test-client` | In-process HTTP test client, without the admin |
| `testkit` / `test_utils` | Test-only schema builders, factories, and constructors |

With `csrf`, the generated `main.rs` calls `.with_csrf()`, which covers every route: a Bearer or JSON client without a CSRF cookie gets `403`. Replace it with `.with_csrf_config(CsrfConfig::default().token_api_prefix("/api"))` (your API prefix) so those calls need no token. See [Security](security.md#protecting-against-csrf).

`--features tenancy` alone picks `--template tenant`; with another template it is refused, because only the tenant `main.rs` serves tenancy. `cargo rustango new --help` prints this list. Backends are **not** valid here. Pass `--backend` instead. Naming one as a feature is refused, because it would pin that backend on for good, out of reach of the project's `[features]` switch.

### Traces and metrics: `--telemetry`

```sh
cargo rustango new shop --telemetry
```

The project comes ready to show where the time of a slow request goes. The generator adds the add-on crate `rustango-telemetry`, calls `rustango_telemetry::init()` in `main.rs`, and puts two `OTEL_*` lines in `.env.example`. Without an address nothing is sent, so you can leave it in and decide later.

To see your first trace, follow "Telemetry" in the project's own `README.md`: start Jaeger, set the two lines in `.env`, open a page. A worker from `make:worker` sends its traces too. The guide is [Telemetry](telemetry.md).

With `--rustango-path` the crate `rustango-telemetry` must be in the folder next to `rustango`, as in the rustango repository.

### A shorter name: `rgo`

```sh
cargo rgo new shop --alias rgo
```

`--alias rgo` writes the dependency under the name `rgo`, and the generated code uses `rgo::` paths and `#[rgo(...)]` attributes. The crate `rgo` on crates.io belongs to someone else, so this is a rename of the `rustango` package:

```toml
[dependencies]
rgo = { package = "rustango", version = "0.99", default-features = false, features = ["batteries"] }

[features]
postgres = ["rgo/postgres"]
```

```rust
use rgo::prelude::*;

#[derive(Model, Debug, Clone)]
#[rgo(table = "item", display = "name")]
pub struct Item {
    #[rgo(primary_key)]
    pub id: Auto<i64>,
    #[rgo(max_length = 64)]
    pub name: String,
}
```

`#[rgo(...)]` means exactly what `#[rustango(...)]` means, and works whatever you call the dependency. One struct or field uses one name: mixing `#[rustango(...)]` and `#[rgo(...)]` on the same item is a compile error. `manage startapp` and the `make:*` generators read Cargo.toml and write `rgo::` paths and `#[rgo(...)]` too.

---

## What gets generated

Every template writes a self-contained Cargo project:

```text
<name>/
  Cargo.toml            # the rustango dependency + features for this template
  .env.example          # copy to .env (DB_HOST, DB_USER, …, RUSTANGO_SESSION_SECRET, …)
  .gitignore
  rust-toolchain.toml   # selects the `stable` toolchain + rustfmt/clippy/rust-analyzer
  docker-compose.yml    # the database service (none for sqlite) + a cargo-watch dev container
  Dockerfile            # production image (multi-stage, release, non-root)
  Dockerfile.dev        # the dev image docker-compose.yml builds
  .dockerignore
  README.md
  config/               # not written by --template api: it reads env vars only
    default.toml        # settings shared across every environment
    dev_settings.toml   # per-tier overrides …
    staging_settings.toml
    prod_settings.toml
  migrations/           # JSON migration files, starting with 0001_initial.json (commit them)
  system/migrations/    # empty on engine v2; MariaDB (engine v1) generates the framework's tables here
  src/
    lib.rs              # the app as a library: `pub mod models; pub mod urls; pub mod views;`
    main.rs             # the single binary — HTTP server + every manage verb
    models.rs           # your #[derive(Model)] structs
    views.rs            # request handlers ("views")
    urls.rs             # pub fn api() -> Router that aggregates your routes
```

### One binary for everything

`src/main.rs` is the only entrypoint. It boots the HTTP server **and** dispatches every `manage` verb. There is no separate manage script or `src/bin/manage.rs`. The modules live in the library target (`src/lib.rs`), so `main.rs` reaches them by crate name, and so can a worker binary under `src/bin/`. The api template's `main.rs`, trimmed:

```rust
use myapp::urls;

#[rustango::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    rustango::env::load_dotenv();
    rustango::manage::Cli::new()
        .api(urls::api())
        .with_health()   // /health + /ready endpoints (every template)
        .run()
        .await
}
```

So `cargo run` starts the server, and `cargo run -- <verb>` runs migrations, generators, and the rest.

### Migrations: engine v2 from the start

A new project runs on [migrations engine v2](migrations-v2.md). `migrations/0001_initial.json` is the file
`cargo run -- dbmigrate make` writes for the starter `Item` model, so the first `cargo run -- dbmigrate apply`
creates the framework's tables (they ship in **Rustango**) and `item`. After you change a model, run
`dbmigrate make`, then `dbmigrate apply`. A `--backend mariadb` project gets no `0001_initial.json` and stays on
engine v1 (`makemigrations`, `migrate`), as engine v2 needs MySQL 8.0.16+.

How the templates differ inside `main.rs` / `urls.rs`:

- **api**: no admin; `urls::api()` simply aggregates your own routes.
- **fullstack**: same `urls.rs`, plus `admin_prefix(&settings)` and an `admin_router(pool, &settings)` helper that `main.rs` mounts with `Cli::try_nest_with(urls::admin_prefix(&settings), …)`, built from the server's pool. The prefix is `[admin] url_prefix` (or `[routes] admin_url`), else `/admin`. `main.rs` loads the settings once and passes them to the `Cli` with `with_loaded_settings`. It takes `rustango::sql::Pool`, so it names no driver, and sits behind a login: create the account with `cargo run -- create-admin <username> --superuser` (see [getting started, Step 11](getting-started.md#step-11-turn-on-the-auto-admin)).
- **tenant**: `main.rs` adds `.tenancy()`, serving the operator console at the apex domain and each tenant under its own subdomain, and `.with_tenant_provisioning("migrations")` for the console's **New tenant** and **Database servers** pages (delete it to turn them off; saving a server needs `RUSTANGO_SECRET_KEY`). The first `cargo run -- dbmigrate apply` migrates the registry and the framework's tables, then every tenant; no extra setup.

### Layered configuration

Settings load `config/default.toml` first, then `config/<RUSTANGO_ENV>_settings.toml` on top. `RUSTANGO_ENV` defaults to `dev`, so a freshly scaffolded `cargo run` works with no edits; set `RUSTANGO_ENV=prod` in production to pick up `prod_settings.toml`.

The environment always wins over the files. `RUSTANGO__SECTION__KEY` overrides `[section] key`, and a few keys also have a bare env var that wins over both: the `DB_*` vars (or `DATABASE_URL`) for `[database]`, `RUSTANGO_BIND` for `[server] bind`, `RUSTANGO_SERVE_RUNTIME` for `[server] runtime`, `RUSTANGO_MAX_CONNECTIONS`, `RUSTANGO_HEADER_READ_TIMEOUT_SECS` and `RUSTANGO_KEEP_ALIVE_TIMEOUT_SECS` for the `[server]` keys of the same name, `RUSTANGO_APEX_DOMAIN` for `[tenancy] apex_domain`, `RUSTANGO_PROBE_ADDR` for `[workers] probe_addr`. So the database address comes from `DB_*` / `DATABASE_URL`, then `RUSTANGO__DATABASE__*`, then `[database]`; the prod tier refuses an address from a settings file. See [Where the database is](database-tuning.md#where-the-database-is). `cargo run -- check --settings` lists every key and where its value comes from, with secrets hidden.

A key that nothing reads, often a typo such as `[server] bnd`, is skipped with a warning on stderr, so an older binary can still read a newer file. To make it an error instead, start the app with `RUSTANGO_CONFIG_STRICT=1` (`true`, `yes` and `on` work too). A deploy script is a good place for it: a typo then stops the release instead of hiding in the logs.

`[server] runtime` switches the server between `"shared"` (the default) and `"per-core"`, one runtime per CPU core. Read [Switch and switch back](speed-tuning.md#switch-and-switch-back) before you change it. The [connection limits](speed-tuning.md#connection-limits) are there too.

The dev and staging files set a `[brand] tagline` of `dev` and `staging`. To change it, or to set your own name and logo, see [Branding](operator-console.md#branding) and the admin's [config keys](admin.md#config-admin-and-brand).

### Settings that do not take effect on their own

Not every key is read by the framework. Keys that did nothing were removed in 0.62.0 (`[sso]`, `[admin] primary_color` / `csrf_cookie_secure`); a file or `RUSTANGO__*` var that still sets one fails to load and names what to use instead.

| Key | Status |
|---|---|
| `[audit] retention_days` | Read by `audit-cleanup` when given neither `--days` nor `--keep-last`; schedule that verb. |
| `[jobs]`, `[i18n]`, `[mcp]`, `[auth.jwt]` TTLs | User-wired: read only by the constructor you call (`jobs::inmemory_from_settings`, `Translator::from_settings`, `mcp::secure_tenant_router_from_settings`, `auth_routes::Config::with_jwt_settings`). |
| `[admin]` | A tenancy app reads it. A single-database app reads it only through `admin::Builder::from_settings`. |
| `[mail] admins`, `managers`, `server_email`, `email_subject_prefix` | Read only by `email::mail_admins` and `mail_managers`. |

### First run

```sh
cd <name>
cp .env.example .env                     # then set DB_HOST=localhost in it
docker compose up -d --no-deps postgres  # only the database: the rust service holds 8080
cargo run -- dbmigrate make              # after a model change; 0001_initial already holds `item`
cargo run -- dbmigrate apply             # apply pending migrations
cargo run -- create-admin admin --superuser  # fullstack: the admin login (any username)
cargo run -- create-operator ops              # tenant: the operator console login
cargo run                                # serve
cargo run -- --help                      # see every manage verb
```

---

## Add a feature module: `manage startapp`

Scaffold a self-contained module of related models, views, and routes:

```sh
cargo run -- startapp blog
```

It writes `src/blog/` containing `mod.rs`, `models.rs` (a starter model named after the singularized app, so `blog` → `Blog`), `views.rs`, `urls.rs`, and `tests.rs`, then declares the module in `src/lib.rs` (`pub mod blog;`; `mod blog;` in `src/main.rs` on a project without a `lib.rs`) and merges its routes into `urls::api()`. It then prints the next steps in your engine's verbs: `dbmigrate make` and `dbmigrate apply` on engine v2, `makemigrations` and `migrate` on engine v1.

Options:

- **`--into <dir>`**: scaffold under `src/<dir>/` instead (`--into apps` writes `src/apps/blog/`); it prints the parent `mod` and `urls.rs` lines to add.
- **`--with-manage-bin`**: also emit a `src/bin/manage.rs` (for layouts that prefer a separate manage binary).

---

## Generate single files: the `make:*` commands

Inside a project, the `make:*` verbs scaffold one file at a time. The full per-flag reference lives in the [manage CLI reference](manage.md); the common shapes are:

| Command | Generates |
|---|---|
| `make:viewset <Name> [--model <M>]` | A CRUD ViewSet: the six REST routes over one model |
| `make:views <Model>` | The HTML pages of one model: list, detail, create, edit and delete. Not in the `api` template, which has no HTML |
| `make:serializer <Name> [--model <M>]` | A serializer for request/response shaping |
| `make:api_routes <app>` | An API route aggregator for an app |
| `make:form <Name>` | An HTML form with validation |
| `make:job <Name>` | A background job handler |
| `make:scheduled <Name>` | A fixed-interval task for `scheduler::Scheduler` |
| `make:worker <Name>` | A worker binary under `src/bin/` that drains the job queue |
| `make:notification <Name>` | An email notification: a struct that builds an `Email` |
| `make:middleware <Name>` | A middleware skeleton |
| `make:test <Name>` | A test module using the in-process test client |

```sh
cargo run -- make:viewset PostViewSet --model Post
cargo run -- make:views Post
cargo run -- make:serializer PostSerializer --model Post
cargo run -- make:test post_smoke
```

---

## A typical flow

```sh
cargo rustango new myblog                              # 1. scaffold the project
cd myblog
cargo run -- startapp blog                             # 2. add a feature module
# …rename the starter `Blog` in src/blog/models.rs to `Post`, add fields…
cargo run -- dbmigrate make                            # 3. generate a migration
cargo run -- dbmigrate apply                           # 4. apply it
cargo run -- make:viewset PostViewSet --model Post     # 5. expose a JSON API
cargo run -- make:views Post                           # 6. or HTML pages for it
cargo run                                              # 7. serve the URLs they printed
```
