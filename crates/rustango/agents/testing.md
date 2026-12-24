# Testing

This helps you test an app without a running server: a client that calls your routes directly, tests that undo their database writes, and two ready tenants. Cargo features: `test-client`, `testkit`, `test_utils`, as dev-dependencies; other names: integration tests, fixtures, factories, test database.

## When to use

- Use `TestClient` for every route.
- Use an in-memory SQLite database for fast tests, and your real database for the final word.

## Cargo feature

```toml
[dev-dependencies]
rustango = { version = "0.99", features = ["testkit", "test-client", "test_utils", "sqlite"] }
```

## Example

```rust
use rustango::prelude::*;
use rustango::sql::Pool;
use rustango::testkit::client::TestClient;
use rustango::testkit::{create_tables_for, db::with_rollback};
use serde_json::json;

#[derive(Model, Debug, Clone)]
#[rustango(table = "notes")]
pub struct Note {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub title: String,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Routes: cookies, redirects and CSRF work as in a browser.
    let echo = |axum::Json(v): axum::Json<serde_json::Value>| async move { axum::Json(v) };
    let app = axum::Router::new().route("/echo", axum::routing::post(echo));
    let res = TestClient::new(app).post("/echo").json(&json!({"a": 1})).send().await;
    assert_eq!(res.status, 200);
    assert_eq!(res.json_value()["a"], 1);

    // The database: all writes in the closure are undone.
    let pool = Pool::connect("sqlite::memory:").await?;
    create_tables_for::<Note>(&pool).await?;
    let p = pool.clone();
    with_rollback(&pool, move |_tx| {
        Box::pin(async move {
            Note { id: Auto::Unset, title: "x".into() }.save(&p).await?;
            assert_eq!(Note::count(&p).await?, 1);
            Ok(())
        })
    })
    .await?;
    assert_eq!(Note::count(&pool).await?, 0);
    Ok(())
}
```

## Options

- Client: `.header(..)`, `.form(..)`, `.with_csrf()`, `client.login(path, &[..])`, `force_login_tenant_user(..)`.
- Three databases: `tri_dialect_test!`. Two tenants: `two_tenants_test!`; a `Tenant` value: `Tenant::for_test_pools(org, &pools)`.
- Passwords and keys: `testkit::secrets::password("ada")`, `secrets::key("session")`, random per run. Never write one in a test.
- `InMemoryMailer`, `InMemoryStorage`, `InMemorySecrets`, `InMemoryJobQueue` stand in for the real services.

## Errors

- `ExecError::NestedAtomic`: drop the `tx` guard before you use the pool.

## Traps

- `create_tables_for` is for tests. An app migrates.
- A test for a hook that runs after a commit cannot use `with_rollback`: use `with_truncate_after`.
- Each `sqlite::memory:` pool is its own empty database.
- Test tenancy with two tenants, or a leak does not show.

## Full guide

[Testing](https://github.com/ujeenet/rustango/blob/main/docs/testing.md)
