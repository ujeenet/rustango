//! File body templates for `cargo rustango new`.
//!
//! Templates are plain `const &str` (or builder fns when they need
//! interpolation). Keeping them in-source means the binary has zero
//! runtime filesystem dependency and `cargo install cargo-rustango`
//! ships everything in one artifact. CI snapshot-tests the generated
//! output by running `cargo check` on each template.

use super::{Backend, DepName, Engine, Template};

// ---------------- Cargo.toml ----------------

/// `[dependencies]` of every generated project after `rustango`. The project
/// name must not match one (#2287), so this list is the only copy.
const DEPENDENCIES: &[(&str, &str)] = &[
    (
        "tokio",
        r#"{ version = "1", features = ["macros", "rt-multi-thread", "sync", "signal", "net"] }"#,
    ),
    (
        "axum",
        r#"{ version = "0.8", default-features = false, features = ["tokio", "http1", "json", "form", "query"] }"#,
    ),
    ("tower", r#"{ version = "0.5", features = ["util"] }"#),
    ("serde", r#"{ version = "1", features = ["derive"] }"#),
    ("serde_json", r#""1""#),
    (
        "chrono",
        r#"{ version = "0.4", default-features = false, features = ["serde", "clock"] }"#,
    ),
    ("tracing", r#""0.1""#),
    (
        "tracing-subscriber",
        r#"{ version = "0.3", features = ["env-filter"] }"#,
    ),
    ("mimalloc", r#"{ version = "0.1", optional = true }"#),
];

/// The end of the axum feature list, and the same with `multipart` added.
const AXUM_LAST_FEATURE: &str = r#""query"]"#;
const AXUM_WITH_MULTIPART: &str = r#""query", "multipart"]"#;

/// Every crate a generated `Cargo.toml` can name, `rustango` included.
pub fn dependency_names() -> impl Iterator<Item = &'static str> {
    ["rustango"]
        .into_iter()
        .chain(DEPENDENCIES.iter().map(|(n, _)| *n))
}

/// `s` as a TOML basic string, so a Windows path or a quote stays data.
pub fn toml_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

pub fn cargo_toml(
    name: &str,
    template: Template,
    backend: Backend,
    features: &[String],
    rustango_path: Option<&str>,
    dep: DepName,
) -> String {
    let rustango_dep = template.rustango_dep(rustango_path, features, dep);
    let default_backend = backend.feature();
    let krate = dep.ident();

    // `uploads` takes an axum `Multipart`: name the feature here, not only through rustango.
    let wants_multipart = template
        .base_features()
        .iter()
        .copied()
        .chain(features.iter().map(String::as_str))
        .any(|f| matches!(f, "uploads" | "batteries" | "tenancy"));
    let deps = DEPENDENCIES
        .iter()
        .map(|(n, v)| match *n {
            "axum" if wants_multipart => format!(
                "{n} = {}",
                v.replace(AXUM_LAST_FEATURE, AXUM_WITH_MULTIPART)
            ),
            _ => format!("{n} = {v}"),
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        r#"[package]
name = "{name}"
version = "0.1.0"
edition = "2021"

# Empty `[workspace]` table makes this project standalone: if a parent
# directory has its own workspace `Cargo.toml`, cargo would otherwise
# refuse to build (see "current package believes it's in a workspace
# when it's not"). This declaration severs that link without taking on
# any workspace members. Delete it if you intentionally want the
# project to be a member of a parent workspace.
[workspace]

[dependencies]
# `rustango` re-exports every proc-macro (Model / Form / ViewSet /
# Serializer / embed_migrations / main), so you do NOT need to depend
# on `rustango-macros` directly. Use `{krate}::Model` etc.
{krate} = {rustango_dep}
{deps}

[dev-dependencies]
tokio = {{ version = "1", features = ["macros", "rt-multi-thread"] }}

# Backend switch: `default` picks the one `cargo run` uses; switch with
# e.g. `cargo run --no-default-features --features sqlite,mimalloc`.
[features]
default = ["{default_backend}", "mimalloc"]
postgres = ["{krate}/postgres"]
sqlite = ["{krate}/sqlite"]
mysql = ["{krate}/mysql"]
# mimalloc as the global allocator (src/main.rs); drop it to use the system one.
mimalloc = ["dep:mimalloc"]

# `#[derive(Model)]` expands `inventory`, whose 0.3.26 names `target_os = "qnx"`,
# a value older rustc (1.94, 1.96) does not know.
[lints.rust]
unexpected_cfgs = {{ level = "warn", check-cfg = ['cfg(target_os, values("qnx"))'] }}
"#
    )
}

// ---------------- .env.example ----------------

pub fn env_example(name: &str, template: Template, backend: Backend) -> String {
    // In the compose network the service name is the host.
    let database: String = backend
        .database_parts(name, backend.service().unwrap_or_default())
        .into_iter()
        .map(|(key, value)| format!("DB_{}={value}\n", key.to_ascii_uppercase()))
        .collect();
    // Only a tenancy project has an operator console and tenant secrets.
    let (apex, reseal) = if template == Template::Tenant {
        (
            "\n# Apex domain the operator console is served on.\nRUSTANGO_APEX_DOMAIN=localhost\n# Port in tenant links (`create-tenant` output, redirects): the dev\n# server's. Unset or 443 behind a proxy that serves the default port.\nRUSTANGO_TENANT_PORT=8080\n",
            "\n# Rotation: old key here, new one above, then\n# `cargo run -- reseal-tenant-secrets --apply`.",
        )
    } else {
        ("", "\n# Rotation: old key here, new one above.")
    };
    let bind_note = if template.reads_settings() {
        "# Bind address. Unset, the tier's `[server] bind` applies (127.0.0.1 in
# dev); docker-compose.yml sets 0.0.0.0 for the container only."
    } else {
        "# Bind address. Unset, 127.0.0.1:8080 (0.0.0.0:8080 when RUSTANGO_ENV is
# staging or prod); docker-compose.yml sets 0.0.0.0 for the container only."
    };
    // SQLite is a file in the bind mount, so there is no host to swap.
    let host_note = match backend.service() {
        Some(svc) => format!(
            "# Defaults suit `docker compose up -d`; the database name matches
# docker-compose.yml. Running cargo on the host instead of in the rust
# container? Change `DB_HOST={svc}` to `DB_HOST=localhost`."
        ),
        None => "# SQLite needs no database server — the file lives beside the
# project and is created on first `cargo run -- dbmigrate apply`."
            .to_owned(),
    };
    format!(
        "# Copy to .env and edit for your environment; src/main.rs loads it at startup.
{host_note}
# In production give the password as a file: DB_PASSWORD_FILE=/run/secrets/db.
# Together they win over a DATABASE_URL in this file. A DATABASE_URL set in
# your shell wins over this file.
{database}{bind_note}
# RUSTANGO_BIND=127.0.0.1:8080

# This is a developer's machine. On a server set `prod`: the server then
# refuses unsafe settings, and login cookies need HTTPS.
RUSTANGO_ENV=dev
{apex}
# Session signing key — base64 of at least 32 bytes. Outside prod a bad
# value only warns at boot and the key saved in ./var/ is used instead;
# on prod the server refuses to start. Leave it commented in development;
# set a real one in production and keep it out of source control:
#   RUSTANGO_SESSION_SECRET=$(openssl rand -base64 32)
# RUSTANGO_SESSION_SECRET=

# Encryption key for sealed secrets: saved database server passwords,
# tenant database URLs, EncryptedString fields. Any string of 32 or more
# characters (it is hashed into the key); back it up: without it sealed
# values cannot be read. Unset on the dev and test tiers, a key is
# generated and saved in ./var/; staging and prod must set it.
#   RUSTANGO_SECRET_KEY=$(openssl rand -base64 48)
# RUSTANGO_SECRET_KEY={reseal}
# RUSTANGO_SECRET_KEY_PREVIOUS=

# Log filter, standard RUST_LOG syntax. Default is `info,sqlx=warn`.
# Production sets this in the orchestrator rather than here.
# RUST_LOG=info,my_app=debug
"
    )
}

// ---------------- .gitignore ----------------

/// What a generated project must never commit.
///
/// `var/` is the one that matters and was missing. When
/// `RUSTANGO_SESSION_SECRET` is unset, the server generates a signing
/// key and writes it to `./var/.rustango_session.key` — plus
/// `.rustango_tenant_session.key` and `.rustango_operator_session.key`
/// on a tenancy project. So `cargo run` followed by `git add .`
/// committed a session signing key, on the very first run, in a
/// three-line `.gitignore` that did not mention the directory.
///
/// `.env.*` too (`.env.local`, `.env.prod`): only `.env.example` is safe.
///
/// `*.db*` for the same reason in a different register: a
/// sqlite-backend project otherwise commits its development database.
/// (The generated `.dockerignore` already excluded those and this file
/// did not, which is the asymmetry that made it easy to miss.)
pub const GITIGNORE: &str = "/target
/.env
/.env.*
!/.env.example

# Runtime state. The server writes generated session signing keys here
# when RUSTANGO_SESSION_SECRET is unset — never commit them.
/var/

# Local databases (sqlite backend, test fixtures).
*.db
*.db-wal
*.db-shm
*.db-journal
*-migrate.lock*

*.log
";

// ---------------- rust-toolchain.toml ----------------

/// Point rustup at `stable` in the new project so users on macOS who
/// have Homebrew's older `rust` binary on PATH (currently 1.86) don't
/// get the "rustc 1.86.0 is not supported by the following packages"
/// error when they `cd` into the project. rustup reads this file and
/// uses the named toolchain inside the project regardless of which
/// cargo they invoked.
///
/// Deliberately **not** an exact version. rustango's MSRV lives in
/// `Cargo.toml` (`rust-version`), which is a floor — a generated app
/// has no reason to be held *at* that floor, and pinning one would
/// leave every project born on an ageing compiler. A stale exact pin
/// also breaks IDE support: rust-analyzer refuses toolchains much
/// older than itself, so VS Code warns that the channel is too old
/// and silently drops to no IDE services.
///
/// `components` is the second half of that fix — it makes the editor
/// use the toolchain's own rust-analyzer rather than the one bundled
/// with the extension. Mirrors this repo's own `rust-toolchain.toml`.
pub const RUST_TOOLCHAIN: &str = "[toolchain]
channel = \"stable\"
components = [\"rustfmt\", \"clippy\", \"rust-analyzer\"]
";

// ---------------- docker-compose.yml ----------------

/// Bundle a working Postgres + Rust hot-reload dev stack out of the
/// box (#86). The `rust` service runs `cargo watch -x run` against
/// the bind-mounted source tree; the three named volumes
/// (`cargo-target`, `cargo-registry`, `cargo-git`) preserve
/// incremental build state across container restarts so a fresh
/// `docker compose up` doesn't trigger a full from-scratch rebuild.
///
/// Users who prefer running cargo on the host can simply ignore the
/// `rust` service and run the postgres service standalone with
/// `docker compose up -d postgres`.
pub fn docker_compose(name: &str, backend: Backend) -> String {
    let db_service = match backend {
        Backend::Postgres => format!(
            r#"  postgres:
    image: postgres:16-alpine
    environment:
      POSTGRES_USER: rustango
      POSTGRES_PASSWORD: rustango
      POSTGRES_DB: {name}_dev
    # Without this the data lives in the container's writable layer, so
    # `docker compose down` deletes your development database and `up`
    # hands back an empty one, with nothing said either way.
    volumes:
      - postgres-data:/var/lib/postgresql/data
    ports:
      # Loopback only: the password above is public.
      - "127.0.0.1:5432:5432"
    healthcheck:
      test: ["CMD-SHELL", "pg_isready -U rustango -d {name}_dev"]
      interval: 2s
      timeout: 2s
      retries: 20

"#
        ),
        Backend::Mysql => format!(
            r#"  mysql:
    image: mysql:8
    # Case-sensitive like PostgreSQL/SQLite; the stock `_ai_ci` ignores case.
    command: --character-set-server=utf8mb4 --collation-server=utf8mb4_0900_as_cs
    environment:
      MYSQL_ROOT_PASSWORD: rustango
      MYSQL_DATABASE: {name}_dev
      MYSQL_USER: rustango
      MYSQL_PASSWORD: rustango
    # Without this the data lives in the container's writable layer, so
    # `docker compose down` deletes your development database and `up`
    # hands back an empty one, with nothing said either way.
    volumes:
      - mysql-data:/var/lib/mysql
    ports:
      # Loopback only: the password above is public.
      - "127.0.0.1:3306:3306"
    healthcheck:
      test: ["CMD-SHELL", "mysqladmin ping -h 127.0.0.1 -u rustango -prustango"]
      interval: 2s
      timeout: 2s
      retries: 30

"#
        ),
        // MySQL's `utf8mb4_0900_as_cs` is missing on most MariaDB versions.
        Backend::Mariadb => format!(
            r#"  mariadb:
    image: mariadb:11.4
    # Case-sensitive like PostgreSQL/SQLite; the stock `_ai_ci` ignores case.
    command: --character-set-server=utf8mb4 --collation-server=utf8mb4_uca1400_as_cs
    environment:
      MARIADB_ROOT_PASSWORD: rustango
      MARIADB_DATABASE: {name}_dev
      MARIADB_USER: rustango
      MARIADB_PASSWORD: rustango
    # Without this the data lives in the container's writable layer, so
    # `docker compose down` deletes your development database and `up`
    # hands back an empty one, with nothing said either way.
    volumes:
      - mariadb-data:/var/lib/mysql
    ports:
      # Loopback only: the password above is public.
      - "127.0.0.1:3306:3306"
    healthcheck:
      test: ["CMD", "healthcheck.sh", "--connect", "--innodb_initialized"]
      interval: 2s
      timeout: 2s
      retries: 30

"#
        ),
        // A file in the bind mount — nothing to run.
        Backend::Sqlite => String::new(),
    };
    // Declared only when the matching service exists — compose errors on a
    // volume that nothing mounts, and SQLite has no service at all.
    let db_volume = match backend {
        Backend::Postgres => "  postgres-data:\n",
        Backend::Mysql => "  mysql-data:\n",
        Backend::Mariadb => "  mariadb-data:\n",
        Backend::Sqlite => "",
    };
    let (skip_hint, depends_on) = match backend.service() {
        Some(svc) => (
            format!(
                "  # Skip it and run cargo on the host with\n  \
                 # `docker compose up -d --no-deps {svc}`."
            ),
            format!("    depends_on:\n      {svc}:\n        condition: service_healthy\n"),
        ),
        // Nothing else to boot, so skipping it means not using compose.
        None => (
            "  # Skip it by running `cargo run` on the host — with SQLite\n  \
             # there is nothing else compose needs to start."
                .to_owned(),
            String::new(),
        ),
    };
    format!(
        r#"services:
{db_service}  # Hot-reload Rust dev container. `cargo watch -x run` rebuilds and
  # restarts the binary on every source edit.
{skip_hint}
  rust:
    # Dockerfile.dev, not Dockerfile: the plain one is the deployable
    # release image, which copies the source in and would defeat the
    # bind mount below.
    build:
      context: .
      dockerfile: Dockerfile.dev
{depends_on}    env_file:
      - .env
    volumes:
      - ./:/app
      - cargo-target:/app/target
      - cargo-registry:/usr/local/cargo/registry
      - cargo-git:/usr/local/cargo/git
    environment:
      CARGO_TARGET_DIR: /app/target
      CARGO_INCREMENTAL: "1"
      # All interfaces inside the container, so the port mapping reaches it.
      RUSTANGO_BIND: 0.0.0.0:8080
    command: bash -c "cargo watch -x run"
    ports:
      # Loopback only: a dev server is not for the network.
      - "127.0.0.1:8080:8080"

volumes:
{db_volume}  cargo-target:
  cargo-registry:
  cargo-git:
"#
    )
}

// ---------------- Dockerfile ----------------

/// Companion to [`docker_compose`] — a thin Rust dev image with
/// `cargo-watch` preinstalled. The image stays small because all
/// project sources land via the bind mount; this image only needs
/// the toolchain + cargo-watch installed.
///
/// Tracks the latest Rust 1.x release, matching the `stable` channel
/// in `rust-toolchain.toml` — see [`RUST_TOOLCHAIN`] for why neither
/// is pinned to an exact version. Pin both together (`rust:1.90` +
/// `channel = "1.90"`) if you need byte-reproducible dev images.
///
/// This is `Dockerfile.dev`. The plain `Dockerfile` is
/// [`dockerfile_prod`] — see its docs for why a project needs both.
///
/// `RUSTUP_TOOLCHAIN` names the image's own toolchain: the bind-mounted
/// `rust-toolchain.toml` says `stable`, which the image lacks, so rustup
/// would download it again on every container run.
pub fn dockerfile_dev() -> &'static str {
    "FROM rust:1\n\
     # The image's own toolchain, not rust-toolchain.toml's `stable`.\n\
     ENV RUSTUP_TOOLCHAIN=$RUST_VERSION\n\
     \n\
     WORKDIR /app\n\
     \n\
     RUN cargo install cargo-watch\n\
     # Not root. New volumes take the owner of these folders.\n\
     RUN useradd --uid 1000 --create-home app \\\n    \
     && mkdir -p /app/target /usr/local/cargo/registry /usr/local/cargo/git \\\n    \
     && chown -R app:app /app /usr/local/cargo\n\
     USER app\n"
}

/// The image you actually deploy.
///
/// For a long time the only generated Dockerfile was [`dockerfile_dev`],
/// which builds nothing: it installs a toolchain and waits for a bind
/// mount. That is right for the hot-reload loop and wrong for every
/// other purpose — it runs the **debug** profile, needs the source tree
/// mounted at run time, and runs as root. A generated project could be
/// developed in Docker but not shipped in it.
///
/// So: multi-stage, release profile, sources copied in rather than
/// mounted, and a runtime stage that carries only the binary. The two
/// stages must agree on libc, hence `bookworm` on both — a
/// `bookworm`-built binary will not start on `bullseye`.
///
/// `--locked` is deliberate once `Cargo.lock` exists: a deploy image is
/// exactly where an unnoticed dependency bump should fail the build rather
/// than ship. A fresh project has no lock yet, so the first build resolves.
pub fn dockerfile_prod(name: &str, template: Template, engine: Engine) -> String {
    // Only a template that reads `config/` writes one for the image to copy.
    let config = if template.reads_settings() {
        "COPY config /app/config\n"
    } else {
        ""
    };
    // Only a template with sessions (the admin, the consoles) needs a session key.
    let (run_keys, keys_note) = if template == Template::Api {
        (
            "-e RUSTANGO_SECRET_KEY=...",
            "# The image runs on the prod tier, which needs RUSTANGO_SECRET_KEY\n# (`openssl rand -base64 48`).",
        )
    } else {
        (
            "-e RUSTANGO_SESSION_SECRET=... -e RUSTANGO_SECRET_KEY=...",
            "# The image runs on the prod tier, which needs RUSTANGO_SESSION_SECRET\n# (`openssl rand -base64 32`) and RUSTANGO_SECRET_KEY (`openssl rand -base64 48`).",
        )
    };
    let migrations_note = match engine {
        Engine::V1 => {
            "`system/` holds the framework's\n# own migrations: without it `migrate` skips framework schema changes."
        }
        Engine::V2 => "Engine v2 ships the\n# framework's own tables in the binary, so `system/` stays out.",
    };
    let copies: String = engine
        .runtime_dirs()
        .iter()
        .map(|dir| format!("COPY {dir} /app/{dir}\n"))
        .collect();
    format!(
        r#"# The deployable image. `Dockerfile.dev` is the hot-reload one
# docker-compose.yml uses; this one is for shipping.
#
#   docker build -t {name}:latest .
#   docker run --rm -p 8080:8080 -e DB_HOST=... -e DB_USER=... \
#     -e DB_PASSWORD=... -e DB_NAME=... \
#     {run_keys} {name}:latest
#
{keys_note}
#
# Pick a non-default backend at build time (NO_DEFAULT drops mimalloc unless listed):
#   docker build --build-arg FEATURES=sqlite,mimalloc --build-arg NO_DEFAULT=1 .

FROM rust:1-bookworm AS builder
# The image's own toolchain, not rust-toolchain.toml's `stable`.
ENV RUSTUP_TOOLCHAIN=$RUST_VERSION
ARG FEATURES=""
ARG NO_DEFAULT=""
WORKDIR /src
COPY . .
# Incremental compilation only grows the cache in a one-shot image build.
ENV CARGO_INCREMENTAL=0
RUN set -eux; \
    flags="--release"; \
    if [ -f Cargo.lock ]; then flags="$flags --locked"; fi; \
    if [ -n "$NO_DEFAULT" ]; then flags="$flags --no-default-features"; fi; \
    if [ -n "$FEATURES" ]; then flags="$flags --features $FEATURES"; fi; \
    cargo build $flags; \
    mkdir -p /out; \
    cp target/release/{name} /out/

# Same Debian release as the builder: the binary links the builder's glibc.
FROM debian:bookworm-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl \
 && rm -rf /var/lib/apt/lists/*
COPY --from=builder /out/{name} /usr/local/bin/{name}
# Migrations and settings are read at run time, so they travel with the
# binary rather than being baked into it. {migrations_note}
{copies}{config}# Never root. The numeric id keeps the ownership stable if the image is
# rebuilt on a host whose useradd picks a different one.
RUN useradd --uid 10001 --create-home app && chown -R 10001 /app
USER 10001
WORKDIR /app
# A release image runs the prod tier. Unset, the dev tier would load and
# bind 127.0.0.1, which the port mapping cannot reach.
ENV RUSTANGO_ENV=prod
EXPOSE 8080
# `.with_health()` mounts /health; drop this line if you removed it.
HEALTHCHECK --interval=5s --timeout=3s --start-period=20s --retries=12 \
  CMD curl -fsS http://127.0.0.1:8080/health || exit 1
CMD ["{name}"]
"#
    )
}

// ---------------- .dockerignore ----------------

/// Without this, `docker build .` sends the whole working tree to the
/// daemon — `target/` included, which is gigabytes, and `.env`, which is
/// secrets. Both then land in the image.
///
/// It matters for [`dockerfile_dev`] too: that image mounts the source
/// rather than copying it, but the build context is still uploaded.
pub const DOCKERIGNORE: &str = "\
# Build output — the image builds its own, and this is the single
# biggest thing that would otherwise be uploaded to the daemon.
target/
**/target/

# Secrets. `.env.example` is the committed template and is safe.
.env
.env.*
!.env.example

# Runtime state: generated session keys and the MCP agent secret.
var/

# Local databases — a SQLite file here would be baked into the image.
*.db
*.db-wal
*.db-shm
*.db-journal
*-migrate.lock*

# Nothing in the image needs these.
.git/
.gitignore
node_modules/
**/node_modules/
";

// ---------------- README.md ----------------

pub fn readme(name: &str, template: Template, backend: Backend) -> String {
    let template_label = match template {
        Template::Api => "api (bare ORM + axum, no admin)",
        Template::Fullstack => "fullstack (ORM + auto-admin)",
        Template::Tenant => "tenant (multi-tenancy + operator console)",
    };
    let backend_label = backend.label();
    // Engine v2 refuses MariaDB: say so before a dev setup adopts it.
    let engine_note = if backend == Backend::Mariadb {
        "\nMariaDB projects use migrations engine v1 (`makemigrations`, `migrate`);\n\
         engine v2 (`manage dbmigrate`) needs MySQL 8.0.16+ and refuses MariaDB.\n"
    } else {
        "\nThe project runs on migrations engine v2: `migrations/0001_initial.json`\n\
         creates the starter `item` table. After you change a model, run\n\
         `cargo run -- dbmigrate make`, then `cargo run -- dbmigrate apply`.\n"
    };
    let (make, apply) = migrate_verbs(backend);
    let host_block = host_steps(template, backend);
    let (up_line, host_title) = match backend.service() {
        Some(svc) => (
            format!("docker compose up -d                 # boots {svc} + rust + cargo-watch"),
            format!("Cargo on the host (Docker just for {svc})\n\n"),
        ),
        None => (
            "docker compose up -d                 # boots rust + cargo-watch".to_owned(),
            "Cargo on the host (no Docker at all)\n\n\
             SQLite is a file next to the project, so nothing else has to be running.\n\n"
                .to_owned(),
        ),
    };
    let docker_make = if backend.engine_v2() {
        String::new()
    } else {
        format!("docker compose run --rm rust cargo run -- {make}\n")
    };
    let docker_admin = match first_account(template) {
        Some((verb, _)) => format!("docker compose run --rm rust cargo run -- {verb}\n"),
        None => String::new(),
    };
    let tenant_note = match template {
        Template::Tenant => tenant_dev_note(backend),
        _ => String::new(),
    };
    let docker_path = format!(
        "All-in-Docker (hot-reload via cargo-watch)

```sh
cp .env.example .env
{up_line}
{docker_make}docker compose run --rm rust cargo run -- {apply}
{docker_admin}# server lives at http://localhost:8080 — edits to src/ trigger rebuild
```

The `rust` service runs `cargo watch -x run` against the bind-mounted
source tree. Three named volumes preserve incremental build state
across container restarts so a fresh `up` doesn't recompile from
scratch."
    );
    let host_path = format!("{host_title}```sh\n{host_block}```");
    // The shorter way first: SQLite needs no Docker.
    let (first, second) = match backend.service() {
        Some(_) => (docker_path, host_path),
        None => (host_path, docker_path),
    };
    let system_line = if backend.engine_v2() {
        "system/migrations/ — stays empty: engine v2 ships the framework's tables in rustango; the image skips it"
    } else {
        "system/migrations/ — the framework's own migrations (commit them too; the image ships them)"
    };
    format!(
        r#"# {name}

Generated with `cargo rustango new {name}` — template `{template_label}`,
backend `{backend_label}`.
{engine_note}
## Run locally — two paths

### A. {first}

### B. {second}

Either way: `cargo run` (no args) is `runserver`. Every other
management verb (`{make}`, `{apply}`, `startapp`, `check`, …)
flows through the same binary via `rustango::manage::Cli` — see
`src/main.rs`.
{tenant_note}
## Project layout

```text
src/
  main.rs         — Cli::new().api(urls::api()).run() boots both server + verbs
  lib.rs          — the app's modules; main.rs and src/bin/* reach them by crate name
  models.rs       — every #[derive(Model)] lives here
  views.rs        — request handlers
  urls.rs         — pub fn api() -> Router aggregator

migrations/       — JSON migration files (committed to git)
{system_line}
```

Adding a new model is one struct in `models.rs`; the auto-admin sees
it immediately. See <https://github.com/ujeenet/rustango> for the full
feature list.

If rustango helps you, please give it a star on GitHub:
<https://github.com/ujeenet/rustango>. It helps others find the project.
[Rustango CMS](https://github.com/ujeenet/rustango-cms) is a CMS built on it.
"#
    )
}

/// The verb that makes the first account a template's login accepts, and
/// what it signs into. The bare admin lets only superusers in; the tenant
/// console only operators. A real name, not `<username>`: PowerShell
/// reads `<` as an operator.
fn first_account(template: Template) -> Option<(&'static str, &'static str)> {
    match template {
        Template::Fullstack => Some((
            "create-admin admin --superuser",
            "the admin login (any username)",
        )),
        Template::Tenant => Some((
            "create-operator ops",
            "the operator console login (any username)",
        )),
        Template::Api => None,
    }
}

/// Getting a fresh project running with cargo on the host: the README's
/// "on the host" path and the scaffolder's "next:" list, so the two cannot drift.
fn host_steps(template: Template, backend: Backend) -> String {
    let mut steps: Vec<(String, String)> = Vec::new();
    let mut step = |cmd: &str, note: &str| steps.push((cmd.to_owned(), note.to_owned()));
    match backend.service() {
        Some(svc) => {
            step("cp .env.example .env", "then set `DB_HOST=localhost` in it");
            step(
                &format!("docker compose up -d --no-deps {svc}"),
                "only the database: the rust service holds 8080",
            );
        }
        None => step("cp .env.example .env", ""),
    }
    let (make, apply) = migrate_verbs(backend);
    // On engine v2 the project ships its first migration.
    if !backend.engine_v2() {
        step(
            &format!("cargo run -- {make}"),
            "generate the framework's (and your) tables",
        );
    }
    step(
        &format!("cargo run -- {apply}"),
        match backend {
            Backend::Sqlite => "creates the database file and applies migrations",
            _ => "apply pending migrations",
        },
    );
    if let Some((verb, note)) = first_account(template) {
        step(&format!("cargo run -- {verb}"), note);
    }
    step("cargo run", "boot the HTTP server");
    step("cargo run -- --help", "full verb list");
    let width = steps.iter().map(|(cmd, _)| cmd.len()).max().unwrap_or(0);
    steps
        .into_iter()
        .map(|(cmd, note)| match note.as_str() {
            "" => format!("{cmd}\n"),
            note => format!("{cmd:<width$}  # {note}\n"),
        })
        .collect()
}

/// The verbs that write and apply migrations: engine v2's, or engine v1's
/// on MariaDB.
fn migrate_verbs(backend: Backend) -> (&'static str, &'static str) {
    if backend.engine_v2() {
        ("dbmigrate make", "dbmigrate apply")
    } else {
        ("makemigrations", "migrate")
    }
}

/// Where the first engine v2 migration lives in a new project.
pub const FIRST_MIGRATION_PATH: &str = "migrations/0001_initial.json";

/// What `cargo run -- dbmigrate make` writes for the starter `Item` model
/// of [`models_rs`]; the generated-project test checks they agree.
pub const FIRST_MIGRATION: &str = include_str!("first_migration.json");

/// The closing note `cargo rustango new` prints after the next steps.
pub const STAR_NOTE: &str = "\
Rustango and Rustango CMS (a CMS built on it):
  https://github.com/ujeenet/rustango
  https://github.com/ujeenet/rustango-cms
If they help you, please star both repositories on GitHub.";

/// What `cargo rustango new` prints after writing the project.
pub fn next_steps(name: &str, template: Template, backend: Backend) -> String {
    format!("cd {name}\n{}", host_steps(template, backend))
}

/// How to save the compose database as a server in the console.
fn tenant_dev_note(backend: Backend) -> String {
    let server = match backend {
        Backend::Postgres => {
            "The compose Postgres has no TLS: save it with host `postgres`
(`localhost` from the host), user `rustango` and TLS `disable`."
        }
        Backend::Mysql => {
            "The compose `rustango` user cannot create users or grant rights:
save the server as `root` (password `rustango`), host `mysql` (`localhost`
from the host)."
        }
        Backend::Mariadb => {
            "The compose `rustango` user cannot create users or grant rights:
save the server as `root` (password `rustango`), host `mariadb` (`localhost`
from the host)."
        }
        Backend::Sqlite => {
            "SQLite tenants use database mode, one file each, in a saved server's
directory. The directory must be absolute and exist:

```sh
mkdir -p var/tenants
cargo run -- add-db-server files --sqlite-dir \"$PWD/var/tenants\"
cargo run -- create-tenant <slug> --mode database --server files
```

In PowerShell:

```powershell
New-Item -ItemType Directory -Force var/tenants | Out-Null
cargo run -- add-db-server files --sqlite-dir \"$PWD\\var\\tenants\"
cargo run -- create-tenant <slug> --mode database --server files
```"
        }
    };
    format!(
        "
## Tenants and database servers

The operator console has **New tenant** and **Database servers** pages (see
`src/main.rs`). A saved server password is sealed with `RUSTANGO_SECRET_KEY`.
In dev, an unset key is generated once into `var/.rustango_secret.key`; any
other tier needs it set (see `.env.example`).

{server}
"
    )
}

// ---------------- src/main.rs ----------------

/// Per-template `main.rs` — api/fullstack get the simple sqlx pool +
/// `urls::router(pool)` shape; tenant gets `rustango::server::Builder`
/// which auto-mounts the operator console at the apex and the tenant
/// admin at every subdomain via host-based dispatch. Without Builder,
/// the tenant template would scaffold a server that 404s on `/admin`
/// because nothing wires the auto-admin or operator console in — the
/// v0.8.1 Builder does that work.
///
/// Emits `src/main.rs` — the binary, which uses the library target
/// written by [`lib_rs`].
///
/// `name` is the package name; the crate name Rust sees replaces `-`
/// with `_`. Interpolated with `replace` rather than `format!` because
/// these templates are Rust source full of braces.
pub fn main_rs(template: Template, name: &str) -> String {
    let body = match template {
        Template::Api => MAIN_RS_API,
        Template::Fullstack => MAIN_RS_FULLSTACK,
        Template::Tenant => MAIN_RS_TENANT,
    };
    body.replace("{crate_name}", &crate_name(name)).replacen(
        MAIN_LINE,
        &format!("{ALLOCATOR}{MAIN_LINE}"),
        1,
    )
}

/// The line every `main.rs` template has before `fn main`.
const MAIN_LINE: &str = "// Errors print with Display, so a multi-line CLI error reads as lines.\n";

/// The `mimalloc` feature's allocator: the system malloc is a large share of
/// request CPU on macOS and glibc.
const ALLOCATOR: &str = "// The `mimalloc` feature (on by default) swaps in a faster allocator.
#[cfg(feature = \"mimalloc\")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

";

/// [`main_rs`] plus the `Cli` calls the chosen `--features` need.
pub fn main_rs_for(template: Template, name: &str, features: &[String]) -> String {
    let has = |f: &str| features.iter().any(|x| x == f);
    let mut extra = String::new();
    if has("csrf") {
        extra.push_str(
            "        // `--features csrf`: form POSTs must carry `_csrf`. A Bearer/JSON API\n",
        );
        extra.push_str("        // needs `.with_csrf_config(CsrfConfig::default().token_api_prefix(\"/api\"))`.\n");
        extra.push_str("        .with_csrf()\n");
    }
    main_rs(template, name).replacen(API_LINE, &format!("{API_LINE}{extra}"), 1)
}

/// The `Cli` line every `main.rs` template has; optional calls go after it.
const API_LINE: &str = "        .api(urls::api())\n";

/// The identifier Rust uses for a package: hyphens become underscores.
pub fn crate_name(package_name: &str) -> String {
    package_name.replace('-', "_")
}

/// `src/lib.rs` — where the app actually lives.
///
/// A generated project had only a binary, and that made
/// `manage make:worker` produce something that could not work: a file
/// under `src/bin/` is **its own crate**, so the `crate::jobs::…` its
/// template suggested referred to the worker itself, and there was no
/// path from it to the app's models or job types. Every project that
/// wanted a worker had to notice this and restructure by hand.
///
/// With a library target the binary and every `src/bin/*.rs` share one
/// crate: `use my_app::jobs::SendReceipt;` works from both, and the
/// worker registers exactly the types the server dispatches — which is
/// not a nicety. A worker that registers a *different* set picks up
/// rows it has no handler for and returns without unlocking them,
/// stranding work where `pending_count()` cannot see it.
pub fn lib_rs(name: &str) -> String {
    let krate = crate_name(name);
    format!(
        "//! `{krate}` — the application, as a library.
//!
//! Everything lives here rather than in `src/main.rs` so that binaries
//! under `src/bin/` can reach it. A file in `src/bin/` is its own
//! crate: `crate::` there is that binary, not this project, so a
//! worker generated by `manage make:worker` could not otherwise see
//! your models or job types.
//!
//! From `src/main.rs` or any `src/bin/*.rs`:
//!
//! ```ignore
//! use {krate}::urls;
//! use {krate}::models::SomeModel;
//! ```
//!
//! `manage startapp <name>` adds its `pub mod <name>;` line here.

pub mod models;
pub mod urls;
pub mod views;
"
    )
}

const MAIN_RS_API: &str = "//! Project entrypoint — `Cli::run()` is the unified dispatcher
//! that handles `cargo run` (runserver) AND `cargo run -- dbmigrate apply` /
//! `dbmigrate make` / `startapp` / etc. from one binary. No
//! `src/bin/manage.rs` needed.
//!
//! Logging is auto-configured by `#[rustango::main]` —
//! `tracing_subscriber::fmt` with env-filter, default
//! `info,sqlx=warn`. Override with `RUST_LOG` (env, or `./.env`: the macro reads that key)
//! or replace the macro with a hand-rolled subscriber in front of
//! `Cli::new()` for JSON / file-rotation / OTel export.

// The app's modules live in the library target (src/lib.rs) so that
// binaries under src/bin/ — a worker from `manage make:worker`, say —
// can reach the same models and jobs this one does. A `src/bin/*.rs`
// file is its own crate, so `crate::` there is NOT this project.
use {crate_name}::urls;

// Errors print with Display, so a multi-line CLI error reads as lines.
#[rustango::main]
async fn main() -> std::process::ExitCode {
    if let Err(e) = run().await {
        eprintln!(\"Error: {e}\");
        return rustango::manage::exit_code(&*e);
    }
    std::process::ExitCode::SUCCESS
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    rustango::env::load_dotenv();
    rustango::manage::Cli::new()
        .api(urls::api())
        .with_health() // /health + /ready; the Dockerfile HEALTHCHECK probes /health
        // Behind a load balancer, name its addresses so per-IP limits see clients:
        // .with_trusted_proxies([\"10.0.0.0/8\"])?
        // No config/*.toml here: loading them needs the settings layers,
        // i.e. batteries, i.e. the fullstack template. RUSTANGO_BIND and
        // RUSTANGO_ENV still apply.
        .run()
        .await
}
";

const MAIN_RS_FULLSTACK: &str = "//! Project entrypoint — `Cli::run()` is the unified dispatcher
//! that handles `cargo run` (runserver) AND `cargo run -- dbmigrate apply` /
//! `dbmigrate make` / `startapp` / etc. from one binary. No
//! `src/bin/manage.rs` needed. The auto-admin is at `/admin` (or
//! `[admin] url_prefix`), behind a superuser login; make the account with
//! `cargo run -- create-admin <username> --superuser`.
//!
//! Logging is auto-configured by `#[rustango::main]` —
//! `tracing_subscriber::fmt` with env-filter, default
//! `info,sqlx=warn`. Override with `RUST_LOG` (env, or `./.env`: the macro reads that key)
//! or replace the macro with a hand-rolled subscriber in front of
//! `Cli::new()` for JSON / file-rotation / OTel export.

// See the note in the api template: the app's modules live in the
// library target so `src/bin/*.rs` binaries can reach them.
use {crate_name}::urls;

// Errors print with Display, so a multi-line CLI error reads as lines.
#[rustango::main]
async fn main() -> std::process::ExitCode {
    if let Err(e) = run().await {
        eprintln!(\"Error: {e}\");
        return rustango::manage::exit_code(&*e);
    }
    std::process::ExitCode::SUCCESS
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    rustango::env::load_dotenv();
    // config/*.toml for the RUSTANGO_ENV tier (default `dev`), then
    // RUSTANGO__* env overrides; loaded once for the server and the admin.
    // No config/ dir: a warning, and both run on defaults.
    let loaded = rustango::config::Settings::load_from_env();
    let settings = loaded.as_ref().cloned().unwrap_or_default();
    let admin_settings = settings.clone();
    rustango::manage::Cli::new()
        .api(urls::api())
        // Built from the server's own pool, so other verbs need no database.
        .try_nest_with(urls::admin_prefix(&settings), move |pool| {
            urls::admin_router(pool, &admin_settings)
        })
        .with_health() // /health + /ready endpoints for load balancers
        // Behind a load balancer, name its addresses so per-IP limits see clients:
        // .with_trusted_proxies([\"10.0.0.0/8\"])?
        .with_loaded_settings(loaded)
        .run()
        .await
}
";

const MAIN_RS_TENANT: &str = r##"//! Tenant project entrypoint — HTTP server serving both the operator
//! console and per-tenant apps via subdomain routing.
//!
//! Logging is auto-configured by `#[rustango::main]` —
//! `tracing_subscriber::fmt` with env-filter, default
//! `info,sqlx=warn`. Override with `RUST_LOG` (env, or `./.env`: the macro reads that key)
//! or replace the macro with a hand-rolled subscriber in front of
//! `Cli::new()` for JSON / file-rotation / OTel export.

// See the note in the api template: the app's modules live in the
// library target so `src/bin/*.rs` binaries can reach them.
use {crate_name}::urls;

// Errors print with Display, so a multi-line CLI error reads as lines.
#[rustango::main]
async fn main() -> std::process::ExitCode {
    if let Err(e) = run().await {
        eprintln!("Error: {e}");
        return rustango::manage::exit_code(&*e);
    }
    std::process::ExitCode::SUCCESS
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    rustango::env::load_dotenv();
    rustango::manage::Cli::new()
        .tenancy()
        .api(urls::api())
        .with_health() // /health + /ready hit the registry pool
        // Console "New tenant" and "Database servers" pages; every operator
        // can use them. Delete this line to turn them off.
        .with_tenant_provisioning("migrations")
        // Behind a load balancer, name its addresses so per-IP limits see clients:
        // .with_trusted_proxies(["10.0.0.0/8"])?
        // Loads config/*.toml for the RUSTANGO_ENV tier (default `dev`),
        // then RUSTANGO__* env overrides. Without it the files the
        // scaffolder writes are inert, and the login, admin and operator
        // console send no security headers.
        .with_settings_from_env()
        .run()
        .await
}
"##;

// MANAGE_RS_TENANT removed in v0.16 — tenant projects now use the
// same single-binary `Cli::new().tenancy().run()` shape as every
// other template; src/main.rs is the one entrypoint.

// ---------------- src/models.rs ----------------

pub fn models_rs(template: Template) -> String {
    let header = "//! Project models — every #[derive(Model)] lives here.
//!
//! Adding a struct here makes it admin-visible automatically: the
//! macro populates the `inventory` registry that
//! `rustango::admin::router(pool)` walks.

// The derive plus the ORM traits, so `Item::objects().count(&pool)` resolves.
use rustango::prelude::*;

// `#[derive(Model)]` registers this struct at *runtime* through `inventory`,
// which rustc cannot see — so fields only the framework reads look dead to it.
// Delete this line once your own code reads them.
#[allow(dead_code)]
#[derive(Model, Debug, Clone)]
#[rustango(table = \"item\", display = \"name\")]
pub struct Item {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 64)]
    pub name: String,
    pub active: bool,
}
";

    if matches!(template, Template::Tenant) {
        format!(
            "{header}
// Tenancy registry models (Org, Operator, User) come along automatically
// with the `tenancy` feature — you don't need to redefine them here.
"
        )
    } else {
        header.to_owned()
    }
}

// ---------------- src/views.rs ----------------

/// `src/views.rs`: the start page names the next things to try. Only
/// fullstack mounts an admin, so only its page links one.
pub fn views_rs(template: Template, backend: Backend) -> String {
    let page = start_page(template, backend);
    match template {
        Template::Fullstack => VIEWS_RS_ADMIN.replace("{page}", &page),
        Template::Api | Template::Tenant => VIEWS_RS.replace("{page}", &page),
    }
}

/// The start page's HTML, a new project's own to replace. In the fullstack
/// one `{admin}` is a `format!` argument, so the page itself has no braces.
fn start_page(template: Template, backend: Backend) -> String {
    let (make, apply) = migrate_verbs(backend);
    let steps = match template {
        Template::Fullstack => {
            r#"<li><a href="{admin}">Open the admin</a> and add an <b>Item</b>. No account yet? Make one:
<pre>cargo run -- create-admin admin --superuser</pre></li>
<li>Put a JSON API on it, start the server again and open <a href="/api/item">/api/item</a>:
<pre>cargo run -- make:viewset ItemViewSet --model Item</pre></li>
<li>Change the <code>Item</code> struct in <code>src/models.rs</code>, then update the database:
<pre>cargo run -- {make}
cargo run -- {apply}</pre></li>"#
        }
        Template::Tenant => {
            r#"<li>This is a tenant's own site: every address you give a tenant shows it. You make
tenants in the operator console, at the address without a tenant name.</li>
<li>Put a JSON API on the starter model:
<pre>cargo run -- make:viewset ItemViewSet --model Item</pre></li>
<li>Add models in <code>src/models.rs</code>, then update the databases:
<pre>cargo run -- {make}
cargo run -- {apply}</pre></li>"#
        }
        Template::Api => {
            r#"<li>Your first model is <code>Item</code> in <code>src/models.rs</code>. After a change,
update the database:
<pre>cargo run -- {make}
cargo run -- {apply}</pre></li>
<li>Add a route in <code>src/urls.rs</code> and its handler in <code>src/views.rs</code></li>"#
        }
    };
    let steps = steps.replace("{make}", make).replace("{apply}", apply);
    format!(
        r#"<!doctype html>
<html lang="en">
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>rustango app</title>
<body style="max-width: 42rem; margin: 4rem auto; padding: 0 1rem; font: 1rem/1.7 system-ui; color-scheme: light dark">
<h1>Hello from Rustango!</h1>
<p>Your app is running. Next:</p>
<ol>
{steps}
</ol>
<p>This page is <code>index</code> in <code>src/views.rs</code>: replace it with your own.
   <a href="https://rustango.com">Read the docs</a></p>
</html>
"#
    )
}

const VIEWS_RS: &str = r##"//! Project views — the request handlers this project mounts.

use axum::response::Html;

pub async fn index() -> Html<&'static str> {
    Html(START_PAGE)
}

pub async fn healthz() -> &'static str {
    "ok"
}

const START_PAGE: &str = r#"{page}"#;
"##;

/// The fullstack index links the admin where `main.rs` nests it.
const VIEWS_RS_ADMIN: &str = r##"//! Project views — the request handlers this project mounts.

use std::sync::LazyLock;

use axum::response::Html;

/// The admin's path, as `main.rs` mounts it: `[admin] url_prefix`, else `/admin`.
static ADMIN_PREFIX: LazyLock<String> = LazyLock::new(|| {
    crate::urls::admin_prefix(&rustango::config::Settings::load_from_env().unwrap_or_default())
});

pub async fn index() -> Html<String> {
    let admin = ADMIN_PREFIX.as_str();
    Html(format!(
        r#"{page}"#
    ))
}

pub async fn healthz() -> &'static str {
    "ok"
}
"##;

// ---------------- src/urls.rs ----------------

/// `src/urls.rs`, plus the mounts the chosen `--features` need.
pub fn urls_rs_for(template: Template, features: &[String]) -> String {
    let urls = urls_base(template);
    // `validate_features` keeps `mcp` to the tenant template.
    if template != Template::Tenant || !features.iter().any(|f| f == "mcp") {
        return urls;
    }
    urls.replacen(
        "pub fn api() -> Router<()> {\n    Router::new()",
        "pub fn api() -> Router<()> {\n    let mcp = mcp_settings();\n    Router::new()",
        1,
    )
    .replacen(
        "        .route(\"/healthz\", get(views::healthz))\n}\n",
        MCP_TENANT,
        1,
    )
}

/// `--features mcp` on the tenant template: agent auth, `[mcp]` settings.
const MCP_TENANT: &str = "        .route(\"/healthz\", get(views::healthz))
        // `--features mcp`: agents trade a credential at `{prefix}/token`.
        .nest(
            mcp.prefix(),
            rustango::mcp::secure_tenant_router_from_settings(&mcp),
        )
}

/// The `[mcp]` section of config/*.toml; defaults when it does not load.
fn mcp_settings() -> rustango::config::McpSettings {
    rustango::config::Settings::load_from_env()
        .map(|s| s.mcp)
        .unwrap_or_default()
}
";

fn urls_base(template: Template) -> String {
    match template {
        Template::Api => {
            // Stateless aggregator. `manage startapp <name>` auto-
            // patches a `.merge(crate::<name>::urls::api())` line
            // after `Router::new()` so additional apps compose
            // cleanly. Handlers that need the pool can read it from
            // request extensions (`Extension<rustango::sql::Pool>`) — main.rs
            // attaches it via `.layer(Extension(pool))`.
            "//! Project URL routing (template: api — no admin).
//!
//! `Router::new()` is the auto-mount anchor — `manage startapp`
//! inserts `.merge(crate::<name>::urls::api())` lines here.

use axum::routing::get;
use axum::Router;

use crate::views;

pub fn api() -> Router<()> {
    Router::new()
        .route(\"/\", get(views::index))
        .route(\"/healthz\", get(views::healthz))
}
"
            .to_owned()
        }
        Template::Fullstack => {
            // #1272 — the admin helper is generated again, and `main.rs`
            // mounts it. It takes `rustango::sql::Pool`, so it names no
            // driver (#1210), and it sits behind a login (#1627).
            "//! Project URL routing (template: fullstack — ORM + admin).
//!
//! `Router::new()` in `api()` is the auto-mount anchor —
//! `manage startapp` inserts `.merge(crate::<name>::urls::api())`
//! lines here.

use axum::routing::get;
use axum::Router;
use rustango::admin;
use rustango::config::Settings;
use rustango::auth::signed_cookie::{tier_from_env, try_load_session_secret_for_tier, SessionSecretError};
use rustango::sql::Pool;

use crate::views;

pub fn api() -> Router<()> {
    Router::new()
        .route(\"/\", get(views::index))
        .route(\"/healthz\", get(views::healthz))
}

/// Where the admin mounts: `[admin] url_prefix` (or `[routes] admin_url`), else `/admin`.
pub fn admin_prefix(settings: &Settings) -> String {
    admin::Builder::settings_prefix(settings)
        .unwrap_or(\"/admin\")
        .to_owned()
}

/// The auto-admin, behind a superuser login. Create the first account with
/// `cargo run -- create-admin <username> --superuser`.
///
/// The signing key comes from `RUSTANGO_SESSION_SECRET`, else (off the
/// prod tier) from `./var/`, so a restart keeps you signed in. On prod a
/// missing key is an error `main` prints before it exits.
pub fn admin_router(pool: Pool, settings: &Settings) -> Result<Router, SessionSecretError> {
    let secret = try_load_session_secret_for_tier(
        &tier_from_env(),
        std::path::Path::new(\"./var/.rustango_session.key\"),
    )?;
    Ok(admin::Builder::from_settings(pool, settings)
        .admin_prefix(admin_prefix(settings)) // the path main.rs nests it at
        .with_session_auth(secret)
        .build())
}
"
            .to_owned()
        }
        Template::Tenant => {
            // Multi-tenant: main.rs uses `rustango::server::Builder`,
            // which expects a stateless `Router<()>` and injects the
            // `TenantContext` extension itself so handlers can use
            // `rustango::tenancy::extractors::Tenant`. The user's routes mount
            // on every tenant subdomain alongside the auto-admin.
            "//! Project URL routing (template: tenant).
//!
//! `Builder::api(...)` mounts these routes on every tenant
//! subdomain alongside the auto-admin. Handlers can take
//! `rustango::tenancy::extractors::Tenant` to resolve the current tenant +
//! get a tenant-scoped `&mut PgConnection`. Example:
//!
//! ```ignore
//! pub async fn list_items(mut t: rustango::tenancy::extractors::Tenant)
//!     -> Result<axum::Json<Vec<crate::models::Item>>, axum::http::StatusCode> {
//!     let conn = t.conn().await
//!         .map_err(|_| axum::http::StatusCode::INTERNAL_SERVER_ERROR)?;
//!     let rows = crate::models::Item::objects()
//!         .fetch_on(conn).await
//!         .map_err(|_| axum::http::StatusCode::INTERNAL_SERVER_ERROR)?;
//!     Ok(axum::Json(rows))
//! }
//! ```

use axum::routing::get;
use axum::Router;

use crate::views;

pub fn api() -> Router<()> {
    Router::new()
        .route(\"/\", get(views::index))
        .route(\"/healthz\", get(views::healthz))
}
"
            .to_owned()
        }
    }
}
// The framework's own tables ship in rustango for engine v2; a MariaDB
// (engine v1) project generates them into `system/migrations/` with
// `cargo run -- makemigrations` and applies them with `migrate`.

// ---------------- Tiered settings files (#87) ----------------
//
// Every fresh project ships with four config files: `default.toml`
// for shared knobs + one `<env>_settings.toml` per tier (dev /
// staging / prod). The runtime picks the tier from `RUSTANGO_ENV`
// (default `dev`). Sensible-by-default values mean a freshly-
// scaffolded `cargo run` works without any TOML edits; production
// deploys override the prod tier with their own values.

/// The `[database]` keys of the development database, for cargo on the host.
fn database_toml(name: &str, backend: Backend) -> String {
    let line = |(key, value): (&str, String)| match key {
        "port" => format!("{key} = {value}\n"),
        _ => format!("{key} = \"{value}\"\n"),
    };
    backend
        .database_parts(name, "localhost")
        .into_iter()
        .map(line)
        .collect()
}

/// `text` with every line commented out.
fn commented(text: &str) -> String {
    text.lines().map(|l| format!("# {l}\n")).collect()
}

/// `config/default.toml` — shared values that don't depend on tier.
/// Intentionally sparse — every section is optional and defaults to
/// the section's `Default` impl. Tier files override here.
pub fn config_default_toml(name: &str, backend: Backend) -> String {
    let database = commented(&database_toml(name, backend));
    format!(
        r##"# {name} — shared defaults across every tier
# (`config/default.toml` is loaded first; `config/<RUSTANGO_ENV>_settings.toml`
# overrides on top.) Every section is optional — uncomment + edit
# what you need.

# [database]
{database}# pool_min_size = 2
# pool_max_size = 20

# [tenancy]                        # needs `Cli::tenancy()`
# max_cached_database_pools     = 64   # tenants with their own database kept connected
# database_pool_max_connections = 16   # per pool; on Postgres a tenant has two
# max_cached_scoped_pools       = 16   # schema-mode tenants kept connected
# scoped_pool_max_connections   = 3    # per schema-mode tenant

# [admin]
# allowed_tables   = []        # empty = every registered model
# read_only_tables = []

# [server]
# bind                  = "127.0.0.1:8080"
# request_timeout_secs  = 30
# max_body_bytes        = 2097152      # 2 MiB
# shutdown_timeout_secs = 20           # drain after SIGTERM

# [auth]
# argon2_memory_kib  = 19456    # OWASP 2024 floor
# argon2_iterations  = 2
# lockout_threshold  = 5
# lockout_duration_secs = 900
# login_ip_limit     = 20       # failed logins per IP per window
# login_ip_window_secs = 60
# login_global_limit = 600      # failed logins across all clients, per login, per window
# login_global_window_secs = 60
# hash_wait_ms       = 5000     # wait for a hashing slot before 503

# [auth.jwt]
# access_ttl_secs   = 900       # 15 min
# refresh_ttl_secs  = 604800    # 7 days

# [brand]
# name           = "{name}"
# tagline        = ""
# logo_url       = "https://cdn.example.com/logo.png"  # full URL; beats logo_path
# logo_path      = "assets/logo.png"   # local file the operator console serves
# primary_color  = "#2c6fb0"
# theme_mode     = "auto"       # auto | light | dark

# [security]
# headers_preset       = "strict"
# hsts_max_age_secs    = 31536000     # 1 year
# cors_allowed_origins = []

[errors]
# Styled 4xx/5xx pages for browsers, htmx fragments, plain text for other
# clients; JSON responses are never touched. Uses [brand] for the look.
# Override any page with templates/errors/404.html, errors/5xx.html or
# errors/default.html.
enabled = true
# templates   = "templates"    # template root holding errors/*.html
# htmx_target = "#flash"       # where htmx error fragments are swapped in

# [routes]
# legacy_preset = false
# # Per-field overrides: login_url / admin_url / audit_url / static_url /
# # brand_url / change_password_url / impersonation_handoff_url

# [audit]
# retention_days = 90

# [logging]                        # needs `Cli::with_logging()` AND
#                                  # `#[rustango::main(logging = false)]` —
#                                  # see config/prod_settings.toml for why
# level             = "info,sqlx=warn"   # RUST_LOG syntax; RUST_LOG still wins
# format            = "pretty"           # pretty | json | compact
# with_line_numbers = false
# file_dir          = "/var/log/{name}"  # set to also write a rolling file
# file_rotation     = "daily"            # daily | hourly | minutely | never

# [mcp]                            # Model Context Protocol server (feature = "mcp")
# prefix                = "/mcp"   # URL prefix the MCP router mounts under
# token_ttl_secs        = 900      # agent access-token lifetime (15 min)
# enable_sse            = true     # serve the GET {{prefix}} SSE stream
# allowed_origins       = []       # CORS allow-list (empty = same-origin only)
# rate_limit_per_minute = 0        # per-IP cap (0/unset = unlimited)
# max_tools_listed      = 0        # tools/list page size (0/unset = unlimited)
"##
    )
}

/// `config/dev_settings.toml` — local development. Loose defaults:
/// short JWT TTLs (so token-rotation bugs surface early), no HSTS
/// (so http→https rebinds don't lock the browser), debug-friendly
/// settings.
pub fn config_dev_settings_toml(name: &str, backend: Backend) -> String {
    let database = database_toml(name, backend);
    format!(
        r##"# {name} — local development tier
# Loaded when RUSTANGO_ENV=dev (the default when unset).

[database]
# Matches docker-compose.yml and .env.example. Host is `localhost`, not
# the compose service name: this tier runs the app on the host against
# the container.
{database}
[server]
bind = "127.0.0.1:8080"

[security]
# Drop strict headers in dev so http<->https rebinds don't lock the
# browser into HSTS.
headers_preset    = "dev"
hsts_max_age_secs = 0
# Plain-HTTP dev server: a `Secure` login cookie would be dropped.
secure_cookies    = false

[brand]
# Make the dev tier visually distinguishable from prod (shown as a badge).
tagline = "dev"
"##
    )
}

/// `config/staging_settings.toml` — production-like but pointed at
/// a separate database, with shorter retention.
pub fn config_staging_settings_toml(name: &str, backend: Backend) -> String {
    let staging_url = match backend {
        Backend::Postgres => format!("postgres://staging-host/{name}_staging"),
        Backend::Mysql | Backend::Mariadb => format!("mysql://staging-host/{name}_staging"),
        Backend::Sqlite => format!("sqlite://./{name}_staging.db?mode=rwc"),
    };
    format!(
        r##"# {name} — staging tier
# Loaded when RUSTANGO_ENV=staging. Production-shape security
# headers, but pointed at a separate database with shorter retention
# so QA volume doesn't bleed into prod analytics.

# [database]
# url = "{staging_url}"

[server]
bind = "0.0.0.0:8080"

[security]
headers_preset    = "strict"
hsts_max_age_secs = 31536000

[brand]
tagline = "staging"

[audit]
retention_days = 30
"##
    )
}

/// `config/prod_settings.toml` — production. Strict defaults; expects
/// real values (DB_HOST, RUSTANGO_SESSION_SECRET, etc.) supplied via env
/// vars or out-of-band secret management. The TOML leaves the database
/// address out: the prod tier refuses one from a settings file.
pub fn config_prod_settings_toml(name: &str) -> String {
    format!(
        r##"# {name} — production tier
# Loaded when RUSTANGO_ENV=prod. Strict-by-default; sensitive values
# (database address, secret key) come from the environment or your secrets
# manager — leaving them out of source control.

# The database address comes from the environment: DB_DRIVER, DB_HOST,
# DB_USER, DB_PASSWORD_FILE and DB_NAME, or one DATABASE_URL. On this tier an
# address in a settings file is refused. Set it from your secrets manager.
#
# Pool sizes can be pinned here. If you do, uncomment the header *with*
# the keys: a key left uncommented under a commented-out `[database]`
# lands at the TOML root, where it is silently ignored.
# [database]
# pool_min_size = 5
# pool_max_size = 50

[server]
bind                  = "0.0.0.0:8080"
request_timeout_secs  = 30
shutdown_timeout_secs = 20

[security]
headers_preset    = "strict"
hsts_max_age_secs = 31536000

[audit]
retention_days = 365

# Read by `Cli::with_logging()`, which this project does NOT call. To make
# this section live: add `.with_logging()`, and change `src/main.rs` to
# `#[rustango::main(logging = false)]` so the macro's own subscriber steps
# aside — `tracing` keeps the first one installed, so without that the
# settings here are read and discarded.
# `RUST_LOG` overrides `level` either way, and works today.
# [logging]
# level  = "info"
# format = "json"     # one object per event, for a log aggregator
"##
    )
}
