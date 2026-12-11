# JWT (standalone)

A JSON Web Token is a **stateless** credential: a signed, self-contained string
the client sends on every request, that your server verifies with a secret —
no per-request database or cache lookup. **Rustango**'s `rustango::auth::jwt` module is
the minimal building block: `encode` to sign claims, `decode` to verify and read
them back, HS256 under the hood.

[![Standalone JWT in Rustango: Claims carry sub/exp/custom fields, encode() signs with a shared secret, decode() verifies signature + expiry](img/auth-jwt.png)](img/auth-jwt.png)

> **Source:** `rustango::auth::jwt` (`Claims`, `encode`, `decode`, `decode_at`,
> `decode_with`, `Validation`, `decode_allowing_no_exp`, `decode_unverified`, `JwtError`) — behind the `jwt` feature (in `batteries`, not in the default set).
> For a batteries-included access+refresh **API** with revocation, see
> [JWT auth API](auth-jwt-api.md).
>
> **Runnable version:** snippets are copied from the tested
> [`auth_demo`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/examples/auth_demo/tests/auth_jwt.rs) —
> `cargo test -p auth_demo --test auth_jwt`.

> **New to a term here?** *JWT*, *claims*, *stateless*, *secret* — see the
> [glossary](glossary.md).

> Deep dive companion to the [Security guide](security.md)'s "Issuing and
> refreshing JWTs" section.

---

