# JWT

A JWT is a signed token that a client sends with each request, so the server knows who asks without a session. Cargo feature: `jwt` (with `jwt-asym` for key pairs and `jwt-jwks` for the keys of another service); other names: bearer token, access token, refresh token, typed claims.

## When to use

- Use it for mobile apps, single-page apps and calls between services.
- For a website use [sessions](sessions.md): you can end those at once.
- Need login, refresh and logout routes in a multi-tenant app? Mount `JwtAuth` (`tenancy`) and don't write them.

## Cargo feature

`jwt` (in `batteries`), `jwt-asym`, `jwt-jwks`. The ready routes need `tenancy`.

## Example

```rust
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rustango::auth::jwt::{decode, decode_claims, encode, encode_claims, Claims, Validation};

#[derive(serde::Serialize, serde::Deserialize)]
struct Access {
    sub: String, // who
    exp: u64,    // the end, in Unix seconds
    role: String,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let secret = b"at-least-32-bytes-from-your-environment!";

    // Your own claims struct.
    let end = SystemTime::now() + Duration::from_secs(900);
    let exp = end.duration_since(UNIX_EPOCH)?.as_secs();
    let mine = Access { sub: "user-42".into(), exp, role: "admin".into() };
    let token = encode_claims(&mine, secret)?;
    let back: Access = decode_claims(&token, secret, &Validation::new())?;
    assert_eq!(back.role, "admin");

    // Or a loose bag of claims.
    let mut claims = Claims::new("user-42").ttl(Duration::from_secs(900));
    claims.set("role", "admin");
    let token = encode(&claims, secret)?;
    assert_eq!(decode(&token, secret)?.subject(), Some("user-42"));
    Ok(())
}
```

The ready routes: `JwtAuth::new(Config::default())`, then `.merge(auth.router())` gives `/api/auth/login`, `/refresh`, `/logout` and `/me`; guard your own routes with `require_bearer`.

## Options

- `Claims`: `.issuer(..)`, `.audience(..)`, `.jti(..)`, `.not_before(..)`.
- `Config`: access tokens live 15 minutes, refresh tokens 7 days; `.with_access_ttl_secs(600)`.
- `JwtLifecycle` (`tenancy`): pairs of tokens, rotation and revoke, without the routes.

## Errors

- `JwtError`: wrong signature, expired, or claims that don't fit your struct (`Decode`). Answer 401.

## Traps

- The secret has at least 32 bytes and comes from the environment.
- Anyone can read the content of a token. Put no secrets in it.
- A plain JWT works until it ends, even after logout. Keep it short, or use `JwtLifecycle`, which can revoke.
- `JwtLifecycle` outside `JwtAuth` refuses every token until you give it a store (`with_jti_store`).

## Full guide

[JWT](https://github.com/ujeenet/rustango/blob/main/docs/auth-jwt.md) · [Login API](https://github.com/ujeenet/rustango/blob/main/docs/auth-jwt-api.md)
