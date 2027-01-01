# Runtime models (dynamic models)

A **runtime model**, also called a **dynamic model**, is a model for a table
that your code does not know when it is compiled. A normal model is a Rust
struct with `#[derive(Model)]`. A dynamic model has no struct: rustango looks at
the table in the database while the app runs, and builds the model from what it
finds. You then get the same queries, the same writes and the same REST
endpoints as for a normal model, and you write no SQL.

A picture: a normal model is a printed form, with every box fixed in advance. A
dynamic model is a blank sheet that copies its boxes from the table in front of
it.

Dynamic models are an [add-on crate](addon-crates.md), `rustango-dynmodels`. Add
it next to rustango and name the same database:

```toml
[dependencies]
rustango = { version = "0.99", features = ["batteries", "postgres"] }
rustango-dynmodels = { version = "0.1", features = ["postgres", "admin"] }
```

Add `tenancy` instead of `admin` for an app with tenants or with permission
codenames. Before 0.99 this code was a module of rustango, `dynmodel`:
[how to move](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md).

### When to use it, and when not

| Your table | Use |
|---|---|
| You know its columns when you write the code | A normal [`#[derive(Model)]`](models.md) |
| Your customers add their own tables or fields ("custom objects") | A dynamic model **from a spec** |
| It belongs to another program: a warehouse, a legacy database | A dynamic model **from the table** (*reflect*) |
| It is legacy, but it never changes | Run [`manage inspectdb`](manage.md#migrations-and-schema) once. It writes the structs for you |

Prefer the normal model when you can. The compiler then checks your column
names, and you also get migrations, signals and relations. A
dynamic model has none of these: a typo in a column name is an error when the
code runs, not when it builds.

### A complete example

A shop has an `orders` table that another program made. We want to read it,
change it, and serve it as JSON. Here is the table (SQLite; on PostgreSQL write
`BIGSERIAL PRIMARY KEY`, on MySQL `BIGINT PRIMARY KEY AUTO_INCREMENT`):

```sql
CREATE TABLE orders (
    id         INTEGER PRIMARY KEY,
    status     VARCHAR(20) NOT NULL,
    qty        INTEGER NOT NULL DEFAULT 1,
    note       TEXT NULL,
    card_token VARCHAR(40) NULL,
    created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP
);
```

```rust
use axum::Router;
use rustango_dynmodels::{DynIdent, DynModel, DynModelError, DynRow, ReflectOptions};
use rustango::sql::Pool;
use serde_json::json;

/// Step 1: build the model from the live table. Do this once, at start-up,
/// after the migrations: it reads the database catalog.
pub async fn orders_model(pool: &Pool) -> Result<DynModel, DynModelError> {
    let options = ReflectOptions::default()
        .secret(&["card_token"])      // never shown, never filtered on, never written
        .read_only(&["created_at"]);  // shown, but never written
    DynModel::reflect_with(&DynIdent::new("orders")?, options, pool).await
}

/// Step 2: write, then query.
pub async fn new_order(orders: &DynModel, pool: &Pool) -> Result<Vec<DynRow>, DynModelError> {
    // `insert` takes a JSON object and gives back the saved row.
    let values = json!({"status": "open", "qty": 3, "note": "50% deposit"});
    let row = orders.insert(values.as_object().unwrap(), pool).await?;

    // `update` changes only the columns you send.
    let id = row.get("id").and_then(|v| v.as_i64()).unwrap();
    let patch = json!({"qty": 4});
    orders.update(id, patch.as_object().unwrap(), pool).await?;

    // The same filter words as on a normal model.
    orders
        .objects()
        .filter("status", "open")
        .filter("qty__gte", 2_i64)
        .order_by_desc("id")
        .limit(20)
        .fetch(pool)
        .await
}

/// Step 3: a read-only REST API over the columns you name.
pub fn orders_api(orders: &DynModel, pool: Pool) -> Result<Router, DynModelError> {
    Ok(orders
        .viewset(&["id", "status", "qty", "note"])?
        .filter_fields(&["status", "qty"])
        .read_only()
        .router("/api/orders", pool))
}
```

Ask for it:

```bash
curl 'http://localhost:8080/api/orders?status=open&qty__gte=2'
curl 'http://localhost:8080/api/orders/1'     # {"id":1,"note":"50% deposit","qty":4,"status":"open"}
```

This API is public, because it is read-only. For writes over HTTP, see
[permissions](#who-may-call-it).

> **Runnable version:** every Rust example on this page is compiled, and the
> complete example runs against a real SQLite file, in
> [`docs_compile_runtime_models.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango-dynmodels/tests/docs_compile_runtime_models.rs).

## Reflect a table

To *reflect* a table is to read its columns from the database and build the
model from them.

```rust
use rustango_dynmodels::{DynIdent, DynModel, ReflectOptions};

let table = DynIdent::new("orders")?;
let orders = DynModel::reflect(&table, &pool).await?;

// Options hide, skip, freeze or retype columns. They are code, never user input.
let orders = DynModel::reflect_with(
    &table,
    ReflectOptions::default()
        .secret(&["card_token"])
        .read_only(&["created_at"])
        .soft_delete("deleted_at"),
    &pool,
).await?;

for column in orders.columns() {
    println!("{} {:?}", column.name, column.ty);
}
```

A `DynModel` is cheap to clone. Keep one per table, for example in an axum
`Extension`.

A model is built in this order, and stops at the first refusal:

1. **Names, no SQL.** Table and column names must be plain identifiers of at
   most 63 bytes (`DynIdent`). A column name must not hold `__`, because a filter
   reads `__` as a lookup; a table name may. Framework (`rustango_*`),
   temporary (`tmp_*`), SQLite and junction tables, and tables a derived
   model owns, are refused (ASCII case-insensitive). Leading underscores do not
   matter: `__rustango_migrations__`, where the framework notes which
   migrations ran, is refused too. If you gave the migrations table or the
   cache table a name of your own, the crate cannot know it: do not allow it.
2. **The live catalog.** Each column type maps to a field type, the same
   map `inspectdb` uses. Types the ORM cannot carry (PostgreSQL enums,
   domains, `inet`, MySQL `SET`, an untyped SQLite column) are
   `UnsupportedType` unless you `skip` the column. PostgreSQL `timestamp`
   reads as UTC and is read-only; MySQL unsigned integers read in the next
   wider signed type.
3. **The primary key.** A table with one key column can do everything on this
   page. A table with a key of two or more columns, or with no key, is
   [query-only](#tables-without-a-single-key-column).
4. **Interning.** Each distinct shape becomes one `&'static ModelSchema`,
   shared by every pool with the same shape. New shapes stop at a 16 MiB
   budget (`InternLimit`), and one tenant's stop when it has as much as is still
   free (`TenantLimit`); known shapes keep serving.

## From a spec

A **spec** is a description of a table, written as data. Use it when your
customers design their own tables: you keep one spec per table as a row in your
database. A spec has no schema or "not secret" field; those are code decisions.
`soft_delete` names the column that marks deleted rows, as the option does.

```rust
use rustango_dynmodels::{DynModel, DynModelSpec, ReflectOptions};

let spec: DynModelSpec = serde_json::from_str(r#"{
  "table": "ud_notes",
  "columns": [
    {"name": "id", "ty": "i64", "nullable": false, "primary_key": true},
    {"name": "body", "ty": "string", "nullable": true, "primary_key": false}
  ]
}"#)?;
let notes = DynModel::from_spec(&spec, ReflectOptions::default(), &pool).await?;
```

Every spec column is checked against the live table: it exists, its live
type can hold the declared one, nullability matches, and the declared key
is the live key (or a unique NOT NULL column). `secret: true` hides a
column; a spec cannot un-hide one. Live columns the spec does not list are
left out.

A spec does not create the table by itself. The editor does that, and also
changes the table later and keeps a history: see
[Build a data warehouse](data-warehouse.md). It needs the feature `tables`.

Do you want to run the `CREATE TABLE` yourself? Then pass every name through
`DynIdent` first, so a customer cannot put SQL into it:

```rust
use rustango_dynmodels::DynIdent;
use rustango::sql::raw_execute_pool;

let table = DynIdent::new("ud_notes")?;           // refuses `x"; DROP TABLE users; --`
let body = DynIdent::column("body")?;             // also refuses `__`
let d = pool.dialect();
let sql = format!(
    "CREATE TABLE {} ({} BIGINT PRIMARY KEY, {} TEXT NULL)",
    d.quote_ident(table.as_str()),
    d.quote_ident("id"),
    d.quote_ident(body.as_str()),
);
raw_execute_pool(&sql, vec![], &pool).await?;
```

Under schema-mode tenancy the tenant's own login may not create tables: use the
pool from `TenantPools::ddl_pool(&org)` for this one statement.

## Query and write

```rust
use rustango_dynmodels::{DynModel, DynModelError};
use rustango::sql::Pool;
use serde_json::json;

async fn work(orders: &DynModel, pool: &Pool) -> Result<(), DynModelError> {
    let rows = orders
        .objects()
        .filter("status", "open")
        .filter("data__customer__tier__gte", 2_i64) // JSON key path
        .search(&["note"], "50%")                   // `%` matches itself
        .order_by_desc("id")
        .limit(20)
        .fetch(pool)
        .await?;
    for row in &rows {
        println!("{:?}", row.get("status"));        // Some(String("open"))
    }

    let how_many = orders.objects().exclude("status", "done").count(pool).await?;
    let one = orders.get(7_i64, pool).await?;       // None when there is no row 7

    let row = orders.insert(json!({"status": "open"}).as_object().unwrap(), pool).await?;
    orders.update(7_i64, json!({"status": "done"}).as_object().unwrap(), pool).await?;
    let gone: bool = orders.delete(7_i64, pool).await?;
    Ok(())
}
```

- Lookups are those of `QuerySet::filter` ([the list](orm.md#supported-lookup-suffixes)).
  A plain filter or order on a JSON, binary or PostgreSQL-only column is
  `NotFilterable`; [JSON key paths](orm.md#key-path-lookups) work.
- A wrong column name does not stop the chain. The error comes from `fetch`,
  `count` or whatever call runs the query.
- Rows are `DynRow`s, decoded strictly: a cell that does not decode is an
  error, never `null`. Credential columns are left out, and cannot be
  filtered, searched or ordered on, unless you call `.with_secrets()`.
- Writes take JSON values as typed (`""` stays an empty string). Read-only,
  generated, credential and auto key columns are never written; naming one
  is an error. Send a fractional decimal as a string (`"12.50"`).
- `insert_many`, `upsert_many` and `objects().filter(…).update(&patch, pool)`
  write [many rows at once](data-warehouse.md#many-rows-at-once).
- "Take 3 from stock if there are at least 3", in one statement:
  `objects().where_(DynCondition::parse("stock >= 3")?).update(&[("stock", DynExpr::parse("stock - 3")?)], pool)`
  gives how many rows changed ([the whole story](data-warehouse.md#take-three-from-stock)).
- `model.schema()` works in the ORM's own queries (`UpdateQuery`, `SelectQuery`) on the tenant's pool or a transaction
  of it, with a database or a schema for each tenant.
- `join` and `left_join` read [columns of a related table](data-warehouse.md#join-two-tables).
- Soft-deleted rows are hidden, unless you [look into the trash](#the-trash).
  Only `DynModel::delete(pk)` (and the REST DELETE) stamps the column;
  `DynQuerySet::delete` removes the matching rows for real, even on a
  soft-delete model.
- Every call checks that the pool is the one the model was read from
  (`WrongTarget`), before any SQL. The `_on` forms take a pool transaction
  or a tenant connection.

- Writes also work inside `tokio::spawn` and in a background job.

To read your own struct from a row, use serde:

```rust
use rustango_dynmodels::DynRow;

#[derive(serde::Deserialize)]
struct Order { id: i64, status: String }

fn typed(row: DynRow) -> serde_json::Result<Order> {
    serde_json::from_value(row.into())
}
```

Two writes that must succeed together go in one [transaction](transactions.md),
with the `_on` forms:

```rust
use rustango_dynmodels::DynModel;
use rustango::sql::{transaction_pool, Pool};
use serde_json::json;

async fn split(orders: &DynModel, pool: &Pool) -> Result<(), Box<dyn std::error::Error>> {
    let mut tx = transaction_pool(pool).await?;
    orders.update_on(7_i64, json!({"qty": 1}).as_object().unwrap(), &mut tx).await?;
    orders.insert_on(json!({"status": "open"}).as_object().unwrap(), &mut tx).await?;
    tx.commit().await?;
    Ok(())
}
```

### The trash

A table with [soft delete](#reflect-a-table) works like the bin on your desk. `delete`
puts a row in it. You can look into the bin, take a row out again, or empty it:

```rust
use rustango_dynmodels::{DynModel, DynModelError};
use rustango::sql::Pool;

async fn trash(orders: &DynModel, pool: &Pool) -> Result<(), DynModelError> {
    orders.delete(7_i64, pool).await?;                                  // into the trash
    let bin = orders.objects().only_trashed().fetch(pool).await?;       // only the deleted rows
    let all = orders.objects().with_trashed().count(pool).await?;       // live and deleted rows

    let back: bool = orders.restore(7_i64, pool).await?;                // row 7 is live again
    let gone: bool = orders.force_delete(7_i64, pool).await?;           // gone for good
    let emptied: u64 = orders.objects().only_trashed().delete(pool).await?;
    Ok(())
}
```

- `restore` gives `false` when no deleted row has this key, also when the row is live.
- `force_delete` takes a live row too. It gives `StillReferenced` when rows of other
  tables point to the row.
- On a table without soft delete both are a `NoSoftDelete` error and change nothing. There
  `with_trashed` and `only_trashed` have no effect, as on a normal model.
- With `join` they are about the first table. A deleted row of the joined table still
  counts as not there.
- With the [audit log](#who-changed-what) on, the log says `restore` and `delete`.

### Different rows, the last row, pages

```rust
use rustango_dynmodels::{DynModel, DynModelError};
use rustango::sql::Pool;

async fn lists(orders: &DynModel, pool: &Pool) -> Result<(), DynModelError> {
    // Each status once.
    let statuses = orders.objects().columns(&["status"]).distinct().fetch(pool).await?;

    // The newest order, or `None` when there is none.
    let newest = orders.objects().last(pool).await?;

    // Page 2 with 20 orders, and how many open orders there are in all.
    let open = orders.objects().filter("status", "open");
    let (rows, total) = open.paginate(2, 20, pool).await?;
    Ok(())
}
```

- `distinct` compares the columns that you read. The key is different in every row, so
  choose the columns with `columns` or `defer`. An order by a column that you do not read
  counts too, so order by what you show. PostgreSQL cannot compare a `json` column (it can
  compare `jsonb`): leave it out.
- Totals do not take `distinct` before them (`Totals`): use `values` or `count_distinct`.
- Without an order, `last` and `paginate` go by the primary key. Distinct rows without
  their key go by the columns they show.
- A `limit` or `offset` set before stays: `limit(100)` with pages of 20 ends after page 5.

### Lock a row while you work with it

Two workers must not take the same order. `select_for_update` locks the rows that it reads until
your [transaction](transactions.md) ends, and `skip_locked` leaves out the rows that somebody
else has locked:

```rust
use rustango_dynmodels::DynModel;
use rustango::sql::{write_transaction, Pool};
use serde_json::json;

async fn take_one(orders: &DynModel, pool: &Pool) -> Result<(), Box<dyn std::error::Error>> {
    let mut tx = write_transaction(pool).await?;
    let open = orders.objects().filter("status", "open").skip_locked();
    if let Some(order) = open.first_on(&mut tx).await? {
        let id = order.get("id").and_then(|v| v.as_i64()).unwrap();
        orders.update_on(id, json!({"status": "taken"}).as_object().unwrap(), &mut tx).await?;
    }
    tx.commit().await?;
    Ok(())
}
```

- `nowait` does not wait: a locked row is an error at once. `skip_locked` and `nowait` also lock.
- Use them only with an `_on` form in a transaction. Without one the lock ends at once.
- SQLite has no row locks. There the calls change nothing and log a warning;
  `write_transaction` lets only one writer in, which is enough.
- PostgreSQL refuses a lock together with `distinct` or `left_join`.

### Errors in your own handler

In your own handler, `?` turns a `DynModelError` into an `ApiError`: a missing
table is a 404, an unknown field or a bad value is a 400, too many different
tables and fields in one process (`InternLimit`, `TenantLimit`) is a 503, a table that changes right now
(`e.table_changed()`) is a 503 with `Retry-After`, and the rest is a 500
with no detail for the client.

```rust
use axum::Extension;
use rustango_dynmodels::DynModel;
use rustango::http::api_errors::ApiError;
use rustango::http::Json;
use rustango::sql::Pool;
use serde_json::Value;

async fn open_orders(
    Extension(orders): Extension<DynModel>,
    Extension(pool): Extension<Pool>,
) -> Result<Json<Vec<Value>>, ApiError> {
    let rows = orders.objects().filter("status", "open").limit(50).fetch(&pool).await?;
    Ok(Json(rows.into_iter().map(Value::from).collect()))
}
```

### Totals and groups

"How many orders are open, and how many items are in them?" The database can
count that for you, so you do not load the rows. A **total** is one number made
from many rows: a count, a sum, an average, the smallest or the largest value. A
**group** is a pile of rows that have the same value in a column. You get one
result row for each pile.

```rust
use std::collections::HashMap;
use rustango::core::{Op, SqlValue};
use rustango::sql::Pool;
use rustango_dynmodels::aggregates::{count_all, max, sum};
use rustango_dynmodels::{DynModel, DynModelError};

/// Orders and items per status, the biggest status first.
pub async fn per_status(
    orders: &DynModel,
    pool: &Pool,
) -> Result<Vec<HashMap<String, SqlValue>>, DynModelError> {
    orders
        .objects()
        .filter("status__ne", "draft")          // 1. choose the rows
        .values(&["status"])                    // 2. one pile per status
        .annotate("orders", count_all())        // 3. name each total
        .annotate("items", sum("qty"))
        .having("items", Op::Gt, 10_i64)        // 4. keep only the big piles
        .order_by(&[("items", true)])           // 5. `true` means the largest first
        .limit(10)
        .fetch(pool)
        .await
}

/// One result row for the whole table: `aggregate` in place of `values`.
pub async fn whole_table(
    orders: &DynModel,
    pool: &Pool,
) -> Result<HashMap<String, SqlValue>, DynModelError> {
    let totals = orders
        .objects()
        .aggregate()
        .annotate("orders", count_all())
        .annotate("biggest", max("qty"));
    // Always one row, also for an empty table.
    Ok(totals.fetch(pool).await?.remove(0))
}
```

With two open orders of 4 and 8 items, `per_status` gives one row:
`{"status": String("open"), "orders": I64(2), "items": I64(12)}`.

Everything before `values` or `aggregate` works as in `count`: filters, search,
hidden soft-deleted rows, the tenant's own table. A `limit` there limits the
rows that are counted. A `limit` after it limits the result rows.

| Total | Column | Result |
|---|---|---|
| `count_all()` | | `I64`, the number of rows |
| `count(col)` | any | `I64`, the rows where `col` is not NULL |
| `count_distinct(col)` | not JSON, binary or PostgreSQL-only | `I64`, the number of different values, without NULL |
| `sum(col)` | a number | `I64` for integers, `Decimal` for decimals, `F64` for floats |
| `avg(col)` | a number | always `F64` |
| `min(col)`, `max(col)` | as `count_distinct`, but no bool and no UUID | the type of the column, see below |

Good to know:

- **Nothing to add up.** On an empty set a count is `0`, and `sum`, `avg`, `min`
  and `max` are `Null`, not `0`. NULL values are never added.
- **One type everywhere.** In the result, each whole number is an `I64` and each float an
  `F64`, also in a group column. A bool, date, time, UUID, text or decimal keeps its
  type. So the same code reads the result on every database.
- **NULL is a group too.** Rows with no status are one pile, with the key
  `Null`.
- **Order.** `order_by` takes your names and the group columns. NULL counts as the
  smallest value on every database: first when ascending, last when descending.
  Two groups with the same total come in any order, so add a second key:
  `.order_by(&[("items", true), ("status", false)])`. An order set before `values`
  counts when there is none after it; its column must be in the result, or the
  query is refused.
- **`having`** filters the groups by a total, `filter` filters the rows. It takes
  `Eq`, `Ne`, `Lt`, `Lte`, `Gt`, `Gte`, `In`, `NotIn`, `Between`, `NotBetween` and
  `IsNull`, and for a text `min` or `max` also `Like`, `NotLike`, `ILike` and `NotILike`.
  Two calls must both match.
- **Secret columns** cannot be counted, summed, grouped or named here, unless you
  call `.with_secrets()` before `values` or `aggregate`.
- **Big sums.** An integer sum that does not fit in 64 bits is an error, never a wrong
  number. A decimal that is too long for `Decimal` (about 28 digits) is also an
  error, never `Null`.
- **Decimals on SQLite.** SQLite stores and adds decimals as floating-point numbers. So
  a very large or very exact sum is only approximate there, and `having` with `Eq` can
  miss it: use `Gte` or `Between`.
- **UUIDs on MySQL.** MySQL has no UUID type, so a `CHAR(36)` column reads as text. For
  a UUID, say so: `ReflectOptions::default().ty("u", FieldType::Uuid)`.
- **Text** groups follow the database. MySQL usually sees `Open` and `open` as one
  value, PostgreSQL and SQLite see two.

There is no REST endpoint for totals. Call them in your own handler, and send only
the names you chose.

### Tables without a single key column

Some tables have a key made of several columns, such as `(owner_id, name)`. Some
have no key, for example a table made with `CREATE TABLE … AS SELECT`. Such a
model is **query-only**. `orders.pk()` is then `None`.

| Works | Gives `NoSinglePrimaryKey` |
|---|---|
| `objects()` with every filter and order, then `fetch`, `first`, `count`, `exists`, [totals](#totals-and-groups), and `delete` of the matching rows | `get`, `insert`, `update` and `delete` by key, `viewset`, `DynView::new` |

Without an order, `first` gives any one row. So name an order:
`orders.objects().order_by_asc("name").first(&pool)`.

## REST endpoints

For a table your code names, `viewset` gives a [`ViewSet`](viewsets.md) that
mounts only on the model's pool and answers a bad cell with a 500. A write body
with an unknown key is a 400:

```rust
use rustango_dynmodels::{DynIdent, DynModel};

let orders = DynModel::reflect(&DynIdent::new("orders")?, &pool).await?;
let api = orders.viewset(&["id", "status"])?.read_only().router("/api/orders", pool.clone());
```

For tables created while the app runs, a `DynRouter` takes the table name from
the URL of each request. A **resolver** decides which names it serves. There are
two ready-made resolvers:

```rust
use rustango_dynmodels::{DynRouter, DynSpecSource, DynSpecs, DynTables};

/// Your own model. Each row describes one customer table.
#[derive(Model, Debug, Clone)]
#[rustango(table = "table_specs")]
pub struct TableSpec {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 63, unique)]
    pub name: String,             // "ud_notes"
    pub spec: serde_json::Value,  // the JSON shown under "From a spec"
    pub version: i64,             // add 1 on every change
}
impl DynSpecSource for TableSpec {}

pub fn api() -> Result<axum::Router, rustango_dynmodels::DynModelError> {
    // 1. A fixed list. Only these tables and columns; a column added later is not served.
    let tables = DynTables::allow(&[("orders", &["id", "status"])])?;

    // 2. Tables that spec rows declare. Every name must start with the prefix.
    let specs = DynSpecs::new::<TableSpec>("ud_")?;

    Ok(axum::Router::new()
        .merge(DynRouter::new(tables).tenant_router("/api/data"))      // /api/data/orders
        .merge(DynRouter::new(specs).tenant_router("/api/custom")))    // /api/custom/ud_notes
}
```

`tenant_router(prefix)` uses the pool of the request's tenant. An app with one
database calls `router(prefix, pool)` instead. For another rule, implement
`DynResolve` yourself.

### Who may call it

A **codename** is the name of a right, such as `orders.view`. By default a
`DynRouter` needs one for every action:

| Request | Codename |
|---|---|
| `GET` | `{table}.view` |
| `POST` | `{table}.add` |
| `PUT`, `PATCH` | `{table}.change` |
| `DELETE` | `{table}.delete` |

**Add a login to the router.** A `DynRouter` does not read a login by itself:
without one, a user who is signed in to the admin gets 401 too. Put
`.require_auth(backends)` on it ([how](auth-backends.md#gating-routes-require_auth)).

| Who calls | Answer |
|---|---|
| Nobody is signed in | 401 |
| Signed in, may not view the table and lacks this right | 404, as if there were no such table |
| Signed in, may view the table and lacks this right | 403 |

**Links ask too.** Deleting a customer may delete the orders behind it, or empty their
link. So `DELETE` also needs `orders.delete`, or `orders.change` when the link is only
emptied, over any number of links. Without it the answer is 403, and nothing is deleted.

`migrate` makes the codenames of your normal models, not of runtime tables,
so grant these yourself:

```bash
cargo run -- grant-perm acme alice orders.view
cargo run -- grant-perm acme editor orders.change --role
```

In code the same is `set_user_perm` or `grant_role_perm`
([permissions](auth-backends.md#permissions-require_perm)).

Codenames need user accounts, so they need the `tenancy` feature. In an app
without it, a `DynRouter` can serve public reads only:

```rust
use rustango_dynmodels::{DynAccess, DynRouter, DynTables};

let tables = DynTables::allow(&[("orders", &["id", "status"])])?
    .view(|v| v.filter_fields(&["status"]).map(|v| v.read_only().public_reads()));
let api = DynRouter::new(tables).access(DynAccess::Public).router("/api/data", pool.clone());
```

For writes in such an app, use `DynModel::viewset(..)` behind your own login
layer and say `.allow_anonymous()` ([ViewSet permissions](viewsets.md#permissions-and-throttling)).

### Pages, order and limits

`DynView::customize` sets how one view works. It cannot change the codenames or
the tenant, so a mistake here never opens a table. With a row rule from
`filter_backend`, a write that would put a row outside the rule answers 403 and
saves nothing:

```rust
use rustango::api::viewset::WriteAction;
use rustango_dynmodels::{DynModelError, DynTables, DynView};

fn events(view: DynView) -> Result<DynView, DynModelError> {
    view.customize(|t| {
        t.cursor_pagination_desc("id") // newest first, fast on every page
            .page_size(50)
            .without(WriteAction::Destroy) // nobody deletes: DELETE answers 405
            .throttle_all(120, 60)         // 120 requests in 60 seconds
    })
}

fn tables() -> Result<DynTables, DynModelError> {
    Ok(DynTables::allow(&[("events", &["id", "status"])])?.view(events))
}
```

A wrong column name is an error from `customize`, and the table then answers 500
with the reason in the log. Everything you can set is in
[the reference](#reference).

### How the router behaves

- A refused, unknown or missing table answers the same 404 as a path
  nothing serves. A name the allow list refuses reads no catalog; a
  missing table is remembered for a few seconds.
- Change the rules of a view with a hook, as above: `DynTables::view(..)` or
  `DynSpecs::view(..)` gets each `DynView` before it is served
  (`permissions`, `public_reads`, `read_only`, `filter_fields`, …).
- The router checks the caller before the resolver runs, so a refused
  caller reads no catalog. Views with other codenames
  take `.access(DynAccess::SignedIn)`; `public_reads` views take
  `.access(DynAccess::Public)`. `Public` runs the resolver for every
  caller, so put a rate limit in front of it.
- Views are cached per pool and table (`cache_cap`, default 1024). After an
  `ALTER TABLE`, call `DynRouter::invalidate`, or bump the spec row's
  version; an error from a changed table (a missing column, a cell that
  does not decode) also drops the entry. `invalidate` reaches only this
  process: other replicas see a new table within 5 seconds.

### Pages in the admin

People can make tables in the [admin](admin.md), and work with their rows in the
same pages as any model: a list with search, sorting and pages, a form, delete and
bulk delete. Turn on the feature `console` of `rustango-dynmodels`, and
[make its two own tables](data-warehouse.md#set-it-up). Then one call turns it on:

```rust
use rustango_dynmodels::{Console, DynModelError};

/// Call it once, before the server starts.
pub fn admin_pages() -> Result<(), DynModelError> {
    // Every table made here gets a name that starts with `ud_`.
    Console::new("ud_")?.install()
}
```

The sidebar now has the entry **Warehouse**, under **Data**. Click **New table**, name it, fill
in one line for each column, and press **Create table**. The page of the new table has the
button **Add row**. Its rows are at `/admin/ud_parts`. On the same page people change, share,
rename and drop the table. [The warehouse guide](data-warehouse.md#in-the-admin-click-a-table-together)
shows each click with pictures.

- **Who may make a table**: a user with `dyn_table.view` and `dyn_table.add`. That user
  gets the four rights of the new table at once. Nobody else has them, until the maker
  shares the table with a role: "Who may see and edit this".
- **A table you may not see** is not in the list, and its page is a 404. Changes need
  `dyn_table.change`, and dropping needs `dyn_table.delete`.
- **Links**: the form shows a list of the other table's rows, by name. Someone who may not
  see that table gets no names from it.
- **Rights on the rows** are the four codenames of the table above. Without `ud_parts.view`
  the page is a 404. A table that your code makes with `TableEditor` works here too. Then
  `console.sync_permissions(&pool)` puts its codenames on the tenant's list of permissions.
  In an admin with `admin-staff` (a feature of this crate too) the permission form lists
  them by itself.
- **Your own limits**: `Console::with_rules(TableRules::new("ud_")?.max_tables(50))`.
- **The name on the page** is the one a person typed. Without one, `ud_spare_parts`
  becomes "Spare parts".
- **Every change of a row is in the [audit log](admin.md#audit-trail)**, saved in the same
  transaction: if the entry cannot be written, the change is undone.
- **A CSV import** writes one entry for the whole file, together with its last rows. Do you
  want one entry for each row? Turn on [the audit of the tables](#who-changed-what):
  `Console::options(ReflectOptions::default().audit_all())`.
- **A change of the table itself**, such as a new column, is made first. Its entry follows, in
  the transaction that ends the change. If the entry cannot be written, the column is there,
  but the table says "Not finished", and **Try again** on its page writes the entry.
- **Deleting asks for the links too.** When rows of another table go along or lose their link,
  the person needs the right to delete or change those. The page of "Delete selected" says
  how many rows of which table that are.
- **Secret columns** are on no page, and a form that names one by hand does not
  write it. That is each column with `secret: true`, and each with a name such as
  `password` or `api_key`. If such a column is required, a new row needs your own code.
- **Always the current table.** Each page reads the spec row and the columns
  again. A deleted table is a 404. When the table changed and the spec did not, the
  page answers 409 and names the column.
- **One console per process.** A second `install` is `DynModelError::ConsoleInstalled`.
- **Hide or lock columns from code**: `Console::options(ReflectOptions::default().read_only(&["created_at"]))`
  holds on all these pages. [More about it](data-warehouse.md#a-login-for-the-pages).
- `DynSpecs::view` shapes the REST views only, not these pages. An admin with
  `show_only` serves only the tables it names.

### Who changed what

The admin writes each change of a row to the [audit log](admin.md#audit-trail): who, when, and which
values. Your code and REST do not, until you ask for it. It is one word in the options:

```rust
use rustango_dynmodels::{DynIdent, DynModel, DynModelError, ReflectOptions};

pub async fn parts(pool: &rustango::sql::Pool) -> Result<DynModel, DynModelError> {
    // Log the price and the stock. `audit_all()` logs every column.
    let options = ReflectOptions::default().audit(&["price", "stock"]);
    DynModel::reflect_with(&DynIdent::new("parts")?, options, pool).await
}
```

Now `insert`, `insert_many`, `upsert_many`, `update`, `update_many` and `delete` write one entry for each
row, and so does REST. The entry and the row are saved together: both or none.

- **Where to say it**: `reflect_with`, `from_spec`, `TableEditor::model`, and `options(..)` of
  `DynTables`, `DynSpecs` and `Console`.
- **Secrets stay secret.** Of a secret column the entry says `[set]` or `[changed]`.
- **Rows behind a link** get an entry too when they are deleted or lose their link, if their
  own table is audited. `DynTables`, `DynSpecs` and `Console` know that from their options. In
  plain code, load the model of the other table with its options once, at start-up.
- **The table needs a key of one column.** Without one the model is refused with
  `NoSinglePrimaryKey`.
- **It costs time.** An update first reads the old values, and each row writes one row more.
  A delete first asks the database which tables link to this one. To delete many rows, use one
  `objects().filter(..).delete(..)`, not a loop.

## Tenancy

- **Database mode**: the tenant pool is the tenant's database.
- **Schema mode** (PostgreSQL): the table is read in the tenant's schema,
  and every statement names it (`"tenant"."orders"`), so a dropped tenant
  table never falls through to `public`.
- **Schema aliases**: `ReflectOptions::in_schema("dw")` reads the table in
  the logical schema `dw` ([schema aliases](schema-aliases.md)). A shared entry
  is read-only: mark every column read-only, else `SharedSchemaWrite`. SQLite
  refuses aliases.
- A model belongs to one pool. Two tenants with the same table name each get
  their own model: never keep one `DynModel` for all tenants. `DynRouter` does
  this for you.

**Limits.** A runtime model has no migrations, no signals and no OpenAPI entry.
It does not take
a database view that you made by hand (use [the editor](data-warehouse.md#save-a-question-as-a-view)),
relation spans (`author__name`), `select_related` or `prefetch_related`: use
`join`, whose columns are `author.name`. Over REST a foreign key is served as its
id, and [totals](#totals-and-groups) have no endpoint.

## Reference

**Features** of `rustango-dynmodels`: `postgres`, `mysql`, `sqlite` (name your
database), `admin`, `tenancy`, `tables`, `console` ([pages in the admin](#pages-in-the-admin))
and `admin-staff` (the same, with staff logins). `TableEditor`, `TableRules`,
`DynTable` and `DynChange` need `tables`. `DynRouter`, `DynView`, `DynTables`,
`DynSpecs` and `DynModel::viewset` need `admin` or `tenancy`;
`DynRouter::tenant_router` and `DynView::owned_by` need `tenancy`.

**`ReflectOptions`** (all empty by default; code only, never from request or
tenant data):

| Method | What it does |
|---|---|
| `secret(&[..])` | Hide these columns as credentials. |
| `not_secret(&[..])` | Serve these columns although their names look like credentials. |
| `skip(&[..])` | Leave these columns out. |
| `read_only(&[..])` | Never write these columns. |
| `soft_delete(col)` | Rows with this nullable timestamp set count as deleted. |
| `ty(col, FieldType)` | Read `col` as this type, when its live type can hold it. |
| `audit(&[..])` | Write each change of these columns to the [audit log](#who-changed-what). |
| `audit_all()` | The same for every column. |
| `in_schema(logical)` | Read the table in a logical schema (schema aliases). |

**Spec types** (`DynType`, written in snake case in JSON): `i16`, `i32`,
`i64`, `f32`, `f64`, `bool`, `string`, `date_time`, `date`, `time`, `uuid`,
`json`, `decimal`, `binary`. A `DynColumn` has `nullable`, `primary_key`,
`max_length`, `secret`, `choices` and `validators` (names such as `email` and `url`). For
a table the editor makes it also has `auto`, `unique`, `default`, `decimal` and
`references`; the spec then also has `indexes` and `checks`. All of these may be left out.

A check is kept by the database only. So a spec for a table that you made
yourself may name a check only when the table has one with that name, else the model is a
`MissingRule`.

SQLite keeps no length of a text. So a model from a spec checks the length
there, and a model from `reflect` does not.

**`DynQuerySet`** (`model.objects()`). These build the query:

| Method | What it does |
|---|---|
| `filter(key, value)`, `exclude(key, value)` | `stock__gte`, `joined__year` for a part of a date, `data__color` for a JSON key. |
| `filter_op(field, op, value)`, `where_(condition)`, `where_raw(expr)` | An operator, a text such as `stock >= 3`, or a tree of tests. |
| `search(&[..], term)` | Rows where one of these texts contains the term. Reads only. |
| `join(column, &other)`, `left_join(column, &other)` | Follow a foreign key. The columns of the other table are then `customer.city`, in every call here. `left_join` keeps the rows that have none. |
| `columns(&[..])` | Read only these columns, also of a joined table. |
| `defer(&[..])` | Read every column but these, such as a long text that a list does not show. |
| `order_by_asc`, `order_by_desc`, `limit`, `offset` | Order and part of the rows. |
| `distinct()` | Each different row once, by the columns it reads. |
| `with_trashed()`, `only_trashed()` | Deleted rows too, or only them. |
| `select_for_update()`, `skip_locked()`, `nowait()` | Lock the rows until the transaction ends; leave out locked rows, or fail on one. |
| `with_secrets()` | Read and match credential columns too. |
| `values(&[..])`, `aggregate()` | Totals, see below. |

And these run it: `fetch`, `first`, `last`, `count`, `exists`, `update(&patch, pool)` (one change for all
matching rows, plain values or formulas) and `delete`. Each has an `_on` form. `paginate(page, per_page, pool)`
gives `(rows, total)`.

**`DynModel`** writes rows. Each call has an `_on` form for your own transaction:

| Method | What it does |
|---|---|
| `get`, `insert`, `update`, `delete` | One row, by its key. |
| `restore`, `force_delete` | Take a row [out of the trash](#the-trash), or delete it for good. |
| `get_or_create(&by, &defaults, pool)` | The row with this unique key, or a new one. `true` when it is new. |
| `update_or_create(&by, &values, pool)` | The same, and a row that is there gets the values. |
| `insert_many(&rows, pool)` | All rows, or none. |
| `insert_missing(&rows, &["email"], pool)` | Only the rows that are not there yet. |
| `upsert_many(&rows, &["email"], pool)` | Insert, or update the row with this unique key. |
| `update_many(&rows, pool)` | Each row has its key and its own new values. |

[The warehouse guide](data-warehouse.md#many-rows-at-once) shows them.

**Totals** (`DynAggregateBuilder`, from `DynQuerySet::values(&[..])` or
`aggregate()`):

| Method | Default | What it does |
|---|---|---|
| `annotate(alias, total)` | at least one is needed | Add a total from `rustango_dynmodels::aggregates`. The alias is a plain name of at most 63 bytes. |
| `group_by(col)` | none | Group by one more column. |
| `having(alias, op, value)` | none | Keep the groups whose total matches. |
| `order_by(&[(name, desc)])` | any order | Order by aliases and group columns. |
| `limit(n)`, `offset(n)` | all | Which result rows. |
| `fetch(&pool)`, `fetch_on(exec)` | | Run it: one map per result row. |
| `compile()` | | The query, not run. Its totals have internal names. |

**`DynView`** (built with `DynView::new(&model, &fields)`):

| Method | Default | What it does |
|---|---|---|
| `filter_fields`, `search_fields`, `ordering_fields` | none | Query-string filters, `?search=`, `?ordering=`. |
| `filter_json_paths(&[(path, JsonAs)])` | none | JSON key paths open to the query string. |
| `permissions(ViewSetPerms)` | `{table}.view` / `add` / `change` / `delete` | Codenames per action. |
| `read_only()` | writes allowed | GET only. |
| `public_reads()` | reads need `view` | Reads with no codename. A view with no codename on an action fails to mount (`Undecided`) unless it is `read_only()` with `public_reads()`. |
| `owned_by(OwnedBy)` | none | Scope rows to their owner (`tenancy`). |
| `customize(\|t\| ..)` | | Pages, order and more, see the next table. |
| `with_version(n)` | `0` | A new version remounts the view. |

**`DynView::customize(|t| ..)`** (`t` is a `DynTuning`):

| Method | Default | What it does |
|---|---|---|
| `page_size(n)`, `max_page_size(n)` | 20, 100 | Rows per page, and the most a client may ask for. |
| `max_offset(n)` | 10 000 | The deepest row `?page=` may skip to. Deeper answers 400. `0` means no limit. |
| `count(false)` | `true` | Do not count the table for each list. `count` is then `null`. |
| `limit_offset_pagination()` | page numbers | `?limit=&offset=` in place of `?page=`. |
| `cursor_pagination(field)`, `cursor_pagination_desc(field)` | page numbers | `?cursor=` pages, for big tables. `field` must be NOT NULL, and the view must serve it and the primary key. |
| `ordering(&[(field, desc)])` | the primary key | The order when the request names none. |
| `throttle(ViewSetThrottle)`, `throttle_all(max, seconds)` | no limit | Requests per signed-in user (else per IP), tenant, table and action. Counted in the shared cache when the app has one, so all servers share one limit; else in each process. With a shared cache, two routers over the same table name share one limit. Too many answer 429. |
| `without(WriteAction)` | all writes | No route for this action: it answers 405. |
| `max_bulk_create(n)` | 1000 | Most rows in one `POST` of a list. More answer 413. |
| `filter_backend(filter)` | none | Your own row rule: other rows answer 404. It adds to `owned_by`. A `POST`, `PUT` or `PATCH` that would leave a row outside the rule answers 403 and saves nothing. Return the rule even with no query parameters: writes are checked without them. |

**`DynRouter`**: `new(resolver)`, `access(DynAccess)` (default `Codenames`; `SignedIn`, `Public`), `cache_cap(n)` (default 1024 views, least
recently used goes), `invalidate(&pool, table)`, `router(prefix, pool)`,
`tenant_router(prefix)`. A missing table is remembered for 5 seconds.
Your own `DynResolve` may give each caller another view, for example fewer
columns. `cached` is then maybe the view of another caller: take only
`cached.model()` from it (no catalog read) and build the view anew. The router
keeps up to 8 different views per table. A view with `customize` counts as new each time
you build it, so keep such views in your resolver and return clones.
`DynTables::allow`, `all_columns` (every non-credential column, new ones too)
and `view(hook)`; `DynSpecs::new::<S>(prefix)`, `options(..)` and `view(hook)`.
`DynSpecSource` reads the fields `name`, `spec` and `version`; override
`NAME_FIELD`, `SPEC_FIELD` or `VERSION_FIELD` for other names, and set
`LABEL_FIELD` (default `None`) to the text field with the name people read.

**`Console`** (feature `console`): `new(prefix)`, `with_rules(TableRules)`, `install()` (once per
process), and `sync_permissions(&pool)` (feature `tenancy`), which lists the four
codenames of every table in `rustango_permissions`. You may call it again.

**Errors** (`DynModelError`, `#[non_exhaustive]`):

| Variant | When |
|---|---|
| `InvalidName` | A table, column, alias or prefix that is not a plain identifier, or a column with `__`. |
| `NotFound` | No such table on this pool. |
| `RegisteredTable` / `ReservedTable` | A table a derived model owns, or a framework (`rustango_*`, `__rustango_*`), temporary, junction or SQLite table. |
| `UnsupportedType` | A column type no field type carries; `skip` it. |
| `NoSinglePrimaryKey` | A call by key, a view or a spec on a table without a single key column. |
| `SpecMismatch { column, why }` | A spec column or an option that disagrees with the live column (`why` is a `SpecMismatchKind`: `Missing`, `Duplicate`, `Type`, `Nullable`, `PrimaryKey`, `MaxLength`, `Spec`, `SoftDelete`, `KeyType`). |
| `UnknownField` | A field the model does not have. |
| `InternLimit` | The 16 MiB budget for new shapes is spent. |
| `TenantLimit` | One tenant has its share of that budget. Its known shapes and the other tenants go on; a restart makes room. |
| `NotFilterable` | A plain filter, order or group on a JSON, binary or PostgreSQL-only column, or a total that does not take the column's type, such as `sum` of text. |
| `Totals { why }` | Totals that cannot be built (`why` is a `TotalsError`): `NoGroupColumn` (`values(&[])`), `NoTotal` (no `annotate`), `DuplicateName`, `UnknownOrderKey`, `UnknownAlias`, `Having` (the operator or value does not fit the total). |
| `WrongTarget` | The pool is not the one the model was read from. |
| `UntaggedTenantPool` | A schema-mode tenant pool that does not name its schema. |
| `CredentialField` | A view, write, filter or total that names a credential column. |
| `SharedSchemaWrite` | A writable model in a shared schema alias. |
| `JsonPath` | A bad JSON key path. |
| `Cursor` | A column a view cannot page by with a cursor. |
| `Undecided` | A view with an action that has no codename and is not public. |
| `ConsoleInstalled` | A second `Console::install` in one process. |
| `SearchOnDelete` | `update` or `delete` on a query set that uses `search`. |
| `BrokenRule { columns, why }` | The values break a check of the table. |
| `MissingRule { rule }` | The spec has a check that the live table does not have. |
| `StillReferenced` | A delete of a row that other rows point to. |
| `Row { row, why }` | One of many rows is wrong. `row` is its number, from 1. |
| `NotUnique`, `Deleted` | A call by a unique key without a unique index, or with the key of a deleted row. |
| `NoSoftDelete` | `restore` or `force_delete` on a table without soft delete. |
| `Join` | A join that follows no foreign key, or a column of a table that is not joined. |
| `InvalidSpec`, `Prefix`, `NoTarget`, `Exists`, `Busy`, `Limit`, `HalfDone`, `WouldLoseData`, `StillUsed`, `Drifted`, `Stale`, `UnknownFormat`, `Ddl`, `TooSlow` | Making or changing a table: see [What went wrong](data-warehouse.md#what-went-wrong). |
| `ReadOnly` | A write to a view or a summary table: its rows come from a query. |
| `Catalog`, `Form`, `SchemaAlias`, `Query`, `Exec` | The catalog read, a write value, the alias map, the query or the SQL failed. |

Over REST, a refused or unknown table is the same 404 as a path nothing
serves, and a cell that does not decode is a 500 (a 503 while the table changes), both in the app's
[error format](api-conventions.md#one-error-format). With `?` in your own handler an error gives
[the same answer](data-warehouse.md#what-went-wrong) as `DynRouter`.

**Backends.**

- PostgreSQL: schema-mode tenants; `timestamp` reads as UTC and is read-only;
  enums, domains and `inet` are unsupported.
- MySQL: database-mode tenants; unsigned integers read in the next wider
  signed type; `SET` is unsupported.
- SQLite: an untyped column is unsupported; schema aliases are refused.
