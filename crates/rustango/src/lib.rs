//! **Rustango** is the Rust web framework for SaaS: write one struct, get an admin
//! panel, a REST API and the database table. Built on axum and tokio.
//!
//! Guides and tutorials: <https://rustango.com>.
//!
//! It is built on one derive macro and one connection type, and ships a typed
//! ORM with auto-migrations, an auto-generated admin, multi-tenancy, auth
//! (sessions / JWT / OAuth2-OIDC / HMAC / passkeys), serializers and
//! viewsets, signals, caching, media, email, background jobs, scheduled tasks,
//! OpenAPI 3.1, and the usual production middleware.
//!
//! **Postgres, MySQL and SQLite** all use the same [`sql::Pool`] and the same
//! `#[derive(Model)]` types. The backend is a Cargo feature, not a rewrite.
//!
//! Everything is opt-in: take only the features you use, down to the bare ORM
//! with no HTTP stack. Release history is in the
//! [CHANGELOG](https://github.com/ujeenet/rustango/blob/main/CHANGELOG.md).
//!
//! # Install
//!
//! ```toml
//! [dependencies]
//! rustango = "0.99"                                        # Postgres (the default backend)
//! # or pick another backend — see [`sql`] for choosing one:
//! rustango = { version = "0.99", default-features = false, features = ["sqlite", "batteries"] }
//! rustango = { version = "0.99", default-features = false, features = ["mysql",  "batteries"] }
//! ```
//!
//! The default features are Postgres plus `manage`, `admin`, `config`,
//! `serializer`, `runserver`, `template_views` and `email`. **`batteries`** is
//! everything except the backend (also auth, jobs, cache, media, middleware, …).
//! You pick the backend separately; `default-features = false` with only a
//! backend gives the bare ORM (no axum, no Tera).
//!
//! # A taste
//!
//! ```ignore
//! use rustango::Model;
//! use rustango::sql::{Auto, Pool, FetcherPool};
//!
//! // One derive gives a table, typed columns, migrations, and admin wiring.
//! #[derive(Model, Clone, Debug)]
//! #[rustango(table = "posts")]
//! struct Post {
//!     #[rustango(primary_key)]
//!     id: Auto<i64>,                 // server-assigned auto-increment PK
//!     #[rustango(max_length = 200)]
//!     title: String,
//!     body: String,
//!     published: bool,
//! }
//!
//! # async fn demo() -> Result<(), Box<dyn std::error::Error>> {
//! // One connection type for every backend — the driver is chosen from the
//! // URL scheme (postgres://…, mysql://…, sqlite://…).
//! let pool = Pool::connect_from_env().await?;
//!
//! // Chained queries, compiled to your dialect.
//! let recent: Vec<Post> = Post::objects()
//!     .filter("published", true)
//!     .order_by_desc("id")
//!     .limit(10)
//!     .fetch(&pool)
//!     .await?;
//! # let _ = recent; Ok(())
//! # }
//! ```
//!
//! # Feature flags
//!
//! | Feature | Gives you |
//! |---|---|
//! | `postgres` / `mysql` / `sqlite` | The database backend(s). |
//! | `batteries` | The default bundle minus the backend (see [Install](#install)). |
//! | `admin` | Auto-generated admin UI + session auth; `#[derive(ViewSet)]` REST endpoints (also under `tenancy`). |
//! | `tenancy` | Multi-tenant resolver, per-tenant pools, operator console. |
//! | `serializer` | `#[derive(Serializer)]` JSON serializers. |
//! | `jwt` / `oauth2` | Token auth; social / OIDC login. |
//! | `jobs` / `jobs-postgres` | Background jobs (in-memory / durable). |
//! | `cache` / `cache-redis` | Cache layer; Redis backend. |
//! | `storage` / `storage-s3` / `storage-azure` / `media` | File storage + the `Media` model. |
//! | `mcp` | Model Context Protocol server over HTTP. |
//! | `openapi` | OpenAPI 3.1 schema auto-derive. |
//!
//! Every feature is listed in the crate's `Cargo.toml` with a one-line note.
//!
//! AI agents: read the one-page card of a feature in this package's `agents/`
//! folder ([on GitHub](https://github.com/ujeenet/rustango/tree/main/crates/rustango/agents/)),
//! listed in [`llms.txt`](https://github.com/ujeenet/rustango/blob/main/llms.txt).
//!
//! # Where to look
//!
//! - ORM — [`core`], [`sql`] (pools, backends), [`query`], [`migrate`], [`orm`]
//! - Web — [`http`], [`middleware`], [`api`], [`templates`], [`forms`]
//! - Auth and tenants — [`auth`], [`tenancy`], [`admin`]
//! - Background work — [`jobs`], [`scheduler`], [`email`], [`notifications`], [`cache`]
//! - Running an app — [`manage`] (CLI verbs, quick start), [`server`], [`config`]
//! - Tests — [`testkit`]
//!
//! The workspace [README](https://github.com/ujeenet/rustango) has the full
//! feature matrix and guides.
//! [`examples/cookbook_blog`](https://github.com/ujeenet/rustango/tree/main/crates/rustango/examples/cookbook_blog)
//! is a runnable multi-tenant blog with one chapter per feature.

