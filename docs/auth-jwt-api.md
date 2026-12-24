# JWT auth API

The [standalone JWT](auth-jwt.md) module signs and verifies one token. A real
API needs the whole **lifecycle**: a short-lived *access* token, a long-lived
*refresh* token, rotation on refresh, and **revocation** for logout. **Rustango**
ships that as `JwtLifecycle` — and a batteries-included router that mounts
`POST /api/auth/login`, `/refresh`, `/logout`, and `GET /me` for you.

[![JWT auth API: login issues an access+refresh pair, refresh rotates and blacklists the old token, logout revokes via a JTI store](img/auth-jwt-api.png)](img/auth-jwt-api.png)

> **Source:** `rustango::tenancy::jwt_lifecycle` (`JwtLifecycle`, `JwtTokenPair`,
> `JwtClaims`) and `rustango::tenancy::auth_routes` (`JwtAuth`, `Config`) +
> `rustango::auth::jti_store` (`JtiStore`, `CacheJtiStore`, `InMemoryJtiStore`) — behind `jwt` +
> `tenancy`.
>
> **Runnable version:** the token engine is covered by the tested
> [`auth_demo`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/examples/auth_demo/tests/auth_jwt_api.rs) —
> `cargo test -p auth_demo --test auth_jwt_api`. The HTTP endpoints are
> tenant-scoped and exercised end-to-end by the framework's own
> `crates/rustango/tests/tenant_auth_live.rs`.

> **New to a term here?** *access/refresh token*, *rotation*, *revocation* —
> see the [glossary](glossary.md).

> Deep dive companion to the [Security guide](security.md)'s "Issuing and
> refreshing JWTs" section. For a single, manually-managed token instead, see
> [JWT (standalone)](auth-jwt.md).

---

