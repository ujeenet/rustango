# Migrations engine v2: Rust data steps

A data step moves or fixes rows inside a migration. Use `data_sql` when one SQL statement does it. Use a Rust
step (`data_rust`) when you need code: split a name, call a function, read one table to write another.

A step runs on the migration's own transaction, on the table definitions as they were at that file, not on your
current models. See [engine v2](migrations-v2.md) for the verbs and
[the operations reference](migrations-v2-operations.md) for the other ops.

## Write a step

```sh
manage dbmigrate make --app customers --data-rust split_full_name \
  --tables customer --write customer.first_name,customer.last_name
```

`--tables` is the read list and `--write` is the write list (`table`, or `table.column`). `make` writes three
things:

- the migration file, `NNNN_split_full_name.json`, with one `data_rust` op;
- the step stub `data_steps/split_full_name.rs`, with a test, and `pub mod split_full_name;` in
  `data_steps/mod.rs`. The folder `data_steps/` sits in the project root, next to the app folders;
- a request, once per project, to compile that folder from your crate root: `mod data_steps;`
  (or `#[path = "../data_steps/mod.rs"] mod data_steps;` when the folder sits beside `src/`).
  It prints this line every time, also when you added it already.

The op in the file:

```json
{"op": "data_rust", "v": 1, "id": "split_full_name_v1",
 "tables": {"read": ["customer"], "write": ["customer.first_name", "customer.last_name"]},
 "down": "rust"}
```

| Field | Meaning |
|---|---|
| `id` | The step's name, matched to the `#[data_step]` below. Unique per app. Change it (`_v2`) for new behaviour. |
| `tables` | `read` and `write`. A step can only touch tables listed here; a write entry is a read too. |
| `down` | `"rust"` runs the step's `down`; or `{"noop": "<why>"}`; or `{"irreversible": "<why>"}`. |
| `batch` | Run in batches, see below. |
| `undo` | `true` records what the step changes, so rollback can put it back, see below. |
| `restores` | `table` or `table.column` entries this step's `down` puts back, so rolling back a later drop of them needs no `--accept-data-loss`. |
| `on_fresh` | `"run"` (default) or `"skip"`: leave the step out of an install on an empty database. |

On an empty database the engine builds the final schema in one go and runs the `on_fresh: "run"` steps after it.
If a later file changes a table the step uses, or the chain holds a `raw_sql` or `create_extension` op, it runs
the files one by one instead.

A `{"noop": ...}` down passes `check` only when the file also creates what the step writes (the reverse
drops it); otherwise give a real `down`, or silence `MV2-E028` with an `allow` entry that has a reason.

## The step

```rust
use rustango::core::SqlValue;
use rustango::migrate::v2::{Batch, StepCtx, StepResult};

#[rustango::data_step(app = "customers", id = "split_full_name_v1")]
impl SplitFullName {
    async fn up(ctx: &mut StepCtx<'_>, batch: Batch) -> StepResult {
        let rows = ctx.table("customer")?.query().order_by("id", false).fetch(ctx).await?;
        for row in rows {
            let id = row.key("id").expect("id");
            let full = match row.get("full_name") {
                Some(SqlValue::String(s)) => s.clone(),
                _ => String::new(),
            };
            let (first, last) = match full.trim().split_once(' ') {
                Some((f, l)) => (f.to_owned(), l.trim().to_owned()),
                None => (full.trim().to_owned(), String::new()),
            };
            ctx.table("customer")?
                .query()
                .filter_eq("id", id)
                .update(ctx, &[("first_name", first.into()), ("last_name", last.into())])
                .await?;
        }
        Ok(batch.done())
    }

    async fn down(ctx: &mut StepCtx<'_>, batch: Batch) -> StepResult {
        ctx.table("customer")?
            .query()
            .update(ctx, &[("first_name", String::new().into()), ("last_name", String::new().into())])
            .await?;
        Ok(batch.done())
    }
}
```

