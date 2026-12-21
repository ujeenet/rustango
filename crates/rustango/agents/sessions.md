# Sessions

A session keeps a user logged in: the browser holds a random id in a cookie, and the server holds the data in the cache. Cargo feature: `sessions`; other names: login cookie, server-side session, "log out everywhere", `CurrentSession`.

## When to use

- Use it for websites that people open in a browser.
- For mobile apps and other programs use a [JWT](jwt.md) or an [API key](api-keys.md).
- Don't build your own cookie: this one is random, `HttpOnly` and can be ended by the server.

## Cargo feature

`sessions` (in `batteries`). For several servers also `cache-redis`.

## Example

```rust
use std::sync::Arc;

use axum::routing::{get, post};
use rustango::auth::permissions::UserId;
use rustango::auth::session_store::{CurrentSession, SessionLayer, SessionStore};
use rustango::cache::InMemoryCache;
use rustango::testkit::client::TestClient;

async fn login(session: CurrentSession) -> &'static str {
    // Check the password first. Then: a new id, bound to the user.
    session.login(UserId::new(7)).await.expect("the cache answers");
    session.set("theme", "dark");
    "ok"
}

async fn me(session: CurrentSession) -> String {
    session.user().map(|u| u.to_string()).unwrap_or_default()
}

async fn logout(session: CurrentSession) -> &'static str {
    session.logout();
    "bye"
}

#[tokio::main]
async fn main() {
    let store = SessionStore::new(Arc::new(InMemoryCache::new()));
    let app = axum::Router::new()
        .route("/login", post(login))
        .route("/me", get(me))
        .route("/logout", post(logout))
        .layer(SessionLayer::new(store).allow_global().allow_insecure_for_dev());

    let browser = TestClient::new(app);
    browser.post("/login").send().await;
    assert_eq!(browser.get("/me").send().await.text(), "7");
}
```

## Options

- Layer: `cookie_name`, `cookie_domain`, `same_site`, `rolling()` (each request renews it), `with_csrf(..)`.
- End other devices: `session.store().revoke_all(user, session.id().as_deref())`; list them with `sessions_of(user)`.

## Errors

- 503 from the layer: no tenant in the request, and `allow_global()` is not set.

## Traps

- `allow_insecure_for_dev()` is for `http://localhost` only. Production needs HTTPS.
- `InMemoryCache` loses all logins at a restart and is not shared between servers: use `RedisCache` there.
- Call `login`, not only `set("user_id", ..)`: `login` changes the id, which stops a planted cookie.
- A cookie login needs [CSRF](middleware.md) protection on every POST.

## Full guide

[Sessions](https://github.com/ujeenet/rustango/blob/main/docs/auth-sessions.md)
