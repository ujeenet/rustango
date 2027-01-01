# API conventions

> **Who this page is for.** This is an **advanced reference for Rust developers** working *with* or *on* the framework's code. It explains the naming, return-type and module conventions behind Rustango's Rust API. It is **not** a guide to *calling* a Rustango app's REST API over HTTP. If that's what you want, start with [ViewSets](viewsets.md) (build a REST API) and the [glossary](glossary.md) (plain-language terms); come back here once you're writing Rust against the framework.

This page explains the patterns **Rustango**'s API follows, so you can predict how any method behaves before you read its docs. If you're contributing or auditing a feature, these are the rules.

[![Rustango's naming convention: the method suffix tells you what it takes: `*_on` for a typed pool, bare for the multi-backend pool, and pool-free signals](img/api-conventions.png)](img/api-conventions.png)

## Table of contents

- [Naming](#naming)
- [Constructors](#constructors)
- [Return types](#return-types)
- [Async vs sync](#async-vs-sync)
- [The pool argument](#the-pool-argument)
- [Filtering](#filtering)
- [Errors](#errors)
- [Module naming](#module-naming)
- [Builders vs config structs](#builders-vs-config-structs)
- [Feature flags](#feature-flags)
- [Macros vs runtime](#macros-vs-runtime)
- [Contributing](#contributing)

---

## Naming

The name of a method tells you what it does. Once you learn these suffixes, you can guess most of the API.

### Functions

- **`fetch(&pool)`, `count(&pool)`, `first(&pool)`, `find(pk, &pool)`**: the bare name takes a `rustango::sql::Pool` and is the everyday path. It works on Postgres, MySQL and SQLite, picking the dialect internally. This is what nearly all app code wants. The rule covers `Model` and `QuerySet` methods. Free functions in `tenancy`, `auth` and similar modules (`has_perm`, `authenticate_user`) take the bare name too.
- **`fetch_on(executor)`, `count_on(executor)`**: the `_on` suffix means "run this against the *executor* I'm handing you", meaning a connection or an open transaction rather than the pool. Reach for it when you need several statements inside one transaction. `fetch_on` / `first_on` / `count_on` / `exists_on` and the `values` / `aggregate` `fetch_on` take any `SqlExecutor` (`&mut PoolConn`, `&mut PoolTx`, `&Pool`) on all three backends; so does the rest of the `_on` family.
- **Writes follow the same rule.** `save(&pool)`, `insert(&pool)`, `delete(&pool)`, `upsert(&pool)` and `bulk_insert(rows, &pool)` take a `rustango::sql::Pool` on every backend; their `_on` forms take any `SqlExecutor`. An audited model refuses the `_on` forms, so use the `&pool` ones there. The old `_pool` names of these methods (`save_pool`, `insert_pool`, `delete_pool`) were removed in 0.80.0.
- **`from_X(value)`**: converts FROM another value (e.g. `from_model(post)`, `from_base32(s)`).
- **`with_X(value)`**: a builder method that sets one option and returns the object, so you can chain calls (e.g. `with_default_ttl(d)`, `with_access_ttl(secs)`).
- **`new()`**: the minimal constructor. Any arguments it takes are required dependencies (e.g. `RedisCache::new(url)`, because you can't build the cache without a URL).

### Types

These follow standard Rust casing, the same as Python's PEP 8 split between classes and functions:

- **`PascalCase`**: types, traits, and enum variants (like Python classes).
- **`snake_case`**: modules, functions, fields, and local variables.
- **`SCREAMING_SNAKE_CASE`**: constants, plus the `Model::SCHEMA` constant that the derive macro generates for each model.
- **`Boxed*`**: an alias for `Arc<dyn Trait>`, a thread-safe shared pointer to a trait object (the Rust way to hold "any implementation of this interface"). For example `BoxedCache = Arc<dyn Cache>`. This is the standard type for a pluggable backend you can swap out.

### Modules

- **Singular** when the module holds ONE main type or concept: `cache`, `email`, `storage`, `signed_url`, `request_id`.
- **Plural** when the module holds a COLLECTION of items: `api_keys`, `passwords`, `forms`, `signals`.

---

## Constructors

How you build an object depends on what it needs. There are a few standard shapes:

| Pattern | When | Example |
|---|---|---|
| `T::new()` | Minimal: no required dependencies | `InMemoryCache::new()`, `Validator::new()` |
| `T::new(arg)` | One required dependency | `EnvSecrets::with_prefix(s)`, `RedisCache::new(url)` |
| `T::with_X(arg)` | Builder-style override after `new()` | `InMemoryCache::with_default_ttl(d)`, `JwtLifecycle::new(s)
    .with_access_ttl(60)` |
| `T::from_X(arg)` | Convert FROM Y | `TotpSecret::from_base32(s)`, `Locale::new(s)` (sometimes `from_str`) |
| `T::for_Y(arg)` | Build T scoped to a specific Y | `ViewSet::for_model(schema, &fields)` |

**Avoid this:** `T::with_X_and_Y_and_Z(a, b, c)`, one constructor that takes everything. Split it into `new(...)` plus chained `.with_*()` calls instead.

---

## Return types

A method's return type tells you how it can fail. Rust has no exceptions, so failure is part of the return value. There are three shapes.

**`Result<T, E>`**: like a function that either returns a value or throws. You get either the value `T` or an error `E` with details. Use it for operations that can fail and where the *why* matters:
- I/O: `Post::objects().fetch(&pool).await -> Result<Vec<Post>, ExecError>`
- Validation: `Form::parse(data) -> Result<Self, FormErrors>`
- Issuance: `JwtLifecycle::issue_pair_with(uid, claims) -> Result<_, JwtIssueError>`

**`Option<T>`**: either a value (`Some`) or nothing (`None`), like a nullable field. Use it when "nothing found" is a normal outcome and you don't need an error message explaining why:
- Lookups: `cache.get(k) -> Result<Option<String>, _>` (the `Result` covers I/O failure; the `Option` covers "key not present")
- Verification: `async JwtLifecycle::verify_access(token) -> Option<Claims>` ("expired or invalid" is an expected outcome, so `None` is enough)
- Optional config reads: `env::optional("FOO") -> Result<Option<T>, _>`

**`bool`**: a plain yes/no when no further detail is needed:
- `cache.exists(k) -> Result<bool, _>` (the `Result` covers I/O; the `bool` is the answer)
- `async JwtLifecycle::revoke(token) -> bool` (true = added to the blacklist)
- `disconnect_pre_save(id) -> bool` (true = an entry was removed)

**`Result<Option<T>>` or `Result<T>` with a `NotFound` error?** Both can express "lookup failed," so pick by how exceptional "not found" is:
- Use `Result<Option<T>>` when "not found" is routine. Your code almost always branches on `Some`/`None` anyway.
- Use `Result<T>` with a `NotFound` error variant when "not found" is exceptional: something you'd log as a warning or turn into a 404.

---

## Async vs sync

The rule of thumb: if a method waits on something (the database, network, or disk), it's `async` and you must `.await` it. If it just computes, it's a normal sync call. This table spells it out.

| Operation | Sync or async? |
|---|---|
| Trait method that touches I/O (DB, network, file) | **async** |
| Trait method that's pure compute (`hash`, `verify`, `encode`) | **sync** |
| Builder methods (`with_X`, chainable setters) | **sync** |
| Macros (`derive(Model)`, `derive(Serializer)`) | **N/A** (compile-time) |
| Signal `connect_*` (registers a receiver) | **sync** |
| Signal `send_*` (dispatches to async receivers) | **async** |

**Exception:** `Cache::set` is `async` even though the in-memory version (`InMemoryCache::set`) never actually waits. The trait is shaped for the Redis case, which does. This is intentional: a trait method should be `async` if *any* reasonable implementation needs to wait, so all backends share one signature.

---

## The pool argument

Every ORM call takes a pool or executor (the database handle) as its **last** argument. You pass the connection in every time, rather than relying on a hidden global:

```rust
post.save(&pool).await?
Post::objects().filter(...).fetch_on(&pool).await?
send_post_save(&post, ctx).await                  // ⚠️ no pool — signals are pool-free
```

**One exception:** signals don't take a pool, because they never touch the database. The rule holds: anything that hits the DB takes the pool; anything that doesn't, doesn't.

**Why pass it every time?** Rust prefers dependencies you can see over hidden global state. Keeping the connection in thread-local storage breaks down in Rust's async world, where a task can hop between threads mid-request. The downside is more typing; the upside is that you can grep for every place that touches the database.

If you find yourself passing `&pool` through ten layers of function calls, accept an `E: SqlExecutor` once at the public entry point and let the internal helpers share that single connection.

---

## Filtering

There are three ways to filter a queryset, and they all combine in one query. Pick by where the filter comes from.

```rust
// 1. HTTP query string (set via ViewSet filter_fields, parsed at request time)
//    GET /api/posts?author_id=42&status__ne=archived

// 2. String-keyed (lookup at compile of the queryset; runtime field name resolution)
Post::objects().filter("author_id", 42_i64);                // equality
Post::objects().filter_op("author_id", Op::Gt, 42_i64);     // any operator

// 3. Typed columns (compile-time field check)
Post::objects().where_(Post::author_id.eq(42));
```

| Syntax | Use when |
|---|---|
| HTTP query | Public API endpoints. The ViewSet parses these out of the query string for you |
| String-keyed `.filter` / `.filter_op` | Generic CRUD or admin code, where field names come from config and aren't known at compile time |
| Typed `.where_` | Your app code, and the preferred default. The compiler checks the field exists and the types match |

You can **mix all three** in a single queryset.

---

## Errors

**Rustango** has **20+ error types** (one per module) instead of a single catch-all exception class. They form a loose hierarchy, and a top-level type ties them together so you rarely deal with them individually.

| Layer | Module | Error type |
|---|---|---|
| ORM I/O | `sql::*` | `ExecError` |
| ORM SQL writer | `sql::*` | `SqlError` (variant of `ExecError::Sql`) |
| Migrations | `migrate::*` | `MigrateError` |
| Forms | `forms::*` | `FormError` (single) + `FormErrors` (multi) + `ModelFormError` |
| Cache | `cache::*` | `CacheError` |
| Email | `email::*` | `MailError` |
| Storage | `storage::*` | `StorageError` |
| Auth backends | `tenancy::auth_backends` | `AuthError` |
| JWT | `tenancy::jwt_lifecycle` | `JwtIssueError` |
| API keys | `api_keys::*` | `ApiKeyError` |
| Passwords | `passwords::*` | `PasswordError` |
| Webhooks | `webhook::*` | `EmptySigningKey` from `sign`; `verify_*` returns `bool` |
| Signed URLs | `signed_url::*` | `SignedUrlError` |
| Fixtures | `fixtures::*` | `FixtureError` |
| IP filter | `ip_filter::*` | `IpFilterError` |
| i18n | `i18n::*` | `I18nError` |
| Env | `env::*` | `EnvError` |
| Secrets | `secrets::*` | `SecretsError` |
| API responses | `api_errors::*` | `ApiError` (HTTP-shaped, not internal) |

To branch on a database error, ask the `ExecError` itself: `e.is_not_found()` (no row matched), `e.is_unique_violation()` (a UNIQUE or primary-key clash) and `e.db_code()` (the SQLSTATE, or SQLite's extended code) work on every backend. Don't match the driver's error inside `ExecError::Driver`.

**The one to use in handlers:** there's a top-level `RustangoError` enum (exported from `lib.rs`, along with the alias `RustangoResult<T> = Result<T, RustangoError>`). It wraps every error above with `From` conversions, so the `?` operator promotes any module error into it automatically. It also implements `IntoResponse`, meaning each variant maps to a sensible HTTP status when returned from a handler. The split is simple: use the specific per-module errors deep in your code, and `RustangoError` / `RustangoResult` at the handler boundary. For errors from third-party crates, `RustangoError::other(msg)` / `RustangoError::other_from(e)` wrap any `std::error::Error + Send + Sync + 'static`.

**A handler example:**

```rust
use axum::http::StatusCode;
use rustango::http::api_errors::ApiError;

async fn handler() -> Result<Json<Post>, ApiError> {
    let post = Post::objects().find(1, &pool).await
        // logs the cause; the client gets a generic 500 message
        .map_err(|e| ApiError::logged(StatusCode::INTERNAL_SERVER_ERROR, "load post", e))?
        .ok_or_else(|| ApiError::not_found("no such post"))?;
    Ok(Json(post))
}
```

The text you give to a 5xx, such as `ApiError::internal("...")`, goes to the log. The client gets a generic message, unless `RUSTANGO_DISCLOSE_ERRORS` allows more. `ApiError::logged` does the same and adds a word that says where it happened. Never put `e.to_string()` of a database error into a 4xx: that text is sent.

`ApiError` implements `IntoResponse`, so returning it produces its JSON shape automatically: `{"error": <machine code>, "message": …, "status": …, "details": …}`. Read its parts with `status()`, `code()`, `message()` and `details()`.

The framework's own JSON errors use the same shape: ViewSets, tenant and `Principal` rejections, media, the admin's JSON endpoints, body limits, rate limits and maintenance mode. A `5xx` logs its cause and sends a generic `message`. See [ViewSets: error response shapes](viewsets.md#error-response-shapes).

### Error codes

The key `error` holds a code: a short word that never changes, made for programs. The `message` is for people and may change. So let your client look at the code.

| Code | Status | When |
|---|---|---|
| `bad_request` | 400 | The request is malformed |
| `unauthorized` | 401 | No sign-in, or a credential that is not valid |
| `totp_required` | 401 | The sign-in needs a two-factor code |
| `totp_invalid` | 401 | The two-factor code is wrong or was used before |
| `forbidden` | 403 | The caller may not do this |
| `csrf_failed` | 403 | The CSRF token or the `Origin` is wrong |
| `not_found` | 404 | Nothing there, or nothing the caller may see |
| `method_not_allowed` | 405 | The path exists, the method does not |
| `conflict` | 409 | It clashes with a row that exists |
| `idempotency_key_in_use` | 409 | The first request with this idempotency key still runs |
| `payload_too_large` | 413 | The body is over a limit |
| `unsupported_media_type` | 415 | The endpoint does not read this `Content-Type` |
| `validation_failed` | 422 | A field is missing or wrong; `details` names the fields |
| `idempotency_key_reused` | 422 | The idempotency key was used with another body |
| `rate_limited` | 429 | Too many requests; `Retry-After` says when to try again |
| `internal_error` | 500 | The server failed; the cause is in its log |
| `bad_gateway` | 502 | A service behind the server failed |
| `service_unavailable` | 503 | An outage or a lost conflict: the same request can work later |
| `gateway_timeout` | 504 | The request ran past its time limit |
| `error` | other 4xx | Any other 4xx. Read `status` |

The codes are frozen for 1.x: none goes away and none changes its status. A 1.x release can add a new one, and it can give a 4xx that has the code `error` today a code of its own. So keep a "something else" case in your client.

In Rust the codes are the enum `ErrorCode`, and `ApiError::from_code` makes an error with the right status. For a code of your own, use `ApiError::new`:

```rust
use axum::http::StatusCode;
use rustango::http::api_errors::{ApiError, ErrorCode};

let clash = ApiError::from_code(ErrorCode::Conflict, "this name is taken");
let own = ApiError::new(StatusCode::PAYMENT_REQUIRED, "plan_expired", "please renew your plan");
// "Try again in 30 seconds", as the header `Retry-After: 30`:
let busy = ApiError::service_unavailable("printer 7: no route to host").with_retry_after(30);
// A note your users should read, with `Retry-After: 600`:
let note = ApiError::unavailable("We are back at 10:00.", 600);
```

Mind who reads the text. The text of a `5xx` goes to your log, and the client gets a general one, because such a text is often an error with a host or a table in it. `ApiError::unavailable` is the exception: its text **is sent to the client**. So write a sentence there, never put an error in it.

### Database errors in a handler

A handler that returns `RustangoResult<T>` can use `?` on a database call. The answer says what went wrong, and the database's own text stays in the log:

| What happened | Answer |
|---|---|
| the row is not there, such as a `save` of a deleted row | 404 `not_found` |
| a unique value is taken | 409 `conflict` |
| two writes blocked each other, a lock wait ran out, or no free connection | 503 `service_unavailable` with `Retry-After: 1` |
| the database is down, restarting, or dropped the connection | 503 `service_unavailable` with `Retry-After: 1` |
| anything else, such as a wrong query | 500 `internal_error` |

`find` gives you an `Option`, so there you say it yourself: `.ok_or_else(|| ApiError::not_found("no such post"))`.

A ViewSet uses the same rules for its writes. There, a value the database refuses (too long, a broken rule, no such parent row, a trigger that says no) is the client's fault, so it is a 400. A server that is in trouble (a full disk, a statement that ran too long, a missing column) is still a 500.

### One error format

Every error the framework answers itself uses one format: an unknown path (404), a wrong method (405, with `Allow`), a rejected body (400/413/415/422), the rate limiter (429, with `Retry-After`), CSRF (403), the auth gates (`login_required_or_401`, `permission_required_or_403` and the generated views' access rules: 401/403/503), the IP filter (403), the admin's Basic auth (401, with `WWW-Authenticate`), ViewSet errors, the body limit (413), the request timeout (504), a panic (500), maintenance (503), and every `ApiError` a handler returns. `Cli`, `AppBuilder` and the tenancy `Builder` mount the renderer. Pick the format once:

```toml
[errors]
format = "problem"   # or in code: Cli::new().error_format(ErrorFormat::ProblemDetails)
```

- `ErrorFormat::Rustango` (default): the `ApiError` JSON above.
- `ErrorFormat::ProblemDetails`: RFC 7807 `application/problem+json`, `type` = `about:blank`, `instance` = the request path (never the query).
- `ErrorFormat::custom(renderer)`: your `ErrorRenderer`. It gets the `ApiError` and an `ErrorContext` with the method, matched route, request id and `Accept` header only, and returns the body. Only its body, `Content-Type` and `Vary` are used; the status and other headers stay the framework's. A renderer that picks its body from `Accept` must set `Vary: Accept`, or a cache can serve one client's format to another.

A response your handler builds without `ApiError`, such as a bare `StatusCode::NOT_FOUND` or a plain-text 400, passes through untouched, and so does your router's own `.fallback()`. An app's 5xx message is replaced by fixed text unless `RUSTANGO_DISCLOSE_ERRORS` is on; the framework's own fixed messages, such as `under maintenance`, are kept, and `details` is kept. A page load in a browser gets an [HTML error page](html-views.md#error-pages) instead; `[errors] enabled = false` turns that off.

Bad request bodies get the format when you extract with `rustango::http::{Json, Form, Query, Path}` instead of axum's. They work like axum's, answer a rejection as a tagged `ApiError`, and refuse a NUL byte with a 400, as [`Params`](query-method.md) does:

```rust
use rustango::http::{Json, Path};

async fn update(Path(id): Path<i64>, Json(body): Json<NewPost>) -> Result<Json<Post>, ApiError> { /* … */ }
```

Returned, `Json` sends the same bytes and `Content-Type` as `axum::Json`, at lower cost; a value that cannot serialize is a 500 `ApiError`.

On a router you serve yourself, mount the renderer after every route:

```rust
use rustango::http::error_format::{ErrorFormat, ErrorFormatRouterExt};

let app = routes.error_format(ErrorFormat::ProblemDetails);
```

The same unknown path in each format (`title` is the status phrase, or the error code when that differs from it):

```text
Rustango        404 application/json          {"error":"not_found","message":"not found","status":404}
ProblemDetails  404 application/problem+json  {"type":"about:blank","title":"Not Found","status":404,"detail":"not found","instance":"/nope"}
```

A custom renderer returns any body. This one sends plain text:

```rust
use axum::response::{IntoResponse, Response};
use rustango::http::api_errors::ApiError;
use rustango::http::error_format::{ErrorContext, ErrorFormat, ErrorRenderer};

struct PlainText;

impl ErrorRenderer for PlainText {
    fn render(&self, err: &ApiError, _cx: &ErrorContext<'_>) -> Response {
        format!("{} {}", err.code(), err.message()).into_response()
    }
}

let app = routes.error_format(ErrorFormat::custom(PlainText));
```

**Where to set it.** `Cli::error_format` wins over `[errors] format`; a warning is logged when both are set. `AppBuilder::error_format` and `server::Builder::error_format` (tenancy) take the same value. The default is `ErrorFormat::Rustango`.

**Errors.** An `[errors] format` other than `"rustango"` or `"problem"` stops the boot with `UnknownErrorFormat`.

**Features.** `ErrorFormat` and `ApiError` need only axum. The extractors `rustango::http::{Json, Form, Query, Path}` need `admin` or `template_views` (both in `default` and `batteries`).

**Tenancy.** The tenancy `Builder` mounts the renderer outermost on the whole app, so every tenant's routes and admin answer in one format. It is set per process, not per tenant.

The format does not depend on the database backend.

---

## Module naming

A module's name should let you **guess the type names inside it** without opening the file.

| Module | Hosts | Lookup confidence |
|---|---|---|
| `cache` | `Cache` trait, `*Cache` impls | high |
| `email` | `Mailer` trait, `Email`, `*Mailer` impls | high |
| `storage` | `Storage` trait, `*Storage` impls | high |
| `signed_url` | `sign`, `verify` free fns | medium |
| `text` | `slugify`, `html_escape`, `truncate` free fns | medium |
| `api_keys` | `generate_key`, `verify_key`, `split_token` free fns | medium |

**Avoid this:** a module that holds an unrelated grab-bag (`utils`, `helpers`, `common`). If you can't name the single concept it covers, it shouldn't be a module.

---

## Builders vs config structs

There are two ways to hand over a configured object. Pick based on how users will set it up.

### Builder: chained setters, no `Default`

```rust
let l = SecurityHeadersLayer::strict()
    .csp(...)
    .header("x-extra", "v");
```

Use when:
- Most users start from a preset and tweak
- Setters express intent (e.g. `.errors_only()` reads better than `.log_success(false)`)
- The struct has many optional fields (10+)

### Config struct: set fields directly, fall back to `Default`

```rust
let mut e = Email::new()
    .to("ada@example.com")
    .subject("Welcome")
    .body("Hello");
e.html_body = Some("<p>Hello</p>".into()); // public fields stay assignable
```

Use when:
- Users want to be explicit about every field
- Reflection / serialization matters
- Updating in place is common (`config.field = ...`)

**As a rule, **Rustango** uses builders** for HTTP middleware (`security_headers`, `cors`, `rate_limit`, `access_log`, and so on) and config structs for plain data carriers (`Email`, `RateLimitLayer`'s internal state).

---

## Feature flags

A *feature* is a Cargo build flag (`Cargo.toml`'s `[features]`) that switches a chunk of the crate on or off. It is the list of parts your build includes, resolved at compile time. Every module that pulls in an extra dependency sits behind one. The default set is the slim one: ORM, admin, config, serializers, dev server, template views and email. `batteries` adds everything else:

```toml
default = ["postgres", "manage", "admin", "config", "serializer", "runserver",
           "template_views", "email"]

# every optional battery, without the backend; the old `default`
batteries = [
    "manage", "admin", "config", "forms", "serializer", "cache", "signals",
    "email", "storage", "scheduler", "secrets", "totp", "webhook",
    "webhook-delivery", "api_keys", "passwords", "signed_url", "notifications",
    "casts", "jobs", "jobs-postgres", "auth_flows", "sse", "websocket",
    "oauth2", "http-client", "compression", "openapi", "csp-nonce", "sessions",
    "hmac-auth", "jwt", "uploads", "storage-s3", "storage-azure", "media",
    "runserver", "template_views",
]
```

The indirection is deliberate: `batteries` is a single name a downstream
crate can switch off (`default-features = false, features = ["postgres"]`)
without having to restate the list. It also lets a project keep everything and
pick another backend: `default-features = false, features = ["batteries", "sqlite"]`. The alternative, spelling all thirty-eight
into one list, means anyone opting in has to know all thirty-eight.

**Off by default:** features that pull in heavy dependencies or external services:
- `tenancy`: adds `argon2`, `hmac`, `sha2`, `cookie`, `tower` (most apps don't need it)
- `cache-redis`: adds the `redis` crate (most apps are fine with the in-memory cache)
- `csrf`: turned on automatically by `admin`, but available on its own too

To trim a binary that doesn't need everything, opt out of the defaults and list only what you use:

```toml
rustango = { version = "0.99", default-features = false, features = ["postgres", "admin"] }
```

---

## Macros vs runtime

A *macro* is code that generates code at compile time (`#[derive(Model)]` and friends). It runs on every build, and the compiler checks the result. The split below decides what's done by a macro versus plain runtime code.

| Concern | Macro or runtime? |
|---|---|
| Schema metadata for `inventory` | macro (`#[derive(Model)]`) |
| Schema-driven query building | runtime (uses the `&'static ModelSchema` from the macro) |
| Form parsing | macro for the struct (`#[derive(Form)]`); runtime for the parsing logic |
| Serializer field selection | macro (`#[derive(Serializer)]`): emits a `from_model` + custom `Serialize` |
| Migration ops | runtime (`SchemaSnapshot` diff) |
| Signal dispatch | runtime (`TypeId`-keyed registry, no per-model macro) |
| Auth backend pattern matching | runtime (`#[async_trait]` on `AuthBackend`) |

**Rule:** use a macro for anything the compiler can verify up front (field names must exist, types must match). Use runtime code for anything that varies per request or per deployment.

---

## Contributing

When you add a new feature, follow these steps:

1. **One module per concept**, in `crates/rustango/src/<name>.rs` or `<name>/mod.rs`.
2. **Add module-level rustdoc** with a "Quick start" example in a `// ignore` block.
3. **Add a feature flag if you pull in a new dependency**: name it after the module (`feature = "<name>"`).
4. **Re-export the module from `lib.rs`** with a one-line rustdoc.
5. **Put unit tests in the same file**, behind `#[cfg(test)] mod tests`, with no database unless you truly need one.
6. **Put integration tests in `crates/rustango/tests/<name>.rs`** for the end-to-end story.
7. **Don't add a new error type unless the existing ones don't fit**: extend an existing enum first.
8. **Follow the [return-type guide](#return-types)** when choosing `Result`, `Option`, or `bool`.
9. **Adding a `manage` subcommand?** Wire it into the `match cmd` dispatcher and `print_help`, add a test in `crates/rustango/tests/migrate_manage.rs`, and document a row in `docs/manage.md`.
10. **Update `CHANGELOG.md`** with an `Added` entry under the next version.

When you break the API:
- Mark the old item `#[deprecated(since = "...", note = "use X instead")]` and keep it for one full minor version before removing it.
- Record it in `CHANGELOG.md` under `Breaking changes`.
- Link the migration path from the release notes.
