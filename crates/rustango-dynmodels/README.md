# rustango-dynmodels

Runtime models for [rustango](https://github.com/ujeenet/rustango): query, write and serve tables that your code does
not know when it is compiled. A table your customer designed, or one from another program.

A normal model is a Rust struct. A runtime model has no struct: it reads the columns from the live database. You get the
same queries, the same writes and the same REST endpoints, and you write no SQL.

- Built from the live table, or from a spec that is checked against it
- Totals and groups: count, sum, average, smallest and largest, per column value
- Table and column names are checked before any SQL runs
- Password and token columns are hidden, and never filtered on or written
- REST endpoints for one table, or for all tables a rule allows, each action behind its own permission
- The rows in the admin's own pages, with rights and an audit log (feature `console`)
- Each tenant sees only its own tables
- PostgreSQL, MySQL and SQLite

## Start

```toml
[dependencies]
rustango-dynmodels = { version = "0.1", features = ["sqlite", "tenancy"] }
```

Choose your database: `postgres`, `mysql` or `sqlite`. For the REST endpoints add `tenancy` (many tenants, user
accounts) or `admin`. With no other feature you get queries and writes.

```rust
use rustango::sql::{raw_execute_pool, Pool};
use rustango_dynmodels::{DynIdent, DynModel, ReflectOptions};
use serde_json::json;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let pool = Pool::connect("sqlite::memory:").await?;
    // The table of another program.
    let ddl = "CREATE TABLE orders (id INTEGER PRIMARY KEY, status VARCHAR(20) NOT NULL, token TEXT)";
    raw_execute_pool(ddl, vec![], &pool).await?;

    // Read the columns once, at start-up. The model is cheap to clone.
    let options = ReflectOptions::default().secret(&["token"]);
    let orders = DynModel::reflect_with(&DynIdent::new("orders")?, options, &pool).await?;

    let new = json!({"status": "open"});
    orders.insert(new.as_object().unwrap(), &pool).await?;
    let open = orders.objects().filter("status", "open").limit(20).fetch(&pool).await?;
    assert_eq!(open.len(), 1);

    // A read-only REST API over the columns you name.
    let _api = orders.viewset(&["id", "status"])?.read_only().router("/api/orders", pool);
    Ok(())
}
```

## More

- [The guide](https://github.com/ujeenet/rustango/blob/main/docs/runtime-models.md): specs, permissions, tenants and every
  error
- [Changelog](https://github.com/ujeenet/rustango/blob/main/crates/rustango-dynmodels/CHANGELOG.md)

This crate uses hidden parts of rustango. So each version works with one rustango minor, and with every patch of it:

| rustango-dynmodels | rustango |
|---|---|
| 0.1 | 0.99 |

## License

MIT or Apache-2.0, as you prefer.