`#[data_step(app, id)]` goes on `impl Name`, declares `pub struct Name;` for you, and registers the step. `up` is
required, `down` is optional. The step must be compiled into the binary that runs `dbmigrate`; if it is not,
`apply` and `check` stop with `MV2-E029` and name close ids. Two steps with one `(app, id)` are refused.

Things to know:

- **`ctx.table("name")`** gives the table as it was at this op. It refuses a table outside `tables`, and one
  that is not in state at this op (`check` reports a `tables` entry like that as `MV2-E027`).
- **Column names are the real column names.** A `ForeignKey<Customer>` field named `customer` is the column
  `customer`, not `customer_id`.
- **Reading:** `.query()` then `filter_eq`, `filter_ne`, `filter_gt`, `filter_gte`, `filter_lt`, `filter_lte`, `filter_in`,
  `filter_is_null`, `order_by(column, desc)`, `limit(n)` (filters are ANDed), then `fetch(ctx)`,
  `count(ctx)` or `exists(ctx)`. `fetch` returns `HistRow`s: `get(column)`, `key(column)`, `iter()`. A cell that
  does not read as its column's type is an error, never `NULL`.
- **Writing:** `update(ctx, &[(column, value)])` and `delete(ctx)` on a query, where `limit(n)` changes at most `n` rows
  (the table needs a primary key of one column); `insert`, `insert_ignore`,
  `upsert(ctx, &[conflict columns], row)` and `insert_many` on the table. An `update` of `table.column` needs that
  entry (or the whole `table`) in `write`; `insert` and `delete` need the whole table. Generated and sealed
  columns refuse writes.
- **Values are `SqlValue`s and only widen:** `I16` into an `i32` or `i64` column, `F32` into `f64`, and `Null`
  into a nullable column. Anything else (a `F64` into a `decimal`, an `I64` into an `i32`) is refused:
  convert first (for example with `Decimal::from_f64`). A text longer than its column's `max_length` is refused too,
  on every database.
- **Auto keys:** leave an auto integer key out of an insert. To write one, call `.reset_sequence()` on the table;
  on PostgreSQL the sequence then moves past it at the end of the unit. An auto uuid key gets a v7 uuid,
  an automatic creation or update time gets the time of the step.
- **No pools.** Any call that takes your app's `Pool` (a model's `save()`, a queryset) fails inside a step with
  "a migration data step cannot use a pool"; the step reads and writes only through `ctx`.
- **A failed statement poisons the unit.** If a statement fails and the step carries on, the unit is rolled
  back anyway. To recover on purpose, run the risky statement inside `ctx.savepoint(...)`, which takes a closure that
  returns a boxed future: an error inside rolls back to the savepoint and the unit goes on.
- **A panic** rolls the unit back and leaves the migration resumable.

### `ctx.raw`

`ctx.raw(template, binds, columns)` runs one SQL statement with the same placeholders as `data_sql`: `{{t:table}}`,
`{{c:column}}` (or `{{c:table.column}}`) and `{{?}}` for the next value in `binds`. With `columns:
Some(("table", &["a", "b"]))` it returns the rows, decoded as those columns of that table; with `None` it returns
nothing. It refuses:

- a name outside `tables`, and a statement that writes (after `UPDATE`, `INTO` or `DELETE FROM`) a table that
  `write` lacks;
