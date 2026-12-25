# Runtime tables (data warehouse)

Runtime tables are real database tables that your users make and change while the app runs: columns, relations, indexes and rules, with a history. Cargo feature: `tables` of the add-on crate `rustango-dynmodels`; other names: data warehouse, triggers, row history, views, summary tables, custom tables, table builder, DDL API, create table at run time.

## When to use

- Use it when users create, change or drop tables. Don't write `CREATE TABLE` or `ALTER TABLE` yourself.
- Don't use it for a table you know when you write the code: that is a [model](models.md) with a [migration](migrations.md). To read and write the rows, or to use a table of another program: [dynamic models](dynamic-models.md).

## Cargo feature

```toml
rustango-dynmodels = { version = "0.1", features = ["postgres", "tenancy", "tables"] }
```

Then run `manage dynmodels sync` and `manage dbmigrate apply` once: they make the tables of the crate.

## Example

```rust,no_run
use rustango::sql::Pool;
use rustango_dynmodels::{
    DataLoss, DynColumn, DynIdent, DynModelSpec, DynOnDelete, DynType, ReflectOptions, TableEditor, TableRules,
};

async fn warehouse(pool: &Pool) -> Result<(), Box<dyn std::error::Error>> {
    // Every table a user makes is named `ud_…`.
    let tables = TableEditor::new(&TableRules::new("ud_")?, pool)?.by("anna");

    let customers = DynIdent::new("ud_customers")?;
    let name = DynColumn::new(DynIdent::column("name")?, DynType::String).max_length(100);
    let id = DynColumn::id(DynIdent::column("id")?);
    tables.create(&DynModelSpec::new(customers.clone(), vec![id.clone(), name]), "Customers").await?;

    // A relation: the type is the type of the other table's key.
    let owner = DynColumn::new(DynIdent::column("customer_id")?, DynType::I64)
        .references(customers.clone(), DynOnDelete::Restrict);
    tables.create(&DynModelSpec::new(DynIdent::new("ud_orders")?, vec![id, owner]), "Orders").await?;

    let model = tables.model("ud_customers", ReflectOptions::default()).await?;
    let row = serde_json::json!({"name": "Ada"});
    model.insert(row.as_object().unwrap(), pool).await?;

    // `Allow` only after the user agreed.
    tables.drop_column(&customers, &DynIdent::column("name")?, DataLoss::Allow).await?;
    Ok(())
}
```

## Options

