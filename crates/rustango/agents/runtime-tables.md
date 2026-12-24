# Runtime tables (data warehouse)

Runtime tables are real database tables that your users make and change while the app runs: columns, relations, indexes and rules, with a history. Cargo feature: `tables` of the add-on crate `rustango-dynmodels`; other names: data warehouse, views, summary tables, custom tables, table builder, DDL API, create table at run time.

## When to use

- Use it when users create, change or drop tables. Don't write `CREATE TABLE` or `ALTER TABLE` yourself.
- Don't use it for a table you know when you write the code: that is a [model](models.md) with a [migration](migrations.md).
- To read and write the rows, or to use a table of another program: [dynamic models](dynamic-models.md).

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
- Columns: `.nullable()`, `.unique()`, `.default(..)`, `.default_now()`, `.decimal(12, 2)`, `.choices(..)`, `.references(..)`. Rules of a row: `DynCheck`.
- Calculated: `spec.calculated(name, DynExpr::parse("price * qty")?)?`. `+ - * / %`, `if(cond, a, b)`, `coalesce`, `round`, `greatest`, `concat`, `year`, `start_of_month` and more: `DynFunction::ALL`. Conditions: `DynCondition::parse("price > 0")`.
- Joins: `orders.objects().join("customer_id", &customers).columns(&["id", "customer.name"]).filter("customer.city", "Rome")`; `left_join` keeps rows without one. Also in `values(&["customer.name"])`.
- Many rows: `insert_many(&rows, pool)`, `upsert_many(&rows, &["email"], pool)`, `objects().filter(..).update(&patch, pool)`.
- Views: `tables.create_view(&name, &query, "Label")` with `DynQuerySpec::new(orders).join(DynJoin::new(customer, customer_id, customers)).show(name, DynExpr::parse("customer.name")?).total(sold, DynTotal::Sum, DynExpr::parse("total")?).only(..).having(..).order_by(sold, true).limit(10)`. `preview(&query)` gives 20 rows; `change_query` changes it.
- Summary tables keep the answer: `create_summary(..)`, then `refresh(&name)`; `last_refresh(&name)` has its age and error. In a job or a schedule: `RefreshSummary::new("ud_totals")` (feature `jobs`).
- CSV: `CsvImport::new().columns(file)?` guesses columns, `.preview(&model, file, 20)?` checks, `.update_by(&["email"]).keep_good_rows().resume_as("upload-7").run(&model, file, pool).await?` imports (in a job too). `CsvExport::new().write(query, &mut out, pool).await?`.
- `TableRules`: `max_tables(200)`, `max_changes_per_day(500)`. `history(name, limit)` tells who changed what.
- Pages for people: feature `console`, once at start `Console::with_rules(rules)?.install()?`. They make, share, change and drop tables at `/admin/dyn_table`.
- REST for all of them: `DynRouter::new(DynSpecs::new::<DynTable>("ud_")?)` with `.require_auth(..)`.

## Errors

- `Formula`: the text does not read, `at` is the place. `InvalidSpec`, `Prefix`, `Exists`, `Limit`: nothing was made. `WouldLoseData`: ask, then pass `DataLoss::Allow`. `StillUsed`: `by` names what uses it.
- `Busy`: try again. `Stale`: read the spec again. `HalfDone` (MySQL, MariaDB): call `resume` or `undo`.

## Traps

- The editor does not check who calls it: test the user's rights first.
- After a change take a new model with `tables.model(..)`.
- A schema tenant's job may fill tables but not change them (`NoTarget`).
- Views and summary tables are only to read (`ReadOnly`) and show soft-deleted rows too: add `only`. A summary table is empty before its first `refresh`.
- No partial indexes on MySQL and MariaDB. A formula reads plain columns of its own row, in UTC; one empty value makes the result empty.

## Full guide

[Build a data warehouse](https://github.com/ujeenet/rustango/blob/main/docs/data-warehouse.md)
