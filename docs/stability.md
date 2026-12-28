# Stability promise

From 1.0.0, Rustango follows [semantic versioning](https://semver.org). This page says what that covers and what it doesn't.

## What a version number means

- **Patch** (1.0.x): bug fixes only. No new public items, no behaviour changes you'd have to react to.
- **Minor** (1.x.0): new features, new optional items, deprecations. Code that builds on 1.0 still builds and behaves the same.
- **Major** (x.0.0): breaking changes. Each one is listed in [UPGRADING.md](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md) with the fix.

A deprecated item stays until the next major release. It is never removed in a minor.

## What is covered

- Every public item you can reach through a documented path: types, functions, traits, macros, and their signatures.
- Derive and attribute macros: the attributes they accept and the code they make you write.
- Both ORM flavours ([ORM guide](orm.md#strict-and-relaxed-flavours)). Strict: the typed column constants and their `Column` methods (`eq`, `set`, `set_expr`, `f`, `asc`, `desc`, …), `TypedFilter`, `TypedExpr`, `TypedAssignment`, `TypedOrder`, `TypedNullsOrder`, `ModelExpr`, and the traits the builders take (`IntoOrderBy`, `IntoWindowOrder`, `IntoModelExpr`, `ColumnRef`, `ColumnOf`, `RelatedField`, `ForeignKeyOf`, `ForeignKeyValue`). A strict call that compiles keeps compiling, and a column of the wrong model keeps failing. Relaxed: the string forms (`filter("title__icontains", ..)`, `order_by(&[("id", true)])`, `F("col")`) and the `QueryError` they return.
- Feature names. A feature is never renamed or removed in a minor. A feature's contents can grow.
- Wire formats you store or send: session and signed-cookie formats, password hash format, migration file format, the migration ledger tables, and the sealed job payload envelope `{"$rustango_sealed":1,"kid":"…","ct":"…"}` (version 1; `kid` names the key, a later version gets a new number, and a release that cannot read it leaves the row for one that can). The envelope does not bind the row id: someone with write access to the table can replay a sealed row.
- The JSON a ViewSet sends: the list envelopes (page, cursor, limit/offset), and every [`error` code](api-conventions.md#error-codes) of the framework with its HTTP status. The list of codes is frozen but can grow: a new release can add a code, and can give a 4xx that says `error` a code of its own. A cursor token from an older 1.x release is still accepted. New keys can be added to a response.
- The error formats of framework responses ([API conventions](api-conventions.md#one-error-format)): the `Rustango` keys `error`, `message`, `status`, `details`, and the RFC 7807 member set `type`, `title`, `status`, `detail`, `instance`, `details`. `type` is `about:blank` by default; an app may set its own per error through a custom renderer. `instance` is the request path, never the query. New keys can be added.
- CLI commands and their flags under `manage` and `cargo rustango`.
- The soft-delete default, frozen: a `#[rustango(soft_delete)]` model's querysets and the `Model` shortcuts built on them hide soft-deleted rows unless the query calls `.with_trashed()` (or lifts the `"soft_delete"` global scope). Lookups from a row you hold — the instance methods keyed by the primary key, a forward `ForeignKey`, `select_related` — still see them. See [Soft delete](orm.md#soft-delete).

## What is not covered

These parts can change in a minor release:

- **Anything `#[doc(hidden)]` or starting with `__`**, such as `rustango::__rt`: hidden modules, re-exports, functions and trait methods (most `Dialect` methods, the engine v1 internals in `migrate`). These exist for the macros and the framework; don't use them directly.
- **Driver escape hatches**: every item whose signature names a sqlx type — `rustango::sql::sqlx`, `Pool::as_postgres` / `as_mysql` / `as_sqlite`, the `Pool` variants, `Pool::connect_postgres` and friends, `PoolConn::conn` / `PoolTx::conn`, and any other that takes or returns one, such as `TenantPools::new` or `Tenant::pool_conn`. They hand you the driver's own types, so they follow the driver's versions (see below).
- **Features starting with `_`**, such as `_axum` or `_tera`. These are internal plumbing; turn on the public feature instead.
- **Exact text** of error messages, log lines, admin HTML and default templates. Match on error variants, not on their text.
- **Which driver error a "no row" is.** Check `ExecError::is_not_found()`, the stable test; the `sqlx::Error::RowNotFound` it wraps follows the driver.
- **The SQL Rustango emits.** Results stay the same; the exact statements may change.
- **Default values that are security limits** (timeouts, size caps, rate limits) may get stricter in a minor if a security fix needs it. The change is listed in the CHANGELOG.

## Traits you implement

When we add a method to a public trait that you implement (for example a storage backend, a cache backend, an auth backend or an [`Observer`](https://docs.rs/rustango/latest/rustango/observe/index.html)), the new method always has a default body. Your implementation keeps building. A custom job queue implements `JobRegistry`, `JobSink` and `JobQueue`.

An `Observer` can get to hear of new kinds of work in a minor release, as new variants of `Work` and `End`. Both are `#[non_exhaustive]`, so your `match` already has an arm for them.

Sealed traits (`Dialect`, `TenantDb`, `TenantPoolInvalidator`, `TenantProvisioner`, `TenantBound`) can't be implemented outside Rustango, so they can gain methods in a minor release.

## Model methods

`#[derive(Model)]` keeps these methods inherent, frozen for 1.x: `objects`, `insert` / `insert_on` / `insert_tx`, `save` / `save_on` / `save_tx`, `save_if` / `save_if_on`, `delete` / `delete_on` / `delete_tx`, and the hidden `__rustango_*` hooks. A field with one of these names is a compile error.

Every other model method is on the prelude traits `ModelShortcuts`, `PkShortcuts` and `SoftDeleteShortcuts`, which only the derive implements. They can gain methods in a minor release. A field or inherent method of yours with the same name wins, and the shortcut stays reachable as `<Post as ModelShortcuts>::count(&pool)`. If a new shortcut clashes with a method of another trait in scope (error E0034), call it that way too.

## Dependencies in the public API

Rustango's public API exposes types from **axum**, **sqlx** and **Tera**, `tracing::Span` in `rustango::observe`, and `indexmap::IndexMap` in the OpenAPI model. A new major version of any of these is a breaking change for you, so it only lands in a new Rustango **major** version.

Other dependencies are private. We update them in any release.

## Minimum Rust version (MSRV)

- Rustango 1.0 needs **Rust 1.94** or newer.
- The MSRV only goes up in a **minor** release, never in a patch, and the release notes say so.
- We stay at least two Rust versions behind the current stable.

## Names that stay in pairs

A behaviour has one name. These pairs differ on purpose:

- `QuerySet::only(cols)` and `defer(cols)`: include and exclude forms of one projection, both returning a `ValuesQuerySet`; `only` is the same IR as `values_dict`.
- `order_by_asc(col)` / `order_by_desc(col)` and `order_by(&[(col, desc)])`: the first two are single-column shortcuts that append to the same list.
- `reorder(items)` and `order_by(items)`: `reorder` replaces the list, `order_by` appends.

## Types that can grow

- Every public enum, and the output-only structs (reports, outcomes, events), are `#[non_exhaustive]`. Adding a variant or a field is not a breaking change. End a `match` on one with `_`. A few enums stay closed.
- Structs you build (config, options, settings, and records such as `Operator`, `TenantContext`, `WebhookState`, `PendingEntry`, `ProvisionPayload`) are `#[non_exhaustive]` too. Build them with `new` or `Default` and the `with_*` setters, for example `Operator::new` or `ConflictClause::do_update`. [UPGRADING.md](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md) lists each type and its constructor.
- The reqwest hooks in `rustango::http::reqwest` (`client_builder`, `client`, `ClientConfig`, `FromReqwest`, `WithHttp`, `WithClientConfig`) are exempt from semver. They follow the reqwest version.

## Before 1.0

Releases before 1.0.0 (0.x) don't follow these rules: a 0.x minor can break things. [UPGRADING.md](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md) lists every break and its fix.