// Headroom for sqlx 0.9's deeper futures (the tenant pool build is boxed, so
// user crates need no raise). A test pins the value: raise it only with a reason.
#![recursion_limit = "256"]
// Sync argon2 calls in `clippy.toml` must go through the `*_async` variants.
#![deny(clippy::disallowed_methods)]

// Name the real problem first; the empty `match pool` errors still follow.
#[cfg(not(any(feature = "postgres", feature = "mysql", feature = "sqlite")))]
compile_error!(
    "rustango needs a database backend: enable one of the `postgres`, `mysql` or `sqlite` features"
);

// Lets `::rustango::...` paths emitted by the proc-macro resolve to
// ourselves inside this crate.
extern crate self as rustango;

/// `Debug` that prints `shown` fields and `[redacted]` for `secret` ones, so
/// a `{:?}`, `dbg!` or panic message never carries a hash or password.
#[allow(unused_macros)]
macro_rules! redacted_debug {
    ($ty:ident $(<$lt:lifetime>)? { $($shown:ident),* $(,)? ; $($secret:ident),* $(,)? }) => {
        impl ::std::fmt::Debug for $ty $(<$lt>)? {
            fn fmt(&self, f: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                f.debug_struct(stringify!($ty))
                    $(.field(stringify!($shown), &self.$shown))*
                    $(.field(stringify!($secret), &format_args!("[redacted]")))*
                    .finish_non_exhaustive()
            }
        }
    };
}

/// `with_*` consuming setters for the public fields of a `#[non_exhaustive]`
/// config struct, so downstream code builds it as `Foo::default().with_x(..)`.
#[allow(unused_macros)]
macro_rules! with_setters {
    ($ty:ident { $($setter:ident => $field:ident : $fty:ty),* $(,)? }) => {
        impl $ty {
            $(
                #[doc = concat!("Set `", stringify!($field), "`.")]
                #[must_use]
                pub fn $setter(mut self, $field: $fty) -> Self {
                    self.$field = $field;
                    self
                }
            )*
        }
    };
}

/// The examples of the cards in `agents/`, as doctests. Every feature they
/// use must be on, so they run under `--all-features`.
#[cfg(all(
    doctest,
    feature = "batteries",
    feature = "sqlite",
    feature = "tenancy",
    feature = "mcp",
    feature = "admin-staff"
))]
mod agent_cards;

pub(crate) mod cli_args;
/// The built-in `manage` verbs and the did-you-mean hint, for both CLIs.
pub(crate) mod cli_verbs;
pub mod core;
pub mod migrate;
pub mod orm;
pub mod query;
pub mod sql;

pub mod testkit;

#[cfg(feature = "admin")]
pub mod admin;

/// The one theme (tokens, rules, override) and the brand colour, shared by
/// every built-in page.
#[cfg(any(
    feature = "admin",
    feature = "template_views",
    feature = "_http_layers",
    feature = "_tera"
))]
pub(crate) mod styles;

/// The project's stylesheet for every built-in page; see [`theme::set_css`]
/// and `[theme] css`.
#[cfg(any(
    feature = "admin",
    feature = "template_views",
    feature = "_http_layers",
    feature = "_tera"
))]
pub mod theme {
    pub use crate::styles::{set_override_css as set_css, BadThemeCss};
}

/// A write may only point an FK at a row the writer can see.
#[cfg(any(feature = "admin", feature = "tenancy", feature = "template_views"))]
pub(crate) mod fk_target;

#[cfg(feature = "config")]
pub mod config;

#[cfg(feature = "forms")]
pub mod forms;

#[cfg(feature = "cache")]
pub mod cache;

pub mod events;

#[cfg(feature = "email")]
pub mod email;

pub mod api;
pub mod auth;
pub mod crypto;
pub mod http;
pub mod middleware;
pub mod templates;