## Table of contents
- [The built-in router](#the-built-in-router) · [Wiring it up](#wiring-it-up)
- [The token engine](#the-token-engine-jwtlifecycle) · [Refresh & rotation](#refresh-and-rotation)
- [Revocation & the JTI store](#revocation-and-the-jti-store) · [Custom claims](#custom-claims)
- [Notes & limits](#notes-and-limits)

---

## The built-in router

`JwtAuth::router()` mounts the standard four endpoints against the per-tenant
`rustango_users` table — the ~50 lines of login boilerplate every project
otherwise rewrites:

| Method | Path | Body / Auth | Returns |
|---|---|---|---|
| POST | `/api/auth/login` | `{username, password}` | `{access, refresh, user}` |
| POST | `/api/auth/refresh` | `{refresh}` | `{access, refresh}` |
| POST | `/api/auth/logout` | `Authorization: Bearer <access>` + optional `{refresh}` | `204` (revokes both JTIs) |
| GET | `/api/auth/me` | `Authorization: Bearer <access>` | `{user_id, username, is_superuser}` |

Login verifies the password with [argon2id](auth-passwords.md), then issues a
pair. A wrong password, an unknown user and an inactive account all get the
same `401 invalid credentials`, so the endpoint cannot list accounts. Logins
share the rate limits and account lock of the tenant admin login: over the
limit the answer is `429`, and `503` when password hashing is busy. `/me`
answers `403` for an inactive account. A refresh or logout the JTI store could not
record answers `503` with `Retry-After`. Paths, TTLs, and the signing key are
configurable via `Config`.

## Wiring it up

```rust
use axum::middleware::from_fn_with_state;
use rustango::tenancy::auth_routes::{require_bearer, Config, JwtAuth};

let auth = JwtAuth::new(Config::default());
rustango::manage::Cli::new()
    .tenancy()
    .api(my_app::urls::api()
        .layer(from_fn_with_state(auth.clone(), require_bearer)) // your routes
        .merge(auth.router()))                                   // /api/auth/*
    .run()
    .await
```

With `server::Builder::atomic_requests` on, pass `auth.router()` to
`.auth_routes(..)` instead of merging it into `.api()`: framework auth routes
stay outside the request's transaction.

With `Cli::with_csrf()`, a cookie-less JSON or Bearer call to the default
`/api/auth` prefix needs no CSRF token; see [Protecting against CSRF](security.md#protecting-against-csrf)
for the rule and for another prefix.

Build **one** `JwtAuth` and pass clones of it everywhere: clones share the
revocation store and the refresh rate limit.

`require_bearer` and `/me` accept only tokens minted by `/login` or `/refresh`,
and refuse them once the user logs out anywhere or changes password.

`Config::default()` signs with `RUSTANGO_SESSION_SECRET` (the same key as the
admin session cookie, base64-decoded) and uses 15-min access / 7-day refresh
TTLs. `JwtAuth::new` panics when the key is under 32 bytes, so a misconfigured
server refuses to start. `Config` is `#[non_exhaustive]`: start from
`Config::default()` and chain a `with_<field>` setter per field, for example
`Config::default().with_access_ttl_secs(600)`. The `Config` fields:

| Field | Default | Meaning |
|---|---|---|
| `prefix` | `/api/auth` | URL prefix of the four endpoints |
| `access_ttl_secs` | `900` | access token lifetime |
| `refresh_ttl_secs` | 7 days | refresh token lifetime |
| `refresh_absolute_ttl_secs` | 30 days | longest a login lasts across refreshes; must be > 0. An SSO provider with a session limit can make it shorter |
| `refresh_reuse_grace_secs` | `10` | retry window after a rotation; `0` treats every reuse as theft |
| `refresh_per_minute` | `30` | refreshes per user per minute in this process; past it a 429; `0` turns it off |
| `session_secret` | `None` | explicit signing key instead of `RUSTANGO_SESSION_SECRET` |
| `jti_store` | `None` | revocation store; `None` is a `DbJtiStore` on the request's registry |
| `issuer` | `None` | `iss` written into every token and required on verify |
| `audience` | `None` | `aud` written into every token and required on verify |
| `extra_claims` | `None` | hook that adds claims to both tokens at login and on every refresh |

`extra_claims` gets a `ClaimsContext` (`user_id`, `username`, `is_superuser`,
`tenant_slug`). Returning a reserved name (`sub`, `exp`, `iat`, `jti`, `typ`, `iss`, `aud`, `kind`)
fails the login with `500`; `tenant`, `org_id`, `pwf`, `sat`, `fam` and `sxp` are the
router's own. With the `config` feature, `Config::with_jwt_settings(&settings.auth.jwt)`
reads `access_ttl_secs`, `refresh_ttl_secs`, `issuer` and `audience` from
`[auth.jwt]`. Those are the only keys in that section. A `JwtBackend` you build
yourself takes `with_issuer` / `with_audience` too.

The endpoints run under the tenant context, so mount them in a tenancy app.
For a tenant database type other than the default, use `router_for::<DB>()`
and `require_bearer_for::<DB>`. `auth.lifecycle()` gives the `JwtLifecycle`
behind it, and `auth.verify_for_tenant(bearer, &tenant)` runs the same checks
as `require_bearer` and returns the user id.

```sh
# Login → access + refresh
curl -sX POST localhost:8080/api/auth/login \
  -H 'content-type: application/json' \
  -d '{"username":"alice","password":"hunter2hunter"}'

# Call a protected endpoint
curl localhost:8080/api/auth/me -H "Authorization: Bearer $ACCESS"
```

---

## The token engine (`JwtLifecycle`)

Under the router sits `JwtLifecycle` — usable directly if you want the lifecycle
without the built-in HTTP shape:

```rust
use rustango::auth::jti_store::InMemoryJtiStore;
use rustango::auth::signed_cookie::SessionSecret;
use rustango::tenancy::jwt_lifecycle::JwtLifecycle;
use std::sync::Arc;

// Outside `JwtAuth` a lifecycle needs a store, or it refuses every token.
// InMemoryJtiStore is for one process; see the JTI store section below.
let jwt = JwtLifecycle::new(SessionSecret::try_from(key_bytes)?)
    .with_jti_store(Arc::new(InMemoryJtiStore::new()));

// Login: issue the pair.
let pair = jwt.issue_pair(user_id);
// → pair.access  (short TTL, send in the Authorization header)
// → pair.refresh (long TTL, store in an HttpOnly cookie / secure storage)

// Authenticated request: verify the access token.
match jwt.verify_access(&access).await {
    Some(claims) => { /* claims.user_id_in(scope)? is the UserId */ }
    None => { /* 401: invalid, expired, revoked, or wrong type */ }
}
```

`JwtLifecycle::new` takes a `SessionSecret`, so a key under 32 bytes is refused by
`SessionSecret::try_from(bytes)` before it reaches the lifecycle. The TTLs default to 15 min / 7 days; change them with
`.with_access_ttl(secs)` and `.with_refresh_ttl(secs)`.
`issue_access_with(user_id, custom)` mints a lone access token with no refresh
half, and `blacklist_size()` reports roughly how many JTIs are revoked (`0`
for a store that cannot count).

Claims carry their kind in `typ`, a `TokenType` (`jwt_lifecycle::TokenType::Access`
or `Refresh`), not a string: compare with those variants. `user_id_in(scope)`
returns `Result<UserId, ClaimsError>`, and `agent_id_in(scope)` gives the `AgentId`
of an agent token. A token with no `iat` is refused everywhere. A pair from
`refresh` keeps the login's `iat`, so logout-all and a password change end a
refreshed chain too. Custom claims named `iat`, `tenant`, `org_id`, `kind`, `pwf`,
`sat`, `fam` or `sxp` are refused; mint a tenant-bound token with
`issue_pair_for_tenant` / `issue_access_for_tenant`. To mint a pair right after a
logout-all, use `issue_pair_for_user` / `issue_pair_for_tenant_user`.

Access and refresh tokens are **not interchangeable** — `verify_access` rejects
a refresh token and vice versa, so a stolen short-lived access token can't be
used to mint new ones:

```rust
let pair = jwt.issue_pair(UserId::new(42));
assert!(jwt.verify_refresh(&pair.access).await.is_none());
assert!(jwt.verify_access(&pair.refresh).await.is_none());
```

---

## Refresh and rotation

`refresh` exchanges a valid refresh token for a **new pair** and blacklists the
old refresh token's JTI — sliding expiry with single-use refresh tokens (replay
of the old one is rejected):

```rust
let pair = jwt.issue_pair(UserId::new(7));
let rotated = jwt.refresh(&pair.refresh).await.expect("refresh ok");
assert_ne!(pair.access, rotated.access);
assert!(jwt.refresh(&pair.refresh).await.is_none());   // old refresh is now dead
```

By default `refresh` **preserves** the token's custom claims. If permissions may
have changed (role revoked, scope downgraded), use `refresh_with(token, new_claims)`
to substitute a fresh payload while still blacklisting the old refresh JTI. The
framework's own claims (tenant binding, session) carry over.

`POST /api/auth/refresh` adds three checks: a password change since login ends the
chain, no chain outlives `Config::refresh_absolute_ttl_secs` (30 days) from login, and
replaying an already-rotated token revokes the whole chain. A retry within about
`Config::refresh_reuse_grace_secs` (10–20 s) of the rotation only gets a 401, so an
honest client that sent two refreshes stays logged in; the cost is that a thief who
replays inside that window does not trigger the revoke. Revocation is only as strong
as the JTI store (an `InMemoryJtiStore` forgets on restart).

---

## Revocation and the JTI store

Each token carries a unique `jti`. `revoke` adds it to a blacklist so subsequent
`verify_*` calls fail until the token would have expired anyway — this is what
`POST /api/auth/logout` calls. It checks only the signature, so it also takes an
expired token, and it returns `false` for a token it cannot verify:

```rust
let pair = jwt.issue_pair(UserId::new(1));
assert!(jwt.revoke(&pair.access).await);
assert!(jwt.verify_access(&pair.access).await.is_none());
```

### Send the refresh token to `/logout`

Revoking the bearer alone ends a token that would have expired in minutes
anyway. The refresh token is the one with days of life, and it can mint fresh
access tokens for its whole TTL — so a logout that leaves it alive doesn't end
the session, it postpones it:

```jsonc
POST /api/auth/logout
Authorization: Bearer <access>
{ "refresh": "<refresh>" }        // revokes the long-lived half too
```

The body is optional, so clients written against the older endpoint keep
working unchanged — they simply revoke less. Send it. An empty body counts as
no body, with any content type. A body that cannot be read gets a `400` (or
`415` / `422`), but the bearer's session has ended by then. Both halves are pinned to
the calling tenant, so one subdomain cannot revoke another's token.

The blacklist lives in a pluggable `JtiStore`. The default is a `DbJtiStore`
(the `rustango_used_jti` table in the registry database), so a logout on one
replica is honored by all and survives a restart. `JwtAuth` and the MCP router
bind it to the registry of the tenant context they serve; until a request does,
the lifecycle refuses every token. A `JwtLifecycle` used anywhere else needs a
store of its own:

```rust
use rustango::auth::jti_store::JtiStore;
use rustango::tenancy::DbJtiStore;
use std::sync::Arc;

let shared: Arc<dyn JtiStore> = Arc::new(DbJtiStore::new(registry_pool));
let a = JwtLifecycle::new(secret.clone()).with_jti_store(Arc::clone(&shared));
let b = JwtLifecycle::new(secret).with_jti_store(Arc::clone(&shared));

let pair = a.issue_pair(UserId::new(5));
a.revoke(&pair.access).await;
assert!(b.verify_access(&pair.access).await.is_none());   // B sees A's revocation
```

> `InMemoryJtiStore` is the opt-in for a single process: it forgets revocations
> on restart, and a token revoked there is still accepted on another replica.

`DbJtiStore::new(pool).with_spent_cache(capacity)` keeps up to `capacity` ids read as spent in memory, so a revoked
token presented again costs no query. An id stays cached only while its row may still exist (its `exp` plus 5
minutes), and a "not spent" answer is never cached. The cache is per process.

`CacheJtiStore` keeps spent ids in a cache every replica shares, such as Redis:
one atomic `add` per id, kept until the token's `exp` (plus 5 minutes for clock
skew). Use it when the replicas share Redis and a write to the registry on each
refresh is too much. A cache can lose keys (eviction, a restart without
persistence), and a lost id is a revoked token that works again, so keep
`DbJtiStore` when that is not acceptable. `CacheJtiStore::new(cache)` keys ids
globally; `CacheJtiStore::in_scope(&CacheScope::for_tenant(cache, &tenant))` keys them under
the tenant, so the tenant's `purge()` drops them.

`new` and `in_scope` return `UnfitJtiCache` for a process-local cache:
`InMemoryCache` evicts, and an evicted id is a token that redeems again. Give
Redis `maxmemory-policy noeviction` (or a `volatile-*` policy with room).
Global ids are stored as `~jti:<id>`, a key no app key can be.

```rust
use rustango::auth::jti_store::CacheJtiStore;

// The cache installed with `rustango::cache::configure_shared`; `None` without one.
let store = CacheJtiStore::shared().expect("a shared cache");
let jwt = JwtLifecycle::new(secret).with_jti_store(Arc::new(store));
```

### Writing a durable store

`JtiStore` is async (since v0.52), so a durable implementation is one
query — no background flusher, no convergence window during which a revoked
`jti` is still accepted elsewhere. Both methods return
`JtiFuture<'_, T>` (a boxed future — the trait is used as `Arc<dyn JtiStore>`,
and native `async fn` in traits is not dyn-compatible):

```rust
use rustango::auth::jti_store::{JtiFuture, JtiStore, JtiStoreError};

impl JtiStore for PgJtiStore {
    fn is_used<'a>(&'a self, jti: &'a str) -> JtiFuture<'a, Result<bool, JtiStoreError>> {
        Box::pin(async move { self.lookup(jti).await.map_err(JtiStoreError::new) })
    }

    fn mark_used<'a>(&'a self, jti: &'a str, exp_unix: i64) -> JtiFuture<'a, Result<bool, JtiStoreError>> {
        Box::pin(async move {
            // One conditional write — atomic, and immediately visible to every
            // replica. `INSERT … ON CONFLICT DO NOTHING` (or Redis `SET NX`);
            // never a read followed by a write.
            self.insert_if_absent(jti, exp_unix).await.map_err(JtiStoreError::new)
        })
    }
}
```

`mark_used` MUST be atomic: concurrent callers for the same `jti` must see
exactly one `true`, or the single-use refresh guarantee is gone.
Return `Err` when the backend fails: the framework then refuses the token,
so an outage never reads as "not revoked".
Three more methods have defaults: `any_used` (one call for several ids; the
default asks `is_used` for each, so a database store should override it with
one query), `approx_size` (`None`, used by `blacklist_size`) and
`is_process_local` (`false`; return `true` only for a
store that does not share revocations, which makes `JwtAuth::new` log a
warning).

Because verification consults the store, `verify_access`, `verify_refresh`,
`refresh`, `revoke` and the MCP/tenant token helpers
(`mcp::verify_agent_token`, `tenancy::auth_routes::JwtAuth::verify_for_tenant`) are all
`async`. Token **expiry is checked before** the store is consulted, so an
expired token never costs a round trip.

---

## Custom claims

Embed `roles` / `scope` directly in the token so verification needs no DB
lookup. The names the framework writes and trusts (`sub`, `exp`, `iat`, `jti`,
`typ`, `iss`, `aud`, `tenant`, `org_id`, `kind`, `pwf`, `sat`, `fam`, `sxp`) are rejected with
`JwtIssueError::ReservedClaim`. Bind a token to a tenant with
`issue_pair_for_tenant(user_id, &tenant, custom)` or `issue_access_for_tenant`:

```rust
let custom = serde_json::json!({ "roles": ["admin"], "plan": "pro" })
    .as_object().unwrap().clone();
let pair = jwt.issue_pair_with(UserId::new(99), custom)?;

let claims = jwt.verify_access(&pair.access).await.unwrap();
let roles: Vec<String> = claims.get_custom("roles").unwrap();   // ["admin"]
```

Custom claims survive `refresh` (carried onto the new pair) unless you use
`refresh_with`.

---

## Notes and limits

- **Sessions vs JWT vs this:** a plain [JWT](auth-jwt.md) can't be revoked; a
  [Session](auth-sessions.md) is revocable but needs a per-request store lookup;
  `JwtLifecycle` is the middle path — stateless verify, plus a JTI blocklist for
  the revocations you actually need (logout, rotation).
- **HTTP endpoints are tenant-scoped.** `JwtAuth::router()` resolves users via the
  tenant context + `rustango_users`; mount it in a `.tenancy()` app. The token
  engine (`JwtLifecycle`) itself has no such requirement.
- **Pair this with** the [auth backend chain](auth-backends.md)'s `JwtBackend`
  to authenticate arbitrary routes from the `Authorization: Bearer` header.
- **Tokens from another issuer** (`Jwks`) carry no tenant binding of their
  own. Check their tenant claim against the routed `TenantSlug`, and bind the
  `Principal` to it: a tenant route refuses a principal bound to another
  tenant, or to none, with `403`. See [JWT](auth-jwt.md#public-keys-and-jwks).
- **HS256 signing**, 32-byte key floor — same algorithm and constraints as
  [standalone JWT](auth-jwt.md#security-model).
- **The tokens are ordinary JWTs**, so anything that verifies a JWT can verify
  these: `jwt.io`, your platform's standard library, an API gateway, another
  service you hand a token to. Three segments, a JOSE header of
  `{"alg":"HS256","typ":"JWT"}`, signed over `header.payload`.

  A two-segment token (the pre-0.62 shape, with no header) is refused, by
  `JwtLifecycle` and `JwtBackend` alike.


---

## See also

- [JWT (standalone)](auth-jwt.md)
- [Auth backends](auth-backends.md)
- [Sessions](auth-sessions.md)
- [Security guide](security.md)
