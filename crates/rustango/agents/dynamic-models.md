# Dynamic models (runtime models)

A dynamic model, also called a runtime model, queries, writes and serves a table that your code does not know when it is compiled. Cargo feature: none, it is the add-on crate `rustango-dynmodels`; other names: custom objects, user-defined tables, reflection, introspection, schema at run time.

## When to use

- Use it when customers add their own tables or fields, or for a table of another program.
- Don't build SQL strings with table or column names: this feature checks the names for you.
- Don't use it when you know the columns: a normal [model](models.md) is checked by the compiler and has migrations. For a legacy table that never changes, `manage inspectdb` writes the struct.

## Cargo feature

Add the crate, with the database your app uses:

```toml
rustango-dynmodels = { version = "0.1", features = ["postgres", "admin"] }
```

`viewset` and `DynRouter` need its feature `admin` or `tenancy`; admin pages need `console`.

## Example

```rust
use rustango_dynmodels::aggregates::count_all;
use rustango_dynmodels::{DynIdent, DynModel, ReflectOptions};
use rustango::sql::{raw_execute_pool, Pool};
use serde_json::json;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let pool = Pool::connect("sqlite::memory:").await?;
    // The table of another program.
    let ddl = "CREATE TABLE orders (id INTEGER PRIMARY KEY, status VARCHAR(20) NOT NULL, token TEXT)";
    raw_execute_pool(ddl, vec![], &pool).await?;

    // Read the columns once, at start-up, and keep the model (it is cheap to clone).
    let options = ReflectOptions::default().secret(&["token"]);
    let orders = DynModel::reflect_with(&DynIdent::new("orders")?, options, &pool).await?;

    let new = json!({"status": "open"});
    orders.insert(new.as_object().unwrap(), &pool).await?;
    let open = orders.objects().filter("status", "open").limit(20).fetch(&pool).await?;
    assert_eq!(open.len(), 1);

    // Totals per status: `aggregates` has count_all, count, count_distinct, sum, avg, min, max.
    let per_status = orders.objects().values(&["status"]).annotate("n", count_all());
    assert_eq!(per_status.order_by(&[("n", true)]).fetch(&pool).await?.len(), 1);

    // A read-only REST API over the columns you name.
    let _api: axum::Router = orders
        .viewset(&["id", "status"])?
        .filter_fields(&["status"])
        .read_only()
        .router("/api/orders", pool);
    Ok(())
}
```

## Options

- `ReflectOptions`: `.secret(..)` (never shown, filtered or written), `.read_only(..)`, `.soft_delete("deleted_at")`, `.audit(&["price"])` or `.audit_all()` (each written row gets an audit entry, in the same transaction; off by default, the admin always logs).
- No table yet? `TableEditor` makes it from a `DynModelSpec`: see [runtime tables](runtime-tables.md).
- `DynView::customize(|t| t.page_size(50).cursor_pagination_desc("id"))`: pages, order, throttles, write routes and row filters of a table behind a `DynRouter`.
- Write calls: `insert`, `update(pk, ..)`, `delete`; query calls: `filter`, `order_by_asc`, `order_by_desc`, `limit`, `fetch`, `first`, `last`, `columns(&["status"]).distinct()`; `paginate(page, per_page, &pool)` gives `(rows, total)`. Trash of a soft-delete model: `objects().with_trashed()` or `.only_trashed()`, `restore(pk, &pool)`, `force_delete(pk, &pool)`; `objects().delete(..)` always deletes for real. Row locks, in a transaction with an `_on` form, no effect on SQLite: `.select_for_update()`, `.skip_locked()`, `.nowait()`.
- Admin pages: once at start `Console::new("ud_")?.install()?`. Page "Warehouse" makes, changes and shares tables (`dyn_table.view`, `.add`, `.change`, `.delete`); the maker gets the new table's `{table}.view`, `.add`, `.change`, `.delete`; `sync_permissions(&pool)` lists those of tables made in code.
- Totals: `values(&[..])` (per group) or `aggregate()` (one row), then `annotate`, `having`, `order_by`, `limit`, `fetch`. Rust only, no REST.

## Errors

- `DynModelError`: a wrong name, an unknown column, a call by key on a table with a composite key or none (such a table takes `objects()` queries only). In a handler `?` turns it into an `ApiError`.

## Traps

- Reflect after the migrations ran, and again after an `ALTER TABLE`. No signals; a relation is served as its id.
- Writes over HTTP need permission codenames and the crate's `tenancy` feature; without them only a read-only router builds. A `DynRouter` also needs `.require_auth(..)`, else signed-in admins get 401. A table the caller may not view is a 404. A delete that also deletes or empties rows of other tables needs `{other}.delete` or `{other}.change`, over REST and in the admin.
- In a multi-tenant app pass the tenant's pool, and reflect per tenant if their tables differ.

## Full guide

[Runtime models](https://github.com/ujeenet/rustango/blob/main/docs/runtime-models.md)
