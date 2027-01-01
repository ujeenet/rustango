# Account flows (reset, verify, magic link)

The flows every app needs around the edges of login: **password reset**, **email
verification**, and **magic-link (passwordless) login**. All three are the same
shape — email the user a tamper-proof, time-limited link, then act when they
click it — and **Rustango** builds them on one substrate: **signed URLs**. A
signed URL is a normal URL with an HMAC signature appended, so the server can
trust its parameters without storing anything.

[![Account flows in Rustango: signed_url::sign appends an HMAC signature + expiry; the three flows (password reset, email verification, magic link) issue a link, email it, and verify on click](img/auth-flows.png)](img/auth-flows.png)

> **New to a term here?** *HMAC*, *token*, *expiry* — see the [glossary](glossary.md).

> **Source:** `rustango::crypto::signed_url` (`sign`, `verify`, `SignedUrlError`) and
> `rustango::auth::flows` (`PasswordReset`, `EmailVerification`, `MagicLink`,
> `confirm_password_reset_into`) — behind the `signed_url` / `auth_flows`
> features (in `batteries`, not in the default set; reset-confirm also needs `passwords` + a DB backend).
>
> **Runnable version:** every snippet is copied from
> [`auth_flows_doc.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/auth_flows_doc.rs)
> (`cargo test -p rustango --features sqlite --test auth_flows_doc`).

## Table of contents

- [Signed URLs: the substrate](#signed-urls-the-substrate)
- [Password reset](#password-reset)
- [Email verification](#email-verification)
- [Magic-link login](#magic-link-login)
- [Single-use tokens](#single-use-tokens)
- [Complete example: one database](#complete-example-one-database)
- [What you provide](#what-you-provide)
- [See also](#see-also)

---

## Signed URLs: the substrate

`sign` appends an HMAC-SHA256 signature (and optional expiry) over the whole URL
before the fragment: scheme, host, path and query. Verify the full public URL,
not `req.uri()` (which has no scheme or host). `verify` recomputes it: tamper with any parameter, use the wrong secret,
or let it expire, and it fails.

```rust
use rustango::crypto::signed_url::{sign, verify, SignedUrlError};

let url = "https://app.example.com/files/42?user_id=7";
let signed = sign(url, secret, None);     // None = never expires
assert!(verify(&signed, secret).is_ok());

// Flip any signed byte → InvalidSignature.
let tampered = signed.replace("user_id=7", "user_id=8");
assert_eq!(verify(&tampered, secret), Err(SignedUrlError::InvalidSignature));
```

Add a TTL and an expired link is rejected (`sign_at` / `verify_at` take explicit
unix seconds for deterministic tests):

```rust
use rustango::crypto::signed_url::{sign_at, verify_at, SignedUrlError};

let signed = sign_at(url, secret, Some(100));         // expires at t=100
assert!(verify_at(&signed, secret, 50).is_ok());      // before → ok
assert_eq!(verify_at(&signed, secret, 1000), Err(SignedUrlError::Expired));
```

The query is sorted before signing, so parameter order doesn't matter. Errors
are `MissingSignature`, `MalformedSignature`, `InvalidSignature`, `Expired`.

---

## Password reset

The `auth_flows` helpers wrap signed URLs with a **purpose tag** (so a reset
token can't be replayed as a magic link) and encode the user id. `PasswordReset`
also ships a confirm helper that verifies the token and **rotates the stored
hash** in one call.

```rust
use std::time::Duration;
use rustango::auth::flows::{LinkScope, PasswordReset, confirm_password_reset};

// The request's tenant (`t: Tenant`): links redeem only in it.
let scope = LinkScope::from(&t);

// 1. User asks to reset → look them up → issue a link → email it.
let url = PasswordReset::issue(
    &scope,
    "https://app.example.com/auth/reset",   // your callback route
    user_id,                                // encoded in the token
    secret,
    Duration::from_secs(3600),              // 1-hour TTL
);
mailer.send(&Email::new().to(addr).subject("Reset your password").body(&url)).await?;

// 2. User clicks + submits a new password → verify + rotate the hash.
let user_id = confirm_password_reset(
    &t, &url, "a-brand-new-strong-password", secret,
).await?;
```

> **Multi-tenant apps must pass `&t`** (the `Tenant`, or a `TenantScope`) to
> confirm, so the pool and the scope come from one value. A link issued for
> another scope fails with `Err(WrongScope)`. `LinkTarget::audience(SingleDb::new(&pool), "app")`
> and `LinkScope::audience(SingleDb::new(&pool), "app")` are for apps with a single user database.

> **Use this form for `rustango_users`.** Framework sessions carry a fingerprint
> of the password hash, so the new hash ends every
> session issued before the reset, an attacker's included. It also stamps
> `password_changed_at`, which records the change but is not what ends them.

The confirm helper applies the [password policy](auth-passwords.md#strength-checks),
argon2id-hashes the new password, and writes it — rejecting weak, expired,
tampered, or wrong-secret inputs without touching the row:

```rust
// valid token + strong pw → hash rotated (starts "$argon2…")
// "12345678"               → Err(WeakPassword), nothing written
// user_id tampered         → Err(InvalidSignature), nothing written
```

It is the same `passwords::strength_score` the rest of the framework uses, so a
password refused at registration cannot be set by resetting.

> `_into` points at your own table/columns — a tenant `app_users`, say. It writes
> only the hash. Sessions the framework issues end on that new hash; a session
> check your app writes itself must compare the hash too, or stamp its own column
> in the same transaction.

### Make the link single-use

`confirm_password_reset` writes only while `password_changed_at` is older
than the link, and stamps it. So any password change, this reset included, ends
every older link: a replay gets `Err(Expired)`.

The `_into` form has no such column, so **its link stays usable for its full
TTL** — including after the password has been changed. A copy of
the email in a shared inbox, a forwarded message, or a support ticket with the
mail pasted in is a working account takeover until the token expires, at a point
where the legitimate user has finished and has no reason to suspect anything.
Two clicks at the same moment can also both pass the time check.

Pass a cache and the token is consumed on first use:

```rust
use rustango::auth::flows::confirm_password_reset_single_use;

let user_id = confirm_password_reset_single_use(
    &t, &url, "a-brand-new-strong-password", secret, &cache,
).await?;                      // a replay → Err(AuthFlowError::AlreadyUsed)
```

`_single_use_into` takes the same table/columns as `_into`. The token is consumed
only once the new password is ready to store. A rejected password, a busy server
or a failed database does not cost the user their link.

The used-marker lives in the cache, not in the token, so every replica must
share one cache — two instances means two blacklists and no enforcement.

---

## Email verification

`EmailVerification` encodes both the user id **and** the email, so on verify you
get both back and can confirm the address still matches (catching links sent
before an email change). There's no built-in DB write here — you set your own
"verified" column:

```rust
use rustango::auth::flows::EmailVerification;

// On signup:
let url = EmailVerification::issue(&scope, callback, user_id, &email, secret, Duration::from_secs(86_400));
mailer.send(&Email::new().to(&email).subject("Confirm your email").body(&url)).await?;

// On click:
let (user_id, email) = EmailVerification::verify(&scope, &url, secret)?;
// → if email still matches the user's current address, mark them verified
```

---

## Magic-link login

`MagicLink` encodes just the email — the user clicks, you look up the account and
mint a [session](auth-sessions.md). Keep the TTL short (10–30 min) and make it
**single-use** (next section), since the link *is* the credential:

```rust
use rustango::auth::flows::MagicLink;

let url = MagicLink::issue(&scope, callback, &email, secret, Duration::from_secs(900));
mailer.send(&Email::new().to(&email).subject("Your sign-in link").body(&url)).await?;

// On click:
let email = MagicLink::verify_single_use(&scope, &url, secret, &cache).await?;
// → look up the user by email, create a session
```

---

## Single-use tokens

Plain `verify` only checks signature + expiry, so a leaked link is replayable
until it expires. For login and reset, prefer `verify_single_use(scope, url,
secret, &cache)` — it records the token's signature in a `Cache` and refuses a second
use. For reset specifically, `confirm_password_reset_single_use` does this as
part of the same call ([above](#make-the-link-single-use)):

```rust
// first click  → Ok(email)
// same link reused → Err(AuthFlowError::AlreadyUsed)
```

Back it with a **shared** cache (Redis) in production so a token can't be replayed
against a different replica. The check is one atomic `Cache::add` and fails closed:
a cache error, or a `NullCache`, refuses rather than risk a replay. A custom `Cache`
must implement `add` atomically; every shipped backend does. An in-memory cache
is named once in the log (target `rustango::security_stores`).

---

## Complete example: one database

All three flows for an app with one user database, such as the blog from
[Getting started, Step 14](getting-started.md#step-14-add-sign-up-login-and-jwt-authentication).
It uses the `ApiUser` model from that step, with two more columns: a unique
`email` and a `verified` flag. Add them, then run `dbmigrate make` and
`dbmigrate apply`.

```rust
#[rustango(max_length = 254, unique)]
pub email: String,

pub verified: bool,
```

The routes share one state. `secret` is your app key, `base` is your public
address, and `cache` must be shared by every replica (see
[Single-use tokens](#single-use-tokens)).

```rust
use std::time::Duration;

use axum::extract::{OriginalUri, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use rustango::auth::flows::{
    confirm_password_reset_single_use_into, EmailVerification, LinkScope, LinkTarget,
    MagicLink, PasswordReset, SingleDb,
};
use rustango::cache::BoxedCache;
use rustango::email::{BoxedMailer, Email};
use rustango::sql::Pool;
use serde::Deserialize;

#[derive(Clone)]
pub struct AppState {
    pub pool: Pool,
    pub cache: BoxedCache,
    pub mailer: BoxedMailer,
    pub secret: Vec<u8>,
    pub base: String, // "https://app.example.com"
}

impl AppState {
    fn scope(&self) -> LinkScope {
        LinkScope::audience(SingleDb::new(&self.pool), "app")
    }
}

#[derive(Deserialize)]
pub struct EmailBody {
    email: String,
}

#[derive(Deserialize)]
pub struct ResetBody {
    link: String, // the full link the user opened
    password: String,
}
```

**Password reset** takes two routes. The first always answers `202`, so nobody
can learn which emails have an account:

```rust
pub async fn request_reset(
    State(s): State<AppState>,
    Json(body): Json<EmailBody>,
) -> StatusCode {
    let user = ApiUser::objects()
        .where_(ApiUser::email.eq(body.email.trim().to_lowercase()))
        .first(&s.pool)
        .await;
    if let Ok(Some(user)) = user {
        let id = user.id.get().copied().unwrap_or_default();
        let link = PasswordReset::issue(
            &s.scope(),
            &format!("{}/auth/reset", s.base), // a page that shows the new-password form
            id,
            &s.secret,
            Duration::from_secs(3600),
        );
        let mail = Email::new()
            .to(user.email.as_str())
            .subject("Reset your password")
            .body(format!("Choose a new password: {link}"));
        let _ = mail.send(&*s.mailer).await; // log a failure here; do not tell the caller
    }
    StatusCode::ACCEPTED
}
```

The page behind that link shows a new-password form and sends the address it
was opened on, plus the new password, to the second route. The `_single_use_into`
form points at your own table and burns the link on first use:

```rust
pub async fn confirm_reset(
    State(s): State<AppState>,
    Json(body): Json<ResetBody>,
) -> StatusCode {
    let done = confirm_password_reset_single_use_into(
        LinkTarget::audience(SingleDb::new(&s.pool), "app"),
        &body.link,
        &body.password,
        &s.secret,
        &s.cache,
        "api_users",
        "id",
        "password_hash",
    )
    .await;
    match done {
        Ok(_) => StatusCode::NO_CONTENT,
        // Weak password: the link still works, ask for a better one.
        Err(rustango::auth::flows::AuthFlowError::WeakPassword(_)) => StatusCode::UNPROCESSABLE_ENTITY,
        // Expired, replayed, tampered or for another scope.
        Err(_) => StatusCode::BAD_REQUEST,
    }
}
```

**Email verification** sends the link after sign-up. When the user clicks, check
that the address is still the one on the row, then set the flag:

```rust
pub async fn send_verification(s: &AppState, user: &ApiUser) {
    let id = user.id.get().copied().unwrap_or_default();
    let link = EmailVerification::issue(
        &s.scope(),
        &format!("{}/auth/verify", s.base),
        id,
        &user.email,
        &s.secret,
        Duration::from_secs(86_400),
    );
    let mail = Email::new()
        .to(user.email.as_str())
        .subject("Confirm your email")
        .body(format!("Confirm your address: {link}"));
    let _ = mail.send(&*s.mailer).await;
}

pub async fn verify_email(
    State(s): State<AppState>,
    OriginalUri(uri): OriginalUri,
) -> StatusCode {
    // Verify the full public URL, not just the path.
    let url = format!("{}{}", s.base, uri);
    let Ok((id, email)) =
        EmailVerification::verify_single_use(&s.scope(), &url, &s.secret, &s.cache).await
    else {
        return StatusCode::BAD_REQUEST;
    };
    // The email in the link must still be the one on the row.
    let updated = ApiUser::objects()
        .where_(ApiUser::id.eq(id))
        .where_(ApiUser::email.eq(email))
        .update()
        .set_typed(ApiUser::verified.set(true))
        .execute(&s.pool)
        .await;
    match updated {
        Ok(n) if n > 0 => StatusCode::NO_CONTENT,
        _ => StatusCode::BAD_REQUEST,
    }
}
```

**Magic link** has the same shape. The click proves the user owns the address,
so look the user up and start a session or token as the login handler in
Step 14 does:

```rust
pub async fn request_magic_link(
    State(s): State<AppState>,
    Json(body): Json<EmailBody>,
) -> StatusCode {
    let email = body.email.trim().to_lowercase();
    if let Ok(Some(_)) = ApiUser::objects()
        .where_(ApiUser::email.eq(email.clone()))
        .first(&s.pool)
        .await
    {
        let link = MagicLink::issue(
            &s.scope(),
            &format!("{}/auth/magic", s.base),
            &email,
            &s.secret,
            Duration::from_secs(900),
        );
        let mail = Email::new()
            .to(email.as_str())
            .subject("Your sign-in link")
            .body(format!("Sign in: {link}"));
        let _ = mail.send(&*s.mailer).await;
    }
    StatusCode::ACCEPTED
}

pub async fn magic_login(
    State(s): State<AppState>,
    OriginalUri(uri): OriginalUri,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let url = format!("{}{}", s.base, uri);
    let email = MagicLink::verify_single_use(&s.scope(), &url, &s.secret, &s.cache)
        .await
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    let user = ApiUser::objects()
        .where_(ApiUser::email.eq(email))
        .first(&s.pool)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::BAD_REQUEST)?;
    // Issue the token or session here, as the login handler in Step 14 does.
    Ok(Json(serde_json::json!({ "username": user.username })))
}
```

Mount them:

```rust
let app = Router::new()
    .route("/auth/reset-request", post(request_reset))
    .route("/auth/reset", post(confirm_reset))
    .route("/auth/verify", get(verify_email))
    .route("/auth/magic-request", post(request_magic_link))
    .route("/auth/magic", get(magic_login))
    .with_state(state);
```

The flow calls in these routes are exercised by
[`auth_flows_doc.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/auth_flows_doc.rs).

---

## What you provide

The framework issues/verifies tokens and (for reset) writes the hash; your app
supplies the rest:

- A **secret** (a stable app key; 32 bytes by convention).
- A **mailer** to send the links — `rustango::email` ships `ConsoleMailer`,
  `FileMailer`, `NullMailer`, `InMemoryMailer` (handy in tests) and, with the
  `email-smtp` feature, `SmtpMailer`.
- A **user table** with the columns each flow needs (email for verify/magic-link
  lookup; a password-hash column for reset; a "verified" column you own).
- The **callback routes** that receive the click and the session minting for
  magic-link login.

---

## See also

- [Passwords](auth-passwords.md) — the hashing that reset rotates.
- [Sessions](auth-sessions.md) — what magic-link login creates on success.
- [HMAC request signing](auth-hmac.md) — the same HMAC primitive, applied to API
  requests instead of URLs.
- [Security guide](security.md) — the broader hardening checklist.
