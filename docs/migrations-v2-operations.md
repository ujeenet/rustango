# Migrations engine v2: every operation

A v2 migration is a JSON file in `<app>/migrations/` (or `migrations/`). `make` writes the schema ops for you.
You write the data, raw SQL, adopt and rename-table ops by hand, in a new file, and then run `check`. This page lists
every op a file can hold, with its fields and one example. For the verbs see [engine v2](migrations-v2.md).

## The file and the op envelope

```json
{"engine": 2, "format": 1, "id": "0003_add_slug", "app": "blog", "target": "tenant",
 "parents": ["0002_fields"], "phase": "expand",
 "operations": [ ... ]}
```

| Field | Meaning |
|---|---|
| `engine`, `format` | `2` and `1`; `format` is `2` for a file with a `move_table` or a placed checkpoint. A higher `format` is refused with "upgrade rustango". |
| `id` | `<NNNN>_<slug>`: four or more digits, then a lowercase slug of at most 50 bytes. It must equal the file name without `.json`. The slug is never `auto`. |
| `app` | The app label: one per folder, and each label in one folder. |
| `target` | `tenant` (the default), `registry`, `every_database` or `database`. See [engine v2](migrations-v2.md). A `database` file also names `"database"`. |
| `parents` | The previous file of this app. One leaf per app: two leaves are `MV2-E007` (`make --merge`). |
| `depends_on` | Files of other apps this one needs first, as `"app:id"`. |
| `phase` | `expand` (default) or `contract`. Contract files hold the drops. |
| `offline` | `true` lets a batched data op and a contract op share a file. |
| `requires` | Under tenancy: `"registry:<app>:<id>"` on a tenant file, `"tenants:<app>:<id>"` on a registry file (a bare `<id>` works too). The file waits until that migration ran there. |
| `tx` | `"none"` runs each op in its own transaction; by default PostgreSQL and SQLite run consecutive schema ops in one. |
| `allow` | Like an op's `allow`, for every op in the file. |
| `operations` | The ops, in order. |

Numbers in a file are integers. Write a decimal as a string.

Every op carries `"op"` and `"v"`, 1 unless it places a table (`schema`, `move_table`): then 2. A higher `v` is
refused with "upgrade rustango". Two optional keys fit any
op. `allow` is `[{"code": "MV2-E028", "reason": "..."}]` and silences that check for the op; `MV2-W010` (a
batched move runs inline) takes it too. `tx`: `"autocommit"` (only on `raw_sql`) runs the op outside a
transaction; `"own"` keeps the op out of the transaction it would share with its neighbours. Data ops always run
in a transaction. A drop's `restore` is `"shape_only"` (the default) or `"archive"`.

Names are at most 63 bytes. `{"scope": ...}` of a table must equal the file's `target`.

A column is an object with `column`, `ty` and `nullable`, and optionally the keys in the table below. The type
tokens are `i16`, `i32`, `i64`, `f32`, `f64`, `bool`, `string`, `datetime`, `date`, `time`, `uuid`, `json`,
`decimal` (or `decimal(P,S)`, from `max_digits` / `decimal_places`) and `binary`, plus the PostgreSQL-only ones.

| Column key | Meaning |
|---|---|
| `max_length` | `VARCHAR(n)` length for `string`. |
| `primary_key`, `auto` | The primary key; `auto` is the generated integer key. Only the primary key can be `auto`. |
| `default` | SQL text after `DEFAULT`, written as is on every backend. |
| `portable_default` | `now`, `true`, `false`, `empty_object` or `empty_array`: each backend spells it its own way. Never beside `default`. |
| `generated_as`, `comment` | A generated column expression; a column comment. |
| `case_insensitive`, `sealed` | Case-insensitive text; a sealed column, which data steps never write raw. |
| `fk` | Only in `create_table` fields: `{"name", "to", "on", "on_delete", "to_ty"}`, see foreign keys below. |

## Tables

### create_table

