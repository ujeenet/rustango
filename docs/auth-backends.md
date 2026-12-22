# Auth backends

An **auth backend** answers one question: *given an incoming request, who is the
user?* **Rustango** lets you stack several — HTTP Basic, API key, JWT — into a
chain that the auth middleware tries in order, so one app can accept humans and
machines on the same routes. You pick which backends to register and in what
order, and the chain is wired to axum. Pair it with `require_auth` /
`require_perm` to gate routes and the `CurrentUser` extractor to read the
result.

[![Auth backends in Rustango: a request flows through a chain of backends (ModelBackend, ApiKeyBackend, JwtBackend); the first to recognise the credential wins and injects CurrentUser, then require_perm checks a codename](img/auth-backends.png)](img/auth-backends.png)

> **New to a term here?** *Backend*, *middleware*, *extractor*, *permission codename* —
> see the [glossary](glossary.md).

> **Source:** `rustango::tenancy::auth_backends` (`AuthBackend`, `ModelBackend`,
> `ApiKeyBackend`, `JwtBackend`, `AuthError`) and
> `rustango::tenancy::RouterAuthExt`, `rustango::auth::{AuthenticatedUser, CurrentUser}` — behind the `tenancy`
> feature.
>
> **Runnable version:** every snippet is copied from
> [`auth_backends_doc.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/auth_backends_doc.rs)
> (`cargo test -p rustango --features sqlite,tenancy --test auth_backends_doc`).

## Table of contents

- [The chain](#the-chain) · [The built-in backends](#the-built-in-backends)
- [Gating routes: require_auth](#gating-routes-require_auth)
- [Reading the user: CurrentUser](#reading-the-user-currentuser)
- [Permissions: require_perm](#permissions-require_perm) · [Grants from your own tables](#grants-from-your-own-tables) (`PermissionSource`)
- [See also](#see-also)

---

## The chain

You hand `require_auth` a `Vec<Arc<dyn AuthBackend>>`. On each request the
middleware tries them **in order**:

- the **first** backend that recognises the credential wins (returns the user);
- a backend that doesn't recognise it returns "none" and the next is tried;
- if a backend hard-errors the chain stops with that error: an inactive account
  on a *valid* credential is `403`, a lockout is `429` (or `503` when password
  hashing is busy), a bad token is `401`;
- if none match, the request is `401` (with `require_auth`) or proceeds
  anonymously (with `optional_auth`).

```rust
use std::sync::Arc;
use rustango::tenancy::auth_backends::{ApiKeyBackend, AuthBackend, ModelBackend};

let backends: Vec<Arc<dyn AuthBackend>> = vec![
    Arc::new(ModelBackend),    // HTTP Basic  → humans
    Arc::new(ApiKeyBackend),   // Bearer key  → machines
];
```

---

## The built-in backends

| Backend | Credential it reads | Identifies a user by |
|---|---|---|
| `ModelBackend` | `Authorization: Basic <base64(user:pass)>` | username + argon2id password verify against `rustango_users` |
| `ApiKeyBackend` | `Authorization: Bearer <prefix.secret>` | the `rustango_api_keys` table (see [API keys](auth-api-keys.md)) |
| `JwtBackend` | `Authorization: Bearer <jwt>` | a signed HS256 token (see [JWT](auth-jwt.md)) |

`ApiKeyBackend` and `JwtBackend` both read `Bearer` and disambiguate by shape (an
API key's first dot-segment is exactly 8 chars). A `Bearer` value that has the
JWT shape but fails verification is a hard `401`, not a pass to the next
backend. `ModelBackend` counts failed passwords per tenant, IP and username,
so repeated guesses get `429`. Construct `JwtBackend` with a
secret of **at least 32 bytes** (it takes a `SessionSecret`; `SessionSecret::try_from(bytes)` refuses a shorter key):

```rust
use rustango::auth::signed_cookie::SessionSecret;
use rustango::tenancy::auth_backends::JwtBackend;

let backends: Vec<Arc<dyn AuthBackend>> = vec![
    Arc::new(ModelBackend),
    Arc::new(JwtBackend::new(SessionSecret::try_from(jwt_key_bytes)?)),
];
```

On a tenant route the token's `tenant` and `org_id` claims must match the resolved tenant, and
MCP agent tokens (`kind` claim) are refused. Mint with `JwtAuth` login or
`JwtBackend::issue_for_tenant`; plain `issue` tokens work only where no tenant is resolved.
These tokens end on logout-all and on a password change; `issue_for_tenant_user`
also ends them when the password hash changes. Right after a logout-all, mint with
`issue_for_user` / `issue_for_tenant_user`: an `issue` token from that second is refused.

`JwtBackend` accepts the access tokens `JwtLifecycle` issues, and refuses its
refresh tokens — the two are wire-identical apart from `typ`, so a refresh
token presented as a bearer would otherwise be an access credential with days
of life instead of minutes. Its tokens carry `iat`, so they end on logout-all and on a
password change too; on a tenant route mint them with `issue_pair_for_tenant`. Right
after a logout-all, mint with `issue_pair_for_user` / `issue_pair_for_tenant_user`. A token
with no `iat` is refused.

**Revocation is on by default.** Like a default `JwtLifecycle`, `JwtBackend` checks
the registry of the request's tenant context (one indexed `EXISTS` per token with a
`jti`), so a token revoked by `/api/auth/logout` is refused at once. Outside a tenant
request, every token with a `jti` is refused until you pass a store, and it must be
the one the lifecycle holds:

```rust
use rustango::auth::jti_store::JtiStore;
use rustango::tenancy::DbJtiStore;

let shared: Arc<dyn JtiStore> = Arc::new(DbJtiStore::new(registry_pool));
let lifecycle = JwtLifecycle::new(secret.clone()).with_jti_store(Arc::clone(&shared));
let backend = JwtBackend::new(secret).with_jti_store(Arc::clone(&shared));
```

It must be the *same* store. Wiring two instances looks configured and enforces
nothing: logout writes to one and verification reads the other. See
[revocation and the JTI store](auth-jwt-api.md#revocation-and-the-jti-store).

Write a custom backend by implementing the trait (one async method that inspects
the request `Parts` and returns `Option<AuthenticatedUser>`):

```rust
use rustango::async_trait;
use axum::http::request::Parts;
use rustango::sql::Pool;
use rustango::auth::AuthenticatedUser;
use rustango::tenancy::auth_backends::{AuthBackend, AuthError};

struct HeaderBackend;

#[async_trait]
impl AuthBackend for HeaderBackend {
    async fn authenticate(&self, parts: &Parts, _pool: &Pool)
        -> Result<Option<AuthenticatedUser>, AuthError>
    {
        // ...inspect parts.headers, return Some(AuthenticatedUser::new(id, username)) or Ok(None)
        Ok(None)
    }
}
```

---

## Gating routes: require_auth

`RouterAuthExt` adds the middleware. `require_auth` rejects anonymous requests
with `401`; `optional_auth` lets them through (so a handler can branch on
logged-in vs not):

```rust
use rustango::tenancy::RouterAuthExt;

let app = Router::new()
    .route("/profile", get(profile))
    .require_auth(backends);           // 401 if no backend matches
```

The database pool comes from the tenant resolved for **each request**, so a credential from one tenant never authenticates on another. Mount the tenancy layer outside these. Without a tenant context in the request extensions they fail closed with a `500` rather than guess a database.

Verified behaviour:

```rust
// no credentials               → 401
// Basic alice:<correct>        → 200
// Basic alice:<wrong>          → 401   (no backend accepted; no enumeration)
// Bearer <valid api key>       → 200
```

---

## Reading the user: CurrentUser

Handlers read the authenticated user with the `CurrentUser` extractor. It's
infallible — `Some(user)` when a backend resolved one, `None` otherwise:

```rust
use rustango::auth::CurrentUser;

async fn profile(CurrentUser(user): CurrentUser) -> Response {
    match user {
        Some(u) => format!("hello {}", u.username()).into_response(),
        None    => StatusCode::UNAUTHORIZED.into_response(),
    }
}
```

> **Foot-gun:** because `CurrentUser` is infallible, forgetting `require_auth`
> doesn't fail to compile — every request just sees `None`. Behind
> `require_auth`, anonymous requests are already `401`'d, so `user` is always
> `Some` there.

---

## Permissions: require_perm

`require_perm` gates a route on a permission **codename** (`{table}.{action}`,
e.g. `post.add`). Apply it to the inner sub-router and `require_auth` to the
outer one, so the user is resolved *before* the permission is checked:

```rust
let admin = Router::new()
    .route("/admin", get(admin_only))
    .require_perm("post.add");     // inner: needs the codename

let app = Router::new()
    .route("/profile", get(profile))
    .merge(admin)
    .require_auth(backends);       // outer: resolves the user first
```

```rust
// alice (granted post.add)   → /admin 200
// bob   (authed, no grant)   → /admin 403
// anonymous                  → /admin 401   (auth runs first)
```

Resolution: a **superuser** (active) passes everything; a **deactivated** user
is denied even with grants; an explicit per-user override wins over role grants;
otherwise any role the user holds that grants the codename passes. Grant with
`set_user_perm` / roles via `create_role` + `assign_role`, all in
`rustango::auth::permissions` (the permission tables are created by
`ensure_tables`). They take a typed `UserId` / `RoleId`, not an `i64`:

```rust
use rustango::auth::permissions::{assign_role, create_role, set_user_perm, Grantor, RoleId, UserId};

let editor: RoleId = create_role("editor", "", &pool).await?;
assign_role(Grantor::System, user.user_id()?, editor, &pool).await?;
set_user_perm(Grantor::System, UserId::new(42), "post.add", true, &pool).await?;
```

### Who is granting

The first argument of every grant helper is a `Grantor`:
`grant_role_perm`, `revoke_role_perm`, `assign_role`, `remove_role`,
`set_user_perm`, `clear_user_perm`, their `_for_model` forms, and
`assign_role_tx` / `remove_role_tx` (these two take the `tx` first, then the
grantor).

- `Grantor::System` is app code, a seed or a job. It is trusted and not checked.
- `Grantor::User(id)` is a signed-in user acting through your code. A superuser
  passes. Anyone else grants or revokes only codenames they hold, assigns only
  roles whose codenames they all hold, and never changes their own roles or
  grants.

A refused change returns `TenancyError::GrantRefused(GrantRefusal)`. The
`GrantRefusal` variants are `NotHeld { codename }`, `OwnGrants`,
`Unidentified`, `Managed { name }`, `Unmanaged { name }`, `ManagedElsewhere`
(an app source replaces the framework tables) and `UnknownCodename { codename }`
(no model or view the admin serves has it). The admin applies the
same rule and answers 403 (`AdminError::GrantRefused`).

```rust
use rustango::auth::permissions::{assign_role, Grantor};
use rustango::tenancy::TenancyError;

match assign_role(Grantor::User(acting_user), target, role, &pool).await {
    Err(TenancyError::GrantRefused(why)) => eprintln!("refused: {why}"),
    other => other?,
}
```

`assign_role_tx` and `remove_role_tx` return `TenancyError`, like the other
permission functions. Use them to change a role inside your own transaction.

Every role, role-permission, user-role and user-permission change writes an
audit row in the same transaction. The row names the grantor.
`ensure_tables` also creates the audit table.

### Managed roles

A role has a `managed` flag. `create_role`, `get_or_create_role` and the
`create-role` verb make managed roles. `get_or_create_role` and SSO role maps use
a role by name only when it is managed. An unmanaged role with that name is
refused with `GrantRefusal::Unmanaged`, because any admin user may have made it.
Only a superuser may create, rename, delete or change a managed role in the admin.

Roles that exist from before 0.95.0 are not managed. Adopt each role your seeds
or SSO maps name, once, after `migrate`:

```rust
use rustango::auth::permissions::adopt_role;

let editor: RoleId = adopt_role("editor", &pool).await?;
```

`adopt_role` returns `TenancyError::Validation` when no role has that name. The
CLI form is `manage adopt-role <tenant> <name>`; see [manage](manage.md).

### Grants from your own tables

An app with its own role tables can let the engine read them, with no copy.
Implement `PermissionSource` and pass it to `Cli::with_grant_source`, or call
`set_grant_source` before anything reads a permission:

```rust
use rustango::auth::permissions::{GrantQuery, GrantSource, PermissionSource};
use rustango::tenancy::TenancyError;

struct AppGrants;

#[rustango::async_trait]
impl PermissionSource for AppGrants {
    async fn codenames(&self, q: &GrantQuery<'_>) -> Result<Vec<String>, TenancyError> {
        let rows = AppGrant::objects()
            .filter("user_id", q.user().get())
            .fetch(q.pool())
            .await?;
        Ok(rows.into_iter().map(|g| g.codename).collect())
    }
}

Cli::new().with_grant_source(GrantSource::replace(AppGrants)).run().await?;
```

- `GrantSource::replace`: only the source counts. The grant helpers, the
  admin's grant tables and the role verbs refuse with
  `GrantRefusal::ManagedElsewhere`. SSO role settings (`default_roles`,
  `role_map`, `role_claims`, `allowed_roles`) and role landing rules are
  refused on save, and `check --deploy` reports old ones. It also names
  each tenant whose framework grant tables still hold rows;
  `clear-builtin-grants <tenant>` (no tenant on a single database) empties them.
- `GrantSource::alongside`: the framework tables and the source both count.
  A framework per-user denial still wins. A user may grant what the source
  grants them; `assign_role_tx` / `remove_role_tx` count the framework tables only.

In both modes:

- Read only from `q.pool()`, the tenant's pool. Keep the app grant table in
  each tenant, never in a shared alias table: a `UserId` is local to its tenant.
- An inactive user holds nothing, and the source is not asked. Superuser comes
  from `rustango_users.is_superuser`, never from the source.
- A source error never allows: gates answer 503.
- Set it once, before the first permission read. Later calls return
  `GrantSourceError::AfterFirstRead` or `AlreadySet`.
- Admin staff (`admin-staff`) always use their own tables.
- `TwoTenants::assert_source_is_tenant_scoped` checks a source reads the pool it is given.
- A slow source holds its request; mount `middleware::request_timeout` for a bound.

**Errors.** A SQL error converts into `TenancyError` with `?`. Wrap any other
failure (a cache, LDAP, HTTP) as
`TenancyError::PermissionSource(PermissionSourceError::new(e))`. Either way the
check fails closed.

**Tenancy.** In database mode `q.pool()` is the tenant's own database. In
schema mode it is the tenant's pool, whose login role cannot read registry
tables, so a source that reads one fails closed. On a single database
(no tenancy) it is the app's pool.

**Backends.** The source runs the same on PostgreSQL, MySQL and SQLite. Its
codenames are compared exactly, whatever the column collation.

### Checking more than one codename

`has_perm` checks one codename. `has_any_perm(uid, &["a", "b"], &pool)` and
`has_all_perms(uid, &[..], &pool)` check several, and an empty list is `false`.
All of them share one read of the user's codenames per request. Codenames
compare exactly on every backend, MySQL included, so keep each in one spelling.

`ViewSet` and the template views read the same user for their codename gates,
but only on `tenant_router`. On a fixed-pool `.router(..)` they refuse a user
these backends resolved (`403`): that pool holds no tenant's users.

---

## See also

- [API keys](auth-api-keys.md) and [JWT](auth-jwt.md) — the credentials
  `ApiKeyBackend` / `JwtBackend` consume.
- [Passwords](auth-passwords.md) — the hashing `ModelBackend` verifies against.
- [Access decorators](auth-decorators.md) — per-handler `login_required` /
  `permission_required` gating, the decorator-style alternative to
  `require_auth`/`require_perm`.
- [Sessions](auth-sessions.md) — cookie-based auth for browsers.