/// The jittered pause before a retry.
pub(crate) mod backoff;

/// Microsoft Entra ID sign-in for Azure services. See [`azure::AzureCredential`].
#[cfg(feature = "azure-identity")]
pub mod azure;

/// One cached access token, shared by its callers.
#[cfg(any(feature = "http-client", feature = "azure-identity"))]
pub(crate) mod token_slot;

/// Lowercase-hex codec, no external deps. It sits outside
/// [`crate::crypto::internal`] so always-on callers (pagination cursors,
/// `row_to_json` binary arms) can use it without the crypto deps.
pub(crate) mod hex;
/// Owner-only files created without following a link.
pub(crate) mod private_file;
/// UTF-8 / UTF-16 text a user wrote or redirected.
pub(crate) mod text_file;

/// Which serve core a thread is on, and the way back to the main runtime.
// Which parts are used depends on the features: serving, pools, tenancy.
#[allow(dead_code)]
pub(crate) mod serve_core;

/// The credential word list, and its matcher for log and audit redaction.
pub(crate) mod secret_keys;

#[cfg(any(feature = "uploads", feature = "media"))]
mod file_name;

#[cfg(feature = "media")]
pub mod media;

#[cfg(feature = "notifications")]
pub mod notifications;

#[cfg(feature = "jobs")]
pub mod jobs;

/// `catch_unwind` for futures: job handlers, MCP tools, event
/// subscribers and HTTP handlers must not unwind into their caller.
pub(crate) mod panic_guard;

mod error;
#[cfg(feature = "_axum")]
pub use error::server_error;
pub use error::{RustangoError, RustangoResult};

#[cfg(feature = "storage")]
pub mod storage;

pub mod env;

#[cfg_attr(
    not(any(feature = "cache", feature = "tenancy", feature = "manage")),
    allow(dead_code)
)]
pub(crate) mod weak_store;

pub mod i18n;

#[cfg(feature = "scheduler")]
pub mod scheduler;

/// For the `rustango-dynmodels` crate only. Not public API.
#[cfg(feature = "_dynmodels")]
#[doc(hidden)]
pub mod __dynmodels;

pub mod text;

pub mod metrics;

pub mod observe;

#[cfg(any(
    feature = "_http_layers",
    feature = "webhook-delivery",
    feature = "oauth2",
    feature = "http-client"
))]
mod cidr;

pub mod logging;

#[cfg(any(feature = "cache", feature = "passwords"))]
pub(crate) mod boot_slot;

#[cfg(feature = "mcp")]
pub mod mcp;

#[cfg(feature = "tenancy")]
pub mod tenancy;

#[cfg(any(feature = "admin", feature = "tenancy"))]
pub mod manage_interactive;

pub mod dbshell;

pub mod server;

pub mod manage;

/// Everything `rustango-macros` emits, reached as `::rustango::__rt::…`, so
/// the public tree can move without touching derives. Not public API.
#[doc(hidden)]
pub mod __rt {
    #[cfg(feature = "openapi")]
    pub use crate::api::openapi;
    #[cfg(feature = "serializer")]
    pub use crate::api::serializer;
    #[cfg(any(feature = "admin", feature = "tenancy"))]
    pub use crate::api::viewset;
    #[cfg(feature = "forms")]
    pub use crate::forms;
    #[cfg(feature = "_http_layers")]
    pub use crate::http::static_files;
    pub use crate::{
        __impl_my_aliased_row_decoder, __impl_my_from_row, __impl_my_load_related,
        __impl_pg_aliased_row_decoder, __impl_pg_from_row, __impl_pg_load_related,
        __impl_sqlite_aliased_row_decoder, __impl_sqlite_from_row, __impl_sqlite_load_related,
        __text_column_impls,
    };
    pub use crate::{
        core, logging, migrate, orm::audit, orm::contenttypes, orm::shortcuts, orm::soft_delete,
        query, query::list_params,
    };
    /// `crate::sql` plus the traits only derived code names:
    ///
    /// ```
    /// use rustango::__rt::sql::MysqlAutoIdSet as _;
    /// ```
    ///
    /// which the public module does not carry:
    ///
    /// ```compile_fail
    /// use rustango::sql::MysqlAutoIdSet as _;
    /// ```
    pub mod sql {
        pub use crate::sql::backend::MysqlAutoIdSet;
        #[cfg(feature = "mysql")]
        pub use crate::sql::executor::LoadRelatedMy;
        #[cfg(feature = "sqlite")]
        pub use crate::sql::executor::LoadRelatedSqlite;
        pub use crate::sql::*;
    }
    // Third-party crates, so derives need no direct dependency on them.
    #[cfg(feature = "admin")]
    pub use ::axum;
    pub use ::inventory;
    pub use ::serde;
    pub use ::serde_json;
    pub use ::tracing;
    pub use ::uuid;
    #[cfg(feature = "runtime")]
    pub mod runtime;
}