```json
{"op": "create_table", "v": 1,
 "table": {"name": "gift_card", "scope": "tenant", "comment": "Prepaid cards",
  "fields": [
   {"column": "id", "ty": "i64", "nullable": false, "primary_key": true, "auto": true},
   {"column": "code", "ty": "string", "max_length": 40, "nullable": false},
   {"column": "balance_cents", "ty": "i64", "nullable": false, "default": "0"},
   {"column": "customer", "ty": "i64", "nullable": true,
    "fk": {"name": "gift_card_customer_fkey", "to": "customer", "on": "id", "on_delete": "set_null"}}]},
 "indexes": [{"name": "gift_card_code_key", "columns": ["code"], "unique": true},
             {"name": "gift_card_customer_idx", "columns": ["customer"]}],
 "checks": [{"name": "gift_card_balance_ok", "column": "balance_cents", "min": 0}]}
```

`"schema": "data_warehouse"` beside `name` puts the table in another database (Postgres: schema) by its logical name;
see [tables in another database](migrations-v2.md#tables-in-another-database). `indexes` and `checks` use the same
shapes as `add_index` and `add_check` below. An FK needs an index whose
first columns are the FK's columns (`MV2-E012`). Rolling back drops the table with its rows.

### drop_table

```json
{"op": "drop_table", "v": 1, "table": "product_image",
 "was": {"name": "product_image", "scope": "tenant",
  "columns": [{"column": "id", "ty": "i64", "nullable": false, "primary_key": true, "auto": true},
              {"column": "product", "ty": "i64", "nullable": false},
              {"column": "url", "ty": "string", "max_length": 255, "nullable": false}],
  "fks": [{"name": "product_image_product_fkey", "columns": ["product"], "to": "product", "on": ["id"]}],
  "pg_pkey": "product_image_pkey", "pg_sequence": "product_image_id_seq"}}
```

`was` must equal the table as the earlier files built it, down to the PostgreSQL key and sequence names, so let
`make` write this op (remove the model, run `make`) and copy nothing by hand. No FK may still point at the table
(drop it first). Rolling back re-creates it empty and needs `--accept-data-loss`.

### rename_table

```json
{"op": "rename_table", "v": 1, "from": "coupon", "to": "discount"}
```

When a table goes and one sharing a column with it comes, `make` refuses until you say which: `make --rename
coupon:discount` writes this op and keeps the rows, `--no-rename` writes `drop_table` and `create_table`. FKs
pointing at the table follow it. On PostgreSQL the owned sequence is renamed; the primary key, unique, check and
FK constraints keep their old names, and `make` keeps them too.

### move_table

```json
{"op": "move_table", "v": 2, "table": "facts", "from": null, "to": "data_warehouse"}
```

Moves a table between logical schemas; `null` is the tenant's own database. `from` must be where the table is. The
rows, keys, indexes and FKs go with it. MySQL runs `RENAME TABLE` (its own unit, so a cut-off run resumes by
probing); Postgres runs `ALTER TABLE … SET SCHEMA`. SQLite refuses it (`MV2-E035`). It is a contract op, like a
rename, and rolling back swaps `from` and `to`. Before it runs, the target schema is checked for names the table
brings (`MV2-E037`), and a MySQL table with triggers is refused: drop them, move, create them again.

### alter_table_comment

```json
{"op": "alter_table_comment", "v": 1, "table": "gift_card", "from": "Prepaid cards", "to": null}
```

`from` must be the current comment (`null` for none).

## Columns

### add_column

```json
{"op": "add_column", "v": 1, "table": "product",
 "column": {"column": "price_cents", "ty": "i64", "nullable": false}, "fill": "0"}
```

A NOT NULL column on an existing table needs a `default` or a `fill` (`MV2-E011`). `fill` is a SQL value written
into the existing rows in one step, and no default is left behind: code that does not know the column fails to
insert from this op on. `make` writes `fill` only with `--no-split` or on SQLite alone; otherwise it writes a
`default` here and an `alter_column` that drops it in the contract file (see
[Adding a required column](migrations-v2.md#adding-a-required-column)). The column cannot be a primary key or `auto`, and cannot
carry an `fk`: add the column, an index on it, then `add_fk`.

### drop_column

```json
{"op": "drop_column", "v": 1, "table": "customer", "column": "full_name",
 "was": {"column": "full_name", "ty": "string", "max_length": 200, "nullable": false},
 "restore": "archive"}
```

`was` must equal the column in state. Drop its FK first. A primary key column cannot be dropped. `restore`
is `"archive"` or left out. With `"archive"` the forward run copies the key and the values into a table named
`__rustango_archive_<hash>`, and rollback adds the column back and refills it, even for a NOT NULL column with no
default. An archive over 256 MiB needs `apply --accept-archive-size`. Archive needs a one-column primary key.
`make` does not write `restore`: add it by hand.

### rename_column

```json
{"op": "rename_column", "v": 1, "table": "product", "from": "title", "to": "name"}
```

`make` writes this when you pass `--rename product.title:name`. It is one native rename in the contract file, with
no window where both names work; for that, see
[Renaming a column with no downtime](migrations-v2.md#renaming-a-column-with-no-downtime). A CHECK that names the column blocks it
(`MV2-E3959`): write `drop_check` before and `add_check` with the new text after.

### alter_column

```json
{"op": "alter_column", "v": 1, "table": "orders", "column": "total",
 "changes": {"ty": {"from": "f64", "to": "decimal"}}}
```

`changes` holds any of `ty`, `nullable`, `default`, `portable_default`, `max_length`, `comment`,
`case_insensitive` and `sealed`, each as `{"from": ..., "to": ...}`. Every `from` must match state. Changing
`primary_key`, `auto` or `generated_as` is not supported, and a type change under an FK is refused
(`MV2-E3780`): drop the FK before and add it after. `using` and `using_down` are not enabled.

## Indexes and checks

### add_index

```json
{"op": "add_index", "v": 1, "table": "post", "name": "post_title_trgm", "columns": ["title"],
 "method": "gin", "skipped_on": ["mysql", "sqlite"]}
```

The index keys sit next to `op` and `table`: `name`, `columns`, and optionally `unique`, `method` (default
`btree`), `where` (a partial index), `include`, `constraint` (a UNIQUE constraint, not just an index),
`skipped_on` and `concurrently`. `skipped_on` lists backends that cannot build the index; render, probe and drift
skip it there, and a backend that cannot build it without being listed is an error. On PostgreSQL an index on an
existing table is built `CONCURRENTLY` unless you write `"concurrently": false`.

### drop_index

```json
{"op": "drop_index", "v": 1, "table": "product_image", "name": "product_image_product_idx",
 "was": {"name": "product_image_product_idx", "columns": ["product"]}}
```

`was` is the index as it stands. An index that is the only one covering an FK cannot be dropped: drop the FK
first. `concurrently` works as on `add_index`.

### rename_index

```json
{"op": "rename_index", "v": 1, "table": "post", "from": "post_title_idx", "to": "post_name_idx"}
```

### add_check

```json
{"op": "add_check", "v": 1, "table": "stock_level", "name": "stock_qty_nonneg", "expr": "qty >= 0"}
```

Either `expr` (SQL, run as written on every backend) or `column` with `min` and/or `max` (integers, quoted per
backend). On SQLite a check is added by rebuilding the table.

### drop_check

```json
{"op": "drop_check", "v": 1, "table": "stock_level", "name": "stock_qty_nonneg", "was": "qty >= 0"}
```

`was` is the SQL string, or `{"column": "qty", "min": 0}` for a range.

## Foreign keys

An FK is `{"name", "to", "on", "on_delete", "to_ty"}`: `to` and `on` are the target table and its primary or unique
column; `on_delete` is `no_action` (the default), `restrict`, `cascade`, `set_null` or `set_default`; `to_ty` is
the target column's type, needed only for a target that is a framework table. A tenant table cannot point at a
registry table (`MV2-E030`). On PostgreSQL, adding an FK to an existing table runs `NOT VALID` first and then
validates it in its own step; on SQLite the table is rebuilt.

### add_fk

```json
{"op": "add_fk", "v": 1, "table": "product", "column": "supplier",
 "fk": {"name": "product_supplier_fkey", "to": "supplier", "on": "id"}}
```

The column and an index starting with it must exist. The FK's target must be a primary or unique key of the
same type.

### drop_fk

```json
{"op": "drop_fk", "v": 1, "table": "product", "column": "supplier",
 "was": {"name": "product_supplier_fkey", "to": "supplier", "on": "id"}}
```

### add_composite_fk and drop_composite_fk

```json
{"op": "add_composite_fk", "v": 1, "table": "line",
 "fk": {"name": "line_parent_fkey", "columns": ["pa", "pb"], "to": "parent", "on": ["a", "b"]}}
```

`drop_composite_fk` takes `table` and `was`, the same object. Rolling back a `drop_table` of a table with a
composite FK is not enabled.

## SQL ops

### raw_sql

```json
{"op": "raw_sql", "v": 1, "id": "stock_totals_view",
 "up":   {"any": "CREATE VIEW stock_totals AS SELECT product, SUM(qty) AS total_qty FROM stock_level GROUP BY product"},
 "down": {"any": "DROP VIEW stock_totals"},
 "state": [],
 "tx": "autocommit",
 "probe": {"sql": {
   "postgres": "SELECT 1 FROM pg_views WHERE viewname = 'stock_totals'",
   "mysql": "SELECT 1 FROM information_schema.views WHERE table_schema = DATABASE() AND table_name = 'stock_totals'",
   "sqlite": "SELECT 1 FROM sqlite_master WHERE type = 'view' AND name = 'stock_totals'"}}}
```

| Key | Meaning |
|---|---|
| `id` | A name for the op. |
| `up`, `down` | One statement per backend: `postgres`, `mysql`, `sqlite`, or `any`. A text is a string, or a list of lines joined with newlines. A backend with `null` or no entry runs nothing. Rollback runs `down`; without a `down` for every backend `up` ran on, rollback is blocked. |
| `state` | Required. The schema ops the SQL performs (`add_index`, `create_table`, ...), so replay and `check --drift` know about them. `[]` when the SQL changes no table, column, index, check or FK. Rollback reverses them. |
| `tx` | `"autocommit"` runs the statement outside the migration's transaction. |
| `probe` | Required with `tx: "autocommit"`. See below. |

Each op is one statement: a `;` inside quotes, comments, `$$` bodies and the `BEGIN ... END` body of a trigger
(SQLite, MySQL) does not count. `PRAGMA` is refused, but SQLite's `PRAGMA defer_foreign_keys` in a transaction.
In a transaction, `BEGIN`, `COMMIT`, `ROLLBACK`, `SET` and `USE` are refused; what ends with the unit is fine:
PostgreSQL's `SET LOCAL`, `SET CONSTRAINTS` and `SET TRANSACTION`, MySQL user variables (`SET @x`) and temporary
tables. On MySQL anything else MySQL commits by itself (`CREATE`, `ALTER`, `DROP`, ...) is refused: mark those
`autocommit`. A tenant file's SQL cannot name another schema (`MV2-E031`).

**What a probe means.** An autocommit statement commits on its own, so a run that dies at that moment leaves the
database in an unknown state. On the next run the engine asks the probe whether the statement's effect is there:

- `{"sql": {...}}`: your query, one per backend. **A row back means done**; no row means the statement did not
  happen, so it runs again. (The engine counts the rows of your query as a subquery.)
- `{"idempotent": true}`: the statement is safe to run twice, so it simply runs again.
- `"state"`: compare the database with the `state` ops. All present means done, none present means run again,
  a mix is refused with the differences listed. Needs a non-empty `state`.

`tx: "autocommit"` belongs to the op, not to a backend, so it applies on every backend the op has SQL for, and
each of those needs a probe: write the `sql` probe for all of them, or use `idempotent` or `state`. Without one
the op fails to render with `MV2-E019`.

### state_only

```json
{"op": "state_only", "v": 1, "reason": "the index was built by hand on every server",
 "ops": [{"op": "add_index", "v": 1, "table": "post", "name": "post_slug_idx", "columns": ["slug"]}]}
```

Records schema ops in the state and runs no SQL. The `ops` are schema ops only (no `raw_sql`, no `state_only`).
The database must already match, or `check --drift` reports it. Rollback runs nothing either.

## Data ops

### data_sql

```json
{"op": "data_sql", "v": 1, "id": "fill_slug_v1",
 "tables": {"read": ["post"], "write": ["post.slug"]},
 "up": {"any": "UPDATE {{t:post}} SET {{c:slug}} = LOWER({{c:title}}) WHERE {{c:slug}} IS NULL AND {{batch_range}}"},
 "down": {"any": "UPDATE {{t:post}} SET {{c:slug}} = NULL"},
 "batch": {"table": "post", "key": "id", "size": 1000}}
```

| Key | Meaning |
|---|---|
| `id` | The step's name. |
| `tables` | `read` and `write` (`table` or `table.column`). The SQL may name only these. |
| `up` | One statement per backend, or `any`. `{{t:table}}` and `{{c:column}}` are quoted names checked against `tables`; `{{?}}` is the next value of `binds`. |
| `binds`, `down_binds` | `[{"ty": "string", "value": "x"}]`: the values for `{{?}}`, typed by a column type token. |
| `down` | SQL like `up`, `{"noop": "<why>"}` or `{"irreversible": "<why>"}`. A `noop` passes `check` only when the same file creates the table or column the op writes; otherwise `MV2-E028`. |
| `batch` | `{"table", "key", "size"}`, plus optional `sleep_ms` and `max_batches_per_run`. The statement must hold `{{batch_range}}` where the rows are chosen. Rules for `key` are on the [data steps](migrations-v2-data-steps.md) page. |
| `restores` | Entries (`table`, `table.column`) that `down` puts back, so a later drop of them rolls back without `--accept-data-loss`. |
| `on_fresh` | `"run"` (default) or `"skip"`. |

### data_rust

```json
{"op": "data_rust", "v": 1, "id": "recompute_totals_v1",
 "tables": {"read": ["orders", "order_line"], "write": ["orders.total"]},
 "down": "rust",
 "batch": {"table": "orders", "key": "id", "size": 10},
 "undo": true}
```

Same keys as `data_sql` without `up`, `binds` and `down_binds`: the code is the `#[data_step]` with this `id`,
`down` is `"rust"`, `{"noop": ...}` or `{"irreversible": ...}`, and `undo` records changes for rollback. See
[Rust data steps](migrations-v2-data-steps.md).

## Adopt ops

### adopt_table

```json
{"op": "adopt_table", "v": 1,
 "table": {"name": "gift_card", "scope": "tenant",
  "fields": [{"column": "id", "ty": "i64", "nullable": false, "primary_key": true, "auto": true},
             {"column": "code", "ty": "string", "max_length": 40, "nullable": false}]},
 "indexes": [{"name": "gift_card_code_key", "columns": ["code"], "unique": true, "constraint": true}]}
```

Same keys as `create_table`. If the table exists it is checked against this definition and no DDL runs; if it
does not, it is created. See [adopting a table you made by hand](migrations-v2-adopt.md).

### adopt_column

```json
{"op": "adopt_column", "v": 1, "table": "customer",
 "column": {"column": "phone", "ty": "string", "max_length": 30, "nullable": true},
 "indexes": [{"name": "customer_phone_idx", "columns": ["phone"]}]}
```

The same for one column and the indexes on it: each is checked if present and created if missing. The column
cannot carry an `fk`; add one with `add_fk`.

## Framework and extension ops

### create_extension

```json
{"op": "create_extension", "v": 1, "name": "citext", "skipped_on": ["mysql", "sqlite"]}
```

PostgreSQL only: on another backend it needs `skipped_on`, or that backend fails with `MV2-E010`. It runs
`CREATE EXTENSION IF NOT EXISTS`. Under tenancy the extension lives in the `extensions` schema, so do not write
`schema`. A rollback past it is blocked. `make` writes one for `citext` in an `every_database` file when a
case-insensitive column first needs it. `check --drift` reports an extension the state names that Postgres lacks.
With schema-mode tenants, a `tenant` file's `create_extension` would install it in the first tenant's schema: `migrate`
and tenant provisioning refuse it unless the extension is already in `extensions`. Declare it in an `every_database`
file.

### extern_table

```json
{"op": "extern_table", "v": 1, "table": "rustango_user", "owner": "system",
 "columns": [{"name": "id", "ty": "i64", "unique": true}]}
```

Declares a table this chain does not own, so an FK can point at it and `data_sql` can name it. `columns` lists the
columns you use (`unique: true` when an FK targets it) and `unique_sets` lists multi-column unique keys. `owner` is
`system` for the framework's tables, which `make` declares for you. A file may write rows of such a table but not
create, alter, drop or rename it (`MV2-E034`).

Need one more column of the same table later? Write a second `extern_table` with just that column; `make` does the same.
It only adds. If it gives a known column another type, or the table another `schema` or `owner`, the file is refused.

## Ops not enabled

`alter_check`, `rename_constraint`, `add_exclusion`, `drop_exclusion`, `create_m2m`, `drop_m2m` and `verify` are
named in the format but refused today (`MV2-E004`), and so is `verify` on a data op. A many-to-many junction is a
plain `create_table`. A squash or adopt checkpoint is written by `squash` and `adopt`; do not write one by hand.