- Where: `TableEditor::new(&rules, &pool)` (one database, or a job), `for_request(&rules, &parts)`, `for_tenant(&rules, &pools, &org)`.
- Changes: `create`, `create_link` (many to many), `add_column`, `change_column`, `rename_column`, `drop_column`, `add_index`, `drop_index`, `rename_table`, `drop_table`, `set_formula`; several at once with `plan` and `apply(&old, &new, loss)`.
- Columns: `.nullable()`, `.unique()`, `.default(..)`, `.default_now()`, `.decimal(12, 2)`, `.choices(..)`, `.validator("email")` (names as in a model's `validators`), `.references(..)`. Rules of a row: `DynCheck`. Soft delete: `spec.soft_delete(column)`; reads and views hide those rows, `with_deleted()` on the query or a `DynJoin` shows them.
- Calculated: `spec.calculated(name, DynExpr::parse("price * qty")?)?`. `+ - * / %`, `if(cond, a, b)`, `coalesce`, `round`, `greatest`, `concat`, `year`, `start_of_month` and more: `DynFunction::ALL`. Conditions: `DynCondition::parse("price > 0")`. With a name: `create_function(&DynFormula::new(margin, vec![DynArg::decimal(price, 10, 2), ..], DynExpr::parse("price - cost")?)?, "")`, then `functions().await?.parse("margin(price, cost) * qty")`; `change_function` changes every use.
- At each write, by the database: `set_touched(&table, Some(&column))` notes the time; `keep_old_rows(&table)` copies the old row to `{table}_old` (read-only, own right `{table}_old.view`), `forget_old_rows(&old, before)` deletes what is too old, `stop_keeping` ends it. Don't write triggers yourself.
- Joins: `orders.objects().join("customer_id", &customers).columns(&["id", "customer.name"]).filter("customer.city", "Rome")`; `left_join` keeps rows without one. Also in `values(&["customer.name"])`.
- One row, safe when two calls run at once: `get_or_create(&by, &defaults, pool)` and `update_or_create(&by, &values, pool)` give `(row, is_new)`; `by` needs a unique index. Many rows: `insert_many(&rows, pool)`, `insert_missing(&rows, &["email"], pool)` skips rows that are there, `upsert_many(&rows, &["email"], pool)`, `update_many(&rows, pool)` (each row has its key and its own values); all rows or none, in your transaction with `_on(.., &mut tx)`. One change for all: `objects().filter(..).update(&patch, pool)`. Take from stock, safe for two buyers at once: `objects().filter("id", id).where_(DynCondition::parse("stock >= 3")?).update(&[("stock", DynExpr::parse("stock - 3")?)], pool)` gives 1 when there was enough; `update_on(.., &mut tx)` in a transaction.
- Views: `tables.create_view(&name, &query, "Label", &DynReader::app())` with `DynQuerySpec::new(orders).join(DynJoin::new(customer, customer_id, customers)).show(name, DynExpr::parse("customer.name")?).total(sold, DynTotal::Sum, DynExpr::parse("total")?).only(..).having(..).order_by(sold, true).limit(10)`. `preview(&query, &reader)` gives 20 rows; `change_query` changes it. `DynReader::app()` is for queries your code wrote; for a person `DynReader::person().may_view(&specs.served("ud_orders", pool).await?)`, only for tables they may view (else `Forbidden`).
- Summary tables keep the answer: `create_summary(..)`, then `refresh(&name)`; `last_refresh(&name)` has its age and error. In a job or a schedule: `RefreshSummary::new("ud_totals")` (feature `jobs`).
- CSV: `CsvImport::new().columns(file)?` guesses columns, `.preview(&model, file, 20)?` checks, `.update_by(&["email"]).keep_good_rows().resume_as("upload-7").run(&model, file, pool).await?` imports (in a job too). `CsvExport::new().write(query, &mut out, pool).await?`.
- `TableRules`: `max_tables(200)`, `max_changes_per_day(500)`. `history(name, limit)` tells who changed what.
- Pages for people: feature `console`, once at start `Console::with_rules(rules)?.install()?`. At `/admin/dyn_table` they make, share, change and drop tables, views and summary tables, type formulas and questions, and export rows. The CSV import also needs `.storage(disk)`; imports and refreshes run in a worker after `.jobs(&queue).await` (the queue itself, wrap it later), before `install`, in the workers too. `.options(ReflectOptions::default().read_only(&["created_at"]))` hides or locks columns on all pages. A timetable for summary tables: feature `schedules`, `.schedules(&schedules)` with `.task::<RefreshSummary>()` in them.
- REST for all of them: `DynRouter::new(DynSpecs::new::<DynTable>("ud_")?)` with `.require_auth(..)`. Audit each row: `.options(ReflectOptions::default().audit_all())` on `DynSpecs` or `Console`.

## Errors

- `Formula`: the text does not read, `at` is the place. `InvalidSpec`, `Prefix`, `Exists`, `Limit`: nothing was made. `WouldLoseData`: ask, then pass `DataLoss::Allow`. `StillUsed`, `NameTaken`, `Breaks`: `by` names what uses it. `Row { row, why }`: the number of the first wrong row, from 1. `BrokenRule`: a `DynCheck` said no. `NotUnique`: add a unique index. In a handler use `?`: refused values are a 422, 400 or 409 like in `DynRouter`.
- `Busy`: try again; `e.table_changed()`: load the model again or answer 503. `Stale`: read the spec again. `HalfDone` (MySQL, MariaDB): call `resume` or `undo`. `Refreshed`: a refresh came during an export, start again. `HiddenColumn`: its question reads a column the console hides.

## Traps

- The editor does not check who calls it: test the user's rights first. The admin pages do; a table with your own rules for single rows (`ObjectPermission`, a queryset scope) has no import there, and no question reads it.
- After a change take a new model with `tables.model(..)`. `TenantLimit`: too many changes by one tenant, restart the server. A schema tenant's job may fill tables but not change them (`NoTarget`).
- Views and summary tables are only to read (`ReadOnly`). Whoever may read one needs no right to its tables. A summary table is empty before its first `refresh`.
- No partial indexes on MySQL and MariaDB. A formula reads plain columns of its own row, in UTC; one empty value makes the result empty.

## Full guide

[Build a data warehouse](https://github.com/ujeenet/rustango/blob/main/docs/data-warehouse.md)