/// Proc-macros crate, re-exported. End users normally reach
/// [`Model`] and [`embed_migrations`] directly via the facade rather
/// than naming `macros`.
pub use rustango_macros as macros;

/// `#[rustango::main]` — the application entrypoint. Wraps
/// `#[tokio::main]` and boots `tracing-subscriber` from `RUST_LOG`,
/// falling back to `info,sqlx=warn`. `RUSTANGO__LOGGING__FORMAT=json` logs JSON.
#[cfg(feature = "runtime")]
pub use rustango_macros::main;

/// `#[derive(Model)]` — populates the `inventory` registry the admin
/// walks, generates `objects()` / typed columns / `insert` / `delete`
/// / `save`.
///
/// `#[rgo(...)]` is a short alias of `#[rustango(...)]`:
///
/// ```
/// #[derive(rustango::Model)]
/// #[rgo(table = "rgo_doc_note")]
/// pub struct Note {
///     #[rgo(primary_key)]
///     pub id: rustango::Auto<i64>,
/// }
/// # fn main() {}
/// ```
///
/// One item or field uses one name; a mix does not compile:
///
/// ```compile_fail
/// #[derive(rustango::Model)]
/// #[rustango(table = "rgo_doc_note")]
/// #[rgo(display = "id")]
/// pub struct Note {
///     #[rgo(primary_key)]
///     pub id: rustango::Auto<i64>,
/// }
/// # fn main() {}
/// ```
///
/// More derive examples are on [`core::Model`].
pub use rustango_macros::Model;

/// `col!(Model::field)` — the target column of a `ForeignKey` that does
/// not point at the primary key. See [`sql::ForeignKey`].
pub use rustango_macros::col;

/// `#[derive(TextEnum)]` — an enum field stored as text. See
/// [`core::text_enum`]; the trait is [`core::TextEnum`].
pub use rustango_macros::TextEnum;

/// Re-exported for `register_admin_computed!` and any user code that
/// wants to submit inventory entries via macros that reference
/// `$crate::inventory`. The runtime indirection costs nothing —
/// `inventory` is a thin wrapper around static `ctor`-style entries.
#[doc(hidden)]
pub use inventory;

/// Implement the crate's async traits (`PermissionSource`, `Cache`, …) without
/// your own `async-trait` dependency: `#[rustango::async_trait]`.
#[cfg(feature = "_async_trait")]
pub use async_trait::async_trait;

/// Server-assigned PK wrapper. `id: Auto<i64>` → `BIGSERIAL`. See
/// [`sql::Auto`] for details.
pub use sql::Auto;

/// `use rustango::prelude::*;` brings the ORM's extension traits into
/// scope, so `Item::objects().count(&pool)` resolves without hunting them down.
///
/// ```no_run
/// use rustango::prelude::*;
///
/// #[derive(Model)]
/// #[rustango(table = "prelude_item")]
/// pub struct Item {
///     #[rustango(primary_key)]
///     pub id: Auto<i64>,
///     pub active: bool,
/// }
///
/// async fn demo(pool: &rustango::sql::Pool) -> Result<(), rustango::sql::ExecError> {
///     let total: i64 = Item::objects().count(pool).await?;
///     let any = Item::objects().where_(Item::active.eq(true)).exists(pool).await?;
///     let rows: Vec<Item> = Item::objects().fetch(pool).await?;
///     let _ = (total, any, rows);
///     Ok(())
/// }
/// # fn main() {}
/// ```
pub mod prelude {
    pub use crate::core::{Column, Model, TextEnum};
    pub use crate::orm::shortcuts::{ModelShortcuts, PkShortcuts, SoftDeleteShortcuts};
    pub use crate::sql::{Auto, CounterPool, ExistsPool, FetcherPool, FetcherTx, UpdaterPool};
    /// The derives, beside the traits of the same name.
    pub use rustango_macros::{Model, TextEnum};
}

