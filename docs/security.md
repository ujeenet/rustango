# Security guide

This guide covers every security feature **Rustango** ships and how to combine them. Each feature below is usually one line of setup. When you're ready to ship, run `manage check --deploy` for an automated audit.

The middleware layers, CSRF and password hashing are in the default features. JWT (`jwt`), API keys (`api_keys`), TOTP (`totp`), signed URLs (`signed_url`), HMAC signing (`hmac-auth`), sessions (`sessions`), OAuth2 (`oauth2`), webhooks (`webhook`), secrets (`secrets`), CSP nonces (`csp-nonce`) and the outbound client (`http-client`) are not: add `features = ["batteries"]`, or the one feature you need.

[![The hardened middleware stack wired in one chain: request IDs, access logging, rate limiting, CORS, and security headers](img/security.png)](img/security.png)

## Table of contents

- [The defense-in-depth checklist](#the-defense-in-depth-checklist)
- [Setting security headers](#setting-security-headers)
- [Allowing cross-origin requests (CORS)](#allowing-cross-origin-requests-cors)
- [Rate limiting requests](#rate-limiting-requests)
- [Allowing or blocking IPs](#allowing-or-blocking-ips)
- [Reading the client IP](#reading-the-client-ip)
- [Protecting against CSRF](#protecting-against-csrf)
- [Preventing XSS](#preventing-xss)
- [Preventing SQL injection](#preventing-sql-injection)
- [Authenticating users](#authenticating-users)
- [Hashing and checking passwords](#hashing-and-checking-passwords)
- [Issuing and refreshing JWTs](#issuing-and-refreshing-jwts)
- [Authenticating with API keys](#authenticating-with-api-keys)
- [Adding two-factor auth (TOTP)](#adding-two-factor-auth-totp)
- [Sending signed URLs (magic links)](#sending-signed-urls-magic-links)
- [Verifying incoming webhooks](#verifying-incoming-webhooks)
- [Fetching user-supplied URLs](#fetching-user-supplied-urls)
- [Keeping secrets out of your logs](#keeping-secrets-out-of-your-logs)
- [Tracing requests across services](#tracing-requests-across-services)
- [Managing secrets](#managing-secrets)
- [Secure defaults](#secure-defaults)
- [Auditing before you deploy](#auditing-before-you-deploy)

---

## The defense-in-depth checklist

Good security comes from many small layers, not one big wall. A production **Rustango** app should stack the layers below — most are one line each. The rest of this guide explains each one.

```rust
let app = Router::new()
    .route("/...", ...)
    .merge(health::health_router(pool.clone()))         // /health, /ready
    .request_id(RequestIdLayer::default())              // log correlation
    .access_log(AccessLogLayer::default())              // PII-redacted by default
    .rate_limit(RateLimitLayer::per_ip(60, Duration::from_secs(60))) // 60 req/min/IP
    .cors(CorsLayer::new().allow_origins(vec!["..."])) // explicit allowlist
    .security_headers(                                   // HSTS + XFO + nosniff + Referrer + CSP
        SecurityHeadersLayer::strict()
            .csp(CspBuilder::strict_starter().build()),
    );
// Plus: TLS termination at reverse proxy.
// Plus: argon2 for passwords, JWT lifecycle for tokens, TOTP for MFA.
```

Path-prefix tenants share one origin with the operator console: see
[Hostnames](operator-console.md#hostnames). Prefer a host per tenant in production.
On the prod tier a `HeaderResolver` with no allow list stops the boot: the
server, `ChainResolver::push` and the tenant admin's `build` all refuse it.

---

## Setting security headers

Security headers tell the browser how to protect your users (block clickjacking, force HTTPS, stop content-type sniffing). `SecurityHeadersLayer` sets a safe default set with one line, and you can override any single header. (A "layer" is **Rustango**'s term for middleware; you attach it to your router.)

> Deep dive: [Middleware](middleware.md) covers how layers work, ordering, the full built-in catalog, and writing your own (locale-, timezone-aware, headers, CSRF).

```rust
use rustango::middleware::security_headers::{SecurityHeadersLayer, SecurityHeadersRouterExt, CspBuilder};

let app = router.security_headers(SecurityHeadersLayer::strict());
```

### Presets

| Preset | When to use |
|---|---|
| `strict()` | Production: HSTS preload + XFO=DENY + nosniff + Referrer-Policy=same-origin + COOP=same-origin + Permissions-Policy locked down |
| `relaxed()` | Embeddable in iframes: SAMEORIGIN + 1y HSTS |
| `dev()` | Local: nosniff only (no HSTS to avoid locking localhost into HTTPS forever) |
| `empty()` | Build up from scratch |

`SecurityHeadersLayer::default()` is `strict()`. `from_preset(name)` picks one by name (`"strict"`, `"relaxed"`, `"dev"`, `"none"` or `"empty"`); an unknown name gives `strict()`, never no headers. `from_settings(&settings.security)` reads `[security] headers_preset`, `csp` and `hsts_max_age_secs` (`0` turns HSTS off). A header the handler already set is kept.

Two more layers belong here. `host_validation::AllowedHostsLayer::new(["example.com", ".example.com"])` answers `400` to a request whose `Host` is not listed (`.example.com` also covers its subdomains). `ssl_redirect::SslRedirectLayer::new()` answers plain HTTP with a `301` to HTTPS; behind a TLS-terminating proxy add `.proxy_ssl_header("X-Forwarded-Proto", "https")`, or it redirects in a loop.

### HTTPS redirect behind a proxy

Most apps sit behind a load balancer that ends TLS (the HTTPS part). The app only sees plain HTTP, so it needs a hint about what the user really used. With the `Cli`, three settings mount the redirect for you. It is off by default.

```toml
[security]
secure_ssl_redirect = true
secure_proxy_ssl_header = ["X-Forwarded-Proto", "https"]
secure_redirect_exempt = ["/health"]
```

- `secure_ssl_redirect` turns the redirect on.
- `secure_proxy_ssl_header` is the header the proxy sets, and the value it holds when the user came in over HTTPS. It needs exactly two entries, name then value. Any other length is ignored.
- `secure_redirect_exempt` lists path prefixes that stay on plain HTTP, such as a health check the load balancer calls.

Leave out the header pair behind a proxy and every request looks like HTTP, so the app sends the user to HTTPS forever. It is a polite loop, but still a loop.

### Custom CSP

```rust
let csp = CspBuilder::new()
    .default_src(&["'self'"])
    // The placeholder becomes a per-request nonce only under CspNonceLayer (below).
    .script_src(&["'self'", "'nonce-__RUSTANGO_NONCE__'", "https://cdn.example.com"])
    .style_src(&["'self'", "'nonce-__RUSTANGO_NONCE__'"])
    .img_src(&["'self'", "data:", "https:"])
    .font_src(&["'self'", "data:"])
    .connect_src(&["'self'", "wss://realtime.example.com"])
    .frame_ancestors(&["'none'"])                 // disallow embedding (clickjacking)
    .object_src(&["'none'"])
    .directive("base-uri", &["'self'"])
    .build();

let layer = SecurityHeadersLayer::strict().csp(csp);
```

`'nonce-__RUSTANGO_NONCE__'` (the constant `csp_nonce::CSP_NONCE_PLACEHOLDER`) is only a placeholder. Mount `csp_nonce::CspNonceLayer::default()` with `.csp_nonce(...)` **after** `.security_headers(...)`, so it runs outside it: it makes a random nonce per request, puts it in the request as `Extension<Nonce>`, and replaces the placeholder in the CSP header. Without it the browser gets the literal placeholder and blocks every inline script and style.

The built-in [error pages](html-views.md#error-pages) and the admin templates put the same nonce on their inline tags, so they pass this policy.

### Staged CSP rollout

Use `csp_report_only` to monitor without breaking production:

```rust
let layer = SecurityHeadersLayer::strict()
    .csp(CspBuilder::strict_starter().build())
    .csp_report_only(true);                       // sends Content-Security-Policy-Report-Only
```

After verifying no console errors → flip `csp_report_only(false)` to enforce.

---

## Allowing cross-origin requests (CORS)

CORS controls which other websites are allowed to call your API from a browser. By default browsers block these calls; you opt specific origins back in. List your real front-end domains in production and never open it up to everyone.

```rust
use rustango::middleware::cors::{CorsLayer, CorsRouterExt};

// Production
let layer = CorsLayer::new()
    .allow_origins(vec!["https://app.example.com", "https://admin.example.com"])
    .allow_methods(vec!["GET", "POST", "PUT", "PATCH", "DELETE"])
    .allow_headers(vec!["content-type", "authorization"])
    .allow_credentials(true)
    .max_age(Duration::from_secs(3600));

// Dev only
let layer = CorsLayer::permissive();              // any origin, common methods
```

`CorsLayer::new()` allows no origin until you add some. `CorsLayer::from_settings(&settings.security)` reads `[security] cors_allowed_origins`: an empty list gives `None` (mount nothing), `"*"` gives `permissive()`, and named origins give an allowlist with the common methods (QUERY included) and the `Content-Type`, `Authorization`, `X-Date`, `Idempotency-Key`, `If-Match`, `If-None-Match` request headers. Both expose `Retry-After`, `Idempotent-Replayed`, `ETag`, `Location`, `Link` to scripts. `cors_allowed_headers` and `cors_expose_headers` add to those lists, and `cors_allow_credentials = true` sends `Access-Control-Allow-Credentials` with named origins; with `"*"` it is refused with a logged error, and a `"*"` header entry is dropped.

**Security note:** with credentials you MUST list explicit origins. `allow_credentials(true)` combined with `allow_any_origin()` does not give you credentialed wildcard CORS — there is no such thing, and asking for it gets you neither half.

Rustango answers such a request with `Access-Control-Allow-Origin: *` and **no** `Access-Control-Allow-Credentials` header, so the browser blocks the credentialed request. Older releases echoed the requesting origin back instead, which browsers *do* accept alongside credentials — that combination was a working hole, readable by any site the user happened to visit, and this page previously described it as something the browser would reject.

Use `.allow_origins([...])` with the origins you actually serve. That path is unchanged and still sends `Access-Control-Allow-Credentials: true`.

---

## Rate limiting requests

Rate limiting caps how many requests a client can make in a window of time. Use it to slow down brute-force logins, scraping, and abuse. You can limit per IP, per API key, or globally for one expensive endpoint.

```rust
use rustango::middleware::rate_limit::{RateLimitLayer, RateLimitRouterExt};

// Per-IP
router.rate_limit(RateLimitLayer::per_ip(60, Duration::from_secs(60)));

// Per-API-key (header)
router.rate_limit(RateLimitLayer::per_header("authorization", 1000, Duration::from_secs(3600)));

// Global ceiling for an expensive endpoint
router.rate_limit(RateLimitLayer::global(10, Duration::from_secs(1)));
```

When exhausted: `429 Too Many Requests` with `Retry-After` header. Every successful response includes `X-RateLimit-Limit` + `X-RateLimit-Remaining`. The layer is a token bucket: `capacity` requests, refilled over `refill_period`. It keeps at most 100,000 buckets; change that with `.max_buckets(n)`.

> **Behind a reverse proxy, name your proxies or `per_ip` limits nothing useful**. `RateLimitLayer::per_ip` keys on the connecting socket, which behind a proxy is the *proxy's* address — so every client shares one bucket. One noisy client rate-limits everybody, and no individual attacker is ever limited.
>
> Mount `RealIpLayer` **and tell it which hops to believe**:
>
> ```rust
> use rustango::middleware::real_ip::{HeaderStrategy, RealIpLayer, RealIpRouterExt};
>
> app.rate_limit(RateLimitLayer::per_ip(60, Duration::from_secs(60)))
>    .real_ip(
>        RealIpLayer::new(HeaderStrategy::XForwardedFor)
>            .trust_proxies(["10.0.0.0/8"])?,   // your ingress, not the internet
>    );
> ```
>
> **Order is load-bearing and fails silently.** Layers apply outermost-last, so `real_ip` must be added *after* `rate_limit` in order to run *before* it. Get it backwards and the limiter sees no resolved address and quietly keys on the socket again — it warns once when a forwarding header arrives without one.
>
> **`trust_proxies` is not optional decoration.** `X-Forwarded-For` is set by whoever sends it. Without a declared proxy list the header is only a claim, so the limiter ignores it entirely and keys on the socket — deliberately. If it did otherwise, any client could mint a fresh bucket per request by varying a header, turning "the limit is too coarse" into "there is no limit". `RealIp` (the claim) is fine for logging; only `TrustedRealIp`, which appears when the peer matches `trust_proxies`, keys a limiter.
>
> **One rule for every IP reader.** Rate limits, ViewSet throttles, login limits, auth signals and the access log all use the same address: `TrustedRealIp` (read `X-Forwarded-For` right to left, take the first hop not in `trust_proxies`), else the socket. None reads the leftmost hop: the client writes it.
>
> Name the addresses your ingress actually connects from. Trusting a range wider than that hands the bypass to anyone inside it.

### Built-in login limits

Every built-in password login (admin, operator console, tenant admin, JWT `/auth/login`) goes through `rustango::auth::login_throttle` before the user lookup. It checks, in order, a per-username lock (5 failures, 15 min) that counts unknown usernames the same as real ones, a per-IP limit (20 failed logins/min; IPv6 counts per /64) and a global limit per login (600 failed logins/min each for the admin, the operator console and every tenant). A successful login does not count against the limits. A username that signed in from an IP in the last 30 days skips a spent global limit from that IP, so a spray from many IPs cannot lock every user out. From that IP it also counts on its own username lock, so another client's bad passwords cannot lock the user out; its per-IP limit still applies. Once the user row is found, the lock also follows the stored username, so spellings the database treats as equal (MySQL matches `alicé` to `alice`) share one lock. HTTP Basic and API keys have their own scope and only count failures. API keys, agent secrets and SSO sign-ins also have their own per-IP limit, so a program with a dead key does not lock out the people behind the same address. A refused login gets `429` with `Retry-After` (for a locked username, the time the lock has left), and the same answer whether or not the account exists.

Behind a reverse proxy, mount `RealIpLayer` with your proxies as shown above; a `Cli` app calls `Cli::with_trusted_proxies(["127.0.0.1/32"])?` or sets `[server] trusted_proxies = ["127.0.0.1/32"]` instead (code wins; an invalid entry stops boot). Without it every client has the proxy's address and shares one per-IP bucket; a warning is logged once when forwarding headers arrive.

Password hashing runs at most one job per CPU, shared by every login; HTTP Basic, API keys and agent secrets may use at most half the slots. A login that waits longer than `hash_wait_ms` (5 s) for a slot gets `503` with `Retry-After`, for known and unknown users alike.

Tune them under `[auth]`: `login_ip_limit`, `login_ip_window_secs`, `login_global_limit`, `login_global_window_secs`, `lockout_threshold`, `lockout_duration_secs`, `hash_wait_ms`. A value set in code (`login_throttle::configure_shared`, `account_lockout::configure_shared`, `passwords::configure_hash_wait`) wins over these keys. The per-IP and global buckets and the username lock count in the app's shared cache (`[cache] backend = "redis"` or `cache::configure_shared`), else per process; `login_throttle::configure_shared(LoginThrottle::with_cache(limits, cache))` and `account_lockout::configure_shared` pick another cache. In a cache the buckets count in fixed windows (on a cache error both fall back to the process unless `.on_store_error(OnStoreError::Deny)`, which answers `429`; a burst across a window edge can reach twice a limit; apps sharing one cache share the counters unless each uses its own `ScopedCache`). Boot logs a warning for each store that counts per process. Failures count in a fixed window (1 hour by default) that starts at the first failure, so an attacker gets `lockout_threshold - 1` guesses per window without a lock; the per-IP and global limits bound the rest. The `[auth]` keys are applied by `manage::Cli` when it loads settings; an app that builds `server::Builder` without it calls the functions instead.

**Sign-in field.** Tenant users sign in with their username unless `[auth] login_field = "email"` (or `Cli::login_field(LoginField::Email)` / `server::Builder::login_field`, which win over the key). Email needs the `sso` feature. The email matches ignoring case on every backend, on the tenant sign-in form (labelled "Email"), HTTP Basic and `/auth/login` (`{"username": …}` or `{"email": …}`), and the login lock above follows the stored email. Each user needs their own email: a user without one cannot sign in, and an email two users share ignoring case signs neither in. The server logs each tenant with such users at boot; it warns rather than refusing to start, so one tenant's data cannot take every tenant down. `create-user --email` sets it.

`RateLimitLayer` counts in the app's shared cache when one is installed (`[cache] backend = "redis"` or `cache::configure_shared`), in fixed windows of its refill period; limiters with the same key, capacity and period share a counter there. Without one it is **process-local** — it counts requests only within one running instance, which is fine if you run a single instance. If you run several instances (replicas) behind a load balancer, each would keep its own count, so the real limit multiplies, and boot warns. To pick the cache yourself, use `rate_limit_cache::CacheRateLimitLayer`, which delegates to any `cache::Cache` impl (pair with `cache::RedisCache` for a shared counter incremented atomically by Redis `INCRBY`):

```rust
use rustango::cache::RedisCache;
use rustango::middleware::rate_limit::KeyBy;
use rustango::middleware::rate_limit_cache::{CacheRateLimitLayer, CacheRateLimitRouterExt};

let cache: rustango::cache::BoxedCache =
    std::sync::Arc::new(RedisCache::new("redis://localhost").await?);

let app = axum::Router::new()
    .route("/api/login", axum::routing::post(login))
    .cache_rate_limit(
        CacheRateLimitLayer::new(cache, 5, Duration::from_secs(60))
            .key_by(KeyBy::Ip)
            .key_prefix("login"),
    );
```

It counts in fixed windows, so a burst across a window edge can reach twice the limit. A cache error lets the request through (fail open) and logs a warning; `.on_store_error(OnStoreError::Deny)` answers `429` instead.

> **Keying by a secret header is safe to share.** When you `key_by(KeyBy::Header("authorization"))` or `"x-api-key"`, the cache-backed limiter **hashes** the header value before using it as a key, so a shared Redis never stores a live credential where someone reading keys could harvest it. Keying by `KeyBy::Ip` needs `ConnectInfo` (or a `RealIpLayer` with `trust_proxies` in front); without it the limiter warns once and falls back to a single shared bucket.

`key_by(KeyBy::Tenant)` gives each tenant its own bucket, keyed by org id, so one busy tenant cannot use up another's quota; `KeyBy::Global` stays one bucket for the whole platform. Mount it on the tenant routes: outside them every request shares one bucket.


---

## Allowing or blocking IPs

Lock down sensitive routes (like your admin) to a known set of IP addresses, or block specific abusers. An allowlist permits only the listed networks; a blocklist denies the listed ones.

```rust
use rustango::middleware::ip_filter::{IpFilterLayer, IpFilterRouterExt};

// Internal admin only
let admin_router = admin_router
    .ip_filter(IpFilterLayer::allow_only(vec![
        "10.0.0.0/8",
        "192.168.0.0/16",
        "203.0.113.0/24",
    ])?);

// Block known abusers
let public_router = public_router
    .ip_filter(IpFilterLayer::block(vec!["203.0.113.42"])?);
```

**IPv4 + IPv6 supported.** Cross-family safe (an IPv4 CIDR doesn't match IPv6 addresses). Returns `403 Forbidden` on rejection.

**Important:** **Rustango** reads the client IP from `ConnectInfo<SocketAddr>`. Mount with:

```rust
axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await?;
```

A request with no `ConnectInfo` is refused by `allow_only` and let through by `block`; change that with `.allow_no_ip(bool)`. Behind a reverse proxy the peer is the proxy. Call `.behind_trusted_proxy()` to check the client IP that a `RealIpLayer` with `trust_proxies` resolved instead. The filter must sit inside that `RealIpLayer` (add `.real_ip(...)` after `.ip_filter(...)`), or it checks the proxy address and a blocklist lets everyone in. `ip_filter` never reads a forwarded header itself.

---

## Reading the client IP

For audit logs, per-IP limits of your own, or "new sign-in from" emails, take the
`ClientAddr` extractor (or call `real_ip::client_ip(&parts.extensions, &parts.headers)`).
It is the address the rate limiter and IP filter use: the `TrustedRealIp` when a
proxy named in `RealIpLayer::trust_proxies` forwarded the request, else the
connecting socket. A forwarded header from anyone else is ignored.

```rust
use rustango::middleware::real_ip::ClientAddr;

async fn sign_in(ClientAddr(ip): ClientAddr) { /* … */ }        // 500 without ConnectInfo
async fn audit(ip: Option<ClientAddr>) { /* … */ }             // None without ConnectInfo
```

---

## Protecting against CSRF

> **CSRF and token APIs.** CSRF protects **cookie-authenticated** requests. A
> pure token / Bearer / [JWT](auth-jwt.md) API isn't a CSRF target — don't apply
> the CSRF layer to it (or you'll 403 legitimate clients). For an SPA that *does*
> use cookies, read the `rustango_csrf` cookie and echo it in the `X-CSRF-Token`
> header.

CSRF (cross-site request forgery) is when another site tricks a logged-in user's browser into submitting a request to your app. The defense is a secret token on every form, which the middleware checks on every unsafe request. The CSRF middleware lives in `rustango::forms::csrf` (behind the `csrf` feature, which is turned on automatically by the `admin` feature):

```rust
use rustango::forms::csrf;

let app = Router::new()
    .route("/contact", get(form).post(submit))
    .layer(csrf::layer());
```

`csrf::layer()` takes the cookie's `Secure` flag from `rustango::auth::signed_cookie::secure_cookies()`: the boot policy (`[security] secure_cookies`, which the `manage` path sets to `true` by default), else `Secure` unless `RUSTANGO_ENV` is `dev` or `test` (see [Secure cookies](#secure-cookies)). The `template_views` CBVs mint their cookie through `forms::csrf::ensure_token`, which follows the same policy. `csrf::with_config(CsrfConfig)` uses `CsrfConfig::secure` instead (default `true`); on `http://localhost` call `CsrfConfig::default().allow_insecure_for_dev()`, or the browser drops the cookie and every POST gets `403`. `with_config` also sets the cookie/header names and `trusted_origins` — extra origins allowed beside the request's own Host (`.trust_origin("https://app.example.com")`, `*.example.com` wildcards allowed). The Origin check runs even when it is empty: a foreign `Origin` gets `403`, and over TLS so does a POST with no `Origin`. In templates, `{{ csrf_token }}` gives you the raw token and `{{ csrf_input }}` a ready-made hidden `<input>` — write it as `{{ csrf_input | safe }}`, because templates autoescape and without the filter the page renders a visible literal `<input …>` and the form carries no `_csrf` field, so every POST 403s. Both variables are only in context for the `template_views` CBVs or after you call `forms::csrf::stamp_into_context` yourself — a hand-rolled handler has neither. It uses the double-submit cookie pattern. GET, HEAD, OPTIONS and TRACE are safe, and so is QUERY unless `require_csrf_on_query` is set. On every other method the layer checks the `X-CSRF-Token` header (or the `_csrf` form field) against the `rustango_csrf` cookie; a mismatch returns `403 Forbidden`.

**API routes.** Under `Cli`, `AppBuilder` and the tenancy `Builder` the refusal is
a `403` in your [error format](api-conventions.md#one-error-format), with
`"error": "csrf_failed"`. On a router of your own it is plain text. Call
`.json_rejection()` on the layer to get the JSON there too, or `.reject_with(|failure| …)` to build your own
response from a `CsrfFailure` (`Origin` or `Token`).

**Session-bound tokens.** With a [`SessionLayer`](auth-sessions.md#the-session-layer),
`SessionLayer::with_csrf(CsrfConfig)` checks the token against one kept in the
session instead of the `rustango_csrf` cookie, so a cookie planted from a sibling
subdomain cannot pass. Hand the token to the client with
`CurrentSession::csrf_token()` (for example from a `GET /api/csrf` route) and send
it back as `X-CSRF-Token` or the `_csrf` form field. `login()` drops the token, so
fetch a new one after login. The Origin check and exemptions work as above; mount
it on your own routes, not around the admin, whose forms carry cookie tokens.

```rust
use rustango::forms::csrf::CsrfConfig;
use rustango::auth::session_store::{CurrentSession, SessionLayer, SessionStore};

let api = Router::new()
    .route("/api/csrf", get(|s: CurrentSession| async move { s.csrf_token() }))
    .route("/api/messages", post(send_message))
    .layer(SessionLayer::new(SessionStore::new(cache)).with_csrf(CsrfConfig::default()));
```

**Exempting collector endpoints.** `CsrfConfig::exempt_prefix("/path")` (repeatable) skips CSRF enforcement for unsafe methods on requests whose path starts with the given prefix. This is for append-only, no-auth-state endpoints hit via `navigator.sendBeacon` — e.g. an analytics collector — which can't set an `X-CSRF-Token` header and, when the page is served from a CDN cache that strips `Set-Cookie`, may carry no CSRF cookie at all. Keep prefixes narrow and never exempt anything that reads or writes auth state.

**Upload forms.** A `multipart/form-data` form passes with the same hidden field. Put it before the file:

```html
<form method="post" action="/profiles/1/avatar" enctype="multipart/form-data">
  {{ csrf_input | safe }}
  <input type="file" name="avatar">
  <button>Upload</button>
</form>
```

The layer looks for `_csrf` in the first 64 KiB only and never holds the whole file in memory. A token after that is refused with `403`. A script can send the token in the `X-CSRF-Token` header instead, read from the `rustango_csrf` cookie (it is not `HttpOnly`):

```js
const token = document.cookie.match(/(?:^|; )rustango_csrf=([^;]+)/)?.[1];
await fetch("/profiles/1/avatar", {
  method: "POST",
  headers: { "X-CSRF-Token": token },
  body: new FormData(form),
});
```

With HTMX, set the header once for every request: `<body hx-headers='{"X-CSRF-Token": "{{ csrf_token }}"}'>`. Under `SessionLayer::with_csrf` there is no cookie: fetch the token from your own route (the `GET /api/csrf` above) and send it the same way.

**Bearer / JSON APIs next to cookie pages.** `Cli::with_csrf()` (what the scaffold's `main.rs` calls with `--features csrf`) covers every route, so a Bearer or JSON client without a CSRF cookie gets `403`. By default only the `JwtAuth` prefix `/api/auth` is taken out. Declare your own API prefix with `CsrfConfig::token_api_prefix`: a call there needs no token while it carries no cookie except `rustango_csrf` and has an `Authorization: Bearer` header or a JSON body. `exempt_prefix` skips the check for the whole prefix, cookie or not, so use it only where there is no cookie auth.

```rust
use rustango::forms::csrf::CsrfConfig;

let cli = Cli::new()
    .api(urls::api())
    .with_csrf_config(CsrfConfig::default().token_api_prefix("/api"));
```

With the `mcp` feature, `Cli::with_csrf()` and `with_csrf_config()` exempt the MCP endpoints themselves: `{prefix}`, `{prefix}/token` and `{prefix}/oauth/token` for the `[mcp] prefix` (default `/mcp`), nothing else under it. MCP clients send no CSRF cookie. The tenant router checks an agent token there; the single-database `mcp::router(pool)` checks none, so put your own auth in front of it. A prefix of `/` exempts nothing and logs a warning. The exemption applies whether or not an MCP router is mounted, and boot logs a warning naming the paths: keep cookie-auth routes off them.

With the `tenancy` feature, `Cli::with_csrf()` and `with_csrf_config()` also take token calls to the [`JwtAuth`](auth-jwt-api.md) endpoints under `/api/auth`: a call there needs no CSRF token while it carries no cookie except `rustango_csrf` and has an `Authorization: Bearer` header or a JSON body, which a browser sends cross-site only after a CORS preflight. A call with any other cookie, a form post, or a body of no or another type still needs the token. For another `JwtAuth` prefix, add `CsrfConfig::token_api_prefix("/v2/auth")`.

**The auto-admin.** When you call `.with_session_auth(...)`, CSRF is mounted on every admin mutation automatically — create, update, delete, bulk actions, audit cleanup — and every admin form renders its token for you. There is nothing to wire up and no way to opt out.

The condition is deliberate rather than incidental: CSRF defends credentials the browser attaches on its own, so it is the session cookie that makes it meaningful. An admin built without `with_session_auth` has no rustango-managed credential to forge with, and its mutations are reachable directly by anyone who can reach the route — that is an authentication gap, not a CSRF one, and CSRF would not narrow it. That holds only while nothing in front of it is a browser-attached credential. HTTP Basic (`protect_with_basic_auth`) or your own cookie auth is one, so cross-site POSTs ride it — and mounting `csrf::layer()` yourself does not fix it, because the admin renders form tokens only under `with_session_auth`, so every POST 403s. Use `with_session_auth` for a browser-facing admin.

Older versions of this paragraph claimed the protection was unconditional while the only guarded route was `POST /login`. Every other admin mutation accepted a cross-site POST riding the administrator's session — audit cleanup among them, so the same request class could erase its own trace.

---

## Preventing XSS

XSS (cross-site scripting) happens when user input is rendered as HTML and runs as code in someone else's browser. The fix is to escape any user input before it reaches the page. **Rustango** handles this two ways:

**1. Tera template auto-escape** — Tera is **Rustango**'s template engine. Every `{{ var }}` is HTML-escaped automatically in every template the framework builds, whatever its suffix. Build your own engine with `rustango::templates::extensions::html_tera()` / `html_tera_from_glob(glob)` to get the same; a bare `Tera::new` escapes only `.html`, `.htm` and `.xml`. Plain-text email parts (`EmailRenderer` subject and `.txt` body) are the one place rendered raw. Use `{{ var | safe }}` to opt out — rare, and dangerous, so only do it for HTML you fully trust.

**2. Manual escape helper** — for when you build HTML in Rust code instead of a template:

```rust
use rustango::text::html_escape;

let safe = html_escape(user_input);
// "<script>" → "&lt;script&gt;"
// "a & b" → "a &amp; b"
```

Replaces `&`, `<`, `>`, `"`, `'`. Suitable for HTML element content + double-quoted attributes.

For CSP-based XSS defense, see [Setting security headers](#setting-security-headers).

---

## Preventing SQL injection

SQL injection happens when user input gets pasted straight into a SQL string and changes the query. **Rustango**'s ORM stops this by design: it uses sqlx parameter binding everywhere — every value is sent as a bound placeholder (`$1, $2, ...` on PostgreSQL, `?` on MySQL and SQLite), never glued into the query text. (sqlx is the underlying database library.) **You can't accidentally concatenate user input into SQL through the ORM API.**

There are two spots to stay careful about:

**1. Table and column names in bulk actions:**

Placeholders protect values, but they can't carry an identifier (a table or column name), so those need their own guard. The admin and `ListView` bulk actions write through the ORM, so no raw name reaches SQL. Each selected key is parsed with the model's primary-key type, and a key of the wrong type is refused. This guard runs for you — you don't call it yourself.

**2. The raw SQL escape hatch:**

If you drop down to raw `sqlx`, bind every *value* as a parameter and
never paste an *identifier* (table or column name) that came from
user input into the query string — placeholders can't carry identifiers:

```rust
// ✅ values go through bound placeholders
sqlx::query("SELECT * FROM posts WHERE id = $1")
    .bind(1).fetch_all(&pool).await?;

// ❌ NEVER interpolate a user-supplied identifier into the SQL string
let sql = format!("SELECT * FROM \"{user_table}\" WHERE id = $1");
sqlx::query(sqlx::AssertSqlSafe(sql)).bind(1).fetch_all(&pool).await?;
```

sqlx 0.9 takes only a `&'static str` (such as a literal) in `sqlx::query`. Text built at run
time must be wrapped in `sqlx::AssertSqlSafe(...)`, which is your promise
that it holds no user input. Keep every value in a bind.

---

## Authenticating users

Authentication is how you confirm who is making a request. **Rustango** ships three ready-made backends (Basic auth, API keys, and JWTs) and lets you write your own. You attach them to routes, and requests without a recognized credential get a `401`.

> **Admin SSO.** To let operators sign in to the admin with an external IdP (Google, Microsoft/Azure AD, GitHub, or any OpenID Connect provider) instead of a password, enable the `admin-sso` feature — see the [SSO guide](sso.md). Providers are **managed from the admin UI as rows** (multiple per surface; per-tenant, or a shared set across tenants), with the client secret **encrypted at rest**. It signs in the account linked to the IdP subject (email linking is opt-in per provider and never applies to superusers or staff; the bare admin never signs anyone up, a tenant admin provider only per its `signup_mode`) and reuses the existing session.

### Three ready-made backends

```rust
use rustango::tenancy::auth_backends::{ModelBackend, ApiKeyBackend, JwtBackend};
use rustango::tenancy::middleware::{RouterAuthExt, CurrentUser};
use std::sync::Arc;

let backends = vec![
    Arc::new(ModelBackend) as _,                   // Authorization: Basic <b64>
    Arc::new(ApiKeyBackend) as _,                   // Authorization: Bearer <prefix>.<secret>
    Arc::new(JwtBackend::new(secret)) as _,         // Authorization: Bearer <jwt>
];

// `require_auth` / `require_perm` are `Router::layer` calls: each wraps the
// routes registered BEFORE it. Chaining them on one router would put /me
// behind post.add. Gate the permission on an inner sub-router instead.
let posts = Router::new()
    .route("/posts/new", post(create_post))
    .require_perm("post.add");     // inner: needs the codename

let app = Router::new()
    .route("/me", get(profile))
    .merge(posts)
    .require_auth(backends);       // outer: resolves the user first
// No pool argument: the credential is checked against the tenant
// resolved from the request's own host.
```

The middleware tries each backend in order. The first one that succeeds wins; the first one that returns a hard error stops the chain. `require_perm` answers `401` without a user, `403` without the codename and `503` when the permission read fails. `optional_auth(backends)` resolves the user the same way but lets anonymous requests through. All three need the tenancy layer mounted outside them; without a `TenantContext` they fail closed with `500`.

The tenant comes before the sign-in. So on a host that belongs to no tenant, the gates of `auth::decorators` answer `404` `unknown tenant`, also to a visitor who is not signed in. This means a stranger can find out if a tenant's host name exists; do not treat the name as a secret.

### Writing your own backend

```rust
use rustango::auth::AuthenticatedUser;
use rustango::tenancy::auth_backends::{AuthBackend, AuthError};
use async_trait::async_trait;

pub struct OAuthBackend { /* ... */ }

#[async_trait]
impl AuthBackend for OAuthBackend {
    async fn authenticate(&self, parts: &Parts, pool: &rustango::sql::Pool)
        -> Result<Option<AuthenticatedUser>, AuthError>
    {
        // Read your custom header, validate, look up the user
        Ok(None)  // means: not my request, try next backend
    }
}
```

---

## Hashing and checking passwords

Never store passwords as plain text. Hash them on signup with `hash`, and on login compare the attempt with `verify`. Use `strength_score` to reject weak passwords before you ever hash them.

```rust
use rustango::auth::passwords::{hash, verify, strength_score, StrengthIssue};

// Signup
let issues = strength_score(&new_password);
if !issues.is_empty() {
    return Err(format!("password too weak: {issues:?}"));
}
let hashed = hash(&new_password)?;

// Login
let ok = verify(&attempted, &user.password_hash)?;
```

`hash` and `verify` block the thread for the whole hash. In async code use `hash_async` / `verify_async`, which run on the bounded hashing pool and return `PasswordError::Busy` when no slot frees up in time. After a successful login, `needs_rehash(stored)` tells you the hash is below today's cost; `rehash_async` gives the new one.

Hashing uses **argon2id** (the OWASP-recommended default since 2023 — it resists GPU cracking better than bcrypt). Hashes are stored in PHC-string format, so you can change parameters later without breaking old hashes.

The built-in **strength check** is intentionally minimal. For serious deployments, also check passwords against the HIBP / pwned-passwords API to reject ones known to be leaked.

> **Deep dive:** [Passwords](auth-passwords.md) — argon2id internals, automatic salting, timing-safe logins (`verify_dummy`), and where the hash lives. Once authenticated, hand off to a [Session](auth-sessions.md) (browser) or a [JWT](auth-jwt.md) (API).

---

## Issuing and refreshing JWTs

A JWT (JSON Web Token) is a signed token a client sends instead of logging in every time. `JwtLifecycle` handles the whole flow: a short-lived access token plus a longer-lived refresh token, with verify, refresh, and revoke built in.

```rust
use rustango::tenancy::jwt_lifecycle::{JwtLifecycle, JwtTokenPair, JwtIssueError};
use rustango::tenancy::DbJtiStore;
use serde_json::json;
use std::sync::Arc;

let jwt = JwtLifecycle::new(secret)
    .with_access_ttl(900)                         // 15 min
    .with_refresh_ttl(7 * 86400)                  // 7 days
    // Outside `auth_routes` / the MCP router a lifecycle needs a store,
    // or it refuses every token (see "Revoking a token" below).
    .with_jti_store(Arc::new(DbJtiStore::new(registry_pool)));
```

The two TTLs are also the defaults. `JwtLifecycle::new` takes a `SessionSecret`, which refuses a key under 32 bytes, because a short key lets anyone mint tokens. `issue_pair(user_id)` issues a pair with no custom claims, `issue_access_with` a single access token, and `verify_refresh` checks a refresh token.

### Issuing a token with custom claims (no DB lookup on verify)

```rust
let pair = jwt.issue_pair_with(user_id, json!({
    "roles":  ["admin", "editor"],
    "plan":   "pro",
    "scope":  "read:posts write:posts",
    "email":  "alice@example.com",
}).as_object().unwrap().clone())?;
```

"Claims" are the key/value facts you embed in the token (roles, scope, and so on); the client sends them back and you read them without hitting the database. Reserved claim names (`sub`, `exp`, `iat`, `jti`, `typ`, `tenant`, `org_id`, `kind`, `pwf`, `sat`, `fam`, `sxp`) are written or trusted by the framework and can't appear in your custom claims — trying returns `JwtIssueError::ReservedClaim`. Bind a token to a tenant with `issue_pair_for_tenant(user_id, &tenant, custom)`.

### Verifying a token

```rust
let claims = jwt.verify_access(&access_token).await
    .ok_or(StatusCode::UNAUTHORIZED)?;

let roles: Vec<String> = claims.get_custom("roles").unwrap_or_default();
let plan: String = claims.get_custom("plan").unwrap_or_default();
```

A token from an outside identity provider, checked with `jwt::Jwks`, must name
your audience: `Jwks` refuses a `Validation` without one
(`JwtError::AudienceRequired`). Such a token is not bound to a tenant, so
compare its tenant claim with the routed `TenantSlug` before you build a
`Principal`, and bind the principal with `.tenant(slug)`. A tenant ViewSet
refuses a principal bound to another tenant, or to none, with `403`.

### Refreshing a token (keeps your custom claims)

```rust
let new_pair = jwt.refresh(&refresh_token).await
    .ok_or(StatusCode::UNAUTHORIZED)?;
// new_pair has the same roles + scope + plan
```

The old refresh token's JTI (its unique ID) is added to a blacklist so it can't be reused — this blocks replay attacks where a stolen old token is sent again. A refresh token is single use: of two refreshes of one token, even at the same time, the second gets `None`.

### Refreshing with re-checked permissions

```rust
// returns Result<Option<JwtTokenPair>, JwtIssueError>:
// Err on a reserved-claim collision, Ok(None) on an invalid/expired refresh.
let new_pair = jwt.refresh_with(&refresh_token, json!({
    "roles": ["viewer"],     // role was demoted since login
    "plan": "pro",
}).as_object().unwrap().clone()).await?
    .ok_or(StatusCode::UNAUTHORIZED)?;
```

### Revoking a token

```rust
jwt.revoke(&access_token).await;     // adds JTI to blacklist; false if the token isn't ours
jwt.revoke(&refresh_token).await;
```

By default the blacklist is a `DbJtiStore`: one `rustango_used_jti` table in the registry database, so a revocation is seen by every replica and survives a restart. `auth_routes` and the MCP router bind it to the registry of the tenant context they serve; until a request does, the lifecycle refuses every token. A `JwtLifecycle` used outside those routers needs its own store via `.with_jti_store(store)` — `Arc::new(DbJtiStore::new(registry_pool))`, or `InMemoryJtiStore` for a single process only (it forgets revocations on restart and other replicas never see them). A refresh is one conditional insert, so of two concurrent refreshes of one token exactly one wins. `verify_*`, `refresh*` and `revoke` are `async` because they await the store.

> **Deep dive:** [JWT auth API](auth-jwt-api.md) — the built-in `/api/auth/login|refresh|logout|me` router, sliding refresh, and the JTI revocation store. For a single self-managed token, see [JWT (standalone)](auth-jwt.md). To gate browser/API routes by login, see [access decorators](auth-decorators.md).

---

## Authenticating with API keys

API keys let scripts and services authenticate without a username, password, or session — handy for machine-to-machine access. You generate a key, show it to the user once, and store only its prefix and hash.

```rust
use rustango::auth::api_keys::{generate_key_async, split_token, verify_key_async, NewApiKey};

// Issuance
let NewApiKey { token: full_token, prefix, hash, .. } = generate_key_async().await?;
// Format: {8-char hex prefix}.{32-char hex secret}
// Show full_token to the user once. Store prefix + hash in your DB.

// Verification on each request
let (prefix, secret) = split_token(&inbound_header)
    .ok_or(StatusCode::UNAUTHORIZED)?;
let row = lookup_by_prefix(prefix).await?;
if !verify_key_async(secret, &row.hash).await? {
    return Err(StatusCode::UNAUTHORIZED);
}
```

These keys work directly with the multi-tenancy `ApiKeyBackend` — both use the same `{prefix}.{secret}` format. The backend stores an HMAC-SHA256 of the secret (`hmac-sha256v2$…`); it also accepts an argon2id hash from `api_keys` and swaps it for the HMAC on first use, so a key issued here authenticates there with no extra work.

---

## Adding two-factor auth (TOTP)

TOTP is the 6-digit code from an authenticator app — a second factor on top of the password. You generate a secret per user, show it as a QR code to enroll, then verify the code they type on each login. It follows the RFC 6238 standard.

```rust
use rustango::auth::totp::{TotpConfig, TotpSecret, otpauth_url, verify};

// Enrollment
let secret = TotpSecret::generate();                           // 20 random bytes
user.totp_secret = secret.to_base32();                          // store in DB
let qr_url = otpauth_url("MyApp", &user.email, &secret, TotpConfig::default()); // encode as QR

// Verification on login
let secret = TotpSecret::from_base32(&user.totp_secret).unwrap();
if !verify(&secret, &user_supplied_code, TotpConfig::default()) { // 30 s steps, 6 digits, ±1 step
    return Err("bad TOTP code");
}
```

Works with Google Authenticator, Authy, 1Password, Bitwarden, and other standard authenticator apps.

A `TotpSecret` keeps its bytes private. Build one from your own bytes with `TotpSecret::try_from(vec)`, which fails with `SecretTooShort` under `MIN_SECRET_BYTES` (10); read them back with `as_bytes()`. `TotpConfig::default()` is 30 s steps, 6 digits, a window of 1. `otpauth_url` writes the config into the URL, so the app and the server agree.

`verify` accepts the same code again until it expires. To make codes single use, call `matched_step` instead, store the step it returns, and accept a code only when its step is later than the stored one. The built-in admin login does this.

With the `totp` feature the bare admin has two-factor sign-in too. Each user enrolls at `<admin>/account/totp`, and a confirmed device is asked for at every login, SSO included. Enrolling ends the user's other sessions. Turning it off takes a current code; for a lost device run `manage reset-admin-totp <username>` (`reset-operator-totp` for an operator). Enrolling, turning off and failed codes write audit rows.

The operator console has the same second factor, optional per operator or required for all; see [Two-factor sign-in](operator-console.md#two-factor-sign-in).

Tenant users enroll at `/account/totp` on their tenant (`RouteConfig::account_totp_url`), reached from the change-password page. The code step after the password is `{login_url}/totp`. These pages come before your app's own routes; to move them set `account_totp_url` or `login_url` under `[routes]`. A confirmed device is then asked for after a password or SSO sign-in to the tenant console, and the JWT login needs `totp_code` (`401 {"error":"totp_required"}` without it). HTTP Basic refuses an enrolled user, since it cannot carry a code; API keys keep working, as a signed-in user made them. Member SSO asks for no code. Devices live in each tenant's `rustango_user_totp`, sealed under `RUSTANGO_SECRET_KEY` and bound to the org and user; `reset-user-totp <slug> <username>` removes a lost one and ends the user's sessions.

**Recovery codes** (one-time backup codes for when a user loses their phone) aren't shipped yet. The common pattern is to store 8–10 hashed codes per user and burn one each time it's used.

---

### Passkeys

The `passkey` feature adds WebAuthn. `RegistrationOptions` and `AuthenticationOptions` build the JSON for
`navigator.credentials.create()` and `get()`; `verify_registration` and `verify_authentication` check the browser's
answer. Keep the challenge between the two steps with `seal_challenge` and `open_challenge`; an opened challenge cannot
be used twice.

User verification (a PIN or biometric, not just a touch) is **required by default**: the options ask for
`userVerification: "required"`, and `UserVerification::default()` is `Required`. Pass the same policy to
`verify_registration` / `verify_authentication`; a touch-only key then fails with `PasskeyError::UserNotVerified`.
`UserVerification::Preferred` and `Discouraged` are opt-in, set with `.user_verification(..)` on the options.

## Sending signed URLs (magic links)

A signed URL carries a tamper-proof signature, so you can trust it without a session — perfect for magic-link logins, password resets, and time-limited download links. You `sign` a URL (optionally with an expiry) and `verify` it when the user clicks.

```rust
use rustango::crypto::signed_url::{sign, verify, SignedUrlError};
use std::time::Duration;

// Issue a 1-hour magic-link login URL
let url = sign(
    "https://app.example.com/auth/login?email=alice@x.com",
    secret,
    Some(Duration::from_secs(3600)),
);
// Send via email...

// On the callback handler
match verify(&incoming_url, secret) {
    Ok(()) => { /* identity confirmed */ }
    Err(SignedUrlError::Expired) => { /* prompt to request a new link */ }
    Err(SignedUrlError::InvalidSignature) => { /* tampered — log + 401 */ }
    Err(_) => { /* malformed */ }
}
```

Common uses:
- Magic-link login (email a one-time URL instead of asking for password)
- Password reset confirmation
- Time-limited file downloads
- "Click here to verify your email" links
- Unsubscribe links (no auth needed; URL itself proves intent)

The signature is HMAC-SHA256 over the scheme, host, path and the query, sorted first so param order does not matter. Changing any of them, `expires` included, breaks it.

**These links are not single use.** `verify` checks only the signature and the expiry, so a link that leaks (a Referer header, browser history, a forwarded email) keeps working until it expires. For a link that signs someone in or changes data, use the `verify_single_use` variants in `auth_flows`, or delete the record after the first click.

> Deep dive: [Account flows](auth-flows.md) builds password reset, email verification, and magic-link login on this signed-URL primitive.

---

## Verifying incoming webhooks

A webhook is an HTTP callback another service sends you (a payment succeeded, a push happened). Always check its signature so you know it really came from that service and the body wasn't changed. `verify_signature` handles the common formats.

Stripe and Slack do not sign the body alone: they sign a timestamp joined to it, and that timestamp is what stops a replay. Build that string yourself and check the timestamp, as below. Stripe signs `"{t}.{body}"` with your whole `whsec_…` secret as the key; Slack signs `"v0:{ts}:{body}"` and sends `v0=<hex>`.

```rust
use axum::{body::Bytes, http::HeaderMap, http::StatusCode};
use rustango::http::webhook::{verify_signature, SignatureFormat};

/// Stripe sends `Stripe-Signature: t=<unix>,v1=<hex>[,v1=<hex>]`
/// and signs `"{t}.{body}"`, not the body alone.
fn verify_stripe(secret: &[u8], header: &str, body: &[u8], now: i64, tolerance: i64) -> bool {
    let mut ts = None;
    let mut sigs = Vec::new();
    for part in header.split(',') {
        match part.split_once('=') {
            Some(("t", t)) => ts = Some(t),
            Some(("v1", sig)) => sigs.push(sig),
            _ => {}
        }
    }
    let Some(ts) = ts else { return false };
    let Ok(t) = ts.parse::<i64>() else {
        return false;
    };
    if (now - t).abs() > tolerance {
        return false; // stale or future-dated: a replay
    }
    let mut signed = format!("{ts}.").into_bytes();
    signed.extend_from_slice(body);
    sigs.iter()
        .any(|sig| verify_signature(SignatureFormat::HexSha256, secret, &signed, sig))
}

async fn handle_stripe_webhook(headers: HeaderMap, body: Bytes) -> StatusCode {
    let Ok(secret) = std::env::var("STRIPE_WEBHOOK_SECRET") else {
        return StatusCode::INTERNAL_SERVER_ERROR;
    };
    let header = headers
        .get("stripe-signature")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    if !verify_stripe(secret.as_bytes(), header, &body, now, 300) {
        return StatusCode::UNAUTHORIZED;
    }
    // ... process the verified payload
    StatusCode::OK
}
```

| Format | Signs | Used by |
|---|---|---|
| `HexSha256WithPrefix` | body, `sha256=<hex>` | GitHub (`X-Hub-Signature-256`) |
| `HexSha256` | whatever bytes you pass, raw hex | Stripe `v1=` / Slack `v0=` values over the strings above |
| `Base64Sha256` | body, standard base64 | Shopify (`X-Shopify-Hmac-Sha256`) |

### Webhooks from `webhook_delivery`

Rustango's own deliveries carry `X-Webhook-Signature-V2`, signed over the id, event, timestamp and body. Check it with `verify_delivery`, then drop an `X-Webhook-Id` you saw within `max_age`. Pick a `max_age` longer than jobs may queue.

```rust
use axum::{body::Bytes, http::HeaderMap, http::StatusCode};
use rustango::http::webhook::{verify_delivery, DeliveryHeaders, SignatureFormat};

fn check(secret: &[u8], headers: &HeaderMap, body: &Bytes) -> StatusCode {
    let h = |name| headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or("");
    let signed = DeliveryHeaders::new(
        h("x-webhook-id"),
        h("x-webhook-event"),
        h("x-webhook-timestamp"),
        h("x-webhook-signature-v2"),
    );
    let max_age = std::time::Duration::from_secs(600);
    if !verify_delivery(SignatureFormat::HexSha256WithPrefix, secret, &signed, body, max_age) {
        return StatusCode::UNAUTHORIZED;
    }
    // ... drop a repeated id, then process
    StatusCode::OK
}
```

The older `X-Webhook-Signature` covers the body alone and is still sent while receivers move to v2.

A delivery answered 408, 429 or 5xx, or one that fails in transport, is retried: 8 runs in all, waiting 1s and doubling. `WebhookSubscription::max_attempts(n)` and `retry_backoff(base)` change both for a subscription. A `Retry-After` on a 429 or 503, in seconds or as an HTTP date, makes the next retry wait at least that long, but never past two minutes after dispatch, so the signed timestamp stays fresh. Other 4xx answers are dead-lettered at once; `retry_status_codes([...])` adds codes to retry. Retries reuse the first timestamp, so the receiver's `max_age` must cover the whole retry window.

The signature comparison is constant-time, meaning it always takes the same amount of time whether the guess is right or wrong. That stops timing attacks, where an attacker measures tiny response-time differences to guess the secret one character at a time.

Outbound calls to URLs that config can set (webhook delivery, Slack `webhook_callback`, OAuth2/OIDC discovery, token and userinfo) refuse loopback, private, link-local and metadata addresses and never follow redirects. To reach an IdP or Slack hook on your own network, list it in `RUSTANGO_OUTBOUND_ALLOW` (comma-separated hosts and CIDRs, e.g. `10.0.5.0/24,idp.internal`); everything else stays refused. A host entry trusts whatever that name resolves to, so list only names you control. The list never applies to webhook delivery: a subscription opts in with `allow_private_targets(true)`. Nor does it apply to a tenant's own SSO provider rows, which a tenant admin sets: those read `RUSTANGO_TENANT_OUTBOUND_ALLOW` (empty by default, so public addresses only).

These calls ignore `HTTPS_PROXY`/`NO_PROXY`. To send them through an egress proxy, set `RUSTANGO_OUTBOUND_PROXY` (e.g. `http://proxy.internal:3128`); the proxy itself may be private. The app still resolves and checks each target first, so it needs local DNS for them; a lookup failure refuses the call. The proxy resolves the name again, so it must refuse private and metadata destinations too: 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, 127.0.0.0/8, 169.254.0.0/16 (incl. 169.254.169.254, 169.254.170.2, 169.254.170.23), 100.64.0.0/10 (incl. 100.100.100.200), ::1, fc00::/7 (incl. fd00:ec2::254, fd00:ec2::23) and fe80::/10. Without a proxy, addresses are checked again at connect time.

---

## Fetching user-supplied URLs

A URL a user or tenant gives you (a link preview, a webhook target, an avatar
URL) must not reach your private network or the cloud metadata endpoint. Send it
through `outbound::Egress` (the `http-client` feature):

```rust
use rustango::http::outbound::Egress;

let target = Egress::public()?.check(&user_url).await?; // TargetError::Blocked if private
let resp = target.request(reqwest::Method::GET).send().await?;
```

`Egress::public()` refuses loopback, private, link-local, CGNAT, metadata and other non-public
addresses, never follows redirects, and checks every address again when it
connects, so a name that changes its answer after the check (DNS rebinding) gets
nowhere. `Egress::public_or_allowed()` also lets through the hosts and CIDRs in
`RUSTANGO_OUTBOUND_ALLOW`: use it only for URLs the operator sets, never for a
tenant-owned URL, since that list names internal hosts no tenant may reach.
For a URL a tenant sets, use `Egress::tenant_allowed()`, which reads
`RUSTANGO_TENANT_OUTBOUND_ALLOW` instead (public only when unset). For a raw socket, `outbound::resolve_public(host, port)`
resolves once and returns only public addresses: connect to those, never to the
name again.

`HttpClient` takes the same guard, and then checks every URL it sends to,
redirect targets included:

```rust
use rustango::http::{http_client::HttpClient, outbound::Egress};

let client = HttpClient::builder().egress(Egress::public()?).redirects(3).build()?;
let resp = client.get(user_url.as_str()).send().await?; // HttpError::Target if private
```

`HttpClient` follows no redirects unless you call `.redirects(n)`. Once a
chain moves to another scheme, host or port, no later hop carries your headers
(`default_header` or per-request), only the User-Agent. An https to http hop,
or a 307/308 that would resend a body to another origin, is not followed: the
3xx comes back to you.

### Calling an API as your app

Some APIs want a short-lived password, an **access token**, on every call. Your
app gets it by showing its own id and secret at a **token endpoint**. No user is
involved: the app signs in as itself. This is the OAuth2 *client credentials*
flow. Think of it as a visitor badge: show your ID once at the desk, then wear
the badge until it expires.

```rust
use rustango::http::http_client::{ClientCredentials, HttpClient};

let login = ClientCredentials::new(
    "https://login.example.com/oauth2/token", // where tokens come from
    "my-app",                                 // your app's id there
    std::env::var("ORDERS_SECRET")?,          // your app's secret there
)
.scope("orders.read"); // what the token may do

let orders = HttpClient::builder().client_credentials(login).build()?;
let resp = orders.get("https://api.example.com/orders").send().await?;
```

The client asks for the token on the first call, keeps it, and asks for a new
one shortly before it expires. If 50 calls need a new token at once, only one
asks and the other 49 wait for it.

- The secret and the token never appear in logs, in errors or in `Debug` output.
- The token endpoint must have a public address, or one listed in
  `RUSTANGO_OUTBOUND_ALLOW`. If the client has its own `.egress(..)`, that rule
  applies; `ClientCredentials::egress(..)` sets one for the token endpoint only.
- No token means no call: you get `HttpError::Token` with the reason.
- After a `401` the next call gets a new token. The failed call is not repeated.
- The token goes to every URL you call with this client, so use one client per
  API. After a redirect to another host it is no longer sent.
- `.param("audience", "…")` adds a field some servers ask for. `.basic_auth()`
  sends the id and secret as a header instead of form fields.

### Choosing what to retry

`HttpClient` repeats a failed GET after a short wait when the server answers
`408`, `429` or any `5xx`. `retry_if` lets you choose other answers, by status
and headers:

```rust
use rustango::http::http_client::{HttpClient, RetryPolicy};

// This API answers 500 to a bad request: asking again does not help.
let policy = RetryPolicy::default().retry_if(|status, _headers| {
    RetryPolicy::retries_by_default(status) && status.as_u16() != 500
});
let client = HttpClient::builder().retry_policy(policy).build()?;
```

The rule picks *which answers* to retry, not *which requests*. A POST is sent
once whatever the rule says, because a second POST could create a second order.
If yours is safe to repeat, say so on the request with `.send_with_retry(true)`.

The wait doubles after each try, from `initial_backoff` (200 ms) up to
`max_backoff` (10 s). A random part of up to half is taken off each wait, so a
thousand clients that failed at the same moment do not all knock again at the
same moment. A `Retry-After` header from the server wins over this.

---

## Keeping secrets out of your logs

Logged URLs can leak passwords and tokens that show up in query strings. `AccessLogLayer` automatically masks known credential params before writing the log line (PII = personally identifiable information).

```rust
let app = router.access_log(AccessLogLayer::default());
```

By default a query param is replaced with `[redacted]` when its name holds a secret word, matched by word, so `api_key`, `reset_token` and `X-Api-Key` all count. The words include `password`, `pass`, `pwd`, `token`, `jwt`, `secret`, `key`, `signature`, `auth`, `credential`, `cookie`, `session` and `otp`, plus the OAuth names `code`, `state` and `assertion`.

Add to the list:

```rust
let layer = AccessLogLayer::default()
    .redact_additional("session_id")
    .redact_additional("private_key");
```

Replace the entire list:

```rust
let layer = AccessLogLayer::default()
    .redact(vec!["only_this".into()]);
```

`token`, `signature` and `code` stay redacted even after `.redact(...)`, because the framework puts credentials in them.

Is the secret in the path, as in `/t/abc123secret`? List the path shape in `[audit] redact_paths`: see [Hiding secrets in the path](logging.md#hiding-secrets-in-the-path).

Note: this covers the URL only. To scrub request bodies or headers, filter at the source with `tracing::Subscriber`.

---

## Tracing requests across services

A request ID tags every log line for one request with the same ID, so you can follow that request across handlers — and across services. `RequestIdLayer` adds one to every request.

```rust
let app = router.request_id(RequestIdLayer::default());
```

It reuses an inbound `X-Request-Id` only from a proxy named in `RealIpLayer::trust_proxies` (or `Cli::with_trusted_proxies`), so chained services share one ID, and otherwise generates a fresh 22-char base64 ID. Inbound IDs must be at most 128 visible ASCII characters with no quote or backslash, which blocks header and log injection.

In handlers:

```rust
async fn handler(id: rustango::middleware::request_id::RequestId) -> String {
    tracing::info!(req_id = %id.0, "handling /me");
    format!("req {}", id.0)
}
```

To put the ID on every log line of the request, also mount `tracing_layer::TracingLayer::new()`: its request span has a `request_id` field that the layer fills. Without it the ID reaches only the response header.

In a zero-trust setup, where you don't trust IDs sent by upstream services, always make your own:

```rust
// Under `Cli` (or `server::Builder::request_id`), which mounts the layer:
let cli = Cli::new().request_id(RequestIdLayer::always_generate());
// A plain `Router` mounts it itself:
let router = router.request_id(RequestIdLayer::always_generate());
```

---

## Managing secrets

Never hard-code secrets (database passwords, API keys) in your source.

Your `config/*.toml` files are committed to git, so keep passwords out of them too. Any setting can come from an environment variable named `RUSTANGO__SECTION__KEY` instead. For example, `RUSTANGO__MAIL__SMTP_PASSWORD` sets `[mail] smtp_password`. Put it in `.env` on your machine (the scaffolded `.gitignore` leaves `.env` out of git) and in your host's secret settings in production. See [Keep the SMTP password out of git](email.md#keep-the-smtp-password-out-of-git).

Read the secrets your own code needs at runtime through the `Secrets` trait, which abstracts over where they actually live. (A "trait" is Rust's version of an interface.) The built-in `EnvSecrets` reads from environment variables.

```rust
use rustango::crypto::secrets::{Secrets, EnvSecrets, BoxedSecrets};
use std::sync::Arc;

// Env vars (with optional prefix)
let secrets: BoxedSecrets = Arc::new(EnvSecrets::with_prefix("MYAPP_"));

let db_pwd = secrets.require("DB_PASSWORD").await?;       // reads MYAPP_DB_PASSWORD
let redis_url = secrets.get("REDIS_URL").await?;          // None when unset
```

To pull secrets from Vault, AWS Secrets Manager, or GCP Secret Manager, implement the trait yourself — it's just one async method, `get`. In tests use `InMemorySecrets::new().with(&[("DB_PASSWORD", "x")])`.

Errors (`SecretsError`). A backend you write picks the one that fits, so the
caller can tell "not there" from "not allowed" from "try later":

| Error | Meaning |
|---|---|
| `NotFound(key)` | `require` found no value for `key`. |
| `Invalid(why)` | The key or the stored value is not valid for this backend. |
| `Denied(why)` | The backend refused access. Check the app's rights. |
| `Unavailable(why)` | The backend could not be reached or was busy. Try again later. |
| `Backend(why)` | Any other failure. |

---

## Secure defaults

These refuse the unsafe choice unless you opt out, so you do not have to remember them.

- **`HeaderResolver` on prod.** With `RUSTANGO_ENV=prod`, a `HeaderResolver` with neither `.allow_only([..])` nor `.allow_any_tenant("reason")` stops the boot (`TenancyError::OpenHeaderResolver`). `ChainResolver::push` and `TenantAdminBuilder::build` panic for it too. A resolver that wraps another should forward `OrgResolver::check_boot`.
- **Cookies.** Login, CSRF and single sign-on cookies are `Secure` unless `RUSTANGO_ENV` is `dev` or `test`. An unset variable is not development, but it does load `config/dev_settings.toml`, which may turn `Secure` off. See [Secure cookies](#secure-cookies).
- **Tenant admin login.** `TenantAdminBuilder::build()` compiles only after `.with_session(secret)` or `.without_auth("reason")`; the reason is logged at boot. A non-superuser enters only with `auth.access_admin` (`ConsoleAccess`); a sign-in that lands on the admin without it gets no session. See [admin](admin.md).
- **ViewSet bodies.** A create or update reads only `application/json`; anything else is a 415. `accept_forms()` reads urlencoded again, and then you add a CSRF layer for cookie or Basic auth. See [ViewSets](viewsets.md).
- **Grant tables.** `rustango_permissions`, `rustango_roles`, `rustango_role_permissions`, `rustango_user_roles` and `rustango_user_permissions`, and the four agent skill tables, are admin-only: a ViewSet or template view panics at mount on them.
- **Grants.** A non-superuser changes only codenames they hold, never their own, and every change is audited. See [auth backends](auth-backends.md#who-is-granting).
- **MCP.** `mcp::router` and `mcp::tenant_router` must be wrapped in `McpAuth`, your own auth layer, or `.allow_unauthenticated("reason")`. See [MCP](mcp.md).
- **JWT.** A key under 32 bytes is `JwtError::WeakKey`. A token with no `iat` is refused. `Jwks::decode` needs a `Validation` with an audience (`JwtError::AudienceRequired`). See [JWT](auth-jwt.md).

### Secure cookies

A `Secure` cookie travels over HTTPS only, so nobody on the network can read your login. The framework makes one choice for all its login cookies: the admin, the operator console, the tenant admin, single sign-on and `csrf::layer()`. The first rule that fits wins:

1. `set_secure_cookies(true or false)`, called first in `main`.
2. `[security] secure_cookies`, when your app loads settings with `Cli::with_settings`. A missing key means `true`.
3. `RUSTANGO_ENV`: `dev` and `test` send plain cookies. Every other value, and no value, sends `Secure` ones.

**You log in on your laptop and land on the login page again?** Your browser dropped the cookie, because the page came over plain HTTP. The log has a warning that says so. Pick one fix:

- Your app does not load settings: set `RUSTANGO_ENV=dev`. This is the easy one.
- Your app loads settings: put `secure_cookies = false` under `[security]` in `config/dev_settings.toml`. A new project already has it.
- Or choose in code:

```rust
rustango::auth::signed_cookie::set_secure_cookies(false); // local work only
```

**Set `RUSTANGO_ENV` on every machine.** With no value, an app that loads settings reads `config/dev_settings.toml`, and in a new project that file says `secure_cookies = false`. So a server where you forgot the variable sends plain login cookies. The server warns about it at start. Use `RUSTANGO_ENV=prod` on a server and `RUSTANGO_ENV=dev` on your laptop.

The admin can have its own answer: `admin::Builder::secure_cookies(..)` and `admin::Builder::from_settings` win over these rules for the admin's cookies.

Some browsers accept `Secure` cookies on `http://localhost` and others do not, so do not count on it. Never use these fixes on a public server.

---

## Auditing before you deploy

Before going to production, run the built-in audit. It catches common misconfigurations — like a missing or too-short signing secret — that you don't want to discover in production.

```bash
manage check --deploy
```

Always-on checks (run with or without `--deploy`):
- ✅ Models registered in inventory
- ✅ DB reachable (`SELECT 1`)
- ✅ Migrations on disk for registered models

Additional `--deploy` (production-hardening) checks:
- ✅ `RUSTANGO_ENV` is `prod` or `production`
- ✅ `RUSTANGO_SESSION_SECRET` set and **decoding to** ≥ 32 bytes (the HMAC key for cookie + JWT signing — `SECRET_KEY` is **not** read by the framework), with no scaffolder placeholder left in. It is base64: `openssl rand -base64 32` gives you 44 characters. A 32-*character* secret is only 24 bytes and is refused — by `check --deploy` and the runtime alike, which is the point: the check used to measure the encoded string and pass a value the app then rejected
- ✅ A database is configured: `DB_HOST` + `DB_USER` + `DB_NAME`, or `DATABASE_URL` (and warns if it points at localhost, or if both are set)
- ⚠️ `RUSTANGO_APEX_DOMAIN` / `RUSTANGO_BIND` sanity warnings for tenancy + non-loopback binding
- ⚠️ Settings left at dev values in the prod tier: `[security] headers_preset`, `secure_cookies = false`, `hsts_max_age_secs = 0`, empty or `"*"` `allowed_hosts`, `"*"` in `cors_allowed_origins`, empty `csrf_trusted_origins`, no `secure_ssl_redirect`; `[server] request_timeout_secs` and `max_body_bytes` unset; a low `[auth] argon2_memory_kib`; an `[auth.jwt] access_ttl_secs` over an hour; `[mail] backend` unset or `console`
- ⚠️ An admin router with no authentication, a login lockout store that is per process, the database collation and time zone, models whose `required_db_vendor` or `required_db_features` the database lacks, and SSO providers that would refuse every user
- ✅ Under `GrantSource::replace`: no framework grant table still holds rows (on a single database, or in each tenant, inactive ones too); `clear-builtin-grants` empties them. SSO role settings and role landing rules it would refuse are reported too
- ✅ A registered sealed job has a `RUSTANGO_SECRET_KEY` (32+ bytes on prod)
- ⚠️ Job rows that still need `RUSTANGO_SECRET_KEY_PREVIOUS` (run `reseal-jobs --apply`; under tenancy `reseal-tenant-secrets --apply`)
- ⚠️ A `[tenancy]` pool cap smaller than the number of active tenants (see [Tenant-pool tuning](manage.md#tenant-pool-tuning))

`RUSTANGO_SECRET_KEY` is a different key: it encrypts stored secrets such as SSO client secrets and sealed job payloads (queued emails included; see [jobs](jobs.md#the-persistent-queue-production)). While `RUSTANGO_SECRET_KEY_PREVIOUS` is set, `check --deploy` warns about job rows that still need it until `reseal-jobs --apply` runs. Under tenancy the old key also opens tenant URLs, server passwords, TOTP and SSO secrets, so run `reseal-tenant-secrets --apply` before you unset it; `check --deploy` says so for as long as it is set. When tenant provisioning is mounted, `check --deploy` warns if it is missing or shorter than 32 bytes.

Returns non-zero exit on any **error-level** finding (good for CI gates). Warnings don't trigger failure but show in output.

For checks beyond what ships, register your own verb with `register_command!` and run it next to `check --deploy`.

---

## What's NOT yet shipped

A couple of end-to-end flows still need gluing together from the primitives below:

- **Password reset + email verification** — the token issue/verify helpers exist (`rustango::auth::flows::confirm_password_reset`, plus email-verification round-trips) and the email pipeline ships separately, but there's no single prebuilt view + email + validate cycle wired for you.
- **PII redaction of request body / headers** in `access_log` — field-level log redaction exists (see [Keeping secrets out of your logs](#keeping-secrets-out-of-your-logs)), but not automatic scrubbing of the request body or headers.

Already shipped (don't reach for a workaround):

- **OAuth2 / OIDC social login** — `oauth2::providers` ships Google, GitHub, Microsoft, GitLab, and Discord helpers (plus `OAuth2Provider::from_discovery` for any OIDC provider), and `oauth2::router::oauth2_router` mounts the login + callback routes; your `OnAuthSuccess` hook finds the user by `AuthSuccess::identity_key()` and sets the session cookie.
- **Per-account lockout** — `rustango::auth::account_lockout::Lockout` (cache-backed; `is_locked` / `record_failure` / `clear`, and `is_locked_for` / `record_failure_for` / `clear_for` taking a resolved `UserAccount::Tenant(tenant, id)` or `UserAccount::Global(id)`, configurable `max_attempts` + `lockout_duration`).
- **CSP report endpoint** — `security_headers::csp_report_router(path)` + `SecurityHeadersLayer::csp_report_uri(uri)`.
- **Distributed rate limiting** — `rate_limit_cache::CacheRateLimitLayer` (see [Rate limiting requests](#rate-limiting-requests)).

Until the unshipped flows land, glue them from the primitives above (`rustango::crypto::signed_url::sign` for password-reset tokens, the email pipeline for delivery, etc.).

---

## See also

- [Middleware](middleware.md) — how the security layers attach, their order, and the full catalog.
- [Authentication](auth-passwords.md) — passwords, sessions, JWTs, API keys, HMAC, auth backends, and account flows, each in depth.
- [API conventions](api-conventions.md) — the error-type and return-type rules behind these APIs.
