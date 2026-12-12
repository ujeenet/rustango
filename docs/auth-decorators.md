# Access decorators

Once a user is authenticated, you gate routes. **Rustango** ships a
`login_required` family of composable axum **layers**: attach one to a router
and anonymous requests are turned away — 302'd to your login page (browser flow)
or answered with 401/403 (API flow) — before they ever reach the handler.

[![Access decorators: login_required 302s anonymous browsers to /login?next=, the _or_403 family returns 401/403 for APIs, superuser_required gates by role](img/auth-decorators.png)](img/auth-decorators.png)

> **Source:** `rustango::auth::decorators` (`login_required`, `login_required_or_401`,
> `user_passes_test`, `superuser_required`, `active_required`,
> `permission_required` + `_or_403` variants; `safe_next`, `extract_next`) —
> the gates are behind the `tenancy` feature and work only under the tenancy
> server (they read the user `require_auth` proved, else the `SessionUser`
> extractor). `safe_next`, `extract_next`,
> `extract_next_named` and `redirect_to_login` need only axum.
>
> **Runnable version:** the gating behavior is covered by the tested
> [`auth_demo`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/examples/auth_demo/tests/auth_decorators.rs) —
> `cargo test -p auth_demo --test auth_decorators`.

> **New to a term here?** *middleware/layer*, *extractor*, *401/403* — see the
> [glossary](glossary.md).

> Deep dive companion to the [Security guide](security.md).