/// Bake every migration file in a directory into the binary at
/// compile time, for shipping a single-binary distribution. Pair
/// with [`migrate::migrate_embedded_v2`] (engine v2, one call per app
/// folder) or [`migrate::migrate_embedded`] (engine v1).
///
/// A directory that does not exist still builds, with a `deprecated`
/// warning naming it:
///
/// ```
/// const NONE: &[(&str, &str)] = rustango::embed_migrations!("./no_such_migrations_dir");
/// assert!(NONE.is_empty());
/// ```
///
/// so `#![deny(deprecated)]` (or `-D warnings`) makes it a build error:
///
/// ```compile_fail
/// #![deny(deprecated)]
/// const NONE: &[(&str, &str)] = rustango::embed_migrations!("./no_such_migrations_dir");
/// ```
pub use rustango_macros::embed_migrations;

/// Register an engine v2 data step; see [`migrate::v2::StepCtx`].
pub use rustango_macros::data_step;

/// Compile a static directory into the binary; serve it with
/// [`http::static_files::StaticFiles::embedded`].
#[cfg(feature = "_http_layers")]
pub use rustango_macros::embed_static;

/// `Q!()` — compact filter syntax compile-time-resolved against
/// typed columns. Each invocation expands to the equivalent typed-column
/// method call, so field-name typos fail the build. See
/// [`rustango_macros::Q`] for the supported lookup suffixes.
///
/// ```ignore
/// use rustango::{Q, core::Column as _};
///
/// User::objects()
///     .where_(Q!(User.email__icontains = "alice"))
///     .fetch(&pool).await?;
/// // → WHERE "email" ILIKE $1   ($1 = "%alice%")
/// ```
pub use rustango_macros::Q;

/// `#[derive(Form)]` — implements [`forms::Form`] so a struct can be
/// parsed from an HTTP form payload with multi-error validation.
/// Re-exported only when the `forms` feature is on.
#[cfg(feature = "forms")]
pub use rustango_macros::Form;

/// `#[derive(ViewSet)]` — generates a `router(prefix, pool) -> axum::Router`
/// associated method on a marker struct, wiring the full CRUD ViewSet in one
/// annotation. Re-exported under `admin` or `tenancy` (the generated
/// `router(...)` expands to `__rt::axum::Router`, which `admin` provides); the
/// generated `router(...)` works without tenancy, and `tenant_router(...)`
/// adds the multi-tenant path when `tenancy` is also enabled.
#[cfg(any(feature = "admin", feature = "tenancy"))]
pub use rustango_macros::ViewSet;

/// `#[derive(Serializer)]` — implements [`api::serializer::ModelSerializer`] on a
/// struct, generating `from_model`, a custom `serde::Serialize` (respecting
/// `write_only`), and `writable_fields`. Re-exported when the `serializer`
/// feature is on.
#[cfg(feature = "serializer")]
pub use rustango_macros::Serializer;

#[cfg(test)]
mod build_guard_tests {
    use std::fs;

    /// `sqlx-core` is pinned for `TransactionManager`, an API sqlx does not
    /// keep stable: the pin must name the sqlx release the lock resolves.
    #[test]
    fn the_sqlx_core_pin_matches_the_locked_sqlx() {
        let dir = env!("CARGO_MANIFEST_DIR");
        let manifest = fs::read_to_string(format!("{dir}/Cargo.toml")).unwrap();
        let pin = manifest
            .lines()
            .find(|l| l.starts_with("sqlx-core"))
            .and_then(|l| l.split("version = \"=").nth(1))
            .and_then(|v| v.split('"').next())
            .expect("sqlx-core pinned with `=`");
        // A packaged crate has no workspace lock: nothing to compare.
        let Ok(lock) = fs::read_to_string(format!("{dir}/../../Cargo.lock")) else {
            return;
        };
        let locked = |name: &str| {
            let entry = format!("name = \"{name}\"\nversion = \"");
            let v: Vec<&str> = lock
                .split(&entry)
                .skip(1)
                .filter_map(|rest| rest.split('"').next())
                .collect();
            assert_eq!(v.len(), 1, "one {name} in Cargo.lock: {v:?}");
            v[0]
        };
        assert_eq!(
            locked("sqlx"),
            pin,
            "sqlx moved: move the sqlx-core pin with it"
        );
        assert_eq!(locked("sqlx-core"), pin);
    }

    /// The limit sqlx 0.9 needs, and no more: a deeper future is a layout to box.
    #[test]
    fn the_recursion_limit_does_not_creep() {
        let attrs: Vec<&str> = include_str!("lib.rs")
            .lines()
            .filter(|l| l.starts_with("#![recursion_limit"))
            .collect();
        assert_eq!(attrs, ["#![recursion_limit = \"256\"]"]);
    }
}
