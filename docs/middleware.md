# Middleware

Middleware is code that runs **around** every request: before your handler
sees it and after it produces a response. It's where cross-cutting concerns
live: logging, rate limiting, security headers, CSRF, locale and timezone
resolution. **Rustango** ships a deep catalog of ready-made middleware and
makes writing your own a few lines. Each one is a layer attached to your
router.

[![Middleware in Rustango: a request flows down through a stack of tower layers (request-id, locale, security headers, CSRF) into the handler and back up through the response side of each layer](img/middleware.png)](img/middleware.png)

> **Source:** middleware is built on [`tower::Layer`](https://docs.rs/tower) +
> `axum::middleware::from_fn`. Built-ins live across `rustango::{middleware::access_log,
> rate_limit, middleware::cors, middleware::security_headers, middleware::request_id, …}`, plus
> `rustango::forms::csrf` (the `csrf` feature) and `rustango::i18n`
> (`middleware::LocaleMiddleware`, `timezone`). Most come with `batteries`.
>
> **Runnable version:** every snippet below is copied from the tested example
> at `crates/rustango/examples/getting_started_blog/tests/middleware.rs`
> (locale, timezone, security headers, CSRF, all DB-free). Run it with
> `cargo test -p getting_started_blog --test middleware`.

> **New to a term here?** *Middleware*, *layer*, *CSRF*, *locale*? The
> [glossary](glossary.md) explains them in plain language.

## Table of contents

- [How middleware works in Rustango](#how-middleware-works-in-rustango)
- [Ordering matters](#ordering-matters)
- [The built-in catalog](#the-built-in-catalog)
- [Locale-aware middleware](#locale-aware-middleware)
- [Timezone-aware middleware](#timezone-aware-middleware)
- [Security headers](#security-headers)
- [CSRF protection](#csrf-protection)
- [Writing your own middleware](#writing-your-own-middleware)
- [See also](#see-also)

---

## How middleware works in Rustango

There are two shapes, and you'll use both:

1. **A config struct plus a `…RouterExt` one-liner**: how most built-ins are
   shaped. The `…Layer` type is a configuration struct, *not* a `tower::Layer`:
   it is installed by its extension trait, which wraps it in
   `axum::middleware::from_fn` internally. `SecurityHeadersLayer`,
   `RateLimitLayer`, `RequestIdLayer`, `CorsLayer`, `EtagLayer`,
   `CompressionLayer`, `BodyLimitLayer`, `IdempotencyLayer` and `AccessLogLayer`
   are all this shape, so `.layer(…)` on them does not compile:

   ```rust
   use rustango::middleware::security_headers::{SecurityHeadersLayer, SecurityHeadersRouterExt};

   // The RouterExt method is the only form — the name ends in `Layer`, but the
   // type does not implement `tower::Layer`.
   let app = router.security_headers(SecurityHeadersLayer::strict());
   ```

   Only these are a real `tower::Layer`, so only these accept `.layer(…)`:

   | Layer | What it does | Read more |
   | --- | --- | --- |
   | `forms::csrf::CsrfLayer` | Blocks forged form posts | [CSRF protection](#csrf-protection) |
   | `i18n::middleware::LocaleMiddleware` | Picks the language for each request | [Locale-aware middleware](#locale-aware-middleware) |
   | `auth::hmac_auth::HmacAuthLayer` | Checks signed requests | [HMAC request signing](auth-hmac.md) |
   | `auth::session_store::SessionLayer` | Loads and saves the server-side session | [Sessions](auth-sessions.md) |
   | `cache::page::CachePageLayer` | Caches whole GET responses | [Caching whole pages](caching.md#caching-whole-pages) |
   | `middleware::tracing_layer::TracingLayer` | Wraps each request in a `tracing` span | [Request spans](logging.md#request-spans-and-opentelemetry) |
   | `orm::signals::request::RequestSignalsLayer` | Fires `request_started` / `request_finished` | [Request lifecycle](orm.md#request-lifecycle) |
   | `middleware::method_override::MethodOverrideLayer` | Lets an HTML form send PUT / PATCH / DELETE | [The built-in catalog](#the-built-in-catalog) |
   | `api::api_version::VersionStrategy::as_layer()` | Puts the requested API version on the request | — |
   | `auth::decorators::login_required(…)` and the other gates | Lets a request through only for the right user | [Access decorators](auth-decorators.md) |

   Each built-in module exports a `…RouterExt` trait (`SecurityHeadersRouterExt`,
   `RateLimitRouterExt`, …). Bring it into scope and you get a `.security_headers()`
   / `.rate_limit()` / `.cors()` method directly on `Router`. That's the
   idiomatic way to wire a stack:

   ```rust
   let app = router
       .request_id(RequestIdLayer::default())
       .access_log(AccessLogLayer::default())
       .rate_limit(RateLimitLayer::per_ip(60, Duration::from_secs(60)))
       .cors(CorsLayer::new().allow_origins(vec!["https://app.example.com"]))
       .security_headers(SecurityHeadersLayer::strict());
   ```

   `Cli` and `server::Builder` mount `RequestIdLayer` for you, so there you
   leave `.request_id(...)` out (set it with `Cli::request_id`); a plain
   `Router` must add it itself. A second layer is harmless: the outermost id is
   the one the handler, the logs and the `X-Request-Id` header all carry.

2. **A function via `axum::middleware::from_fn`**: the quickest way to write a
   one-off. You get the `Request` and a `Next`; you call `next.run(req)` to
   continue, and you can do work on either side of that call. The
   [timezone example](#timezone-aware-middleware) below is exactly this.

Both compose freely. A `from_fn` middleware *is* a layer, so it stacks with
the built-ins in the same `.layer(...)` chain.

---

## Ordering matters

A layer wraps everything added **before** it, so the **last** layer you attach
is the **outermost**: it runs first on the way in and last on the way out.
Picture the stack as an onion; the request travels down to the handler and the
response travels back up:

```text
            ┌──────────────────────────────────────┐
request  →  │ security_headers   (added last = top) │  → response
            │   ┌────────────────────────────────┐  │
            │   │ rate_limit                     │  │
            │   │   ┌──────────────────────────┐ │  │
            │   │   │ request_id (added first) │ │  │
            │   │   │      → handler →         │ │  │
            │   │   └──────────────────────────┘ │  │
            │   └────────────────────────────────┘  │
            └──────────────────────────────────────┘
```

Practical consequences:

- **Put `request_id` / `access_log` near the bottom** (added first) so the
  correlation id and the log span cover everything that runs after them.
- **Put rejection-cheap guards near the top** (added last), such as `allowed_hosts`,
  `rate_limit`, `body_limit`. Then a blocked request is dropped before it
  reaches the expensive inner layers.
- **`security_headers` outermost** so the headers are stamped on *every*
  response, including ones short-circuited by an inner layer (a 429, a 403).
- **`Cli`, `AppBuilder` and the tenancy `Builder` render framework errors outermost**, just
  inside the request id: a 404, 405, 413, 429, 403, 504 or panic 500 from any
  layer is sent in the app's [error format](api-conventions.md#one-error-format).
  Your own layers' responses pass through unless they return `ApiError`.

---

## The built-in catalog

Most entries are config structs installed by their `…RouterExt` one-liner, not
`tower::Layer`s. See [How middleware works](#how-middleware-works-in-rustango) for
the few that accept `.layer(…)`. Bring the module's `…RouterExt` trait into scope
to get the method.

| Concern | Layer | Wire it with |
| --- | --- | --- |
| **Security & access** | | |
| Security headers (HSTS, XFO, CSP…) | `SecurityHeadersLayer` | `.security_headers(..)` |
| CSRF (double-submit cookie) | `CsrfLayer` | `.layer(csrf::layer())` |
| Server-side session cookie (+ session-bound CSRF) | `SessionLayer` | `.layer(SessionLayer::new(store))` / `.layer(SessionLayer::new(store).with_csrf(cfg))` |
| CORS | `CorsLayer` | `.cors(..)` |
| Host allow-list | `AllowedHostsLayer` | `.allowed_hosts(..)` |
| IP allow/block | `IpFilterLayer` | `.ip_filter(..)` |
| Force HTTPS | `SslRedirectLayer` | `.ssl_redirect(..)` |
| CSP nonce per request | `CspNonceLayer` | `.csp_nonce(..)` |
| HMAC request signing | `HmacAuthLayer` | `.layer(..)` |
| **Traffic & resilience** | | |
| Rate limit (per-IP/global) | `RateLimitLayer` | `.rate_limit(..)` |
| Distributed rate limit (cache-backed) | `CacheRateLimitLayer` | `.cache_rate_limit(..)` |
| Request timeout (per route: `.route(..)`, `.exempt(..)`) | `RequestTimeoutLayer` | `.request_timeout(..)` |
| Max body size (per route: `.route(..)`) | `BodyLimitLayer` | `.body_limit(..)` |
| Maintenance mode (503) | `MaintenanceLayer` | `.maintenance(..)` |
| Idempotency keys | `IdempotencyLayer` | `.idempotency(..)` |
| Restrict HTTP methods | `MethodRestrictLayer` | `.require_get()` / `.require_post()` / `.require_safe()` / `.require_methods([..])` |
| Method override (`_method` field / `X-HTTP-Method-Override`) | `MethodOverrideLayer` | `.layer(..)` |
| [Error pages](html-views.md#error-pages) (on by default for page loads) | `ErrorPagesLayer` | `.error_pages(..)` |
| **Observability** | | |
| Request id (`X-Request-Id`) | `RequestIdLayer` | `.request_id(..)` |
| [Access log](logging.md#the-access-log) (PII-redacted) | `AccessLogLayer` | `.access_log(..)` |
| `tracing` spans | `TracingLayer` | `.layer(..)` |
| `Server-Timing` header | `ServerTimingLayer` | `.server_timing(..)` |
| Real client IP (behind proxies) | `RealIpLayer` | `.real_ip(..)`; read it with the `ClientAddr` extractor |
| Request signals (`request_started` / `request_finished`) | `RequestSignalsLayer` | `.layer(..)` |
| **Content & response** | | |
| gzip/deflate compression | `CompressionLayer` | `.compression(..)` or [`[server] compression_level`](speed-tuning.md#the-compression-level) |
| ETag / conditional GET | `EtagLayer` | `.etag(..)` |
| Trailing-slash redirect | `TrailingSlashLayer` | `.trailing_slash(..)` |
| Page caching | `CachePageLayer` | `.layer(..)` |
| **Localization** | | |
| Locale negotiation | `LocaleMiddleware` | `.layer(..)` (+ `ActiveLocale` extractor) |
| Active timezone | *(compose with `from_fn`)* | see [below](#timezone-aware-middleware) |
| **Development** | | |
| Live reload | `LiveReloadLayer` | `.livereload(..)` |
| Debug panel | `DebugPanelLayer` | `.debug_panel()` / `.debug_panel_with(..)` |

Under `tenancy`, mount `CachePageLayer` inside the tenancy layer: on a router
you pass to the server builder. It puts the resolved tenant in the key; outside
the tenancy layer it cannot see the tenant and does not cache. A CDN in front
must also vary on the tenant header (`X-Org`), or it will mix tenants itself.

**API version.** `VersionStrategy` says where the version comes from: `Header("X-API-Version")`, `Query("version")` (percent-decoded), `UrlPrefix` (`/v1/users` gives `v1`) or `Fixed("v1")`. Mount it with `.layer(strategy.as_layer())` and read it with the `ApiVersion` extractor. `strategy.or_default("v1")` gives a request that sends no version that one; without it `ApiVersion::as_str()` is `None` for such a request.

The next sections walk the ones the request asked for in detail.

### Rate-limit keys and the 429 body

`KeyBy` picks who shares a bucket: `Ip`, `Header`, `Global`, `Tenant`, and
`User` (the authenticated user, per tenant), `ApiKey` (the key's id, never its
secret: a `require_auth` API key or an HMAC `keyId`), `UserRoute` (a user on
one matched route pattern) and `KeyBy::custom(name, |parts| ..)` for your own
key. `User`, `ApiKey` and `UserRoute` need the limiter **inside** the auth
layer (`.rate_limit(..)` before `.require_auth()`), and fall back to the client
IP when no user or key is present, as does a custom closure that returns
`None`. A `SessionLayer` login (feature `sessions`) is a user too. Without `tenancy`
it is the only one, so other logins count by IP.
Give each distinct custom closure its own `name`: limiters on a shared cache
tell each other apart by it. With `tenancy`, `Header`, custom and the user and
key buckets count per tenant: the tenant the credential is bound to, else the
request's. A request with tenancy mounted and no tenant resolved counts in one
bucket set of its own. `.on_limited(|info, req| ..)` on `RateLimitLayer`
and `CacheRateLimitLayer` shapes the `429` body; `Retry-After` and the
`x-ratelimit-*` headers are added if you leave them out. The default body is a
framework error, sent in the app's [error format](api-conventions.md#one-error-format);
an `on_limited` body is sent as you built it.

```rust
use rustango::middleware::rate_limit::{KeyBy, RateLimitLayer, RateLimitRouterExt};
use std::time::Duration;

let minute = Duration::from_secs(60);
let app = Router::new()
    // 10 requests a minute per signed-in user.
    .route("/reports", get(reports))
    .rate_limit(RateLimitLayer::per_user(10, minute))
    // Any key you like; `None` falls back to the client IP.
    .rate_limit(RateLimitLayer::keyed(
        KeyBy::custom("plan", |parts| {
            parts.headers.get("x-plan")?.to_str().ok().map(str::to_owned)
        }),
        100,
        minute,
    ))
    // Your own 429 body; `Retry-After` is still set.
    .rate_limit(RateLimitLayer::global(1000, minute).on_limited(|info, _req| {
        (StatusCode::TOO_MANY_REQUESTS, format!("retry in {}s", info.retry_after)).into_response()
    }));
```

---

## Locale-aware middleware

`LocaleMiddleware` resolves one locale per request and injects it into the
request so any handler can read it. The pick order is **cookie →
`Accept-Language` → default**. The first locale you list is the default unless
you override it.

```rust
use rustango::i18n::middleware::{ActiveLocale, LocaleMiddleware};

// First entry is the default; `.default("en")` is explicit here. `ar`
// (Arabic) is included so we can prove the RTL convenience too.
let layer = LocaleMiddleware::new(&["en", "fr", "ar"]).default("en");

let app = Router::new()
    .route(
        "/",
        // The extractor pulls the locale the layer chose for THIS request.
        get(|loc: ActiveLocale| async move { format!("{} {}", loc.0, loc.direction()) }),
    )
    .layer(layer);
```

Handlers read the result with the `ActiveLocale` extractor. It's
`Infallible`: if no middleware ran it falls back to `"en"`. It also carries
RTL helpers so templates can branch on bidirectionality. Templates get the same
two values as [`LANG` and `LANG_DIR`](i18n.md#the-language-in-templates-lang-and-lang_dir):

```rust
loc.0            // the picked locale, e.g. "fr"
loc.direction()  // "ltr" / "rtl" — feed straight into <html dir="…">
loc.is_rtl()     // true for ar, he, fa, …
```

The cookie name defaults to `django_language`; change it with
`.cookie_name("my_locale".to_string())`. The parameter is
`impl Into<Option<String>>`, which `&str` does not satisfy, so a bare literal is
a trait-bound error. Or pass `None` to disable cookie lookup entirely.
The resolution precedence, verified end-to-end:

```rust
// Cookie says fr, Accept-Language says ar → the cookie wins.
//   Cookie: django_language=fr ; Accept-Language: ar   → "fr ltr"
//
// No cookie → negotiate Accept-Language (ar is RTL).
//   Accept-Language: ar,en;q=0.5                        → "ar rtl"
//
// Neither cookie nor a supported language → the default locale.
//   (no headers)                                        → "en ltr"
```

To let the visitor choose, mount [`set_language_router`](i18n.md#a-language-switcher):
it writes this cookie.

For URL-prefix locales (`/en/about`, `/fr/about`) instead of header
negotiation, mount a sub-router per locale with `Router::nest("/fr", …)` and
inject the locale there.

---

## Timezone-aware middleware

There is deliberately **no timezone layer**. Instead the framework gives you a
task-local active offset (`rustango::i18n::timezone`) and a header/cookie
decoder, and you compose a one-line middleware that activates it. This is the
canonical "write your own" example. The rule is: store UTC, render in the
user's local clock.

```rust
use axum::middleware::{from_fn, Next};
use rustango::i18n::timezone::{current_offset, from_request_headers, with_offset};

/// Per-request middleware: decode the client's UTC offset from the
/// `tz_offset` cookie (or a `Time-Zone:` header), then run the rest of the
/// stack with that offset active so `current_offset()` / the `localtime`
/// Tera filter see it. Falls back to UTC when nothing parseable is sent.
async fn timezone_mw(req: Request<Body>, next: Next) -> Response {
    match from_request_headers(req.headers(), "tz_offset") {
        Some(offset) => with_offset(offset, next.run(req)).await,
        None => next.run(req).await,
    }
}

let app = Router::new()
    .route(
        "/now",
        // The handler runs inside the activated scope, so the task-local
        // offset is visible here (and inside any `.await` it makes).
        get(|| async { current_offset().local_minus_utc().to_string() }),
    )
    .layer(from_fn(timezone_mw));
```

`with_offset` installs the offset in a **`tokio::task_local`**, so it survives
`.await` points and thread hops within the request. Unlike a thread-local, it
won't vanish when tokio reschedules the task. Inside the scope:

- `current_offset()` returns the active `FixedOffset` (UTC outside any scope),
- `localtime(utc_dt)` converts a stored UTC `DateTime` to it,
- the `{{ ts | localtime }}` Tera filter (register with
  `timezone::register_filters`) renders in it automatically,
- the `dateformat`, `timeformat` and `naturalday` filters use it too, so
  "today" is the user's today.

`from_request_headers` accepts the `tz_offset` cookie first, then a
`Time-Zone:` (or `X-Timezone:`) header. The accepted formats are flexible:
`"+05:30"`, `"+0530"`, `"Z"`/`"UTC"`, or **signed integer minutes** (`"330"`,
`"-300"`), the shape JS's `Date.getTimezoneOffset()` produces. The cookie is
typically set by a tiny snippet on page load:

```html
<script>
  // getTimezoneOffset() is positive west-of-UTC, so flip the sign.
  const minutes = -new Date().getTimezoneOffset();
  document.cookie = `tz_offset=${minutes};path=/;max-age=31536000`;
</script>
```

Behavior, verified:

```rust
// Cookie: tz_offset=330  (UTC+05:30)   → current_offset() = +19800s
// Header: Time-Zone: -300 (UTC-05:00)  → current_offset() = -18000s
// nothing sent                          → current_offset() = 0 (UTC)
```

> **Note: `FixedOffset`, not IANA.** This models the active timezone as a
> fixed offset, which is everything a *single point in time* needs and avoids
> the ~3 MB `chrono-tz` database. It does **not** handle DST transitions. For
> full IANA support, parse the user's `Tz` with `chrono-tz` at request time and
> pass `tz.offset_from_utc_datetime(...)` into `with_offset`. The middleware
> shape above is unchanged.

---

## Security headers

`SecurityHeadersLayer` stamps the standard browser-hardening headers (HSTS,
`X-Frame-Options`, `X-Content-Type-Options`, Referrer-Policy, and an optional
Content-Security-Policy) onto every response, in one line.

```rust
use rustango::middleware::security_headers::{CspBuilder, SecurityHeadersLayer, SecurityHeadersRouterExt};

let app = Router::new()
    .route("/", get(|| async { "ok" }))
    .security_headers(SecurityHeadersLayer::strict().csp(CspBuilder::strict_starter().build()));
```

That hardens every response:

```rust
// strict-transport-security: max-age=31536000; includeSubDomains; preload
// x-content-type-options:     nosniff
// x-frame-options:            DENY
// content-security-policy:    <built from CspBuilder::strict_starter()>
```

Three presets cover the common cases:

| Preset | Use for | HSTS | `X-Frame-Options` |
| --- | --- | --- | --- |
| `strict()` | production | 1 year + preload | `DENY` |
| `relaxed()` | embeddable pages | 1 year | `SAMEORIGIN` |
| `dev()` | local dev | *(omitted)* | — |

`empty()` sends no headers. `from_preset("strict" | "relaxed" | "dev" | "none")`
picks one by name; an unknown name gives `strict()`, so a typo never strips the
headers.

Use `dev()` locally. HSTS would otherwise pin your browser to HTTPS for a year
on `localhost`. Build a CSP fluently with `CspBuilder` (`.default_src(..)`,
`.script_src(..)`, …, `.build()`), and roll it out safely with
`.csp_report_only(true)` + `.csp_report_uri("/csp-report")` before enforcing.

### CSP for a WebAssembly app

`CspBuilder::strict_wasm_app()` is a strict policy for a same-origin WASM app:
`default-src 'none'`, `script-src 'self' 'wasm-unsafe-eval'` (WASM compiles,
JS `eval` does not), no inline script or style, `blob:` images and media, and
`require-trusted-types-for 'script'`. Widen it only where you need to:

```rust
use rustango::middleware::security_headers::CspBuilder;

let csp = CspBuilder::strict_wasm_app()
    // A storage bucket the client uploads to.
    .add_source("connect-src", "https://bucket.example.com")
    // Workers from `blob:` URLs, minted only by the `app-boot` Trusted Types policy.
    .blob_workers("app-boot")
    .build();
```

Use `blob_workers` only when the worker script is fetched with SRI and the
policy admits that one blob. A page with an inline import map needs its hash:
build the CSP per response with `.script_hash(&import_map)`, passing the map
text your code embeds (never text parsed back out of the HTML, which injected
markup could choose), and set it on that response. The layer keeps a CSP
header the handler already set, so the static policy still covers every other
response.

---

## CSRF protection

CSRF (cross-site request forgery) is when another site tricks a logged-in
user's browser into submitting to your app. **Rustango** defends with the
**double-submit-cookie** pattern, in `rustango::forms::csrf` (behind the `csrf`
feature, turned on automatically by `admin`).

```rust
use rustango::forms::csrf;

let app = Router::new()
    .route("/form", get(|| async { "render form" }))
    .route("/submit", post(|| async { "accepted" }))
    .layer(csrf::layer());
```

A safe method (GET/HEAD/OPTIONS/TRACE, and `QUERY` unless
`require_csrf_on_query` is set) mints a `rustango_csrf` cookie. An unsafe
method (POST/PUT/PATCH/DELETE) must echo that cookie's value back, either in the
`X-CSRF-Token` header or the `_csrf` form field; a mismatch is `403 Forbidden`:

```rust
// GET /form                            → 200 + Set-Cookie: rustango_csrf=…
//
// POST /submit  (no token)             → 403 Forbidden
//
// POST /submit  with both:
//   Cookie:        rustango_csrf=<t>
//   X-CSRF-Token:  <t>                 → 200 OK   (double-submit matches)
```

In Tera templates, `{{ csrf_token }}` gives the raw token and `{{ csrf_input | safe }}`
a ready-made hidden `<input name="_csrf">`. Drop one in every form. The `| safe`
is required: templates autoescape, so without it the form carries no `_csrf`
field and every POST 403s. The admin's own login form does exactly this. See
`crates/rustango/src/admin/templates/login.html`. Override
the cookie/header names or the `Secure` flag with `csrf::with_config(CsrfConfig)`.
The plain `csrf::layer()` takes the cookie's `Secure` flag from the session
policy ([Secure cookies](security.md#secure-cookies)); with `with_config` it is `CsrfConfig::secure` (default `true`;
`.allow_insecure_for_dev()` turns it off for plain-HTTP dev).
The Origin-header check always runs and accepts the request's own Host; an SPA
served from another origin adds it with `.trust_origin(..)` or
`.with_trusted_origins([...])`. For append-only collector endpoints
hit via `navigator.sendBeacon` (e.g. analytics) that can't send a token header,
`CsrfConfig::exempt_prefix("/path")` skips enforcement for a narrow path prefix.
The auto-admin enables CSRF on every mutation with no opt-out.

---

## Writing your own middleware

You saw the quick form already: the [timezone middleware](#timezone-aware-middleware)
is a complete `from_fn` example. Use `from_fn` whenever the logic is app-specific
and you don't need to configure it:

```rust
use axum::middleware::{from_fn, Next};

async fn add_app_version(req: Request<Body>, next: Next) -> Response {
    let mut resp = next.run(req).await;          // run the rest of the stack
    resp.headers_mut()
        .insert("X-App-Version", HeaderValue::from_static(env!("CARGO_PKG_VERSION")));
    resp                                          // …then touch the response
}

let app = router.layer(from_fn(add_app_version));
```

Reach for a full **`tower::Layer`** when the middleware is reusable and
configurable, for example when you'd ship it as part of a library. The pattern is a small
`Layer` struct that builds a `Service`, plus (by convention) a `…RouterExt`
extension trait for the one-liner. `rustango::middleware::request_id` is the smallest module to read, but note it is the
`from_fn` shape above rather than a real `Layer`. For the genuine
`Layer` + `Service` pair copy `rustango::cache::page` (`CachePageLayer` +
`CachePageService<S>`) or `rustango::forms::csrf`:

- `RequestIdLayer`: the configuration struct (`::default()`, `::always_generate()`, `.with_always_generate(bool)`),
- `RequestId`: a `FromRequestParts` extractor so handlers can read the id,
- `RequestIdRouterExt`: gives `Router::request_id(layer)`.

`LocaleMiddleware` (read in `crates/rustango/src/i18n/middleware.rs`) is a second
worked example. It has the same four pieces, plus a pure `.pick(&req)` method that's unit-
testable without spinning up a server. Model new layers on either.

---

## See also

- [Security guide](security.md): the full defense-in-depth stack and a
  deploy-time checklist (`manage check --deploy`).
- [Authentication](auth-backends.md): auth backends and the `CurrentUser`
  middleware build on the same layer mechanism.
- [URLs & routing](urls.md): where layers attach to routers and sub-routers.