## Table of contents
- [Quick start](#quick-start) · [When to use it](#when-to-use-standalone-jwt)
- [Building claims](#building-claims) · [Verifying](#verifying-a-token)
- [Security model](#security-model) — read this · [Inspecting without trust](#inspecting-without-verifying)
- [Notes & limits](#notes-and-limits)

---

## Quick start

```rust
use rustango::auth::jwt::{Claims, encode, decode};
use std::time::Duration;

// HS256 is symmetric — the same secret signs and verifies. Must be >= 32 bytes.
let secret = b"a-shared-signing-secret-at-least-32-bytes!!";

let mut claims = Claims::new("user-42").ttl(Duration::from_secs(900));
claims.set("roles", vec!["editor", "author"]);

let token = encode(&claims, secret)?;        // header.payload.signature

let verified = decode(&token, secret)?;       // checks signature + exp/nbf
assert_eq!(verified.subject(), Some("user-42"));
let roles: Vec<String> = verified.get("roles").unwrap();
```

---

## When to use standalone JWT

Reach for `rustango::auth::jwt` when you want a plain signed token and will handle the
lifecycle yourself:

- **Magic-link / one-time tokens** — a few claims (user id, purpose, short `exp`).
  See [Magic links & auth flows](auth-flows.md).
- **Service-to-service** bearer tokens (the JWT sibling of [HMAC request
  signing](auth-hmac.md) — HMAC for AWS-style canonical requests, JWT for a
  stateless bearer).
- **SSO tokens** you hand to a third party.

If you want a turnkey **login → access + refresh → refresh → logout** API with
token revocation, don't build it on this — use [JWT auth API](auth-jwt-api.md),
which wraps this module with rotation + a revocation store. And if you need to
forcibly log a user out *now*, prefer a revocable [Session](auth-sessions.md):
a plain JWT is valid until it expires.

---

## Building claims

`Claims` wraps a JSON object, so standard claims and your own extension fields
coexist:

```rust
let mut claims = Claims::new("user-42")     // sets `sub` + `iat=now`
    .ttl(Duration::from_secs(3600))         // sets `iat`=now and `exp`=now+ttl
    .issuer("api.example.com")              // `iss`
    .audience("web-client")                 // `aud`
    .jti("unique-token-id");                // `jti` (for your own blocklist)
claims.set("role", "admin");                // any Serialize value
claims.set("org_id", 7_i64);
```

| Builder / setter | Claim |
|---|---|
| `Claims::new(sub)` | `sub` + `iat` |
| `Claims::empty()` | none (full control) |
| `.ttl(Duration)` | `iat` (now) + `exp` (now+ttl) |
| `.expires_at(secs)` / `.not_before(secs)` | absolute `exp` / `nbf` |
| `.issuer(s)` / `.audience(s)` / `.jti(s)` | `iss` / `aud` / `jti` |
| `.set(name, value)` | any custom claim |

Read them back with `.subject()` and `.get::<T>(name)` (returns `None` for a
missing or wrong-typed claim).

---

## Verifying a token

```rust
use rustango::auth::jwt::{decode, JwtError};

match decode(&token, secret) {
    Ok(claims) => { /* trust claims.subject() etc. */ }
    Err(JwtError::Expired(_))      => { /* 401 — token aged out */ }
    Err(JwtError::BadSignature)    => { /* 401 — forged or wrong key */ }
    Err(JwtError::NotYetValid(_))  => { /* nbf in the future */ }
    Err(_)                         => { /* malformed / unsupported alg */ }
}
```

`decode` verifies the **signature**, then the `alg` header, then `exp` and
`nbf`. **`exp` is required**: a token without one fails with
`JwtError::MissingExp`, because it would never expire. For a deliberate
non-expiring service token, call `decode_allowing_no_exp(token, secret)` (or
`decode_at_allowing_no_exp` with a pinned time); every other check still runs.

To test clock-window
behavior (or add skew tolerance), `decode_at(token, secret, now)` lets you pin
the "current" second:

```rust
let token = encode(&Claims::new("x").expires_at(1000), secret)?;
assert!(decode_at(&token, secret, 500).is_ok());                     // before exp
assert!(matches!(decode_at(&token, secret, 2000), Err(JwtError::Expired(_)))); // after
```

---

## Security model

This is auth-boundary code — three things you must know:

1. **`decode` does NOT validate `iss` / `aud`.** A valid signature proves the
   token was minted with your secret, not that it was minted *for your service*.
   If you set `iss`/`aud` at issue time, verify with `decode_with` and a
   `Validation`. A mismatch is `JwtError::InvalidIssuer` / `InvalidAudience`:

   ```rust
   use rustango::auth::jwt::{decode_with, Validation};

   let check = Validation::new()
       .issuer("api.example.com")
       .audience("web-client")             // repeat to accept several
       .leeway(Duration::from_secs(30));   // clock skew on exp / nbf
   let c = decode_with(&token, secret, &check)?;
   ```

2. **The secret must be ≥ 32 bytes** — `encode` refuses to sign with a shorter
   key and returns `JwtError::Decode` (a short key is guessable, and a guessable HMAC key means forgeable
   tokens). HS256 is symmetric: anyone with the verify secret can also *mint*
   tokens, so it stays inside your trust boundary (single service / shared
   backend). Cross-org token issuance wants asymmetric RS256/ES256, which this
   module deliberately doesn't ship.

3. **`alg=none` and tampering are rejected.** `decode` pins HS256 (the classic
   "alg: none" forgery is refused), and any change to the header or payload
   breaks the signature — verified by a constant-time comparison.

`decode` allows **no clock-skew leeway**: `exp`/`nbf` compare against the exact
current second. If issuer and verifier clocks drift, set `Validation::leeway`.

---

## Inspecting without verifying

`decode_unverified` reads the payload **without** checking the signature or
expiry — useful only to peek at a claim (e.g. a key id) so you can pick the right
secret, then call `decode` for real.

```rust
let peek = rustango::auth::jwt::decode_unverified(&token)?;   // NOT trusted
let kid = peek.get::<String>("kid");
// ... look up the secret for `kid`, then verify properly:
let claims = decode(&token, &resolved_secret)?;
```

**Never authorize on `decode_unverified` output** — it carries no integrity
guarantee.

---

## Notes and limits

- **HS256 only** — symmetric, single shared secret. No RS256/ES256 (keeps the
  always-on dep tree small; most single-service apps use HS256 anyway).
- **Stateless = not revocable.** A plain JWT is valid until `exp`. If you need
  "log out now" / per-token revocation, use [JWT auth API](auth-jwt-api.md) (JTI
  blocklist) or a [Session](auth-sessions.md) (delete the server entry).
- **Keep `exp` short** for access tokens (minutes). Long-lived plain JWTs are a
  liability precisely because they can't be revoked.
- Pair issuance with [Passwords](auth-passwords.md) (verify, then issue) and
  gate API routes via the [auth backend chain](auth-backends.md)'s `JwtBackend`.


---

## See also

- [JWT auth API](auth-jwt-api.md)
- [Auth backends](auth-backends.md)
- [API keys](auth-api-keys.md)
- [Sessions](auth-sessions.md)
