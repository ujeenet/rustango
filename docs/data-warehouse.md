# Build a data warehouse

A **data warehouse** is a set of tables that people make to answer questions. Which customers bought the most? How much
did we sell last week? The tables change often, because the questions change often.

With rustango your users can make these tables while the app runs. Nobody writes SQL, and nobody waits for a release.
Each table is a real table in the database, with real relations, indexes and rules.

A picture: your models are the walls of the house. You draw them once, and moving them takes a plan. The tables on this
page are the shelves. Anyone with a key puts up a new one on Tuesday.

You need the [add-on crate](addon-crates.md) `rustango-dynmodels`, with its feature `tables`.

> **New to a term here?** *tenant*, *migration*, *foreign key* — see the [glossary](glossary.md).

## Table of contents

- [Four words first](#four-words-first)
- [When to use it, and when not](#when-to-use-it-and-when-not)
- [Set it up](#set-it-up)
- [In the admin: click a table together](#in-the-admin-click-a-table-together)
- [Who sees what](#who-sees-what)
- [Make a table](#make-a-table)
- [Link two tables](#link-two-tables)
- [Many to many](#many-to-many)
- [Indexes and rules](#indexes-and-rules)
- [Change a table safely](#change-a-table-safely)
- [Who changed what](#who-changed-what)
- [Several tenants](#several-tenants)
- [A REST API for the tables](#a-rest-api-for-the-tables)
- [What went wrong](#what-went-wrong)
- [Types in each database](#types-in-each-database)
- [Limits](#limits)
- [Backups and `manage` commands](#backups-and-manage-commands)

## Four words first

- **Spec**: the description of a table. Its name, its columns, its rules. It is data, so you can save it or send it as
  JSON.
- **Editor** (`TableEditor`): the one thing that makes and changes tables. It checks the spec, asks the database to do
  the work, and writes down what happened.
- **Prefix**: the first letters of every table made this way, such as `ud_`. It keeps your users away from your own
  tables.
- **Tenant**: one customer of your app, with their own data. An app without tenants has just one database, and everything
  here works there too.

## When to use it, and when not

| You want | Use |
|---|---|
| Tables your users design while the app runs | This page |
| A table you know when you write the code | A normal [model](models.md) with a [migration](migrations-v2.md) |
| To read a table that another program made | [Runtime models](runtime-models.md#reflect-a-table) |

## Set it up

**1. Add the crate.** Name your database, and the feature `tables`:

```toml
[dependencies]
rustango = { version = "0.99", features = ["batteries", "postgres"] }
rustango-dynmodels = { version = "0.1", features = ["postgres", "tenancy", "tables"] }
```

**2. Make its two own tables.** `dyn_table` holds the specs, and `dyn_change` holds the history. The first command
copies the crate's migrations into your project. The second one runs them, also for each tenant:

```bash
cargo run -- dynmodels sync
cargo run -- dbmigrate apply
```

On MariaDB the first command writes no files. Run `makemigrations` and then `migrate` there.

**3. Choose the rules** once, in your code:

```rust
use rustango_dynmodels::{DynModelError, TableEditor, TableRules};
use rustango::sql::Pool;

pub fn table_rules() -> Result<TableRules, DynModelError> {
    // Every table your users make is named `ud_…`. One tenant may have 50.
    Ok(TableRules::new("ud_")?.max_tables(50))
}

/// For an app with one database. `by` is the name that goes into the history.
pub fn editor(pool: &Pool, user: &str) -> Result<TableEditor, DynModelError> {
    Ok(TableEditor::new(&table_rules()?, pool)?.by(user))
}
```

> **Check the user first.** The editor does not ask who is calling. Making tables is for people you trust, so test their
> rights before you call it.

## In the admin: click a table together

Your users do not write code. They open the admin and press buttons. The part that draws these pages is called the
**console**. Turn it on with the feature `console`:

```toml
rustango-dynmodels = { version = "0.1", features = ["postgres", "tenancy", "console"] }
```

Then install it once, before the server starts:

```rust
use rustango_dynmodels::{Console, DynModelError};

pub fn turn_the_pages_on() -> Result<(), DynModelError> {
    // Every table made on these pages is named `ud_…`.
    Console::new("ud_")?.install()
}
```

Use `Console::with_rules(table_rules()?)` to give it your own limits. That is all. Now the admin has the page **Tables**,
under the heading **Data** in the side menu.

### Make a table and add a row

1. Open **Tables** and press **New table**.
2. Give it a name, such as Parts.
3. Fill in one line for each column: a name and a type. You do not make the key, the table gets its `id` by itself.
4. For a link to another table, choose the type "Link to a table". Then choose the table.
5. Look at **Who may see and edit this**. Nobody else sees the table until you say so.
6. Press **Create table**.

[![The New table form with three columns and the choice who may see the table](img/warehouse-new-light.png)](img/warehouse-new-light.png)

The admin also has a dark mode:

[![The same form in dark mode](img/warehouse-new-dark.png)](img/warehouse-new-dark.png)

The page of your new table opens. It is a real table now. Press **Add row**, fill in the form and press **Save**. Did you
make a link? Then the form shows a list with the rows of the other table, by name. You never type a number.

[![The page of a table: columns, who may see it, indexes, rules and history](img/warehouse-table-light.png)](img/warehouse-table-light.png)

[![The page of a table in dark mode](img/warehouse-table-dark.png)](img/warehouse-table-dark.png)

### Change it later

Everything is on the page of the table:

| You want to | Press | Good to know |
|---|---|---|
| Add a column | **Add a column** | Are there rows already? Then a required column needs a default. |
| Change or rename a column | **Change** in its line | A shorter text can cut data. The page asks you first. |
| Drop a column | **Change**, then **Drop the column…** | Its data goes from every row. |
| Find rows faster | **Add an index** | Choose the columns you search by. |
| Keep wrong rows out | **Add a rule** | Such as: `price` is at least 0. |
| Give the table another name | **Rename** | The rows, the rights and the history come along. |
| Say who may open it | **Who may see and edit this** | One choice for each role. |
| Drop the table | **Drop the table…** | You see what goes: the rows, the rights. A table that is still used stays. |
| See who did what | Look at **History** | The newest change is at the top. |

On the page **Tables** there is one more button, **Link two tables**. Use it for [many to many](#many-to-many).

**"Not finished"?** The database stopped in the middle of a change. Open the table and press **Try again**. Or press
**Go back**, and the table is as it was before.

**"Someone else changed this table"?** A colleague was faster. Look at the table again, then repeat your change. Nothing
of theirs is lost.

### A login for the pages

These are the rights a person needs. Give them to a role, on the [permission pages](auth-backends.md#permissions-require_perm):

| Right | What it opens |
|---|---|
| `dyn_table.view` | The page **Tables**. It lists only the tables this person may see. |
| `dyn_table.add` | **New table**. Who makes a table gets all four rights on it. |
| `dyn_table.change` | Columns, indexes, rules, names, and who may see the table. |
| `dyn_table.delete` | **Drop the table…**, together with `ud_parts.delete`. |
| `ud_parts.view`, `.add`, `.change`, `.delete` | The rows of the table `ud_parts`. |

The choice **Who may see and edit this** writes the last line for you. You can only share what you may do yourself. Later
changes for a role you are in are made by a superuser, so nobody gives rights to themselves. The choices are saved all
together or not at all. With more than 200 roles, the page shows 200 at a time, with a link to the next ones.

**A link to a table you may not see** is closed: the form says why, and an edit keeps what is stored. If every row needs
that link, you cannot add a row. Ask for the right to see the other table.

**Tables made by your code** are on the page too. Their rights must be put on the permission pages once:

```rust
use rustango::sql::Pool;
use rustango::tenancy::TenancyError;
use rustango_dynmodels::Console;

/// After your code made tables, with the pool of the tenant. Safe to repeat.
pub async fn list_the_rights(console: &Console, pool: &Pool) -> Result<(), TenancyError> {
    console.sync_permissions(pool).await
}
```

**A column with a secret**, such as a password, is on none of these pages. Nobody can see it or write it there.

### Try it

This program starts an admin on your computer, with a new, empty database:

```bash
cd crates/rustango-dynmodels
cargo run --example console --features sqlite,admin-staff
```

Open <http://127.0.0.1:8098/admin/dyn_table> and sign in as `anna`. She may do everything. Make a table and give the role
"Stock team" the choice "See the rows". Then sign in as `bob` in a private window: he is in that role. The password of
both is `try-the-console`.

## Who sees what

Think of an app with three customers: acme, globex and initech. Each is a [tenant](tenancy.md). At acme somebody makes the
table Parts, and shares it with the role "Stock team" as "See the rows".

| Who | The page Tables | The rows of Parts |
|---|---|---|
| The person who made it, at acme | Sees Parts | Sees, adds, changes and deletes them |
| A superuser of acme | Sees every table of acme | Everything |
| The Stock team of acme | Sees Parts | Only looks |
| Others at acme | Parts is not on the list | "Not found", as if there were no such table |
| Everybody at globex and initech | Not there | Not there. They may make their own Parts, with other columns |

[![The same page for a person in the Stock team: no button to change or drop](img/warehouse-reader-light.png)](img/warehouse-reader-light.png)

A link respects this too. Orders may link to Parts, and somebody may see Orders but not Parts. Then the list shows the
plain number, and not the name of the part.

## Make a table

A table needs a name, a key and some columns. The **key** is the column that tells two rows apart. `DynColumn::id` gives
you the usual one: a number that the database counts up.

```rust
use rustango_dynmodels::{DynColumn, DynIdent, DynModelError, DynModelSpec};
use rustango_dynmodels::{DynTable, DynType, TableEditor};

pub async fn make_customers(tables: &TableEditor) -> Result<DynTable, DynModelError> {
    let spec = DynModelSpec::new(
        DynIdent::new("ud_customers")?,
        vec![
            DynColumn::id(DynIdent::column("id")?),
            DynColumn::new(DynIdent::column("name")?, DynType::String).max_length(100),
            DynColumn::new(DynIdent::column("email")?, DynType::String).max_length(200).unique(),
            DynColumn::new(DynIdent::column("city")?, DynType::String).max_length(80).nullable(),
            DynColumn::new(DynIdent::column("joined")?, DynType::DateTime).default_now(),
        ],
    );
    // The second text is the name for people.
    tables.create(&spec, "Customers").await
}
```

When `create` returns `Ok`, the table exists. When it returns an error, there is no table and nothing was saved. There is
no state in between that you must clean up on PostgreSQL and SQLite. MySQL is the special one, see
[a half-done change](#a-half-done-change).

Now add some rows. A row goes in and comes out as JSON:

```rust
use rustango_dynmodels::{DynModelError, DynRow, ReflectOptions, TableEditor};
use serde_json::json;

pub async fn first_customers(tables: &TableEditor) -> Result<Vec<DynRow>, DynModelError> {
    let customers = tables.model("ud_customers", ReflectOptions::default()).await?;
    for (name, city) in [("Ada", "London"), ("Grace", "New York")] {
        let email = format!("{}@example.com", name.to_lowercase());
        let row = json!({"name": name, "email": email, "city": city});
        customers.insert(row.as_object().unwrap(), tables.pool()).await?;
    }
    customers.objects().order_by_asc("name").fetch(tables.pool()).await
}
```

Everything else you can do with rows is in [Runtime models](runtime-models.md#query-and-write): filters, totals, updates
and deletes.

**Is your value a text from a form or a CSV file?** `value_from_text` turns it into the right type for the column, and
refuses `"abc"` for a number:

```rust
use rustango_dynmodels::{DynModel, DynModelError};
use serde_json::{Map, Value};

/// One line of a CSV file as a row. `header` holds the column names.
pub fn csv_row(
    model: &DynModel,
    header: &[&str],
    line: &[&str],
) -> Result<Map<String, Value>, DynModelError> {
    let cells = header.iter().zip(line);
    cells
        .map(|(column, text)| Ok(((*column).to_owned(), model.value_from_text(column, text)?)))
        .collect()
}
```

**What happens when you press Create?**

```text
  You: create(spec)
        |
        v
  1. Check the spec                 a bad name, no key, a type that does not fit?
        |                           -> an error in plain words, the database is not touched
        v
  2. Take the lock                  a migration or another change is running?
        |                           -> Busy, try again
        v
  3. Look at the database           is the name taken? is the limit reached?
        |                           -> Exists, or Limit
        v
  4. Write "pending" in dyn_table   now a crash cannot be missed
        |
        v
  5. Make the table                 with its relations, indexes and rules
        |
        v
  6. Read it back and compare       is the table really what you asked for?
        |
        v
  7. Write "ready" and the history  only now the table is served
```

On PostgreSQL and SQLite steps 4 to 7 happen together, or not at all.

## Link two tables

An order belongs to a customer. So the table of orders has a column that points to a customer: a **relation**. You also
say what happens to the orders when the customer is deleted:

| `DynOnDelete` | When the customer is deleted |
|---|---|
| `Restrict` | It is refused while there are orders. |
| `Cascade` | The orders are deleted too. |
| `SetNull` | The orders stay, and their customer is empty. The column must be `nullable()`. |

```rust
use rustango_dynmodels::{DynColumn, DynIdent, DynModelError, DynModelSpec};
use rustango_dynmodels::{DynOnDelete, DynTable, DynType, TableEditor};

pub async fn make_orders(tables: &TableEditor) -> Result<DynTable, DynModelError> {
    // The type of the column is the type of the other table's key.
    let customer = DynColumn::new(DynIdent::column("customer_id")?, DynType::I64)
        .references(DynIdent::new("ud_customers")?, DynOnDelete::Restrict);
    let status = DynColumn::new(DynIdent::column("status")?, DynType::String)
        .max_length(10)
        .choices(vec!["open".to_owned(), "paid".to_owned()])
        .default("open");
    let total = DynColumn::new(DynIdent::column("total")?, DynType::Decimal).decimal(12, 2);
    let id = DynColumn::id(DynIdent::column("id")?);
    let spec = DynModelSpec::new(
        DynIdent::new("ud_orders")?,
        vec![id, customer, status, total],
    );
    tables.create(&spec, "Orders").await
}
```

The database guards the relation. An order for a customer who does not exist is refused.

**One to one?** Add `.unique()` to the column. Then each customer has at most one row there, such as one address card.

A relation points only to another table made this way, not to one of your models.

## Many to many

An order has many products, and a product is in many orders. This needs a third table with one row for each pair. One call
makes it:

```rust
use rustango_dynmodels::{DynColumn, DynIdent, DynModelError, DynModelSpec, DynType, TableEditor};

pub async fn link_products(tables: &TableEditor) -> Result<(), DynModelError> {
    let products = DynIdent::new("ud_products")?;
    let name = DynColumn::new(DynIdent::column("name")?, DynType::String).max_length(100);
    let id = DynColumn::id(DynIdent::column("id")?);
    tables.create(&DynModelSpec::new(products.clone(), vec![id, name]), "Products").await?;

    let link = DynIdent::new("ud_order_products")?;
    tables.create_link(&link, &DynIdent::new("ud_orders")?, &products).await?;
    Ok(())
}
```

The link table has the columns `id`, `orders_id` and `products_id`. It is a normal table: you may add a column, such as
the quantity. The same pair cannot be there twice, and a link goes away when its order or its product does.

## Indexes and rules

An **index** is like the index of a book: the database finds rows without reading every page. Add one for the columns
you filter by. A **check** is a rule that every row must follow. The database tests it, whoever writes the row.

```rust
use rustango_dynmodels::{DynCheck, DynExpr, DynIdent, DynIndex};
use rustango_dynmodels::{DynModelError, DynOp, DynTable, TableEditor};

pub async fn faster_and_safer(tables: &TableEditor) -> Result<DynTable, DynModelError> {
    let orders = DynIdent::new("ud_orders")?;
    let by_status = DynIndex::new(
        DynIdent::new("ud_orders_status")?,
        vec![DynIdent::column("status")?, DynIdent::column("customer_id")?],
    );
    tables.add_index(&orders, by_status).await?;

    // No order below zero. Take the spec, change it, give both to `apply`.
    let old = tables.get("ud_orders").await?.table_spec()?;
    let total = DynExpr::column(DynIdent::column("total")?);
    let not_negative = total.compare(DynOp::Gte, DynExpr::value(0_i64));
    let new = old.clone().check(DynCheck::new(DynIdent::new("ud_orders_total")?, not_negative));
    tables.apply(&old, &new, rustango_dynmodels::DataLoss::Refuse).await
}
```

An index can also be `unique()`. PostgreSQL has more: `method(DynIndexMethod::Gin)` for JSON columns, `Hash`, `Brin`, and
`include(..)`. `only(condition)` builds an index over a part of the rows, on PostgreSQL and SQLite.

## Change a table safely

Tables change, and the rows in them should live through it. Each change has its own call:

| You want to | Call |
|---|---|
| Add a column | `add_column` |
| Give a column another type, length, default or choices | `change_column` |
| Drop a column | `drop_column` |
| Rename a column or a table | `rename_column`, `rename_table` |
| Add or drop an index | `add_index`, `drop_index` |
| Make several changes in one go | `apply(&old, &new, ..)` |
| Look at the steps before you do them | `plan(&old, &new)` |
| Change the name for people | `set_label` |
| Drop the table | `drop_table` |

```rust
use rustango_dynmodels::{DataLoss, DynColumn, DynIdent, DynModelError, DynType, TableEditor};

pub async fn change_customers(tables: &TableEditor) -> Result<(), DynModelError> {
    let customers = DynIdent::new("ud_customers")?;

    // There are rows, so the new column needs a default, or must be `nullable()`.
    let points = DynColumn::new(DynIdent::column("points")?, DynType::I64).default(0_i64);
    tables.add_column(&customers, points).await?;

    // A rename keeps the data. Dropping and adding a column does not.
    let (city, town) = (DynIdent::column("city")?, DynIdent::column("town")?);
    tables.rename_column(&customers, &city, &town).await?;

    // This would delete data, so the editor asks: are you sure?
    let sure = tables.drop_column(&customers, &town, DataLoss::Refuse).await;
    assert!(matches!(sure, Err(DynModelError::WouldLoseData { .. })));

    // The user said yes.
    tables.drop_column(&customers, &town, DataLoss::Allow).await?;
    Ok(())
}
```

**Four things keep you safe:**

- **No silent loss.** A change that may lose data is refused until you pass `DataLoss::Allow`. Show the user the steps
  in the error, and pass it only after they agree.
- **No lost update.** `apply` takes the spec you read. Did a colleague change the table in the meantime? Then you get
  `Stale`, and their change stays.
- **Nothing in use disappears.** A table that another one points to, or that a view reads, is not dropped.
- **No surprise from outside.** Did somebody change the table by hand, with a database tool? Then you get `Drifted`, and
  the editor does not touch it.

**Rights follow the table.** People hold rights such as `ud_customers.view`. Drop the table, and those rights are deleted
with it, in the same step. So a new table with the old name starts closed. Rename the table, and the rights get the new
name. Does your app keep rights in its own tables, with a [permission source](auth-backends.md)? The editor cannot delete
those. So it does not use a dropped name again, and you get `NameUsedBefore`.

After a change, call `tables.model(..)` again. An old model still has the old columns.

## Who changed what

Each finished change is one row in the history: who, when, the spec before and the spec after. The history of a table
stays when the table is dropped.

```rust
use rustango_dynmodels::{DynModelError, TableEditor};

pub async fn story(tables: &TableEditor) -> Result<Vec<String>, DynModelError> {
    let changes = tables.history("ud_customers", 20).await?; // the newest first
    Ok(changes.iter().map(|c| format!("{} at {}", c.who, c.at)).collect())
}
```

## Several tenants

Each tenant has its own tables, its own specs and its own history. Two tenants can both have a `ud_customers`, with
different columns, and never see each other's.

```rust
use axum::http::request::Parts;
use rustango_dynmodels::{DynModelError, TableEditor, TableRules};
use rustango::sql::Pool;

/// In a handler: the tables of the tenant the request is for.
pub async fn in_a_request(
    rules: &TableRules,
    parts: &Parts,
    user: &str,
) -> Result<TableEditor, axum::response::Response> {
    Ok(TableEditor::for_request(rules, parts).await?.by(user))
}

/// In a job: `pool` is the `pool()` of its `JobTenant`.
pub fn in_a_job(rules: &TableRules, pool: &Pool) -> Result<TableEditor, DynModelError> {
    Ok(TableEditor::new(rules, pool)?.by("nightly import"))
}
```

There is also `TableEditor::for_tenant(&rules, &pools, &org)`, for code that has the server's tenant pools.

A tenant that is a **schema** in a shared PostgreSQL database logs in with a login that may not change tables. In a
request the editor uses the right login for you. A job has only the tenant's own login, so there you get `NoTarget`:
a job can fill the tables of such a tenant, but not change them. A tenant with its own database has no such limit.

## A REST API for the tables

`DynTable` can feed a [`DynRouter`](runtime-models.md#rest-endpoints). Every table that is ready gets its endpoints, and a
new one is there within seconds:

```rust
use std::sync::Arc;

use rustango::tenancy::auth_backends::{ApiKeyBackend, AuthBackend, ModelBackend};
use rustango::tenancy::RouterAuthExt;
use rustango_dynmodels::{DynModelError, DynRouter, DynSpecs, DynTable};

pub fn warehouse_api() -> Result<axum::Router, DynModelError> {
    // Who is calling? A name and password, or an API key.
    let logins: Vec<Arc<dyn AuthBackend>> = vec![Arc::new(ModelBackend), Arc::new(ApiKeyBackend)];
    // GET /api/tables/ud_customers, with the permission `ud_customers.view`.
    let specs = DynSpecs::new::<DynTable>("ud_")?;
    Ok(DynRouter::new(specs).tenant_router("/api/tables").require_auth(logins))
}
```

Do not forget `.require_auth(..)`. It finds out who is calling. Without it nobody is signed in, so every answer is a
refusal.

A table whose last change is not finished answers 503 until you finish it.

## What went wrong

Every error is a `DynModelError` with its own name, so your code can tell them apart. Its text is made for people: you
can show it.

| Error | What it means | What to do |
|---|---|---|
| `InvalidSpec` | The spec cannot be a table. The text says which part: no columns, no key, two columns with one name, a default that does not fit. | Correct that part. Nothing was made. |
| `InvalidName` | A name with a space, a capital letter in the prefix, a quote or another sign. | Use `a` to `z`, `0` to `9` and `_`. |
| `Prefix` | The table's name does not start with your prefix. | Call it `ud_orders`, not `orders`. |
| `Exists` | A table, view or index has this name. | Choose another name, or change the table that is there. |
| `NameUsedBefore` | A dropped table had this name, and your app's own permission source may still give rights to it. | Choose another name. |
| `Limit` | Too many tables, or too many changes in 24 hours. | Drop a table you do not need, wait, or raise the limit in `TableRules`. |
| `Busy` | A migration, another change or a long query holds the table. | Try again in a moment. |
| `WouldLoseData` | The change drops or shortens data. `steps` says where. | Ask the user. Then call again with `DataLoss::Allow`. |
| `StillUsed` | A table, a view, an index or a check uses it. `by` says which. | Change or drop those first. |
| `Stale` | Somebody changed the table after you read it. | Read it again, and look if your change still makes sense. |
| `Drifted` | Somebody changed the table outside of the editor. | Put it back by hand. The text says what differs. |
| `HalfDone` | A change stopped in the middle. | `resume` or `undo`, see below. |
| `Ddl` | The database refused the change, for example a new `unique` column with equal rows. The text has its reason. | Correct the rows or the spec. |
| `NoTarget` | This login may not change tables. | See [Several tenants](#several-tenants). |
| `UnknownFormat` | A newer version of the crate wrote this row. | Update the app on this server. |
| `NotFound` | There is no such table. | Look at `list()`. |

### A half-done change

MySQL and MariaDB save each step at once. Pull the plug between two steps, and one of them is done and the other is not.
The editor wrote down what it wanted to do, so it can go on:

```rust
use rustango_dynmodels::{DynIdent, DynModelError, DynState, TableEditor};

pub async fn finish_all(tables: &TableEditor) -> Result<(), DynModelError> {
    for table in tables.list().await? {
        if table.state == DynState::Pending {
            // Or `undo`, to go back. A dropped column comes back empty.
            tables.resume(&DynIdent::new(table.name)?).await?;
        }
    }
    Ok(())
}
```

Both look at the real table first and do only the steps that are missing. You can call them twice.

## Types in each database

| `DynType` | In JSON | PostgreSQL | MySQL, MariaDB | SQLite |
|---|---|---|---|---|
| `I16`, `I32`, `I64` | `i16`, `i32`, `i64` | `SMALLINT`, `INTEGER`, `BIGINT` | `SMALLINT`, `INT`, `BIGINT` | `INTEGER` |
| `F32`, `F64` | `f32`, `f64` | `REAL`, `DOUBLE PRECISION` | `FLOAT`, `DOUBLE` | `REAL` |
| `Decimal` | `decimal` | `NUMERIC(12, 2)` | `DECIMAL(12, 2)` | `NUMERIC` |
| `Bool` | `bool` | `BOOLEAN` | `TINYINT(1)` | `INTEGER` |
| `String` with a length | `string` | `VARCHAR(100)` | `VARCHAR(100)` | `TEXT` |
| `String` without one | `string` | `TEXT` | `LONGTEXT` | `TEXT` |
| `Date`, `Time` | `date`, `time` | `DATE`, `TIME` | `DATE`, `TIME(6)` | `TEXT` |
| `DateTime` | `date_time` | `TIMESTAMPTZ` | `DATETIME(6)` | `TEXT` |
| `Uuid` | `uuid` | `UUID` | `CHAR(36)` | `TEXT` |
| `Json` | `json` | `JSONB` | `JSON` | `TEXT` |
| `Binary` | `binary` | `BYTEA` | `LONGBLOB` | `BLOB` |

**Money?** Take `Decimal`. A `F64` turns 0.10 + 0.20 into 0.30000000000000004, and your accountant will call you.

SQLite does not know the length of a text. The editor's own models still check it, because they read the spec. A model
from `DynModel::reflect` sees only the database, so there the length is not checked on SQLite.

What each database cannot do:

| | PostgreSQL | MySQL, MariaDB | SQLite |
|---|---|---|---|
| Whole change or nothing | yes | step by step, with `resume` and `undo` | yes |
| An index over a part of the rows (`only`) | yes | no | yes |
| `Gin`, `Hash`, `Brin`, `include` | yes | no | no |
| A backslash in a default or a rule | yes | no | yes |
| A UUID as the key | yes | yes | no |

## Limits

- One table has at most 50 columns, 20 indexes and 20 checks. Names have at most 63 letters.
- One tenant has at most 200 tables and makes at most 500 changes in 24 hours. `TableRules` changes both.
- Every new shape of a table takes a little memory in each server until it restarts. The limit of changes keeps that
  small.
- A column can become longer, or a bigger number. It cannot turn from text into a number: add a new column for that.
- The key of a table does not change, and a relation does not move to another table.
- Not there yet: calculated columns, indexes that sort down (`desc`) and `gist` indexes. The spec has a place for them,
  and the editor refuses them with a clear text.
- A trigger you wrote by hand is not looked at. If it names a column you drop, it breaks.
- `choices` are checked by forms, REST and the runtime model. A program that writes to the database by itself can store
  another text. Use a check to stop that too.

## Backups and `manage` commands

- Back up the database as you always do. The tables, the specs and the history are all in it.
- `manage dumpdata` and `loaddata` leave `dyn_table` and `dyn_change` out. A spec without its table would promise
  something that is not there.
- `manage flush` does not empty them, for the same reason.
- `makemigrations` and `dbmigrate make` do not see the tables your users made. They will never write a migration that
  drops one.

## Try the examples

Each one is a small program that makes a SQLite file, so you need no server:

```bash
cd crates/rustango-dynmodels
cargo run --example create_table --features sqlite,tables
cargo run --example link_tables --features sqlite,tables
cargo run --example change_table --features sqlite,tables
cargo run --example console --features sqlite,admin-staff
```

[Read their code](https://github.com/ujeenet/rustango/tree/main/crates/rustango-dynmodels/examples).
