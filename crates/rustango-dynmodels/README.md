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
- Your users make and change their own tables, with relations, indexes, rules, calculated columns and a history (feature `tables`)
- Formulas with a name, the time of the last change, and old versions of a row, kept by the database (feature `tables`)
- Saved questions as views, and summary tables that a job refreshes (features `tables` and `jobs`)
- PostgreSQL, MySQL, MariaDB and SQLite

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

## Make a table

Turn on the feature `tables`. Then `TableEditor` makes the table for you:

```rust
use rustango::sql::Pool;
use rustango_dynmodels::{DynColumn, DynIdent, DynModelError, DynModelSpec, DynType, TableEditor, TableRules};

async fn make(pool: &Pool) -> Result<(), DynModelError> {
    let id = DynColumn::id(DynIdent::column("id")?);
    let name = DynColumn::new(DynIdent::column("name")?, DynType::String).max_length(100);
    let spec = DynModelSpec::new(DynIdent::new("ud_customers")?, vec![id, name]);

    // Every table a user makes is named `ud_…`.
    let tables = TableEditor::new(&TableRules::new("ud_")?, pool)?.by("anna");
    tables.create(&spec, "Customers").await?;
    Ok(())
}
```

It also adds, renames and drops columns, asks before data is lost, and keeps a history. First run
`manage dynmodels sync` and `manage dbmigrate apply`, which make the crate's own tables.

Small programs to try, no server needed: `cargo run --example create_table --features sqlite,tables`, and the same with
`link_tables`, `change_table`, `calculate`, `join_tables`, `import_csv` and `summary_table`.

## Let people make tables in the admin

The feature `console` adds pages to the rustango admin. People make a table, share it with a role, add rows, link tables,
and change or drop them later. They type no code and no JSON.
They can also type a formula for a calculated column, and import and export CSV files. The import needs
`Console::storage` and `Console::jobs`: see the guide.

```rust
use rustango_dynmodels::{Console, DynModelError};

/// Call it once, before the server starts.
fn admin_pages() -> Result<(), DynModelError> {
    Console::new("ud_")?.install()
}
```

Try it: `cargo run --example console --features sqlite,admin-staff,schedules`. Then open <http://127.0.0.1:8098/admin/dyn_table>.

## More

- [Build a data warehouse](https://github.com/ujeenet/rustango/blob/main/docs/data-warehouse.md): tables, relations,
  views, summary tables, safe changes, and what each error means
- [The guide](https://github.com/ujeenet/rustango/blob/main/docs/runtime-models.md): specs, permissions, tenants and every
  error
- [Changelog](https://github.com/ujeenet/rustango/blob/main/crates/rustango-dynmodels/CHANGELOG.md)

This crate uses hidden parts of rustango. So each version works with one rustango minor, and with every patch of it:

| rustango-dynmodels | rustango |
|---|---|
| 0.1 | 0.99 |

## License

MIT or Apache-2.0, as you prefer.