> **Tenancy apps only.** The gates admit the user an auth layer proved
> (`require_auth` with Basic, Bearer or your own [backend](auth-backends.md)),
> else the user of the signed `rustango_tenant_session` cookie, read through the
> `SessionUser` extractor. The tenancy server sets that cookie when a user signs
> in at the tenant login (`/login` by default) or through SSO. A session user
> reaches the handler as its `Principal`. Agent tokens, admin sessions and
> impersonation cookies never pass. The gates need the tenant context that the
> tenancy server mounts, and do **not** read [`SessionStore`](auth-sessions.md) sessions. In a
> single-database app, or on a router without the tenancy server, every request
> counts as anonymous: `login_required` redirects to the login page every time.
> See [Single-database apps](#single-database-apps) for what to use there.

---

## Table of contents
- [Quick start](#quick-start) · [Browser vs API gates](#browser-vs-api-gates)
- [The gate family](#the-gate-family) · [Predicate & role gates](#predicate-and-role-gates)
- [Permission gates](#permission-gates) · [The `?next=` round-trip](#the-next-round-trip)
- [Single-database apps](#single-database-apps) · [Notes & limits](#notes-and-limits)

---

## Quick start

```rust
use rustango::auth::decorators::login_required;

// Scope the gate to a sub-router (the idiomatic shape):
let private = Router::new()
    .route("/profile", get(profile))
    .route("/settings", get(settings))
    .layer(login_required("/login"));      // anonymous → 302 /login?next=...

let app = Router::new()
    .route("/", get(home))                 // public
    .merge(private);
```

Anonymous requests to `/profile` are redirected to `/login?next=%2Fprofile`; an
authenticated request passes through to the handler.

---

## Browser vs API gates

The same gate comes in two response shapes. Pick by what the caller can do with
the response:

- **Browser / HTML** → the base gates **302-redirect** to your login page (a
  human can follow it and log in).
- **JSON API** → the `_or_403` family returns **status codes**: `401 Unauthorized`
  for anonymous, `403 Forbidden` for authenticated-but-not-allowed (a client
  can't render an HTML login page, and the 401/403 split lets it tell "log in"
  from "you can't do that" apart).

```rust
// Browser: redirect to /login
let app = Router::new().route("/dashboard", get(dash)).layer(login_required("/login"));

// API: 401 for anonymous, never a redirect
let api = Router::new().route("/api/me", get(me)).layer(login_required_or_401());
```

---

## The gate family

| Gate (browser, 302) | API variant (401/403) | Lets through |
|---|---|---|
| `login_required(url)` | `login_required_or_401()` | any logged-in user |
| `active_required(url)` | `active_required_or_403()` | logged-in **and** `active` |
| `superuser_required(url)` | `superuser_required_or_403()` | `is_superuser && active` |
| `user_passes_test(url, pred)` | `user_passes_test_or_403(pred)` | predicate over the `User` row |
| `permission_required(url, codename)` † | `permission_required_or_403(codename)` | holds the permission codename |
† `permission_required` is the one gate in this column that does not always redirect. An **anonymous** visitor gets the 302 to `login_url`; a visitor who *is* logged in but lacks the codename gets a bare **403**, with no redirect and no body. The other four redirect in every failure case.

All are tower layers — `.layer(...)` them onto a router or sub-router.

---

## Predicate and role gates

`user_passes_test` runs your closure against the resolved `User` row, so you can
gate on any field:

```rust
use rustango::auth::decorators::{user_passes_test, superuser_required_or_403};

// Staff-only sub-router (browser):
let staff = Router::new()
    .route("/admin/dashboard", get(dashboard))
    .layer(user_passes_test("/login", |u| u.is_superuser));

// Superuser-only JSON API → 401 anonymous / 403 non-superuser:
let api = Router::new()
    .route("/api/admin/stats", get(stats))
    .layer(superuser_required_or_403());
```

`superuser_required` / `active_required` are pinned shortcuts for the common
`is_superuser && active` / `active` predicates so call sites don't silently
diverge on whether deactivated accounts still count.

---

## Permission gates

`permission_required` checks a permission codename against the tenant's
permission engine (superusers bypass automatically). It additionally resolves
the `Tenant` extractor, so routes using it must be mounted under the tenant
context:

```rust
use rustango::auth::decorators::permission_required;
use rustango::auth::permissions::ACCESS_ADMIN_CODENAME;

let admin = Router::new()
    .route("/admin", get(dashboard))
    .layer(permission_required("/login", ACCESS_ADMIN_CODENAME));
```

Both gates also take a `PermRule` for several codenames: any of them, or all.
An empty list admits nobody.

```rust
use rustango::auth::decorators::permission_required_or_403;
use rustango::auth::permissions::PermRule;

let reports = Router::new()
    .route("/reports", get(reports))
    .layer(permission_required_or_403(PermRule::any(&["report.view", "report.edit"])));
```

A request reads the caller's codenames once, whatever gates it passes. A
handler reads the same set with the `CallerPerms` extractor
(`has`, `has_any`, `has_all`). Outside a request, `has_any_perm(uid, &[..], &pool)`
and `has_all_perms` in `auth::permissions` take a list and read the codenames
once. An empty list is `false`.

### `Principal`

The extractor's `Principal` has private fields. Build one with
`Principal::user(id).superuser(true).tenant(slug)` (`id` is a `UserId`, `slug` a
`TenantSlug`) or `Principal::admin(id)`, and read it with `user_id()`,
`is_superuser()`, `tenant_slug()`, `kind()` and `agent_id()`. `PrincipalKind::Agent`
carries the `AgentId`. `principal.may_access(owner, superuser_sees_all)` says
whether it may act on a row owned by `owner` (a `UserId`): the owner always may,
a superuser only when you pass `true`.

---

## The `?next=` round-trip

`login_required` preserves the originally-requested URL in `?next=` so your login
handler can send the user back after authenticating. **You must sanitize that
value** — echoing it into a redirect unchecked is a textbook open-redirect
(phishing) hole. `safe_next` is the guard:

```rust
use rustango::auth::decorators::{extract_next, safe_next};

async fn login_post(Query(q): Query<HashMap<String, String>>, /* … */) -> Response {
    // … verify credentials, set the session …
    let dest = extract_next(&q)
        .and_then(|n| safe_next(&n))          // rejects open redirects
        .unwrap_or_else(|| "/".to_owned());
    Redirect::to(&dest).into_response()
}
```

A bare URL is a `LoginRequiredConfig` with the default `next` field. To name another query parameter, pass a config to
`login_required`, `user_passes_test` or any other redirecting gate:
`LoginRequiredConfig::default().with_login_url("/signin".to_owned()).with_redirect_field("return_to".to_owned())`.
Read the value back with `extract_next_named(&query, "return_to")`.

`safe_next` only accepts same-origin, root-relative paths — it rejects absolute
URLs, scheme-relative `//host`, backslash variants, their percent-encoded
forms, control characters and empty values:

```rust
assert_eq!(safe_next("/dashboard"),            Some("/dashboard".to_owned()));
assert_eq!(safe_next("https://evil.example/x"), None);
assert_eq!(safe_next("//evil.example/x"),       None);   // scheme-relative
assert_eq!(safe_next("%2F%2Fevil.example/x"),   None);   // decodes to //evil
```

---

## Single-database apps

There is no ready-made gate for an app without tenancy today. Use one of these:

- **Staff pages in the admin.** The bare admin has its own login. Call
  `with_session_auth(secret)` on `rustango::admin::Builder` and every admin
  route asks for a signed-in admin user. The admin puts the session in the
  request as `Extension<AdminSession>`. This gate covers the admin router only,
  not your own routes.
- **Your own routes.** Write a small middleware with
  `axum::middleware::from_fn`: read your session cookie, load the session with
  [`SessionStore::load`](auth-sessions.md), and when there is no user in it,
  return `redirect_to_login(login_url, "next", original_path)`. In the login
  handler, read `?next=` with `extract_next` and pass it through `safe_next`,
  as shown above. These helpers do not need the `tenancy` feature.
  For an API with tokens instead of cookies, [Getting started, Step 14](getting-started.md#step-14-add-sign-up-login-and-jwt-authentication)
  builds the whole thing: a user model, register and login handlers, and a
  Bearer-token middleware.

---

## Notes and limits

- **"Logged in" means a user of this tenant.** An auth layer
  ([JWT](auth-jwt-api.md), [API keys](auth-api-keys.md), Basic) proved one for
  this tenant, or the `SessionUser` extractor resolved an active user from the
  `rustango_tenant_session` cookie. A credential bound to another tenant or to
  none, and an agent token, get `403`, even beside a session cookie. A cookie from another tenant, an expired one, or one minted before the
  user's last password change or logout counts as anonymous.
- **Layer ordering matters.** `.layer(gate)` protects every route added to the
  router *before* it; routes added after are public. Scoping the gate to a
  dedicated sub-router (the quick-start shape) avoids that footgun.
- **`permission_required` needs tenant context** (it queries the tenant perm
  engine) — mount it under the tenant; an untenant'd route 500s.
- The redirect's `?next=` is always percent-encoded, so CRLF / response-splitting
  can't leak into the `Location` header.
- Writing your own gate? `redirect_to_login(login_url, "next", original)` builds
  the same 302, and `extract_next_named(&q, field)` reads a field other than
  `next`.


---

## See also

- [Auth backends](auth-backends.md)
- [Sessions](auth-sessions.md)
- [Security guide](security.md)
