# API keys and signed requests

An API key is a long password for a program, and a signed request (HMAC) proves that nobody changed a call on its way. Cargo features: `api_keys` for keys, `hmac-auth` for signed requests; other names: personal access token, machine login, request signing.

## When to use

- API key: a script or a partner calls your API.
- Signed requests: the same, but a stolen request must not work again or be changed.
- For people use [sessions](sessions.md) or [JWT](jwt.md).

## Cargo feature

`api_keys`, `hmac-auth` (both in `batteries`). The ready key table needs `tenancy`.

## Example

```rust
use std::sync::Arc;

use rustango::auth::api_keys::{generate_key_async, split_token, verify_key_async};
use rustango::auth::hmac_auth::{HmacAuthLayer, KeyResolver};
use rustango::testkit::client::TestClient;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Make a key. Show `token` once; store `prefix` and `hash`.
    let key = generate_key_async().await?;
    // On a request: find the row by its prefix, then check the secret.
    let (prefix, secret) = split_token(&key.token).ok_or("not a key")?;
    assert_eq!(prefix, key.prefix);
    assert!(verify_key_async(secret, &key.hash).await?);

    // Signed requests: the layer checks every call.
    let secrets: KeyResolver = Arc::new(|id: &str| {
        (id == "partner").then(|| b"a-shared-secret-of-at-least-32-bytes".to_vec())
    });
    let app = axum::Router::new()
        .route("/orders", axum::routing::get(|| async { "ok" }))
        .layer(HmacAuthLayer::new(secrets));
    let unsigned = TestClient::new(app).get("/orders").send().await;
    assert_eq!(unsigned.status, 401);
    Ok(())
}
```

With `tenancy`: `create_api_key(user, "ci", None, &pool)` makes a stored key, and `ApiKeyBackend` in `require_auth` accepts it, see [permissions](permissions.md).

## Options

- `HmacAuthLayer`: `.tolerance_secs(300)` (allowed clock difference), `.host("api.example.com")` (the host that must be signed).
- Command: `cargo run -- create-api-key <tenant> <username> --label ci`.
- `auth::ApiKeyId` in the request says which key was used, for logs and limits.

## Errors

- 401 for a wrong key, signature or date; 413 for a signed body that is too large.
- `ApiKeyError::Busy`: too many checks at once, answer 503.

## Traps

- The token is shown once. You cannot read it back later.
- Stored keys (`tenancy`) depend on `RUSTANGO_SESSION_SECRET`. Change it, and all keys stop working.
- Compare keys only with `verify_key_async`, never with `==`.

## Full guide

[API keys](https://github.com/ujeenet/rustango/blob/main/docs/auth-api-keys.md) · [HMAC](https://github.com/ujeenet/rustango/blob/main/docs/auth-hmac.md)