- more than one statement, and `PRAGMA` (but SQLite's `PRAGMA defer_foreign_keys`);
- `BEGIN`, `COMMIT`, `ROLLBACK`, `START TRANSACTION`, `USE`, and any `SET` that would outlive the unit or on MySQL
  commit it. What ends with the unit runs: PostgreSQL's `SET LOCAL`, `SET CONSTRAINTS` and `SET TRANSACTION`,
  MySQL user variables (`SET @x`) and temporary tables;
- on MySQL, a statement that starts like DDL (`CREATE`, `ALTER`, `DROP`, `RENAME`, `TRUNCATE`, `GRANT`, ...),
  because MySQL commits it on its own. Write that as a `raw_sql` op with `"tx": "autocommit"` and a probe.

## Batches

Without `batch`, `up` runs once on the whole table, in one transaction, and returns `batch.done()`. A long move
needs batches: add a `batch` to the op.

```json
{"op": "data_rust", "v": 1, "id": "restock_v1",
 "tables": {"read": ["stock_level"], "write": ["stock_level.qty"]},
 "down": "rust",
 "batch": {"table": "stock_level", "key": "id", "size": 10}}
```

A batched move runs while `apply` runs (or while the server boots), and the app waits until it finishes:
`check` warns `MV2-W010` for that, and `MV2-W011` above the long-move row limit. Silence W010 with an `allow` entry
on the op when that is what you want.

`key` is one column of a table in `tables`: NOT NULL, unique on its own (the primary key, or a non-partial unique
index), of type `i16`, `i32`, `i64`, `string` or `uuid`. `size` is at least 1. A composite key is refused. Two
optional knobs change nothing about the result: `sleep_ms` pauses between batches, and `max_batches_per_run` stops
a command line `apply` after that many batches (the next run resumes; boot and embedded runs ignore it, so
`/ready` never opens on a half-done move). `apply --max-duration <secs>` also stops between batches.

Each batch is its own transaction, and the key it reached is saved in the same one. The runner calls `up` again
and again: read the rows above `batch.lo()`, at most `batch.size()` of them, in key order; change them; return
`batch.advance_to(last_key)`. `advance_to(None)` (no rows) means done. A key that does not move up is an error.

```rust
#[rustango::data_step(app = "inventory", id = "restock_v1")]
impl Restock {
    async fn up(ctx: &mut StepCtx<'_>, batch: Batch) -> StepResult {
        let mut q = ctx.table("stock_level")?.query().order_by("id", false);
        if let Some(lo) = batch.lo() {
            q = q.filter_gt("id", lo.clone());
        }
        let rows = q.limit(i64::try_from(batch.size()).unwrap_or(i64::MAX)).fetch(ctx).await?;
        let mut last = None;
        for r in rows {
            let id = r.key("id").expect("id");
            let qty = match r.get("qty") { Some(SqlValue::I32(n)) => *n, _ => 0 };
            ctx.table("stock_level")?
                .query()
                .filter_eq("id", id.clone())
                .update(ctx, &[("qty", SqlValue::I32(qty + 5))])
                .await?;
            last = Some(id);
        }
        Ok(batch.advance_to(last))
    }

    async fn down(ctx: &mut StepCtx<'_>, batch: Batch) -> StepResult {
        // A down batch covers the keys above `lo` (all, if `None`) up to and including `hi`.
        let mut q = ctx.table("stock_level")?.query().order_by("id", false);
        if let Some(lo) = batch.lo() {
            q = q.filter_gt("id", lo.clone());
        }
        let rows = q.filter_lte("id", batch.hi().expect("a down batch has hi").clone()).fetch(ctx).await?;
        for r in rows {
            let id = r.key("id").expect("id");
            let qty = match r.get("qty") { Some(SqlValue::I32(n)) => *n, _ => 0 };
            ctx.table("stock_level")?
                .query()
                .filter_eq("id", id)
                .update(ctx, &[("qty", SqlValue::I32(qty - 5))])
                .await?;
        }
        Ok(batch.done())
    }
}
```

Going down, the runner walks the key range the forward run covered from the top, in slices of `size`. Your `down`
undoes only the keys in `(lo, hi]` and returns `batch.done()`; the runner calls it for the next slice. A batched
`down` that ignores `hi` runs over the same rows for every slice.

## Undo

Set `"undo": true` and the step can record what it changes. On rollback the runner puts the old values back, and
the step's own `down` is not run (keep `"down": "rust"` and let `down` return `batch.done()`).

```rust
let old = o.get("total").cloned().unwrap_or(SqlValue::Null);
ctx.undo()?
    .update("orders", "id", id.clone(), "total", old, SqlValue::Decimal(total))
    .await?;
ctx.table("orders")?.query().filter_eq("id", id).update(ctx, &[("total", SqlValue::Decimal(total))]).await?;
```

`ctx.undo()` fails unless the op sets `undo`.

- `undo.insert(table, key_column, key)`: rollback deletes that row.
- `undo.update(table, key_column, key, column, old, new)`: rollback sets the old value back, unless the value is
  no longer `new` (someone edited it since), in which case the row is skipped. Values compare as the column stores
  them, on every type: a `Decimal` read back with another scale (MySQL, SQLite) or a time cut to microseconds is
  still `new`.
- `undo.delete(table, key_column, &row)`: pass the row you read before deleting; rollback inserts it again, unless
  a row with that key is back already.

`undo` is for `data_rust` only; a `data_sql` op with `undo` is refused.

## Crashes, retries and resume

- A killed run (power cut, `kill -9`) leaves the migration `running`; `status` shows `[~]`. The next `apply`
  resumes. A batched step continues above the saved key, so no batch is done twice. An unbatched step ran in one
  transaction, so nothing of it was kept and it starts again. Write steps so that running a batch again is
  safe anyway: a lock timeout or deadlock (and on SQLite, a busy database) rolls the batch back and runs it
  again, up to five times with a growing pause.
- A step that returns an error stops `apply` with that error and leaves the migration `[!]` or `[~]` in `status`.
  Fix the code and `apply` again.
- The ledger keeps a hash of the code of each step's `impl` block. It reads the code word by word, so comments,
  doc comments, spaces, line breaks, trailing commas and another Rust compiler do not change it. Braces are code:
  when a formatter puts them around a match arm or takes them away, the step counts as changed. The same goes
  for a comma after a closure's last parameter. Change the code of a
  step that is applied and `apply` only warns. Change one that is partial or failed and `apply` refuses
  (`MV2-E032`): read the change, then `apply --accept-step-change <step id> --reason "<why>"`. Helpers the step
  calls are not part of the hash.
- A hash written before 0.99.0 still counts, and `apply` replaces it with the new form. The old form depended on
  the layout and the compiler, so run `apply` once with 0.99.0 before you change either (see
  [UPGRADING.md](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md)).
- `apply --plan` prints only the migration's name for a Rust step: no SQL, because the code decides. A batched
  move also gets a line with the table, key, batch size and a row estimate (marked `MV2-W011` above the
  long-move limit).

## Test a step

`make --data-rust` writes this test next to the step:

```rust
#[tokio::test]
async fn down_restores_what_up_changed() {
    let Ok(url) = rustango::env::database_url_from_env() else { return };
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("./migrations");
    let step = rustango::migrate::v2::testing::at_url(&url, &dir, "customers", "split_full_name_v1")
        .await
        .unwrap();
    step.assert_prefix_down().await.unwrap();
}
```

`testing::at_url` makes a scratch database of the test's own on the server that `DB_HOST` and the
other `DB_*` variables, or `DATABASE_URL`, name (a temporary file for SQLite; the login needs `CREATE DATABASE`), builds the tables as they are just before the step, also after a
squash, and binds the registered step. The database goes when the test ends, so several tests share one URL, in
parallel too. `testing::at(&pool, ...)` does the same on a pool you give it, which must be an empty database.

| Method | What it does |
|---|---|
| `pool()` | The database's pool: seed rows with it before the step, and read them after. |
| `up()` / `down()` | Run the step once, as one transaction that commits, with a whole-table batch (see below). |
| `dump()` | Every row of the footprint tables, in key order. |
| `assert_prefix_down()` | `up` then `down` leaves the footprint tables as they were. |
| `assert_resume_equals_full()` | A run cut off before its commit, then run again, ends where one full run ends. |

The generated test starts on empty tables, so it proves nothing until you insert rows with `step.pool()` first.

An unbatched step, and any step run by these helpers, gets a whole-table batch: `lo()` is `None` and `size()` is
`u64::MAX`. Clamp `size()` before you turn it into a `LIMIT`, as the batched example does; a bare `size() as i64`
is negative.
