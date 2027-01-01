# ORM cookbook

Patterns for the **Rustango** ORM beyond the basics. Most examples assume you already have a `Post` model from `Getting Started`.

> **Watch the demo:** [ORM basics in 10 minutes](https://www.youtube.com/watch?v=a9NGnQnMP3U): models with validations, an index and a UUID key, migrations, queries, related rows and prefetch, aggregates, updates and a transaction.

[![Type-checked ORM queries: chained filters, ordering, limits, and aggregation, all without raw SQL](img/orm.png)](img/orm.png)

> **Source:** `rustango::sql` (`QuerySet`, the `Q!` macro / `query::Q` builder) and the
> `#[derive(Model)]` query API: always compiled; pick a backend feature
> (`postgres` / `mysql` / `sqlite`).
>
> **Runnable version:** the patterns here run in the tested
> [`orm_cookbook`](https://github.com/ujeenet/rustango/tree/main/crates/rustango/examples/orm_cookbook) example.
>
> **New to a term here?** The [glossary](glossary.md) defines *model*, *queryset*,
> *pool*, and *migration* in plain language.

A few Rust terms recur throughout. `&pool` is a shared reference to a database connection pool. Here it is a `rustango::sql::Pool`, the multi-backend enum that `fetch`, `count` and the writers (`save`, `insert`, `delete`) take. The `_on` methods take any `SqlExecutor`: that `&pool`, a held connection or an open transaction. `sql::Pool` has no `begin()`; its transaction entry points are `transaction_pool` and `atomic`. `.await` runs an async call and waits for the result. `Option<T>` is a value that may be present (`Some`) or absent (`None`). It is Rust's version of null. `Result` is success-or-error; the trailing `?` on a call returns early on error. `Auto<i64>` is an auto-incrementing primary key that's either `Set` (loaded from the DB) or `Unset` (not yet inserted).

## Recent additions

Recent releases added a batch of features that aren't yet woven into every section below. Quick pointers:

- **`Q!` macro + `query::Q` runtime builder**: compile-time-safe filters. `User::objects().where_(Q!(User.email__icontains = "alice"))` fails to build on a typo'd field name. Runtime-composable variant for admin filter chips: `let q = rustango::query::Q::eq("active", true) & rustango::query::Q::gt("age", 18i64);`.
- **Totals over a formula and per month**: `sum(Sale::price.f() * Sale::qty)`, `bucket(Sale::placed_at.f(), DateKind::Month)`. See [Totals over a formula](#totals-over-a-formula) and [Sales per month](#sales-per-month-date-buckets).
- **`.distinct_on(&["author"])`**: PG native; portable window-function fallback on MySQL / SQLite. "Latest per group" patterns.
- **`bulk_upsert(rows, unique_fields, update_fields, &pool)`**: insert many rows, updating the ones that already exist. Tri-dialect ON CONFLICT / ON DUPLICATE KEY UPDATE. Rows that repeat a key: the last one wins.
- **`explain_pool()`**: tri-dialect EXPLAIN. PG `EXPLAIN (FORMAT JSON, ANALYZE, BUFFERS)` / MySQL `EXPLAIN ANALYZE` / SQLite `EXPLAIN QUERY PLAN`.
- **DB function library**: `Cast`, `LPad`, `RPad`, `MD5`, `SHA1`, `SHA256`, `Position`, `Repeat`, `Reverse`, `Sign`, `Mod`, `Power`, `Sqrt`, `Sin`, `Cos`, `Tan`, `Atan2`, `Radians`, `Degrees`. Per-dialect emission with clear errors where SQLite lacks the function.
- **Field types**: `rust_decimal::Decimal` (PG/MySQL native, SQLite via Decode shim), `chrono::NaiveTime`, `Vec<u8>` (`FieldType::Binary`) now accepted by `#[derive(Model)]` (v0.42).
- **`ModelForm::prepare_save()` / `PreparedSave`** (v0.42): validate now, mutate the prepared write set, commit when ready.
- **`#[rustango(unique_when(columns = "...", condition = "..."))]`**: partial unique constraints. "Unique email per non-deleted row" / "Unique slug per tenant".
- **`manage dbmigrate make --merge`**: a merge file over two leaves of the migration graph. See [Migrations engine v2](migrations-v2.md#flags).

The CHANGELOG carries the full ticket index for each release.

> **No struct for the table?** A *dynamic model* (runtime model) runs the same
> `filter`, `order_by_desc`, `fetch` and `insert` on a table you find while the
> app runs, for example one your customer designed. Do not build that SQL by
> hand: see [Runtime models](runtime-models.md).

## Table of contents

- [Strict and relaxed flavours](#strict-and-relaxed-flavours)
- [Querying](#querying)
- [Computed values & database functions](#computed-values--database-functions)
- [Aggregations](#aggregations)
- [Joins & preloading related rows](#joins--preloading-related-rows)
- [Bulk operations](#bulk-operations)
- [Insert or update (upsert)](#insert-or-update-upsert)
- [Transactions](#transactions)
- [Many-to-many](#many-to-many)
- [JSON / JSONB](#json--jsonb)
- [Soft delete](#soft-delete)
- [Audit trail](#audit-trail)
- [Raw SQL escape hatch](#raw-sql-escape-hatch)
- [Lazy FK loading](#lazy-fk-loading)
- [Four ways to filter](#four-ways-to-filter)
- [Tenant-scoped queries](#tenant-scoped-queries)
- [Signals](#signals)
- [Performance tips](#performance-tips)

---

## Strict and relaxed flavours

The ORM has two flavours, and both stay supported.

- **Strict**: typed column constants such as `Post::status`. The compiler checks the field, the value type and the model. Use it in app code; this guide shows it first.
- **Relaxed**: field names as strings such as `"status"`. They are checked when the queryset compiles (`.compile()` or the first fetch) and fail with `QueryError::UnknownField`. Use it where the field is only known at run time: admin, generic CRUD, filters and sorts from a request.

| Task | Strict (checked at build time) | Relaxed (checked at `.compile()`) |
|---|---|---|
| Filter | `.where_(Post::status.eq("draft"))` | `.filter("status", "draft")` |
| Update | `.set_typed(Post::status.set("archived"))` | `.set("status", "archived")` |
| Update from columns | `.set_typed(Post::views.set_expr(Post::views.f() + 1))` | `.set_expr("views", F("views") + 1)` |
| Compare columns | `Post::views.gt_expr(Post::likes.f() * 2)` | `Post::views.gt_expr(F("likes") * 2)` |
| Order | `.order_by(Post::published_at.desc().nulls_last())` | `.order_by(&[("published_at", true)])` |
| Order by expression | `.order_by_expr(Post::a.f() + Post::b.f(), true)` | `.order_by_expr(F("a") + F("b"), true)` |
| Relations | `.select_related(Post::author)`, `fetch_with_prefetch(qs, Post::author, &pool)` | `.select_related("author")`, `fetch_with_prefetch(qs, "author", &pool)` |
| Aggregates | `sum(Post::views)`, `.group_by(Post::author)`, `.sum::<i64>(Post::views, &pool)` | `sum("views")`, `.group_by("author")`, `.sum::<i64>("views", &pool)` |
| Windows | `.partition_by(Post::author).order_by(Post::views.desc())` | `.partition_by("author").order_by(&[("views", true)])` |

A strict call takes only its own model's columns: `Post::objects().order_by(Author::name.asc())` and `Post::views.set_expr(Author::id.f())` do not compile, and `select_related` takes only a `ForeignKey` column. `F("col")` names the SQL column and mixes into a strict expression. The model check stops at builders that take a plain `Expr` (`funcs::lower`, `case()`) and at the aggregate and window builders, which check the column but not the model.

Relaxed only: `values(...)`, `values_dict` / `only` / `defer`, `distinct_on`, `"author__name"` lookups across relations, and prefetching a many-to-many or reverse relation by name.

## Querying

`use rustango::prelude::*;` brings the ORM's extension traits (`FetcherPool`, `CounterPool`, `ExistsPool`, `UpdaterPool`, `FetcherTx`), the model shortcut traits (`ModelShortcuts`, `PkShortcuts`, `SoftDeleteShortcuts`: `Post::find`, `Post::count`, `post.refresh_from_db` …), `Column`, `Model` and `Auto` into scope at once. Without them `.count(&pool)` or `.fetch(&pool)` fails with "QuerySet is not an iterator", and `Post::find(..)` with "no function or associated item named `find`". The examples below import each trait by name instead.

Read rows from the database. `Post::objects()` starts a query; you chain filters and ordering, then call `.fetch(&pool).await?` to run it and get back a `Vec<Post>`. `.where_(...)` adds an AND-joined condition.

```rust
use rustango::core::Column as _;
use rustango::core::{Op, SqlValue, WhereExpr};   // for filter_op / where_raw below
use rustango::sql::FetcherPool as _;

// Simplest — fetch all
let posts = Post::objects().fetch(&pool).await?;

// Single equality filter
let drafts = Post::objects()
    .where_(Post::status.eq("draft"))
    .fetch(&pool).await?;

// Chained filters (AND)
let recent_drafts = Post::objects()
    .where_(Post::status.eq("draft"))
    .where_(Post::author_id.eq(42))
    .where_(Post::deleted_at.is_null())
    .order_by(Post::created_at.desc())
    .limit(20)
    .fetch(&pool).await?;

// String-keyed filter (validated at compile of the queryset)
let by_id = Post::objects()
    .filter_op("id", Op::Eq, SqlValue::I64(42))
    .fetch(&pool).await?;

// Exact text: on MySQL `Op::Eq` also finds "Hello" and "héllo", `Op::ExactEq` does not
let by_slug = Post::objects()
    .filter_op("slug", Op::ExactEq, SqlValue::String("hello".into()))
    .fetch(&pool).await?;

// OR / nested
let qs = Post::objects().where_raw(WhereExpr::Or(vec![
    Post::status.eq("draft").into(),
    Post::status.eq("review").into(),
]));

// XOR — matches rows where an odd number of operands evaluate to
// true (binary case = "exactly one is true").
let either_but_not_both = Post::objects()
    .where_(Post::status.eq("draft").xor(Post::author_id.eq(42)))
    .fetch(&pool).await?;
// Tri-dialect emission: native logical XOR exists on MySQL but not PG
// or SQLite, so the writer emits a portable CASE-WHEN-1/0 tally
// `% 2 = 1`; a NULL operand counts as false.
```

### See the SQL of a query

Do you wonder what a query sends to the database? Ask it. Nothing runs.

```rust
let drafts = Post::objects().where_(Post::status.eq("draft")).limit(10);

// The text `fetch` sends, with placeholders: … WHERE "status" = $1 …
let sql = drafts.clone().to_sql(&pool)?;

// The text and the values.
let stmt = drafts.clone().to_compiled(&pool)?;
println!("{} takes {} values", stmt.sql, stmt.params().len());

// The values in the text, for a log line: … WHERE "status" = 'draft' …
tracing::debug!(sql = %drafts.to_sql_with_binds(&pool)?);
```

Scopes, soft delete, joins, the order and row locks are all in the text, in the dialect of the pool.

- **Never run the text of `to_sql_with_binds`.** It is for your eyes only. The values are not escaped for every server setting, and bytes are only described, like `'<binary 12 bytes>'`.
- **It shows secrets.** A password or token you filter by is in that text. `to_sql` has no values in it, and printing the result of `to_compiled` with `{:?}` shows how many values there are, not what they are.

### Comparison filters

The everyday filter methods, one per SQL operator. These are the field lookups (`__gt`, `__in`, `__icontains`, and so on) in typed form.

```rust
Post::objects().where_(Post::view_count.gt(100)).fetch(&pool).await?;
Post::objects().where_(Post::view_count.gte(100)).fetch(&pool).await?;
Post::objects().where_(Post::view_count.lt(100)).fetch(&pool).await?;
Post::objects().where_(Post::view_count.lte(100)).fetch(&pool).await?;
Post::objects().where_(Post::status.ne("archived")).fetch(&pool).await?;
Post::objects().where_(Post::id.is_in([1, 2, 3])).fetch(&pool).await?;
Post::objects().where_(Post::status.not_in(["draft", "deleted"])).fetch(&pool).await?;
Post::objects().where_(Post::title.like("%draft%")).fetch(&pool).await?;          // case-sensitive contains
Post::objects().where_(Post::title.ilike("%draft%")).fetch(&pool).await?;         // case-insensitive contains
Post::objects().where_(Post::title.ilike("Hello%")).fetch(&pool).await?;          // case-insensitive starts-with
Post::objects().where_(Post::deleted_at.is_null()).fetch(&pool).await?;
Post::objects().where_(Post::published_at.between(start, end)).fetch(&pool).await?;
```

On an enum field (`text_enum`, see [models](models.md#enum-fields-stored-as-text)) a
filter takes the enum, not a string: `Post::stage.eq(Stage::Live)`,
`Post::stage.is_in([Stage::Draft, Stage::Live])`. It binds the stored name.
`pluck::<Stage>("stage")` reads the enum too.

### Sorting results

Sort rows by one or more columns, by an expression, or with explicit control over where NULLs land. `Post::col.asc()` / `.desc()` give a typed key; `.order_by` takes one, an array of them, or the relaxed `&[("col", desc)]`:

```rust
use rustango::core::funcs::lower;
use rustango::core::{F, NullsOrder};

// 1. Plain field + ASC/DESC — implicit NULLS handling differs between
//    dialects; see the dialect note below.
Post::objects()
    .order_by([Post::published_at.desc(), Post::id.asc()])
    .fetch(&pool).await?;
// Relaxed: the same by name, checked at `.compile()`.
Post::objects()
    .order_by(&[("published_at", true), ("id", false)])
    .fetch(&pool).await?;

// 2. Explicit NULLS FIRST/LAST control — portable across PG, MySQL,
//    and SQLite. MySQL has no native `NULLS …` keyword; the writer
//    emulates with an `<col> IS NULL` pre-sort term so the on-wire
//    ordering matches PG/SQLite.
Post::objects()
    .order_by(Post::score.desc().nulls_last())
    .fetch(&pool).await?;
Post::objects()
    .order_by_with_nulls(&[("score", true, NullsOrder::Last)])
    .fetch(&pool).await?;

// 3. Any expression in the ORDER BY position — case-insensitive
//    title sort via `LOWER(title)`, computed sort keys via
//    `case() / when() / value()`, arithmetic over columns.
Post::objects()
    .order_by_expr(lower(Post::title.f()), false)
    .order_by_expr_with_nulls(Post::score.f() + 1_i64, true, NullsOrder::Last)
    .fetch(&pool).await?;
// Relaxed: `F("col")` names the column instead.
Post::objects()
    .order_by_expr(lower(F("title")), false)
    .fetch(&pool).await?;
```

**Per-dialect NULLS handling (no explicit `NullsOrder` set):**

| Dialect | ASC default | DESC default |
|---|---|---|
| PostgreSQL | NULLS LAST | NULLS FIRST |
| SQLite | NULLs first (smallest-value semantics) | NULLs last |
| MySQL | NULLs first (smallest-value semantics) | NULLs last |

The `ORDER BY` inside a window follows the same table. A window takes no `NullsOrder`, so `lag`, `row_number` or `first_value` over a column with NULLs may pick another row on PostgreSQL.

Use `.nulls_first()` / `.nulls_last()` on a typed key, or `.order_by_with_nulls(...)` / `.order_by_expr_with_nulls(...)`, to pin the placement; otherwise the database's native default applies. On MySQL the writer emits `<col> IS NULL <asc|desc>` ahead of the actual sort to emulate; the emitted SQL has two ORDER BY terms per pinned column but the semantic matches PG/SQLite.

**Chain composition.** `.order_by(...)`, `.order_by_with_nulls(...)`, and `.order_by_expr(...)` accumulate into one unified list in **registration order**. `.reorder(...)` takes the same keys and clears every prior order-by call. `.flip_order_by()` inverts every direction AND swaps `NullsOrder::First` ↔ `NullsOrder::Last` so the "NULLs at the same end" semantic survives an inversion (for explicit `First` / `Last`; the dialect-default behavior under `Default` still tracks direction).

**Before totals.** An order set before `.aggregate()`, `.annotate(...)` or `.values(...).annotate(...)` sorts the result when its column is part of the result. When it is not, the call fails with `QueryError::OrderNotInResult`: the rows of a group may differ in that column, so there is no value to sort by. An order given after the totals replaces it. With a `limit` or an `offset`, the order chooses which rows are counted, so it may name any column.

### Field names and column names

A typed column (`Post::author`) needs neither name. In the relaxed form, `filter`, `exclude`, `order_by`, `distinct_on`, `aggregate().group_by`, `aggregate().order_by` and a window's `partition_by` / `order_by` take the Rust field name: `author` for `#[rustango(column = "author_id")] author: ForeignKey<Author>`. `distinct_on`, `group_by`, the window keys and the aggregates (`sum("author")`) also take the column name. An unknown name is `QueryError::UnknownField` at `compile()`. `aggregate().order_by` also takes an annotation alias or a joined `alias.col`.

### Random ordering

Return rows in random order with `.order_random()`. It emits `ORDER BY RANDOM()` on PG and SQLite, `ORDER BY RAND()` on MySQL. Handy for banner rotation, sampling, or A/B-test bucket assignment without pulling rows into the app to shuffle them.

```rust
// Three random posts.
Post::objects()
    .order_random()
    .limit(3)
    .fetch(&pool).await?;

// Random tie-breaker after a primary sort: posts ordered by score
// descending, with ties shuffled.
Post::objects()
    .order_by(&[("score", true)])
    .order_random()
    .fetch(&pool).await?;
```

The IR variant carries no direction or NULLS clause: random ordering is unordered by definition, and the random key is computed per row (non-NULL).

**Performance caveat.** `ORDER BY RANDOM()` forces a **full table scan + in-memory sort by a per-row random key**. The query planner can't use an index. For tables much larger than memory, prefer the index-friendly pattern:

```rust
// Coin-flip offset; range-scans the PK index.
let max_id: i64 = Post::objects().max::<i64>("id", &pool).await?.unwrap_or(0);
let offset = rand::random::<u32>() as i64 % max_id.max(1);
Post::objects()
    .where_(Post::id.gte(offset))
    .order_by(&[("id", false)])
    .limit(1)
    .fetch(&pool).await?;
```

The trade-off: adjacency in the result rows mirrors PK adjacency, so it's not "uniformly random" in the strict sense. But it is free of the full-table-scan cost.

### Pagination

Fetch one page of results at a time. `.limit(size).offset(...)` is the simple page-number form; the cursor form ("everything after the last id I saw") scales better on large tables.

```rust
// Page-number — page 2 of 50-row pages = LIMIT 50 OFFSET 50.
let page = Post::objects().limit(50).offset(50).fetch(&pool).await?;

// Cursor (manual — no auto-next-token from QuerySet)
let next = Post::objects()
    .where_(Post::id.gt(last_id))
    .order_by(&[("id", false)])
    .limit(50)
    .fetch(&pool).await?;
```

For HTTP-side cursor pagination, use `ViewSet::cursor_pagination("id")` instead.

A negative limit or offset is a mistake, so it fails with `QueryError::NegativeSlice` before the query runs. This also covers `paginate`, `for_page`, `take` and `chunk` with a negative page size. `limit(0)` is fine: it returns no rows. If the number comes from a request, clean it first: `n.clamp(1, 100)`.

`paginate` stays inside a limit and offset you set before it. With `limit(100)`, pages of 20 end after page 5, and the total is at most 100.

### Fetching rows into a map

Look up many rows by a list of values and get them back as a `HashMap` keyed by that column. Use `.in_bulk(...)` for "fetch these N rows in one round trip, indexed by id." A `HashMap<K, V>` is Rust's dictionary/hash table.

```rust
use std::collections::HashMap;
use rustango::sql::Auto;

// Default shape: keyed by the Auto<i64> PK.
let books: HashMap<i64, Book> = Book::objects()
    .in_bulk(Book::id, [1_i64, 2, 3], |b| match b.id {
        Auto::Set(v) => v,
        Auto::Unset  => unreachable!("fetched row has Auto::Set PK"),
    }, &pool)
    .await?;
assert_eq!(books[&1].title, "The Rust Programming Language");

// `field_name=` equivalent — key by any unique column.
let by_isbn: HashMap<String, Book> = Book::objects()
    .in_bulk(Book::isbn, ["isbn-1".to_string()], |b| b.isbn.clone(), &pool)
    .await?;
```

Composes with prior `.where_()` filters: the `IN`-list AND-joins with the existing WHERE. Empty `ids` short-circuits with an empty map (no SQL is issued). The closure handles `Auto<T>` / `ForeignKey<T, K>` unwrap explicitly, giving callers control over how the key materializes.

Tenant-scoped sibling: `in_bulk_on(column, ids, extract, &executor)` takes any `SqlExecutor`. Pair it with `tenant.conn().await?` for schema-mode tenants.

A statement holds at most 65535 binds (32766 on SQLite). `in_bulk`, `find_many`, `destroy` and prefetches given a pool split a long key list over several statements. Where a list cannot be split, the call returns `ExecError::InListUnsplittable { table, keys, max }`, with `max` the binds left. That happens for an `IN` list in a `QuerySet` filter that goes past the cap, for a prefetch or `in_bulk` whose limit or offset would apply per batch, and for `in_bulk_on` with more keys than one list holds, since one executor runs one statement. The statement is not sent. Run it on a pool, or send fewer keys.

### Locking rows for update

Lock the rows you select so no other transaction can change them until you commit. This is the standard way to claim work or prevent lost updates. Call `.select_for_update()`; it appends `SELECT … FOR UPDATE` (or a variant) and the lock lasts for the surrounding transaction.

```rust
// Canonical "claim next available row" pattern. Worker A grabs the
// lowest-priority pending job; concurrent worker B with SKIP LOCKED
// skips A's row and grabs the next instead — no blocking.
let mut tx = rustango::sql::write_transaction(&pool).await?;
let claim: Vec<Job> = Job::objects()
    .where_(Job::status.eq("pending"))
    .order_by(&[("priority", false)])
    .limit(1)
    .select_for_update()
    .skip_locked()
    .fetch_on(&mut tx).await?;
// ... mark claim[0] as in-progress, do work ...
tx.commit().await?;
```

**Builder methods**: chain them to opt in:

- `.select_for_update()`: plain `FOR UPDATE`.
- `.for_share()`: a shared lock, see [below](#a-shared-lock).
- `.skip_locked()`: append `SKIP LOCKED`; rows held by another tx are silently filtered out instead of blocking.
- `.nowait()`: append `NOWAIT`; surface a driver error immediately if any matching row is locked. Mutually exclusive with `skip_locked` (writer picks the more permissive `SKIP LOCKED` if both are set).
- `.no_key()`: emit `FOR NO KEY UPDATE` instead (PG 9.3+). Weaker lock that doesn't block writers touching only non-key columns.
- `.of(&["table_or_alias", …])`: restrict the lock to specific tables when the query JOINs.

Calling `.skip_locked()` / `.nowait()` / `.no_key()` / `.of(…)` without a prior `.select_for_update()` or `.for_share()` implicitly enables the `FOR UPDATE` lock.

**Tri-dialect behaviour:**

| Dialect | Behaviour |
|---|---|
| PostgreSQL | Full support: every flag emits its native syntax. |
| MySQL 8.0.1+ | Supports everything except `NO KEY`. That flag falls back to plain `FOR UPDATE` (the stricter lock). |
| MariaDB | Like MySQL, but it has no `OF`: every table the query reads is locked. `SKIP LOCKED` needs MariaDB 10.6. |
| SQLite | No row-level lock syntax; the writer emits no clause. Open the transaction with `rustango::sql::write_transaction(&pool)`: it takes the database write lock at `BEGIN`, so a second worker waits and then sees the claimed row. A `transaction_pool` one locks nothing until it writes, and the second writer fails with `SQLITE_BUSY`. An `atomic` block does the same: its outermost SQLite block starts with `BEGIN IMMEDIATE`. |

**Must run inside a transaction.** `FOR UPDATE` outside a tx is a no-op on PostgreSQL (the implicit single-statement tx releases the lock immediately) and an error on MySQL. Open it with `rustango::sql::write_transaction(&pool)` and read with `.fetch_on(&mut tx)`; that works on every backend.

#### A shared lock

Sometimes you only read a row, but it must not change until you are done. Call `.for_share()`. Others can still read the row and take a shared lock too. Nobody can change or delete it until your transaction ends.

```rust
use rustango::sql::{write_transaction, FetcherPool as _};

let mut tx = write_transaction(&pool).await?;
// The author cannot be deleted while we add a post.
let author = Author::objects()
    .where_(Author::name.eq("Ada"))
    .for_share()
    .fetch_on(&mut tx)
    .await?;
// ... insert the post on `tx` ...
tx.commit().await?;
```

It works with `.skip_locked()`, `.nowait()` and `.of(…)`. `.no_key()` changes nothing here. If you call both `.for_share()` and `.select_for_update()`, the last one wins.

| Database | What is sent |
|---|---|
| PostgreSQL, MySQL 8 | `FOR SHARE` |
| MariaDB | `LOCK IN SHARE MODE` |
| SQLite | nothing, as for `.select_for_update()`; `write_transaction` keeps other writers out |

Do you want to change the row itself? Then use `.select_for_update()`. Two transactions that share a row and both try to write it wait for each other, and the database stops one with a deadlock error.

### Limiting how long a write waits for a busy table

An `ALTER TABLE` or `LOCK TABLES` keeps a whole table for itself, and MySQL lets other writes wait up to a year for it. `.table_lock_wait(limit)` makes one insert or update give up earlier. No session setting changes, so the next statement waits as before.

```rust
use std::time::Duration;
use rustango::sql::update_on;

let update = Job::objects()
    .where_(Job::id.eq(7))
    .update()
    .set("status", "done")
    .compile()?
    .table_lock_wait(Duration::from_secs(2));
match update_on(&update, &pool).await {
    Ok(changed) => println!("{changed} changed"),
    Err(e) if e.is_transient() => println!("the table is busy, try later"),
    Err(e) => return Err(e.into()),
}
```

An insert takes it too: `InsertQuery::new(..).table_lock_wait(limit)`, run with `insert_on`.

| Database | What happens |
|---|---|
| MySQL | Counted in whole seconds, rounded up, at least 1. A locked *row* still waits `innodb_lock_wait_timeout` (50 s by default): MySQL cannot change that for one statement. |
| MariaDB | The same, and the wait for a locked row ends too. |
| PostgreSQL | It has no limit for one statement: the call returns `SqlError::FeatureNotSupportedInDialect` and sends nothing. |
| SQLite | No table locks, so nothing changes. The pool's busy timeout bounds the wait for the file. |

### Combining queries (union, intersection, difference)

Merge two or more queries over the same model with SQL set operators: `.union()`, `.intersection()`, and `.difference()`.

```rust
// Posts that are EITHER drafts OR currently in review.
let inbox: Vec<Post> = Post::objects()
    .where_(Post::status.eq("draft"))
    .union(Post::objects().where_(Post::status.eq("review")))
    .order_by(&[("created_at", true)])
    .limit(50)
    .fetch(&pool).await?;
```

**Builder methods**:

| Method | SQL | Semantic |
|---|---|---|
| `.union(other)` | `UNION` | Combine + deduplicate |
| `.union_all(other)` | `UNION ALL` | Combine, keep duplicates (cheaper, no DISTINCT pass) |
| `.intersection(other)` | `INTERSECT` | Rows in BOTH querysets |
| `.difference(other)` | `EXCEPT` | Rows in first queryset but NOT others |

Every method takes `QuerySet<T>`. Both branches must target the same model `T`, so the column shape matches by construction (verified at compile time by Rust's generics). Calls accumulate; mixing operators in one chain is allowed (`a.union(b).intersection(c)` evaluates left-to-right on every backend, as `(a ∪ b) ∩ c`).

**Outer modifiers apply to the merged result**:

```rust
// Outer .order_by() / .limit() / .offset() / .select_for_update()
// set AFTER the union apply to the combined resultset, NOT per-branch.
let page: Vec<Post> = qs_a
    .union(qs_b)
    .union(qs_c)
    .order_by(&[("id", false)])    // sorts the merged rows
    .limit(20)                     // caps the merged count
    .offset(40)                    // skips into the merged result
    .fetch(&pool).await?;

// Per-branch ORDER BY / LIMIT stay INSIDE the branch's parens:
let mixed = qs_a
    .union(qs_b.order_by(&[("id", true)]).limit(5))   // branch picks its top 5
    .fetch(&pool).await?;
```

**Tri-dialect**: PostgreSQL + SQLite support all four operators on every version **Rustango** supports. MySQL 8.0+ supports `UNION`/`UNION ALL`; `INTERSECT`/`EXCEPT` landed in MySQL 8.0.31. Older MySQL versions surface the driver's syntax error at fetch time. There is no client-side gate. On MariaDB, `exists` and relation filters refuse a set operation that holds another one or a branch with its own limit (error 1054): its inner query cannot see the outer row.

**Filter each queryset before you combine them.** After a set operation you can still sort, limit, skip, lock, or call `.none()`: these work on the merged rows. A filter, a join, `.distinct()`, `.select_related(..)`, `.with_trashed()` or a scope change is an error, `QueryError::AfterSetOperation`, because it would reach only the first queryset. `.find(..)`, `.contains_pk(..)` and `.in_bulk(..)` add a filter themselves, so they fail too. So does a prefetch whose child queryset is a set operation. `.earliest(..)` and `.latest(..)` work on a column that cannot be NULL. Sort the merged rows by the model's own columns: `.order_by("author__name")` there is `QueryError::RelatedOrderAfterSetOperation`, because the merged rows have no author to look at.

```rust
let mine = Post::objects().where_(Post::author_id.eq(42));
let shared = Post::objects().where_(Post::published.eq(true));
// Wrong: an error.
let drafts = mine.clone().union(shared.clone()).where_(Post::status.eq("draft"));
// Right.
let drafts = mine
    .where_(Post::status.eq("draft"))
    .union(shared.where_(Post::status.eq("draft")));
```

**A bad branch is an error, not a panic.** When the queryset you pass to `.union(..)`, `.union_all(..)`, `.intersection(..)` or `.difference(..)` has a mistake, such as a misspelled column or a negative limit, the combined query keeps that error. You get it from `.fetch(..)`, `.count(..)` or `.compile()`. The first mistake wins. If you already hold a compiled query, pass it with `.with_compound(SetOp::Union, branch)`.

### Queries you cannot write with

`delete()` and `update()` need a plain list of rows. A queryset with a set operation, a `join` or a `distinct_on` is refused: `QueryError::SetOperationDml`, `JoinDml` or `DistinctOnDml`. Nothing is written. Read the keys first, then write by key:

```rust
// The newest draft of each author.
let newest = Post::objects()
    .where_(Post::status.eq("draft"))
    .distinct_on(&["author_id"])
    .order_by(&[("author_id", false), ("created_at", true)])
    .values_list_flat("id")
    .fetch::<i64>(&pool).await?;
Post::destroy(newest, &pool).await?;
```

### Streaming large result sets

Process a huge table without loading it all into memory. Call `.iterator(chunk_size)`; it fetches `chunk_size` rows at a time (via `LIMIT N OFFSET M`) and never buffers the whole result set. Reach for it on million-row exports, ETL pipelines, and batch jobs.

```rust
// 1. Whole-chunk loop — process N rows at a time.
let mut iter = Post::objects()
    .where_(Post::published.eq(true))
    .order_by(&[("id", false)])
    .iterator(2_000)?;
while let Some(chunk) = iter.next_chunk(&pool).await? {
    for post in chunk { /* … */ }
}

// 2. Row-by-row loop — buffer one chunk internally, yield one row.
let mut iter = Post::objects().order_by(&[("id", false)]).iterator(2_000)?;
while let Some(post) = iter.next_row(&pool).await? {
    /* … */
}
```

**Set an `order_by`.** `OFFSET` against a query with no stable sort returns unpredictable rows across chunks. Typically you use `.order_by(&[("pk", false)])` so each chunk picks up cleanly. The method doesn't enforce ordering (some queries legitimately want no sort, e.g. a one-shot drain), but unsorted iteration is a footgun.

**Trade-off vs server-side cursors.** This is a simple LIMIT/OFFSET chunker. On a btree-indexed sort column, PostgreSQL scans the first N rows before returning the (N+1)th, so deep pagination is `O(n²)` total work. For a 10M-row drain this matters; for 100k rows it usually doesn't. The chunker wins on portability (works on all backends with no transaction overhead) and simplicity (no cursor lifecycle management). For truly streaming reads on PG, drop into raw sqlx on a held connection (`pool.acquire()`, then `sqlx::query(...).fetch(...)` on the Postgres arm of `conn.conn()`). There the extended protocol streams from the server without offset reseek.

**Mixing `next_chunk` and `next_row` on the same iterator is safe.** The internal `VecDeque` buffer drains in row order before any new DB fetch, so `next_chunk` after a partial `next_row` drain yields the remaining buffered rows first, then continues with fresh chunks.

Both `.rows_seen()` (cumulative count) and `.is_exhausted()` (post-drain flag) are available for progress reporting and termination checks.

**Concurrent-write hazard.** Each chunk is a separate query, so rows inserted/deleted between chunks can be skipped or duplicated (the classic OFFSET-pagination "windowing" problem). For read-only / append-only tables (the typical export use case) this isn't a concern. For tables being written concurrently, run the loop inside an `atomic` block on the same pool: each chunk then runs on the block's transaction and pages by primary key (see below). With a `transaction_pool` handle, which `ChunkedIter` cannot take, hand-roll the chunked SELECT against the tx instead:

```rust
let mut tx = rustango::sql::transaction_pool(&pool).await?;
rustango::sql::raw_execute_tx("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ", vec![], &mut tx)
    .await?;

// Hand-loop LIMIT/OFFSET chunks against the tx with `.fetch_on(&mut tx)`,
// so every chunk reads from the same snapshot.
let chunk_size = 2_000_i64;
let mut offset = 0_i64;
loop {
    let rows: Vec<Post> = Post::objects()
        .order_by(&[("id", false)])
        .limit(chunk_size)
        .offset(offset)
        .fetch_on(&mut tx)
        .await?;
    if rows.is_empty() { break; }
    for post in &rows { /* … */ }
    if (rows.len() as i64) < chunk_size { break; }
    offset += rows.len() as i64;
}
tx.commit().await?;
```

**Inside an `atomic` block.** Given the block's pool, each chunk runs on the block's transaction: it sees the block's writes, keeps the row locks of `.select_for_update()` until the commit, and pages by primary key (`WHERE pk > last`) instead of `OFFSET`, so rows the loop moves out of the filter are not skipped. The queryset must be ordered by the primary key (either direction) or not at all, select the primary key, and not be a set operation; otherwise `next_chunk` returns `ExecError::InAtomic`. See [Transactions](transactions.md#iterating-in-a-block).

**Outside a block `select_for_update()` doesn't propagate across chunks.** Row locks are released at the end of each chunk's implicit transaction. For a locked drain on a `transaction_pool` handle you have two paths, each with a trade-off:

- **Whole-result `.fetch_on(&mut tx)`**: single round trip, full `Vec<T>` in memory. Fine when the result fits.
- **Hand-rolled LIMIT/OFFSET inside the tx**: same shape as the snapshot-isolation snippet above; chunks stay streamed but you're outside the `ChunkedIter` API.

**`chunk_size` must be > 0.** Zero or negative values panic. Pick a value that fits your row-size budget (`2000` is a good start; reasonable for narrow rows, lower for wide TEXT/JSONB columns).

### Selecting specific columns

Fetch just a few columns instead of whole `Post` structs. Use these when you only need a couple of columns off a wide table, or when the result feeds dynamic code (templates, CSV export, JSON). You get maps, tuples, or a flat typed list back instead of model instances.

```rust
use rustango::core::SqlValue;
use std::collections::HashMap;

// 1. Column-keyed map per row.
let rows: Vec<HashMap<String, SqlValue>> = Post::objects()
    .where_(Post::published.eq(true))
    .order_by(&[("id", false)])
    .values_dict(&["id", "title"])
    .fetch(&pool).await?;

// 2. Ordered tuple per row.
//    Cell ordering matches the column-list argument.
let rows: Vec<Vec<SqlValue>> = Post::objects()
    .values_list(&["title", "id"])  // title first, id second
    .fetch(&pool).await?;

// 3. Single-column typed scalar.
//    Returns Vec<U> directly via sqlx's typed scalar path.
let ids: Vec<i64> = Post::objects()
    .where_(Post::published.eq(true))
    .values_list_flat("id")
    .fetch::<i64>(&pool).await?;
```

**Three builders, one IR.** All three set `SelectQuery::projection` to the validated column list. The SQL is identical across the three terminal shapes; only the row-decode differs:

| Builder | SQL shape | Returns |
|---|---|---|
| `.values_dict(&[cols])` | `SELECT col1, col2 FROM …` | `Vec<HashMap<String, SqlValue>>` |
| `.values_list(&[cols])` | `SELECT col1, col2 FROM …` | `Vec<Vec<SqlValue>>` (ordered by `cols`) |
| `.values_list_flat(col)` | `SELECT col FROM …` | `Vec<U>` (typed, via `fetch::<U>(...)`) |

**Works with the rest of the query chain.** `.where_()`, `.filter()`, `.order_by()`, `.limit()`, `.offset()`, and the set operators (`.union()` / `.intersection()` / `.difference()`): every method called BEFORE `.values_*` carries through. The values builders are terminal (nothing chains after them), so set the query shape first, then fetch. A set operation ordered by a column the projection leaves out also compares that column, then drops it from the rows.

**Validation at `.compile()` / `.fetch()` time:**
- Empty column list (`.values_dict(&[])`) → [`QueryError::EmptyValuesProjection`].
- Typo'd column name (`.values_dict(&["nope"])`) → [`QueryError::UnknownField`].

**Tri-dialect: identical projection emission across PG / MySQL / SQLite** (only the identifier quoting differs). For `.values_list_flat::<U>(...)`, `U` must implement sqlx's `Decode + Type` on every backend the binary targets. Common picks (`i64`, `i32`, `String`, `bool`, `f64`) work universally.

**`.values()` is for totals.** `QuerySet::values(cols)` starts a GROUP BY and needs an `.annotate(...)` after it; without one, `.compile()` gives `QueryError::ValuesRequiresAggregate`. To read only some columns, use `.values_dict()`, `.values_list()` or `.values_list_flat()`.

### Including or excluding columns

Same idea as the previous section, but in include/exclude shape: `.only("id", "name")` keeps only the named columns, `.defer("big_field")` keeps everything except them. Use these on wide tables where large TEXT / BLOB / JSONB columns make list views expensive to read:

```rust
// .only(...) — fetch only the named columns.
let rows: Vec<HashMap<String, SqlValue>> = Post::objects()
    .where_(Post::published.eq(true))
    .only(&["id", "title"])
    .fetch(&pool).await?;

// .defer(...) — fetch everything except the named columns.
// Useful for "list view: skip body / metadata / large JSON".
let rows: Vec<HashMap<String, SqlValue>> = Post::objects()
    .defer(&["body", "raw_html"])
    .fetch(&pool).await?;
```

**Semantics**: `.only(&[cols])` is a synonym for `.values_dict(cols)`: same IR, same return shape, separate entry point that reads better at the call site. `.defer(&[cols])` computes the complement against the model schema (every scalar column on the model EXCEPT the listed ones) and routes to the same path.

**Caveat: you do not get model structs back.** `.only()` / `.defer()` return `Vec<HashMap<String, SqlValue>>` (or `Vec<Vec<SqlValue>>` if you swap in `.values_list(...)` instead), not partially-filled `Post` values, and nothing lazy-loads the columns you left out. Typed partial-row decode is queued for a future slice.

**PostgreSQL column types.** A range comes back as `SqlValue::RangeLiteral` (`[1,10)`), an hstore, a vector and a point as `SqlValue::HStore`, `Vector` and `Geometry`, and an array as a JSON array in `SqlValue::Json`.

**Typo-safety**: `.defer(&["nope_col"])` surfaces `QueryError::UnknownField` at `.compile()` time. The typo doesn't silently turn into "project all columns." `.only(&[])` surfaces `QueryError::EmptyValuesProjection`; `.defer(&[])` is a semantic no-op (projects every column).

### Matching with regular expressions

Match a column against a regex pattern. `.regex()` is case-sensitive, `.iregex()` case-insensitive, and `.not_regex()` / `.not_iregex()` are the negated forms.

```rust
use rustango::core::Column as _;

// Names starting with "al" (case-sensitive).
User::objects()
    .where_(User::name.regex("^al.*"))
    .fetch(&pool).await?;

// Names starting with "al" — case-insensitive.
User::objects()
    .where_(User::name.iregex("^al.*"))
    .fetch(&pool).await?;

// Negated: exclude names starting with "admin" (case-sensitive).
User::objects()
    .where_(User::name.not_regex("^admin"))
    .fetch(&pool).await?;

// Lookup-suffix string form.
User::objects()
    .filter("name__iregex", "^bob")
    .fetch(&pool).await?;
```

**Tri-dialect emission**:

| Dialect | Case-sensitive | Case-insensitive | Notes |
|---|---|---|---|
| PostgreSQL | `<col> ~ ?` / `<col> !~ ?` | `<col> ~* ?` / `<col> !~* ?` | Native POSIX operators |
| MySQL | `` `col` REGEXP CONCAT('(?-i)', ?) `` / `NOT REGEXP` | `` `col` REGEXP CONCAT('(?i)', ?) `` / `NOT REGEXP` | Inline ICU/PCRE flag, whatever the collation |
| SQLite | `"col" REGEXP ?` / `"col" NOT REGEXP ?` | `"col" REGEXP ('(?i)' \|\| ?)` / `NOT REGEXP` | Needs the `regexp` user-function loaded on the connection |

**SQLite requires a registered `regexp` user-function**: it's not built in. sqlx-sqlite 0.8 does **not** register one by default. Two paths to enable it:

1. **Easy**: enable sqlx-sqlite's `regexp` cargo feature, then opt the connection in:
   ```rust
   use sqlx::sqlite::SqliteConnectOptions;
   let opts = SqliteConnectOptions::new()
       .filename("app.db")
       .with_regexp();  // gated on sqlx-sqlite/regexp
   ```
2. **Manual**: register a Rust closure via `SqliteConnection::lock_handle()` + raw FFI (`sqlite3_create_function_v2`).

Without one, the query emits valid `REGEXP` SQL that SQLite rejects at execution with `no such function: regexp` (it parses fine; `tests/regex_sqlite_live.rs` pins this).

**Pattern dialect differs across backends.** PostgreSQL uses POSIX extended regex; MySQL uses ICU-based regex with its own flavor; SQLite delegates to whatever the user-function implements (typically Rust's `regex` crate). Patterns that lean on dialect-specific syntax (e.g. PG's `\m` / `\M` word boundaries) don't round-trip. Stick to the portable subset (`^`, `$`, `.`, `*`, `+`, `?`, `[...]`, `()`, `|`) if the same model is queried from multiple backends.

**Non-string values are rejected at `.compile()`**: passing `SqlValue::I64(42)` to `__regex` surfaces `QueryError::InvalidLookupValue { suffix: "regex", expected: "SqlValue::String(<regex pattern>)", … }` rather than silently casting.

---

## Computed values & database functions

Let the database compute things instead of pulling rows into the app, mutating them, and writing them back. `F("col")` refers to a column by name, and the `funcs::*` builders wrap scalar SQL functions like `LOWER` or `COALESCE`. Together they unlock three patterns that plain value-based `.set()` / `.where_()` can't express:

### Atomic increments (no read-modify-write race)

The classic counter bug (fetch a row, bump a field, save) loses updates when two requests run at once. `Post::view_count.f() + 1` collapses the round-trip into a single `UPDATE`, so the database holds the row lock for you. `Column::set_expr` builds the typed assignment and `set_typed` adds it; `Column::set(value)` is the plain-value form:

```rust
use rustango::core::F;
use rustango::sql::UpdaterPool as _;

let post_id: i64 = 42;
Post::objects()
    .eq("id", post_id)
    .update()
    .set_typed(Post::view_count.set_expr(Post::view_count.f() + 1_i64))
    .set_typed(Post::status.set("popular"))
    .execute(&pool).await?;

// Relaxed: the field by name and `F("col")`, checked at `.compile()`.
Post::objects()
    .eq("id", post_id)
    .update()
    .set_expr("view_count", F("view_count") + 1_i64)
    .execute(&pool).await?;
```

Tri-dialect: emits `views = ("views" + $1)` on PG, ``views = (`views` + ?)`` on MySQL, identical on SQLite. The arithmetic is parenthesized so nested operations stay unambiguous: `F("a") + F("b") * 2`.

Supported operators: `+ - * / %` plus `& | ^ << >>` (bitwise; XOR on SQLite emits a clear `OpNotSupportedInDialect` since SQLite has no XOR symbol).

### Comparing two columns in a filter

Filter on one column against another, not against a literal. For example, `Reservation start_date < end_date` to sanity-check a row, or `Inventory available > reserved` to find rows with capacity. The right side can be a column of the same model, bare or in arithmetic:

```rust
use rustango::core::{Column as _, F};

// `views > view_count * 2`; a column of another model does not compile.
let hot = Post::objects()
    .where_(Post::views.gt_expr(Post::view_count.f() * 2_i64))
    .where_(Post::view_count.lt_expr(Post::views))
    .fetch(&pool).await?;

// Relaxed: `F("col")` names the right-hand column. Combine with literal predicates.
let oversold = Post::objects()
    .where_(Post::views.lt_expr(F("view_count")))
    .where_(Post::is_active.eq(true))
    .fetch(&pool).await?;
```

The `*_expr` family (`eq_expr`, `ne_expr`, `lt_expr`, `lte_expr`, `gt_expr`, `gte_expr`) mirrors the literal `eq`, `ne`, … methods but takes an expression on the right side: a column of the same model (`Post::views`, `Post::views.f() * 2`), a column ref by name (`F("col")`, `F("price") * 2`), or a function result (next section).

### Scalar functions — text, math, NULL handling

`rustango::core::funcs` ships 77 scalar builders. The most-used ones, grouped:

| Group | Builders |
|---|---|
| **Text** | `lower`, `upper`, `length`, `trim`, `ltrim`, `rtrim`, `concat`, `substr`, `replace` |
| **Math** | `abs`, `ceil`, `floor`, `round` (1-arg) / `round_to` (2-arg precision) |
| **Trigonometry** | `sin`, `cos`, `tan`, `atan2`, `radians`, `degrees` |
| **NULL** | `coalesce`, `greatest`, `least`, `nullif` |

```rust
use rustango::core::funcs::{lower, upper, concat, coalesce, trim, abs, round};
use rustango::core::F;
use rustango::sql::UpdaterPool as _;

let id: i64 = 42;
// Normalize on write.
User::objects()
    .eq("id", id)
    .update()
    .set_expr("email", lower(trim(F("email"))))
    .execute(&pool).await?;

// Build a derived column from two FKs + a literal.
User::objects()
    .update()
    .set_expr(
        "display_name",
        concat([F("first").into(), " ".into(), F("last").into()]),
    )
    .execute(&pool).await?;

// First non-NULL fallback.
User::objects()
    .update()
    .set_expr(
        "label",
        coalesce([F("nickname").into(), F("username").into(), "anonymous".into()]),
    )
    .execute(&pool).await?;

// Function on the WHERE rhs.
User::objects()
    .where_(User::email_norm.eq_expr(lower(F("email_norm"))))
    .fetch(&pool).await?;

// Functions compose freely — `abs(round(F("score") * 100))` is one Expr.
Player::objects()
    .update()
    .set_expr("score_int", abs(round(F("score") * 100_f64)))
    .execute(&pool).await?;
```

### Tri-dialect behavior

Most functions emit identical SQL across PG / MySQL / SQLite. The divergent shapes are handled per-dialect transparently:

| Builder | PG | MySQL | SQLite |
|---|---|---|---|
| `concat([a, b])` | `(CAST(a AS TEXT) \|\| CAST(b AS TEXT))` | `CONCAT(a, b)` | `(a \|\| b)` |
| `substr(s, 1, 3)` | `SUBSTRING(s FROM 1 FOR 3)` | `SUBSTRING(s, 1, 3)` | `SUBSTR(s, 1, 3)` |
| `greatest([a, b])` | `GREATEST(a, b)` | `GREATEST(a, b)` | `MAX(a, b)` scalar |
| `least([a, b])` | `LEAST(a, b)` | `LEAST(a, b)` | `MIN(a, b)` scalar |
| `sin(x)`, `cos(x)`, `tan(x)`, `atan2(y, x)` | `SIN(x)`, … | `SIN(x)`, … | an error, see below |
| `radians(x)`, `degrees(x)` | `RADIANS(x)`, … | `RADIANS(x)`, … | `(x * 0.017453292519943295)`, … |

### Sines and angles

`sin`, `cos` and `tan` read an angle in radians, not in degrees. A full circle is 360 degrees, or 2π radians. `radians` turns degrees into radians, `degrees` turns them back. `atan2(y, x)` gives the angle of the point `(x, y)`; `y` comes first.

```rust
use rustango::core::funcs::{degrees, radians, sin};
use rustango::core::F;
use rustango::sql::UpdaterPool as _;

// How high does the ball go up? `angle` is in degrees.
Player::objects()
    .update()
    .set_expr("lift", sin(radians(F("angle"))) * F("speed"))
    .execute(&pool).await?;

// And back: radians to degrees. This one also works on SQLite.
Player::objects()
    .update()
    .set_expr("angle", degrees(F("angle_rad")))
    .execute(&pool).await?;
```

- The result is a floating point number, and `NULL` gives `NULL`. The last digits may differ between databases, so compare with a small tolerance.
- **SQLite has no `sin`, `cos`, `tan` and `atan2`.** The SQLite inside `sqlx` is built without its math functions, as for `sqrt` and `power`. You get `SqlError::OpNotSupportedInDialect` before anything runs. Read the row and work it out in Rust.

### Passing mixed arguments to a function

Functions that take a list of arguments (like `concat`) accept any iterable of `Expr`. Rust arrays must hold one type, so a mix of `F` (column) and `&str` (literal) won't type-check on its own. Call `.into()` once per element to lift each into an `Expr`:

```rust
concat([F("first").into(), " ".into(), F("last").into()])
//          ^^^^^^ each element lifted to Expr
```

Or build a `Vec<Expr>` and pass it directly. The shape and result are the same.

### Caveats

- **`length` counts characters** on every backend: `LENGTH` on PG and SQLite, `CHAR_LENGTH` on MySQL.
- **`round` and a half**: a decimal rounds away from zero on every backend (2.5 gives 3). In `round(x)` a float goes to the even number on PG and MySQL (2.5 gives 2), away from zero on SQLite. PG has `round_to` only for `numeric`: a float column or literal goes there and back for you, and any other float expression (`sqrt(…)`) needs a `cast` to `Decimal` first.
- **`greatest` / `least` and NULL**: PG skips a NULL argument. MySQL and SQLite give NULL as soon as one argument is NULL. Wrap the arguments in `coalesce` when a column may be NULL.
- **Lengths and places** (`lpad`, `rpad`, `repeat`, `substr`, `round_to`) take any integer type. On PG they must fit an `i32`.
- **`cast` to a whole number rounds**: 3.7 is 4, and -3.7 is -4. A half goes the way it does in `round`.
- **`cast` of a `DateTime` to `Date` or `Time`** gives the day or the time in UTC. SQLite keeps the time to the millisecond.
- **`round_to` with negative places** rounds to tens and hundreds: 1234.56 at -2 is 1200. On SQLite write the number itself: negative places that come from a column count as 0.
- **`greatest([single_arg])` / `least([single_arg])` on SQLite**: not supported. SQLite's `MAX(x)` with one arg is the *aggregate*, not the scalar, form. The writer returns `OpNotSupportedInDialect`. PG and MySQL accept the single-arg form as a no-op returning `x`. Wrap with at least one literal to stay portable.
- **`substr` with negative start**: PG treats negative as "start from char position N" (effectively clamps to 0); MySQL and SQLite treat negative as "count from end". Avoid negative starts in portable code.

### Date & time functions

The `now()`, `extract_*`, and `bucket()` builders work on dates and timestamps. Use them for cohort queries, time-bucket aggregates, and stamping the current time on write. It all happens in the database, without round-tripping rows through the app.

```rust
use rustango::core::funcs::{
    bucket, now,
    extract_year, extract_month, extract_weekday,
};
use rustango::core::{DateKind, F};

let id: i64 = 42;
// 1. Stamp server-side current time on write.
Post::objects()
    .eq("id", id)
    .update()
    .set_expr("published_at", now())
    .execute(&pool).await?;

// 2. Extract year / month / weekday into denormalized indexable
// columns so cohort + day-of-week queries are cheap.
Signup::objects()
    .update()
    .set_expr("bucket_year", extract_year(F("created_at")))
    .set_expr("bucket_month", extract_month(F("created_at")))
    .set_expr("weekday", extract_weekday(F("created_at")))
    .execute(&pool).await?;

// 3. Filter on the stored bucket — typed integer comparison, uses
// the index, portable across all three dialects.
let friday_signups = Signup::objects()
    .where_(Signup::weekday.eq(5_i64))            // 5 = Friday (0=Sun)
    .fetch(&pool).await?;

// 4. To filter on a range, compare the plain column with a time you work
// out in Rust. The database can then use the index on `created_at`. A
// function around the column would make it read every row.
use chrono::{Datelike, TimeZone};
use rustango::sql::UpdaterPool as _;
let this_year = chrono::Utc::now().year();
let year_start = chrono::Utc.with_ymd_and_hms(this_year, 1, 1, 0, 0, 0).unwrap();

let recent = Order::objects()
    .where_(Order::created_at.gte(year_start))
    .fetch(&pool).await?;

// 5. `bucket` gives the first day of the month (or week, year, …). Store it
// in a DATE column, or group by it: see "Sales per month" under Aggregations.
Order::objects()
    .update()
    .set_expr("day_bucket", bucket(F("created_at"), DateKind::Month))
    .execute(&pool).await?;
```

**Per-dialect emission:**

| Builder | PG | MySQL | SQLite |
|---|---|---|---|
| `now()` | `statement_timestamp()` | `UTC_TIMESTAMP(6)` | `strftime('%Y-%m-%dT%H:%M:%f000+00:00','now')` |
| `now_plus_secs(n)` | `(statement_timestamp() + make_interval(secs => CAST(n AS double precision)))` | `DATE_ADD(UTC_TIMESTAMP(6), INTERVAL n SECOND)` | `strftime(…, 'now', n \|\| ' seconds')` |
| `extract_year(x)` | `CAST(EXTRACT(YEAR FROM (x AT TIME ZONE 'UTC')) AS INTEGER)` | `YEAR(x)` | `CAST(strftime('%Y', x) AS INTEGER)` |
| `extract_week(x)` | `CAST(EXTRACT(WEEK FROM (x AT TIME ZONE 'UTC')) AS INTEGER)`: ISO 8601, range 1–53 | `WEEK(x, 3)`: ISO 8601 | ISO 8601, from the week's Thursday |
| `extract_weekday(x)` | `CAST(EXTRACT(DOW FROM (x AT TIME ZONE 'UTC')) AS INTEGER)` | `(DAYOFWEEK(x) - 1)` | `CAST(strftime('%w', x) AS INTEGER)` |
| `extract_quarter(x)` | `CAST(EXTRACT(QUARTER FROM (x AT TIME ZONE 'UTC')) AS INTEGER)` | `QUARTER(x)` | `((CAST(strftime('%m', x) AS INTEGER) + 2) / 3)` |
| `bucket(x, DateKind::Day)` | `DATE((x AT TIME ZONE 'UTC'))` | `DATE(x)` | `date(x)` |
| `bucket(x, DateKind::Month)` | `DATE_TRUNC('month', (x AT TIME ZONE 'UTC'))::date` | `DATE(CONCAT(LPAD(YEAR(x), 4, '0'), '-', LPAD(MONTH(x), 2, '0'), '-01'))` | `date(strftime('%Y-%m-01', x))` |

**Caveats specific to date/time:**

- **`bucket` always gives a date** (`chrono::NaiveDate`), on every database. The days are UTC days, unless you add `.zone(…)`.
- **`extract_weekday` is normalized to 0 = Sunday** across all three dialects. MySQL's native `DAYOFWEEK()` returns 1=Sunday, so the writer subtracts 1.
- **`extract_week` and `__week` are the ISO 8601 week** (Monday start, 1–53) on all three dialects: 2023-01-01 is week 52.
- **`extract_quarter` on SQLite** has no native quarter token, so the writer computes it from the month: `((month + 2) / 3)`. It works on all three dialects.
- **Everything is read in UTC**, on every database: PostgreSQL gets `AT TIME ZONE 'UTC'`, and MySQL and SQLite store the times in UTC. The time zone of the session changes nothing. For the days of another place, use `bucket(…).zone(…)`.

### CASE WHEN expressions

Build a SQL `CASE WHEN … THEN … ELSE … END` with the `case()` / `.when()` / `value()` builders. Use it for custom orderings, derived columns in `annotate`, computed defaults in `update`, and (paired with `Sum`) conditional aggregates.

```rust
use rustango::core::case::{case, value};
use rustango::core::{Column as _, F};
use rustango::core::funcs::lower;
use rustango::sql::UpdaterPool as _;

// Custom ordering — published posts first, drafts last.
Post::objects()
    .update()
    .set_expr(
        "priority",
        case()
            .when(Post::status.eq("published"), 0_i64)
            .when(Post::status.eq("review"), 1_i64)
            .when(Post::status.eq("draft"), 2_i64)
            .default(99_i64),
    )
    .execute(&pool).await?;

let ordered = Post::objects()
    .order_by(&[("priority", false), ("id", false)])
    .fetch(&pool).await?;

// Computed default on update — drafts get a lowercased title for
// the label, everything else uses the title verbatim.
Post::objects()
    .update()
    .set_expr(
        "label",
        case()
            .when(Post::status.eq("draft"), lower(F("title")))
            .default(F("title")),
    )
    .execute(&pool).await?;

// AND / OR composition in the WHEN predicate.
let viral = Post::status.eq("published").and(Post::views.gt(1_000_i64));
Post::objects()
    .update()
    .set_expr(
        "label",
        case()
            .when(viral, value("viral"))
            .when(Post::status.eq("published"), value("live"))
            .default(value("pending")),
    )
    .execute(&pool).await?;
```

**Builder shape:**

- `case()`: start a builder.
- `.when(condition, then)`: append a branch. `condition` is anything `Into<WhereExpr>` (typically `Column::eq()`, `.and()`, `.or()`); `then` is anything `Into<Expr>` (literal, `F()`, function call, nested `case()`).
- `.default(expr)`: set the optional `ELSE` branch. Omitting it produces a `CASE` that returns `NULL` for unmatched rows (SQL standard).
- `.build()` or `.into()`: finalize into an `Expr` for `set_expr` / `eq_expr` / `annotate`.
- `value(literal)`: sugar for `Expr::Literal(...)`. It is optional, as bare literals coerce via `Into<Expr>`, but `value("…")` reads explicitly as "this is a string literal, not a column ref".

**Tri-dialect emission:**

`CASE WHEN … THEN … [ELSE …] END` is SQL-92 standard. It is emitted identically across PG, MySQL, and SQLite. No dialect dispatch in the writer.

**Caveats:**

- **Empty branches**: `case().build()` with no `.when(...)` calls is rejected at emit time with `SqlError::EmptyCaseBranches`. SQL requires at least one `WHEN` clause. An empty `WHEN` condition (e.g. `WhereExpr::And(vec![])`) is rejected with `SqlError::EmptyCaseWhenCondition` for the same reason.
- **Type unification across branches**: every dialect picks a common type from the `THEN` and `ELSE` values. Mixing types (`THEN 1_i64` + `ELSE "string"`) can throw a runtime cast error or coerce surprisingly. Stick to one type per `CASE`.
- **Performance**: each row evaluates `WHEN` predicates in order until one matches (first-match-wins, per row). Cost grows with the number of branches and the cost of the predicates. For many fixed-string mappings, a join against a small lookup table can be cheaper and more readable.

### Subqueries (EXISTS, IN, scalar)

Embed one query inside another. These builders cover most "does a related row exist?" and "is this value in that set?" patterns:

| Builder | Shape | Use it for |
|---|---|---|
| `exists(qs)` | `EXISTS (SELECT … FROM …)` | "Authors who have at least one book" |
| `not_exists(qs)` | `NOT EXISTS (SELECT …)` | "Authors with no books" (anti-join) |
| `in_subquery(col, qs)` | `<col> IN (SELECT …)` | "Posts in any public category" |
| `not_in_subquery(col, qs)` | `<col> NOT IN (SELECT …)` | Inverse of the above |
| `subquery(qs)` | `(SELECT …)` as a scalar | Computed default in `set_expr` |
| `outer_ref(col)` | `"<outer_table>"."<col>"` | Reference outer row from inside any of the above |

```rust
use rustango::core::subquery::{exists, not_exists, in_subquery, outer_ref};
use rustango::core::{Column as _, WhereExpr};

// "Authors with no books" — the canonical anti-join. Build the inner
// queryset first so its compile() catches typos; embed via not_exists.
let no_books = Book::objects()
    .where_(Book::author_id.eq_expr(outer_ref("id")))
    .compile()?;
let orphans = Author::objects()
    .where_raw(not_exists(no_books))
    .fetch(&pool).await?;

// "Authors who have a published book of more than 100 pages" — the
// inner predicate combines a correlation (outer_ref) with literal
// filters in the same WHERE.
let inner = Book::objects()
    .where_(Book::author_id.eq_expr(outer_ref("id")))
    .where_(Book::status.eq("published"))
    .where_(Book::pages.gt(100_i64))
    .compile()?;
let long_writers = Author::objects()
    .where_raw(exists(inner))
    .fetch(&pool).await?;

// Compose EXISTS with an OR.
let inner = Book::objects()
    .where_(Book::author_id.eq_expr(outer_ref("id")))
    .compile()?;
let featured = Author::objects()
    .where_raw(WhereExpr::Or(vec![
        Author::name.eq("Carol").into(),
        exists(inner),
    ]))
    .fetch(&pool).await?;
```

**Nested correlation works.** OuterRef inside a doubly-nested subquery resolves to the *immediate* enclosing scope. The writer maintains a scope stack as it descends, so `EXISTS (Book WHERE id = outer.id AND EXISTS (Comment WHERE book_id = outer.id))` resolves the inner `outer.id` to `Book.id`, not to the outermost `Author.id`. Use `outer_ref(...)` twice if you really do need to reach two scopes up.

**Errors:**

- **`OuterRefOutsideSubquery`**: emitting `outer_ref("col")` at the top level (not inside any subquery wrapper) is a programming error. The writer raises this loudly with the column name so the call site is easy to find.

**Caveats:**

- **`IN (SELECT …)` projection narrowing**: PG strictly requires the inner SELECT to project exactly one column for the `<col> IN (…)` form. Narrow the inner queryset with `values_list_flat`: `in_subquery("id", Book::objects().values_list_flat("author_id").compile()?)` projects only `author_id` on every backend. A plain `QuerySet::compile()` projects every model column, so pass it only for a single-column model.
- **Scalar `subquery(...)` requires a one-column-one-row inner**: the SQL emitted is `SET col = (SELECT …)`. If the inner produces more than one row, the database errors at runtime. Constrain via `.limit(1)` and either narrow the projection with `values_list_flat` or design the inner around a uniqueness invariant.
- **Subquery compile-time validation lives on the inner queryset**: column typos surface at the inner `queryset.compile()?` call, not at the outer query's `compile()`. Build the inner first and propagate `?`.

### When to drop to raw SQL instead

The table above is a selection, not the whole set. `funcs` also has `cast`, the full-text family (`to_tsvector`, `plainto_tsquery`, `websearch_to_tsquery`, `ts_rank`, `ts_headline`), JSON path (`json_path`, `json_path_indexed`, `json_array_length`) and hashes (`md5`, `sha1`, `sha256`). Window functions are a separate module, `rustango::core::window`, documented below. For anything else the expression tree doesn't reach, see the [Raw SQL escape hatch](#raw-sql-escape-hatch).

---

## Aggregations

Count, sum, average, and group rows. `.count()`, `.sum()`, `.avg()`, `.min()`, and `.max()` return a single number; `.annotate(...)` plus `.values(...)` builds GROUP BY queries. Aggregate results come back as `Vec<HashMap<String, SqlValue>>` rather than typed structs, since the shape is dynamic.

```rust
use rustango::sql::CounterPool as _;

// COUNT
let n = Post::objects()
    .where_(Post::status.eq("published"))
    .count(&pool).await?;

// SUM / AVG / MIN / MAX — a typed column or its field name; each
// returns Option<U> (None when the filtered result set is empty).
let total_views = Post::objects().sum::<i64>(Post::view_count, &pool).await?;
let avg_views = Post::objects().avg::<f64>(Post::view_count, &pool).await?;
let max_views = Post::objects().max::<i64>("view_count", &pool).await?;

// Annotate + GROUP BY
use rustango::core::aggregates::{count_all, sum};

// "Views per author" — typed group and aggregate columns.
let by_author = Post::objects()
    .aggregate()
    .group_by(Post::author_id)
    .annotate("views", sum(Post::view_count).into())
    .order_by(Post::author_id.asc())
    .compile()?;
let rows = rustango::sql::fetch_aggregate_dict(&by_author, &pool).await?;
// rows: Vec<HashMap<String, SqlValue>> — { author_id: 1, views: 30 }, …

// Relaxed: "posts per author", `.values()` lists the GROUP BY columns.
let per_author = Sale::objects()
    .values(&["author_id"])
    .annotate("n", count_all().into())
    .compile()?;
```

### How GROUP BY is inferred

You rarely write `GROUP BY` yourself. **Rustango** infers it from the query's shape. You only call `.group_by(...)` to override that inference. The table shows what each shape produces:

| Shape | Builder | Resulting `GROUP BY` |
|---|---|---|
| **2: values + aggregate** | `.values(&["author_id"]).annotate("n", count_all().into())` | `GROUP BY "author_id"` |
| **3: bare aggregate** | `.annotate("n", count_all().into())` | `GROUP BY` every non-aggregate scalar column on the model |
| **Summary row** | `.aggregate().annotate("n", count_all().into())` | (no `GROUP BY`: one row for the whole queryset) |
| **Window-only** | `.aggregate().annotate("rn", row_number()…)` | (no `GROUP BY`: window funcs are per-row) |
| **Explicit override** | `.aggregate().group_by("month").annotate(...)` | `GROUP BY "month"`: explicit wins |
| **A formula** | `.aggregate().group_by_expr("month", bucket(...)).annotate(...)` | `GROUP BY 1`: the formula's place in the SELECT |

The classifier `AggregateExpr::is_aggregating()` distinguishes the row-collapsing variants (`CountAll` / `Agg` / `ArrayAgg` / `StringAgg` / `JsonbAgg` / `RelatedAggregate`, plus recursive `Filtered` / `Coalesced` wrappers) from `Window`, which is per-row. Only the aggregating variants trigger Shape 3 inference.

```rust
use rustango::core::aggregates::{count_all, sum};

// Shape 2 — "monthly revenue per author".
Sale::objects()
    .where_(Sale::status.eq("paid"))
    .values(&["author_id", "month"])
    .annotate("total", sum("amount").into())
    .compile()?;
// → SELECT "author_id", "month", SUM("amount")::bigint AS "total"
//   FROM "sale" WHERE "status" = $1
//   GROUP BY "author_id", "month"

// Shape 3 — a bare .annotate() with no .values(): rustango adds every
// non-aggregate scalar column of the model to the GROUP BY.
Post::objects()
    .annotate("n", count_all().into())
    .compile()?;
// → SELECT <every Post column>, COUNT(*) AS "n"
//   FROM "post" GROUP BY <every Post column>
```

**Pure projection.** `.values(cols)` *alone* (no aggregate annotation) returns `QueryError::ValuesRequiresAggregate`. That path is reserved for GROUP BY, and a window annotation does not satisfy it either, since a window does not aggregate. Pure projection-as-dicts **has shipped**: use `.values_dict(...)`, `.values_list(...)` or `.values_list_flat(...)`, described above under *Selecting specific columns*. The error's own message names them.

### Totals over a formula

`sum`, `avg`, `min`, `max` and `count` take a formula too, not only a column. A shop wants its revenue: price times quantity, added up over all sales. The database does the math, so no rows travel to your app.

```rust
use rustango::core::aggregates::{avg, sum};
use rustango::core::funcs::decimal_div;

let rows = Sale::objects()
    .aggregate()
    .annotate("revenue", sum(Sale::price.f() * Sale::qty).into())
    .annotate("pieces", sum(Sale::qty.f() * 2_i64).default(0_i64).into())
    .annotate("price_per_kilo", avg(decimal_div(Sale::price.f(), Sale::kilos.f())).into())
    .fetch(&pool).await?;
let revenue = &rows[0]["revenue"]; // SqlValue::Decimal
```

`Sale::price.f()` turns the column into the start of a formula. The compiler checks that every column in it belongs to `Sale`.

What you get back is the same on every database:

| The formula has | `sum` | `avg` | `min` / `max` |
|---|---|---|---|
| only whole numbers | `I64` | `F64` | `I64` |
| a `Decimal` | `Decimal` | `F64` | `Decimal` |
| a float | `F64` | `F64` | the float |

Good to know:

- **No rows gives `NULL`**, as in SQL. Add `.default(…)` for a zero.
- **A `NULL` in the formula leaves that row out** of the total.
- **Too big is an error.** A whole number past `i64`, in one row or in the total, fails the query. You never get a wrong number.
- **Decimals keep their digits.** Two places times three places gives five. SQLite stores decimals as floats, so there about 15 digits are exact.
- **`floor` and `ceil` keep the kind of number**: a `Decimal` stays a `Decimal`, a float is an `F64`, a whole number is an `I64`. `&`, `|`, `<<` and `>>` on whole numbers give an `I64`.
- **A constant may be a `Decimal`**: `sum(Sale::price.f() * Sale::qty * dec!(1.2))` adds the tax and loses no cent. `* 1.2` is a float, so it is refused.
- **`%` takes only whole numbers** in a total or a group key, else it is refused. SQLite takes only whole numbers everywhere. Want the cents of a price? `cast(round(F("price") * 100), FieldType::I64) % 100`.
- **A `Decimal` with a float is refused** (`SqlError::Arithmetic`), because it loses cents. Turn one of them into the other first: `cast(F("weight"), FieldType::Decimal)`.

**Dividing.** `/` on two whole numbers drops the rest: `7 / 2` is `3`. With a `Decimal` on one side it keeps the rest: `7.00 / 2` is `3.5`. PostgreSQL also fails when you divide by zero. `decimal_div(a, b)` is the friendly one: `7` by `2` is `3.5`, with 10 digits after the point, and dividing by zero gives `NULL`. In a total or a group key, `/` on a `Decimal` is refused and the error names `decimal_div`.

### Sales per month (date buckets)

How much did we sell each month? Think of twelve boxes with a month on each. `bucket` tells every sale which box it goes in: the first day of its month. Then you group by the box.

```rust
use rustango::core::aggregates::{count_all, sum};
use rustango::core::funcs::bucket;
use rustango::core::{DateKind, WeekStart};

let per_month = Sale::objects()
    .aggregate()
    .group_by_expr("month", bucket(Sale::placed_at.f(), DateKind::Month))
    .annotate("sales", count_all().into())
    .annotate("revenue", sum(Sale::price.f() * Sale::qty).into())
    .order_by(&[("month", false)])
    .fetch(&pool).await?;
// [{month: 2026-01-01, sales: 12, revenue: 340.00}, {month: 2026-02-01, …}]

// Weeks that start on Monday, by the clock of a shop in India (+05:30).
let india = chrono::FixedOffset::east_opt(5 * 3600 + 1800).unwrap();
let week = bucket(Sale::placed_at.f(), DateKind::Week(WeekStart::Monday)).zone(india);
let per_week = Sale::objects()
    .aggregate()
    .group_by_expr("week", week)
    .annotate("sales", count_all().into())
    .fetch(&pool).await?;
```

- **Sizes:** `Day`, `Week(WeekStart::Monday)`, `Week(WeekStart::Sunday)`, `Month`, `Quarter`, `Year`. You always say which day a week starts on. A week may begin in the old year: 1 January 2026 is in the week of 29 December 2025.
- **Result:** a `SqlValue::Date` on every database, or `NULL` when the time is `NULL`.
- **Clock:** UTC days. `.zone(offset)` moves the start of the day. The offset is fixed: it does not follow summer time. A plain date column has no clock, so `.zone` on it is refused (`SqlError::DateBucket`).
- **Empty months are not there.** The database only returns boxes that hold something.
- **Filter on the column, not on the bucket:** `.where_(Sale::placed_at.gte(start))` can use an index.

`.dates(field, DateKind::Week(WeekStart::Monday))` gives just the list of weeks.

### Grouping by any formula

`.group_by_expr(name, formula)` groups by any formula and returns its value as `name`. Call it more than once for more keys. It adds to the columns of `.group_by(…)` and `.values(…)`, and `.order_by` knows the name.

```rust
use rustango::core::aggregates::count_all;
use rustango::core::funcs::upper;

let rows = Author::objects()
    .aggregate()
    .group_by_expr("initials", upper(Author::name.f()))
    .annotate("n", count_all().into())
    .order_by(&[("n", true)])
    .fetch(&pool).await?;
```

A column of a joined table works too, in keys and in totals: `aliased("s", "region")` from `rustango::core::joins`. The name must be new: one that is a column or is used twice fails with `QueryError::GroupNameTaken`.

### Conditional & statistical aggregates

Count or sum only the rows that match a condition, supply a fallback for empty results, and compute standard deviation / variance. Chain `.filter(...)` and `.default(...)` onto any aggregate builder.

```rust
use rustango::core::aggregates::{avg, count, count_all, stddev, sum};
use rustango::core::Column as _;

// `.aggregate()` adds no GROUP BY: one summary row for the whole queryset.
let rows = Post::objects()
    .aggregate()
    // COUNT(*) FILTER (WHERE is_active AND status = 'published')
    .annotate(
        "active_published",
        count_all()
            .filter(Post::is_active.eq(true).and(Post::status.eq("published")))
            .into(),
    )
    // COALESCE(SUM(price) FILTER (WHERE status = 'published'), 0)
    //   — returns 0 instead of NULL when the queryset is empty.
    .annotate(
        "revenue_or_zero",
        sum("price")
            .filter(Post::status.eq("published"))
            .default(0_i64)
            .into(),
    )
    .annotate("avg_pages", avg("pages").into())
    .annotate("page_stddev", stddev("pages").into())
    .compile()?;
let result = rustango::sql::fetch_aggregate_dict(&rows, &pool).await?;
```

**Builders** in `rustango::core::aggregates`:

| Builder | SQL |
|---|---|
| `count(col)` | `COUNT(col)` |
| `count_all()` | `COUNT(*)` |
| `count_distinct(col)` | `COUNT(DISTINCT col)` |
| `sum(col)` / `avg(col)` / `max(col)` / `min(col)` | the usual |
| `stddev(col)` / `stddev_pop(col)` | `STDDEV_SAMP` / `STDDEV_POP` |
| `variance(col)` / `variance_pop(col)` | `VAR_SAMP` / `VAR_POP` |

`col` is a typed column (`sum(Post::view_count)`), the column or field name (`sum("view_count")`), or a [formula](#totals-over-a-formula). A misspelled name fails with `QueryError::UnknownField` before the query reaches the database, in every aggregate, in `.filter(alias, ..)` and in `.having(..)`, where a plain column is checked too. A column of a joined model works too. Each returns an `AggregateBuilder` with two chainable modifiers:

- `.filter(predicate)`: wrap in `FILTER (WHERE predicate)`. The predicate is any `WhereExpr` (typed `.eq()` / `.and()` / raw `WhereExpr::Or(...)`), so it composes the same way as a normal WHERE.
- `.default(value)`: wrap in `COALESCE(..., value)` so an empty queryset returns the default instead of `NULL`.

Calling both chains as `Coalesced` outside `Filtered`: `COALESCE(SUM(col) FILTER (WHERE p), 0)`. Chain order doesn't matter: `.filter(p).default(0)` and `.default(0).filter(p)` produce the same IR.

**Tri-dialect emission:**

| Feature | PG | MySQL | SQLite |
|---|---|---|---|
| `Count` / `Sum` / `Avg` / `Max` / `Min` / `CountDistinct` | ✓ | ✓ | ✓ |
| `StdDev` / `StdDevPop` / `Variance` / `VariancePop` | ✓ | ✓ (8.0+) | ✗ `SqlError::AggregateNotSupportedInDialect` |
| `.filter(...)`: native `FILTER (WHERE …)` | ✓ | ✗ rewritten | ✓ (3.30+) |
| `.filter(...)`: `CASE WHEN` fallback | — | ✓ `<agg>(CASE WHEN … THEN <arg> END)` | — |
| `.default(...)`: `COALESCE` | ✓ | ✓ | ✓ |

The writer applies the dialect's int/float cast (`::bigint`, `(ROUND(...) DIV 1)`, etc.) around the whole `FILTER` expression. `SUM(col)::bigint FILTER (...)` is a PG parse error, so the emitted form is `(SUM(col) FILTER (...))::bigint`. Same shape for `STDDEV_SAMP` / `VAR_SAMP` (they return NUMERIC on PG for bigint input). A `sum` over an integer column that does not fit an `i64` is an error on every database.

**SQLite + StdDev/Variance:** SQLite has no built-in statistical aggregates, so the writer rejects with `SqlError::AggregateNotSupportedInDialect { aggregate, dialect: "sqlite" }`. Compute the variance formula in app code if portable stats are needed.

### Window functions

Compute running totals, rankings, and row-over-row deltas without collapsing rows. Fourteen functions (`row_number`, `rank`, `dense_rank`, `lag`, `lead`, `first_value`, `last_value`, `ntile`, `sum_over`, `avg_over`, `min_over`, `max_over`, `count_over`, `count_column_over`) plus ROWS/RANGE frames. Every backend **Rustango** supports (PG ≥ 9.0, MySQL ≥ 8.0, SQLite ≥ 3.25) ships native `OVER (…)` syntax, so emission is uniform.

`sum_over` and `avg_over` give the same value kind as the plain `sum` and `avg`, on every database. A sum is an `I64` over an integer column, an `F64` over a float and a `Decimal` over a decimal. An average is always an `F64`. `min_over`, `max_over`, `first_value`, `last_value`, `lag` and `lead` give the kind of their column.

```rust
use rustango::core::aggregates::max;
use rustango::core::window::{lag, rank, row_number};

// "Rank users by score within each tenant" — the canonical
// integration target.
let q = User::objects()
    .aggregate()
    .group_by("id")
    .group_by("tenant_id")
    .group_by("name")
    .group_by("score")
    .annotate("_a", max("id").into())  // satisfies GROUP BY on the projection
    .annotate(
        "tenant_rank",
        rank().partition_by("tenant_id").order_by(&[("score", true)]).into(),
    )
    .order_by(&[("tenant_id", false), ("score", true)])
    .compile()?;
let rows = rustango::sql::fetch_aggregate_dict(&q, &pool).await?;

// Day-over-day delta via LAG with a default for the first row.
let q = Event::objects()
    .aggregate()
    .group_by("id")
    .group_by("day")
    .group_by("count")
    .annotate("_a", max("id").into())
    .annotate(
        "prev_count",
        lag("count", 1, Some(SqlValue::I64(0)))
            .partition_by("user_id")
            .order_by(&[("day", false)])
            .into(),
    )
    .compile()?;

// Stable row index per group for "show me row N" pagination, with
// typed columns throughout.
let q = Post::objects()
    .aggregate()
    .group_by(Post::id)
    .group_by(Post::status)
    .group_by(Post::created_at)
    .annotate("_a", max(Post::id).into())
    .annotate(
        "rn",
        row_number()
            .partition_by(Post::status)
            .order_by(Post::created_at.desc())
            .into(),
    )
    .compile()?;
```

**Builders** in `rustango::core::window`:

| Builder | SQL | Args |
|---|---|---|
| `row_number()` | `ROW_NUMBER()` | — |
| `rank()` | `RANK()` | — |
| `dense_rank()` | `DENSE_RANK()` | — |
| `ntile(buckets)` | `NTILE(buckets)` | bucket count |
| `lag(col, offset, default)` | `LAG(col, offset, default?)` | column + offset + optional default |
| `lead(col, offset, default)` | `LEAD(col, offset, default?)` | column + offset + optional default |
| `first_value(col)` | `FIRST_VALUE(col)` | column |
| `last_value(col)` | `LAST_VALUE(col)` | column |
| `sum_over(col)` | `SUM(col)` | column |
| `avg_over(col)` | `AVG(col)` | column |
| `min_over(col)` | `MIN(col)` | column |
| `max_over(col)` | `MAX(col)` | column |
| `count_column_over(col)` | `COUNT(col)` | column |
| `count_over()` | `COUNT(*)` | — |

Each returns a `WindowBuilder` with three chainable modifiers:

- `.partition_by(Post::col)` or `.partition_by("col")`: append a `PARTITION BY` column. Call multiple times for multi-column partitioning.
- `.order_by(Post::col.desc())` or `.order_by(&[("col", desc)])`: append `ORDER BY` columns (`desc = true` → DESC). A window has no NULL placement, so `.nulls_last()` keys are refused here at build time.
- `.frame(WindowFrame::rows(start, end))`: set the optional `ROWS`/`RANGE` frame clause. `FrameBoundary::UnboundedPreceding` / `Preceding(n)` / `CurrentRow` / `Following(n)` / `UnboundedFollowing`.

The builder lowers via `Into<AggregateExpr>` so window functions compose with `annotate()`. `Into<Expr>` is also implemented (the IR-level slot for window expressions), but **every backend **Rustango** supports restricts window functions to the `SELECT` list and `ORDER BY` clause of a query**. They cannot appear in `WHERE` / `HAVING` / `GROUP BY` / `UPDATE SET` / `JOIN ON` / `RETURNING`. The writer doesn't gate emission on this, so `set_expr("col", row_number())` compiles to SQL the database rejects at execute. Build window expressions through `annotate()`; reach for a subquery if you need to feed a window result into a WHERE filter or an UPDATE.

**`LAST_VALUE` default-frame trap:**

A bare `last_value(col).order_by(&[("x", false)])` emits `LAST_VALUE("col") OVER (ORDER BY "x")` and looks like it should return the partition's last `col`. It doesn't. SQL's *default* window frame is `RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW`, so `LAST_VALUE` returns the **current row's** value, not the partition's last row. To get the intuitive "last row of the partition" behavior, pass an explicit unbounded frame:

```rust
use rustango::core::window::last_value;
use rustango::core::{FrameBoundary, WindowFrame};

last_value("score")
    .partition_by("tenant_id")
    .order_by(&[("created_at", true)])
    .frame(WindowFrame::rows(FrameBoundary::UnboundedPreceding, FrameBoundary::UnboundedFollowing))
```

`first_value` doesn't have this trap. The default frame's start matches the partition start, so the intuitive answer falls out.

**Annotate and GROUP BY:**

A **window-only** `annotate()` on `.aggregate()` now emits no `GROUP BY` at all. Windows are per-row, so nothing needs grouping. Projecting row columns *alongside* a window still goes through the aggregate builder, which is why the examples below list each row column in `.group_by(...)` and add `annotate("_a", max("id").into())` as a no-op to keep the row identity stable. That shape still works. Note that `.values(cols).annotate(window)` does **not**: a window does not aggregate, so it returns `ValuesRequiresAggregate`.

**Frame clauses:**

```rust
use rustango::core::{FrameBoundary, WindowFrame};

// Running total over the last 7 rows:
let frame = WindowFrame::rows(FrameBoundary::Preceding(6), FrameBoundary::CurrentRow);

// Centered 11-row window:
let frame = WindowFrame::rows(FrameBoundary::Preceding(5), FrameBoundary::Following(5));
```

**Tri-dialect emission:**

`<fn>(args) OVER (PARTITION BY … ORDER BY … [frame])` is SQL-standard: identical across PG, MySQL 8+, and SQLite 3.25+. The one quirk: `LAG` / `LEAD` / `NTILE` require integer offsets/buckets on PG (binding as a bigint `$N` parameter causes `function lag(bigint, bigint, bigint) does not exist`). The writer inlines integer literals directly in the SQL for those slots; default-value args bind through normally.

**Caveats:**

- **No `FILTER` on a window function.** `.filter(...)` together with a window raises `SqlError::NestedAggregateWrapper { wrapper: "Filtered(Window)" }`. Filter the rows before the window instead.
- **`PercentRank` / `CumeDist` / `NthValue`** aren't built in. The fourteen above are; the missing three are not available yet.

### Filtering on aggregates (HAVING)

A `.filter(...)` call after `.annotate(...)` lands in either `WHERE` or `HAVING`, depending on whether the name matches an aggregate alias. So filtering on a real column adds a `WHERE`, while filtering on an annotation like `post_count` adds a `HAVING`:

```rust
use rustango::core::aggregates::count_all;
use rustango::core::Op;

// "Authors with > 10 published posts" — the canonical pattern.
// status='published' is on the model       → routes to WHERE.
// post_count > 10 references the annotation → routes to HAVING.
let q = Post::objects()
    .aggregate()
    .group_by("author_id")
    .annotate("post_count", count_all().into())
    .filter("status",     Op::Eq, "published")
    .filter("post_count", Op::Gt, 10_i64)
    .compile()?;
let rows = rustango::sql::fetch_aggregate_dict(&q, &pool).await?;
```

Emits, on PG:

```sql
SELECT "author_id", COUNT(*) AS "post_count"
FROM "post"
WHERE "status" = $1
GROUP BY "author_id"
HAVING COUNT(*) > $2
```

**The aggregate expression is lifted into HAVING, not the SELECT alias.** PG strictly disallows aliases in HAVING (only the expression resolves); MySQL + SQLite are more lenient. The writer emits the lifted form uniformly across all three so the same query works everywhere.

**Chain ordering matters.** Call `.annotate(alias, ...)` BEFORE the corresponding `.filter(alias, ...)`. If the order is reversed, `filter()` looks up an empty annotation registry and routes to `WHERE`. Then the `resolve_pending` validator surfaces `UnknownField` at `compile()` because the alias isn't a real model column.

**A wrong name is caught early.** A name that is neither an alias nor a column fails at `compile()` with `QueryError::UnknownField`, and so does a wrong column inside the aggregate, as in `sum("typo_col")`.

**Supported ops on alias-routed `.filter()`:** the binary-comparison set (`Op::Eq` / `Ne` / `Lt` / `Lte` / `Gt` / `Gte`) **plus** the SQL-92 standard predicates that compose against an aggregate LHS uniformly across every backend: `Op::In` / `NotIn`, `Between`, `IsNull`, `Like` / `NotLike`, `ILike` / `NotILike`. Each emits the predictable shape:

```rust
use rustango::core::{Op, SqlValue};

// HAVING COUNT(*) IN ($1, $2, $3)
Post::objects()
    .aggregate()
    .group_by("author_id")
    .annotate("post_count", count_all().into())
    .filter("post_count", Op::In, SqlValue::List(vec![5_i64.into(), 10_i64.into(), 20_i64.into()]))
    .compile()?;

// HAVING COUNT(*) BETWEEN $1 AND $2
.filter("post_count", Op::Between, SqlValue::List(vec![5_i64.into(), 10_i64.into()]))

// HAVING COUNT(*) IS NULL  /  IS NOT NULL  (bool: true = IS NULL)
.filter("post_count", Op::IsNull, SqlValue::Bool(false))

// HAVING MAX("name") LIKE $1  /  ILIKE $1 (PG) / LOWER(MAX("name")) LIKE LOWER(?) (MySQL/SQLite)
.filter("max_name", Op::ILike, "SMITH%")
```

The remaining ops (the JSON-op family (`JsonContains` / `JsonContainedBy` / `JsonHasKey` / `JsonHasAnyKey` / `JsonHasAllKeys`) and null-safe equality (`IsDistinctFrom` / `IsNotDistinctFrom`)) still need dialect-specific writers that take a `&str` for the LHS, so they reject at `compile()` with `QueryError::HavingOpNotSupported { alias, op }`. For those, drop into the typed `.having(<TypedExpr>)` form with a pre-built predicate.

**Param-vector bloat with non-trivial aggregates**: when the alias targets a `Filtered { Count, filter: pred }` or `Coalesced { Sum, default: 0 }` annotation, the writer lifts the **whole aggregate expression** into HAVING, including its inner predicates and defaults. Their bound literals get fresh parameter slots in HAVING separate from the SELECT-list emission. Concretely:

```text
SELECT … COUNT(*) FILTER (WHERE "status" = $1) AS "published_count" …
HAVING COUNT(*) FILTER (WHERE "status" = $2) > $3
              -- "published" bound twice (once at $1, once at $2)
```

SQL semantic is unchanged (the same row counts come back), but `stmt.params().len()` grows per `.filter()` call that targets a non-trivial alias. For `COUNT(*)` aliases (no inner literals) the bloat is zero. Document if your test suite pins param counts.

---

## Joins & preloading related rows

Pull a foreign-key target along with the main row in a single query, so you don't fire one extra query per row (the N+1 problem). `.select_related(Comment::post)` joins the related table and reads it in the same round trip; only a `ForeignKey` column compiles there. A `ForeignKey<T>` field then arrives already populated instead of needing a separate lookup.

```rust
let comments = Comment::objects()
    .select_related(Comment::post)         // JOIN comment.post -> post.id
    .fetch(&pool).await?;
for comment in &comments {
    let post = comment.post.value().unwrap();    // already loaded
    println!("{}", post.title);
}

// Relaxed: the field path, checked at `.compile()`; it also follows
// several hops (`"post__author"`).
let comments = Comment::objects()
    .select_related("post")
    .fetch(&pool).await?;
```

`select_related` resolves FK fields at compile-of-queryset time. The `ForeignKey<T>` field on each row comes back loaded: `value()` returns the parent.

For reverse FKs (parent.children), use the macro-generated `_set` method:

```rust
let author_posts = author.post_set(&pool).await?;
```

### Prefetching many-to-many and reverse relations

For a list of parents, `fetch_with_prefetch_related` loads a many-to-many (`m2m(name = "tags", ...)`) or reverse-FK (`reverse_has(name = "items", ...)`) relation by name. It runs one query for the parents and one for the relation (more only past the bind limit, see below).

`rustango::sql::fetch_with_prefetch_related(Post::objects(), "tags", &pool)` returns `Vec<(Post, Vec<Tag>)>`. To filter or order the related rows, pass a queryset to `fetch_with_prefetch_related_filtered(Post::objects(), "tags", Tag::objects().order_by(&[("name", false)]), &pool)`; a limit on it applies to all parents together. `crates/rustango/tests/prefetch_related_tri.rs` runs both on PostgreSQL, MySQL and SQLite.

- The parent keys go in one `IN` list, bound as one value: a PostgreSQL array, a JSON array on MySQL and SQLite. MySQL and MariaDB get a short list (up to 128 values in one statement) as plain values, because only then an index over two columns also serves a range on the second one. Keys no such list holds (dates, decimals, SQLite UUIDs) bind one each and split into batches past the bind limit (65,535 on MySQL, 32,766 on SQLite).
- A many-to-many joins its through table, so a tag shared by many posts comes back once under each post. Integer, `String` and `Uuid` keys all work.
- A reverse FK keys on the relation's `self_pk_column`, so children pointing at a unique column (`ForeignKey<Shop, String, rustango::col!(Shop::code)>`) group correctly.
- An unknown name is `QueryError::UnknownField`; asking for the wrong child model is `ExecError::PrefetchTargetMismatch`.

To prefetch by FK field instead of relation name, pass the child's typed FK column, which must point at the parent model: `fetch_with_prefetch(Author::objects(), Post::author, &pool)`, or its name, `"author"`.

### Filtering and counting through relations

`where_has(name)` keeps rows with at least one related row, `where_doesnt_have(name)` rows with none, and `where_has_count(name, Op::Gt, 3)` compares the count. `name` is a `reverse_has`, `m2m` or `generic_has` relation; each is an `EXISTS` / `COUNT` subquery, the same on PostgreSQL, MySQL and SQLite. The related model's global scopes and soft delete apply, and a generic relation also matches the content type.

`annotate_count(name)` adds a `<name>_count` column; `annotate_sum(name, "column")`, `annotate_avg`, `annotate_max` and `annotate_min` add `<name>_sum_<column>` and so on. They turn the queryset into an `AggregateBuilder`, so rows are `HashMap<String, SqlValue>`, and they chain: `Author::objects().annotate_count("posts").annotate_sum("comments", "score")`. A related row set with no rows gives `0` for a count and `NULL` for the others. An unknown relation is `QueryError::UnknownField` at `compile()`.

### Read replicas and routing

Register each pool under a name once at startup: `rustango::orm::databases::register("default", primary)` and `register("replica", replica)`. `Post::objects().using("replica").fetch().await?` runs on that pool. `.routed()` asks the routers instead: implement `DatabaseRouter` (`db_for_read` / `db_for_write` return an alias or `None`), add it with `databases::register_router`, and the first router that answers wins; with no answer `"default"` is used. Both offer read terminals only (`fetch`, `first`, `count`, `exists`), so a write never lands on a replica by accident; write with `&rustango::orm::databases::write_pool_for(Post::SCHEMA)`. A locking read (`select_for_update`) through `.routed()` goes to the write pool, where the lock holds.

### Custom joins

When the join isn't driven by a foreign key (a custom predicate, a non-equi join, INNER instead of LEFT, a self-join, or joining on a non-PK column), use `.join(Join::inner(…))`. Its `on` field takes any `WhereExpr`, so `and()` / `or()` / `Not` / function calls / column-vs-column / literal filters all compose freely.

```rust
use rustango::core::joins::aliased;
use rustango::core::{Join, Op, WhereExpr};

// "Posts that have at least one APPROVED comment" — INNER JOIN with
// an extra predicate inside the ON. Posts with no approved comment
// drop out; LEFT JOIN would keep them.
Post::objects()
    .join(Join::inner(
        Comment::SCHEMA,
        "c",
        WhereExpr::And(vec![
            // Column-on-column condition — both sides aliased.
            WhereExpr::ExprCompare {
                lhs: aliased("c", "post_id"),
                op: Op::Eq,
                rhs: aliased("post", "id"),
            },
            // Bare Filter — unqualified columns inside `on` resolve
            // to the joined alias ("c"), so this becomes
            // `"c"."is_approved" = $N`.
            Comment::is_approved.eq(true).into(),
        ]),
    ))
    .fetch(&pool).await?;
```

**Column qualification rules inside `on`:**

- **Bare `Filter` / `ColumnFilter` columns + `F()` column refs** resolve to the joined alias (`<alias>` you passed). That's the natural reading because most of an ON predicate is about the joined table.
- **`aliased(alias, col)`** emits `"<alias>"."<col>"` explicitly. Use this for cross-references back to the outer table (`aliased("<outer_table>", "<col>")`) or to a previously joined alias.
- **`WhereExpr::ExprCompare { lhs, op, rhs }`** is the right shape for column-vs-column comparisons across tables, since both sides take any `Expr`.

> ⚠️ **DANGEROUS PATTERN: typed filters from the OUTER model inside `on`.**
> `Post::status.eq("draft").into()` produces a `WhereExpr::Predicate(Filter { column: "status", ... })` and **drops the `Post` model tag** at the `Into<WhereExpr>` boundary. The auto-qualification rule above then misroutes that filter to the **joined alias**, not to `Post`. You get `"<joined_alias>"."status" = $N`, the wrong table, and the compiler can't catch it. **Use [`joins::col_filter`] for predicates against any column whose table isn't the join's default alias:**
>
> ```rust
> use rustango::core::joins::{aliased, col_filter};
> use rustango::core::Op;
>
> // SAFE: explicit alias on the LHS.
> col_filter("post", "status", Op::Eq, "draft")
> ```
>
> Reserve bare typed filters (`Comment::is_approved.eq(true).into()`) for columns on the JOINED model only, never for outer-model columns.

**JoinKind tri-dialect support:**

| Kind | PG | MySQL | SQLite |
|---|---|---|---|
| `Inner` | ✓ | ✓ | ✓ |
| `Left` (default) | ✓ | ✓ | ✓ |
| `Right` | ✓ | ✓ | ✗ `SqlError::JoinKindNotSupported` |
| `Full` | ✓ | ✗ | ✗ |

`Right` is easy to work around: swap operands and use `Left`. `Full` on MySQL is usually emulated with `(LEFT JOIN) UNION (RIGHT JOIN)` if you really need it.

**Other emit-time errors:**

- **Empty `on` predicate** (`WhereExpr::And(vec![])` or no `ExprCompare`s) is rejected with `SqlError::EmptyJoinOnCondition`. SQL requires at least one boolean predicate inside `ON`; the auto-`true` shorthand from top-level WHERE doesn't apply here.

**`project` is currently dead data on ad-hoc joins.**

The `Join.project` field tells the writer to emit `<alias>"."<col>" AS "<alias>__<col>"` columns in the SELECT list. Today only `select_related` actually decodes those (via the FK-target's full-row decoder); ad-hoc joins emit the columns but the `Vec<MainModel>` decoder ignores them, so populating `project` on an ad-hoc join just adds bytes to the wire. Leave it as `vec![]` until projection-narrowing + tuple-decoding land.

**When to reach for ad-hoc joins:**

| Need | Tool |
|---|---|
| Pull related rows along with the main row | `select_related` |
| Load many-to-many or reverse-FK rows for a list of parents | `fetch_with_prefetch_related` |
| Filter main rows by a related-table predicate | `exists(...)` / `not_exists(...)` |
| Filter via INNER instead of LEFT, or with extra ON predicates | `.join(...)` |
| Self-join (e.g. `employee.manager_id = manager.id`) | `.join(...)` |
| Anti-join (rows in A with NO match in B) | `not_exists(...)` |

`select_related` stays the right tool when the join is "follow this FK and project all its columns." Ad-hoc joins are the escape hatch when you need: non-FK join key, INNER instead of LEFT, an extra predicate inside the ON, or a self-join.

[`joins::col_filter`]: https://docs.rs/rustango/latest/rustango/core/joins/fn.col_filter.html

[`WhereExpr`]: https://docs.rs/rustango/latest/rustango/core/enum.WhereExpr.html

---

## Saving only some fields

Write just the fields you changed instead of every column. A normal save rewrites every non-PK column; `save_partial(&[...], &pool)` rewrites only the ones you name.

```rust
let mut post = Post::objects().fetch(&pool).await?.pop().unwrap();
post.title = "new title".into();
post.save_partial(&["title"], &pool).await?;  // SET "title" = $1
                                                  // — leaves body, status, views untouched
```

Two motivations:

* **Performance.** Wide rows with `TEXT` / `JSON` / `bytea` columns pay to re-bind and re-write every field on every `save()` even when only one mutated. `save_partial` keeps the `SET` clause to exactly what changed.
* **Concurrency safety.** When two writers diverge after a shared read, the loser silently overwrites the winner's edits on fields it didn't touch. Naming only the field you actually changed preserves the other writer's work everywhere else.

```rust
// Writer A — flips title.
a.title = "from-A".into();
a.save_partial(&["title"], &pool).await?;

// Writer B — started from the same read, flips status.
// B's local `title` is stale, but it's not in the list, so A's
// write survives.
b.status = "from-B".into();
b.save_partial(&["status"], &pool).await?;
```

**Field names are Rust-side struct fields**, not SQL columns: `["author_id"]` (not `["author"]` for an FK-typed field). Unknown field names return `ExecError::Query(QueryError::UnknownField)`. An empty list is a no-op: it returns `Ok(0)` (rows affected) and logs a `tracing::warn!`. Audited models (`#[rustango(audit(...))]`) narrow the audit-log snapshot to the same column set, so the log reflects exactly what was written.

**Auto-PK note.** `save_partial` is UPDATE-only; calling it on an `Auto::Unset` PK, or on a row that is gone, returns `RowNotFound` like `save` (use `insert` / `save` for a new row). Unlike `save` which auto-dispatches `Unset → insert`, this method assumes you've already inserted.

### Compile-time-checked field list

The string-keyed form above suits dynamic field lists (admin forms, API payloads). When the list is fixed in your code, `save_partial_typed((Post::title, ...), &pool)` catches misspelled or renamed fields at **compile time** instead of at runtime:

```rust
post.save_partial_typed((Post::title, Post::slug), &pool).await?;
//                       ──────────  ──────────
//                       title_col   slug_col   ← distinct ZSTs
```

Each `Post::<field>` is its own zero-sized type. So a homogeneous slice (`&[Post::title, Post::slug]`) doesn't type-check in Rust, so the API takes a **tuple** instead. Single-field calls use the trailing-comma idiom: `(Post::title,)`. Tuples are supported from arity 1 up to 12. Past that, drop to `save_partial(&[&str], _)`.

Cross-model tuples are a **compile error**: `(Post::title, Author::name)` fails the `TypedFieldList<Post>` trait bound because `Author::name`'s `Column::Model = Author`. This is the headline value over the string-keyed shape: rename refactors on a column name surface at the typed call site, not at runtime.

Internally lowers to `save_partial`: same audit narrowing, same `Auto::Unset` constraint, same empty-list no-op semantic.

### Saving only if nobody else did

`save_partial` keeps another writer's fields, but the last writer still wins on a field both changed. When an edit must not land on top of one it never saw, keep a version column (an `updated_at` you set on every write, or an `auto_now` one) and save with `save_if(column, expected, &pool)`, where `column` is one of the model's typed columns and `expected` a value of its type. It writes only while `column` still holds `expected`, in the same `UPDATE`, so of two writers that read the same version exactly one gets through: read `let read = post.updated_at;`, change the fields and a new `updated_at`, then `post.save_if(Post::updated_at, read, &pool).await?`.

It returns `SaveIf::Saved`, or `SaveIf::Stale` when the row moved on (or is gone) and nothing was written. On an audited model, nothing is audited either. A `None` `expected` matches `IS NULL`. `save_if_on(column, expected, executor)` does the same on a connection or in a transaction; an audited model refuses it. An `Auto::Unset` PK is `RowNotFound`: there is no stored row to guard.

---

## Bulk operations

> `bulk_insert(rows, &pool)` and `upsert(&pool)` run on every backend;
> `bulk_insert_on` / `upsert_on` take any `SqlExecutor`. Past the bind cap a
> bulk insert writes in chunks inside one transaction. MySQL has no
> `RETURNING`, so `bulk_insert` leaves the `Auto` fields unset there, and on an
> audited model `bulk_insert` and `upsert` are refused there with
> `ExecError::AuditUnsupported` (nothing is written).


> **Pitfall: bulk ops skip per-row hooks.** `bulk_insert`, `bulk_update`, queryset
> `.update().execute()`, and set deletes (`delete_where`, `destroy`) run as
> set-based SQL: they do **not** fire signals or route through soft-delete.
> `bulk_insert` and `bulk_update` still check each row's `choices`, `max_length`,
> `min` / `max` and named validators, and write nothing when one fails. Drop to
> per-row `save()` / `delete()` when you need the signals.

**Empty a table.** `Model::truncate(&pool)` runs `DELETE FROM` on every backend and returns the rows deleted. Each FK's `on_delete` applies, so while a `restrict` row still points at the table it fails with `ExecError::TruncateReferenced` and changes nothing. `Model::truncate_cascade(&pool)` also empties every table that references it, transitively and whatever its `on_delete`: `TRUNCATE … CASCADE` on PostgreSQL, one `DELETE` per table with FK checks off (MySQL) or deferred (SQLite). Neither restarts ids. On MySQL and SQLite a table that references itself with `restrict` can refuse a plain truncate; use `truncate_cascade`. PostgreSQL's cascade also reaches referencing tables in other schemas, such as schema-mode tenants that point at a shared table; MySQL and SQLite stay in the current database.

**Different values per row.** `Post::bulk_update(&posts, &["title", "status"], &pool)` writes each object's own values for the named columns in one statement, matched by primary key, and returns the rows changed. The primary key cannot be one of the columns (`QueryError::BulkUpdatePrimaryKey`); past the bind cap it writes in batches inside one transaction.

**Assignments that read other columns.** `.update().set_expr("x", F("y")).set_expr("y", F("x"))` reads the old values on PostgreSQL and SQLite, so it swaps. MySQL applies `SET` left to right, so the ORM orders the assignments to read old values there, and refuses one it cannot order: two expressions that read each other's columns, such as this swap, fail with "UPDATE SET expressions that read each other's columns (a swap)" and write nothing.

Insert, update, or delete many rows in one statement instead of one per row. The `as _` import brings a trait's methods into scope without naming the trait directly. A bulk update takes typed assignments with `set_typed`:

```rust
use rustango::sql::UpdaterPool as _;

// Bulk UPDATE — the same set for every matched row. `Post::status.set`
// checks the field and the value type at build time.
Post::objects()
    .where_(Post::status.eq("draft"))
    .update()
    .set_typed(Post::status.set("archived"))
    .set_typed(Post::view_count.set(0_i64))
    .execute(&pool).await?;

// Relaxed: `.set` takes the field name, checked at `.compile()`.
let thirty_days_ago = chrono::Utc::now() - chrono::Duration::days(30);
Post::objects()
    .where_(Post::status.eq("draft"))
    .where_(Post::created_at.lt(thirty_days_ago))
    .update()
    .set("status", "archived")
    .execute(&pool).await?;

// Bulk INSERT — rows first (a `&mut [Self]`), the pool second.
let mut rows: Vec<Post> = Vec::new(); // the posts to write
Post::bulk_insert(&mut rows, &pool).await?;

// Bulk DELETE
let stale = Post::objects().where_(Post::deleted_at.is_not_null()).compile_delete()?;
rustango::sql::delete_pool(&stale, &pool).await?;
```

---

## Insert or update (upsert)

Insert a row, or update it if a row with the same key already exists. It emits the database's native upsert: `ON CONFLICT … DO UPDATE` on PostgreSQL and SQLite, `ON DUPLICATE KEY UPDATE` on MySQL.

The single-instance `.upsert_on(executor)` conflicts on the model's first `unique_together`, else on the **primary key**: with an `Auto::Unset` PK the server assigns a new key (equivalent to `insert`); with an `Auto::Set` PK the row is inserted if absent or all non-PK columns are overwritten if present.

```rust
// Upsert on the PK — INSERT, or UPDATE every non-PK column if the
// PK already exists.
post.upsert_on(&pool).await?;
```

On a conflict an `auto_now_add` column keeps its stored value, and `upsert` reads it back into `self`. On MySQL that costs one extra `SELECT` by PK.

On MySQL, `upsert` on a model whose key Rust fills (`default_uuid_v7`) and which has a `unique_together` is refused with `ExecError::UpsertPkUnreadable` before it writes: on a conflict the row keeps its stored key, and MySQL cannot return it. Find the row by its unique fields and `save()` it, or `insert` a new one.

To upsert on an arbitrary unique key, use the bulk helper. It takes the rows, the conflict-target columns, the columns to update on conflict, and the pool LAST:

```rust
let post = Post::objects().find_or_fail(1, &pool).await?;
// ON CONFLICT (external_id) DO UPDATE SET title = EXCLUDED.title
Post::bulk_upsert(
    &[post],
    &["external_id"],          // conflict target (unique key)
    &["title"],                // columns to overwrite on conflict
    &pool,
).await?;
```

---

## Transactions

> **Don't mix `&pool` calls inside a transaction.** Every call between
> `transaction_pool` and `commit` must target the transaction (`&mut tx`). A
> stray `&pool` / `fetch()` / `save(&pool)` checks out a *second* connection and
> can deadlock the pool under load. Thread the `tx` through, or use
> `rustango::sql::atomic`.

Run several writes as a unit that either all succeed or all roll back. Open one with `rustango::sql::transaction_pool(&pool)`: it works on every backend. Read with `fetch_on(&mut tx)` and write with the `_tx` methods (`save_tx`, `insert_tx`, `delete_tx`), so the work lands on the open transaction rather than a fresh pooled connection.

```rust
let mut tx = rustango::sql::transaction_pool(&pool).await?;

let mut a = Account::objects()
    .where_(Account::id.eq(1))
    .fetch_on(&mut tx).await?
    .pop().unwrap();
let mut b = Account::objects()
    .where_(Account::id.eq(2))
    .fetch_on(&mut tx).await?
    .pop().unwrap();

a.balance -= 100;
b.balance += 100;
a.save_tx(&mut tx).await?;
b.save_tx(&mut tx).await?;

tx.commit().await?;
```

Drop the `tx` without calling `commit()` (e.g. on an early `?` return) and the transaction rolls back. Inside an `atomic` block on the same pool, `transaction_pool` returns `ExecError::InAtomic`: use a nested `atomic` to join the block, or `rustango::sql::own_transaction(&pool)` for work that must commit on its own. For a hook that runs only after the commit lands, the scope is `rustango::sql::atomic(&pool, |tx| Box::pin(async move { … }))`, which auto-commits on `Ok` and auto-rolls-back on `Err` (any error type of yours that is `From<ExecError>`). The hook itself is `rustango::sql::on_commit(|| { … })`, called **inside** that closure. `atomic` drains the queue after the commit lands; calling `on_commit` outside an `atomic` scope panics rather than dropping the callback. Inside the closure `tx` is an `AtomicTx`: lock it per statement, `insert_tx(&q, &mut *tx.lock().await?)`. A nested `atomic(&pool, …)` on the same pool runs in a savepoint on the same connection, and its hooks wait for the outermost commit; holding a `TxGuard` across it returns `ExecError::NestedAtomic`. Nesting is per pool object, so pass the request's pool down rather than looking it up again. Two nested blocks at once (`join!`) return `ExecError::NestedAtomic`; a failed savepoint rolls the whole transaction back with `ExecError::AtomicAborted`. A `tokio::spawn`ed task does not inherit the block, so an `atomic` there commits on its own. PostgreSQL slows down past 64 savepoints in one transaction, so avoid nesting in hot loops; on MySQL a deadlock inside a nested block rolls back the whole transaction, and later ORM statements return `ExecError::AtomicAborted`. On MySQL, DDL / `TRUNCATE` / `LOCK TABLES` commit implicitly and `atomic` returns `ExecError::AtomicEndedEarly` with writes already committed. MySQL and SQLite undo only a failed statement (duplicate key, `SQLITE_BUSY`), so a closure that ignores the error and returns `Ok` commits the rest; on PG a failed read or raw statement aborts the whole transaction, while a failed ORM write is undone by its own savepoint.

The [Transactions](transactions.md) guide covers `atomic` in full: what joins a block, failures per backend, isolation levels and settings (`atomic_with`), `get_or_create_tx` races, the `_on` forms, DDL and cancellation.

---

## Many-to-many

Relate many rows to many others through a junction table. Declare the relation on the model, then use the generated accessor to add, remove, set, or list the linked ids.

```rust
#[rustango(
    table = "posts",
    m2m(name = "tags", to = "tags", through = "post_tags",
        src = "post_id", dst = "tag_id"),
)]
pub struct Post { ... }
```

Use the auto-generated accessor:

```rust
let tag_ids: Vec<i64> = post.tags_m2m().all(&pool).await?;
post.tags_m2m().add(42, &pool).await?;
post.tags_m2m().remove(42, &pool).await?;
post.tags_m2m().set(&[1, 2, 3], &pool).await?;        // replace all
post.tags_m2m().clear(&pool).await?;
let has = post.tags_m2m().contains(42, &pool).await?;
```

`all` returns `i64` ids; for `String` or `Uuid` keys use `all::<K>(&pool)`.

Junction table (`post_tags`) is auto-created by `dbmigrate make` with composite PK + two FKs `ON DELETE CASCADE`. `set` deletes only the links that go and inserts only new ones. For an `id` or extra columns on the link rows, name a model: `through = PostTag` (see [Many-to-many through a model](models.md#many-to-many-through-a-model)).

### Polymorphic many-to-many

`generic_m2m(name = "labels", through = "taggables", pk_column = "taggable_id", ct_column = "taggable_type", related_column = "tag_id", to = "tag")` lets several models (`Post`, `Video`) share one pivot and one related set. `post.labels_m2m()` has the same `all` / `add` / `remove` / `set` / `clear` / `contains` as above, scoped to the owner's content type, and deleting an owner deletes its pivot rows. `dbmigrate make` creates the pivot: the three columns, all NOT NULL and together the primary key; `to` (the related table) gives `related_column` that table's key type and a `CASCADE` FK, else it is a `BIGINT`. Owners sharing a pivot must declare the same columns and have the same key type. If you own the table yourself (a model of its own, or raw SQL), set `auto_create = false`. The content types must be seeded: call `rustango::orm::contenttypes::ensure_seeded(&pool)` at startup (`migrate-tenants` does it per tenant), or `add` fails with `ExecError::ContentTypeNotRegistered`.

### Proxy models

`#[rustango(proxy)]` declares a second model over another model's table: the same fields, no table or migration of its own. Give it its own `global_scope`s or methods, such as a `PublishedPost` that only sees published rows; inserts through it land in the same table. It gets its own content-type row, so generic relations tell it apart.

### Generic relations

A child that can point at any model carries a content-type id and a key: `#[rustango(generic_fk(name = "target", ct_column = "content_type_id", pk_column = "object_pk"))]` on a struct with `content_type_id: i64` and `object_pk: i64` fields. A parent declares the reverse side with `generic_has(name = "comments", child = "Comment", ct_column = "content_type_id", pk_column = "object_pk")`, which `where_has` and `annotate_count` use. The content type of a model comes from `rustango_content_types`; seed it at startup with `rustango::orm::contenttypes::ensure_seeded(&pool)` (idempotent; `migrate-tenants` runs it per tenant) and read one with `ContentType::get_for_model::<Post>(&pool)`.

---

## JSON / JSONB

Store and query a JSON document in a column. Declare the field as `serde_json::Value` (the generic JSON type), then query into it with `json_contains` or a path filter.

```rust
#[derive(Model)]
pub struct Event {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(default = "'{}'")]
    pub data: serde_json::Value,
}
```

The default is written as is; on MySQL it becomes `('{}')`, the expression default a JSON column needs.

Query JSON contents:

```rust
use rustango::core::{Expr, Op, SqlValue, WhereExpr};
use rustango::core::funcs::json_path;
use rustango::core::{JsonAs, F};

let with_email = Event::objects()
    .where_(Event::data.json_contains(serde_json::json!({"email_set": true})))
    .fetch(&pool).await?;

// Path extract — `json_path(F("data"), &["type"], JsonAs::Text)` builds the
// `data ->> 'type'` text-extract LHS; compare it via `where_raw`.
let typed = Event::objects()
    .where_raw(WhereExpr::ExprCompare {
        lhs: json_path(F("data"), &["type"], JsonAs::Text),
        op: Op::Eq,
        rhs: Expr::Literal(SqlValue::String("user.created".into())),
    })
    .fetch(&pool).await?;

// Key-path lookups (see below): typed by the value.
let adults = Event::objects()
    .filter("data__user__age__gte", 18_i64)
    .filter("data__status", "open")
    .exclude("data__flags__beta", true)
    .fetch(&pool).await?;
```

Read/write Rust types via `serde_json::from_value` / `to_value`.

### What `json_contains` finds

`json_contains(value)` asks: is all of `value` in the column? It works on every database.

```rust
use serde_json::json;

// The column holds {"tags": ["a", "b"], "n": 1, "o": {"k": "v", "x": 2}}.
let found = Event::objects()
    .where_(Event::data.json_contains(json!({"tags": ["b"], "o": {"k": "v"}})))
    .fetch(&pool)
    .await?;
// By name, below a key: `n` must hold 1.
let one = Event::objects()
    .filter("data__n__contains", json!(1))
    .fetch(&pool)
    .await?;
```

- **Objects:** the column has every key of `value`, and what is under each key matches too. More keys are fine.
- **Arrays:** every item of `value` is somewhere in the array. The order does not count, and `["a", "a"]` asks the same as `["a"]`.
- **One plain value:** the column is that value, or an array with it.
- **Numbers:** `1` is `1.0`. It is not `"1"` and not `true`.
- **null:** `{"a": null}` finds a key that holds `null`, not a missing key.
- **Empty:** `{}` finds every object, `[]` every array.

A row where the column itself is `NULL` is not found, and `exclude` does not return it either.

Where the databases differ:

- **MySQL and MariaDB find more.** They also look for a plain value or an object inside an array. `{"tags": "a"}` finds `{"tags": ["a"]}` there, and `[1]` finds `[[1, 2]]`. PostgreSQL and SQLite do not find these. Write the value with the shape of the column (`{"tags": ["a"]}`) and all of them agree.
- **MariaDB finds even more.** It mixes the arrays inside an array: `[[1, 3]]` finds `[[1, 2], [3]]`, and `[[]]` finds `["a"]`. It reads whole numbers above 9007199254740992 as a double, so two of them can look the same.
- **SQLite** reads whole numbers above 9223372036854775807 and all fractions as a double, so two very long numbers can look the same. JSON null below a key (`data__a__contains` with `null`) is not found; ask with `{"a": null}` on the column. Each object or array inside `value` makes the query longer: SQLite refuses a value with more than about 450 of them side by side, or more than 25 inside each other, with an error. A long list of plain values is fine. No index helps, so SQLite reads each row.

The opposite question, `json_contained_by`, and the key tests (`JsonHasKey` and its siblings) do not work on SQLite. They fail with `SqlError::OpNotSupportedInDialect`.

### Key-path lookups

`filter` reads into a JSON field with `__`: the middle segments are keys and
the last is a lookup when it names one. The value's type picks how the key is
compared: a number compares as a JSON number, a string as a JSON string, a bool
as `true` / `false`.

The example above shows the form: `filter("data__user__age__gte", 18_i64)`,
`filter("data__status", "open")` or `exclude("data__flags__beta", true)`.

Lookups: `exact`, `ne`, `gt`, `gte`, `lt`, `lte`, `in`, `not_in`, `isnull`,
the string ones (`iexact`, `contains`, `icontains`, `startswith`, …) on a
string value, and `contains` with a JSON value. A digit segment is a key
(`data__0__name`). A key named like a lookup (`data__gt__x`) needs
`funcs::json_path(F("data"), &["gt", "x"], JsonAs::Number)`. `JsonAs::Json`
and `Text` read a value; `String`, `Number` and `Bool` only type a comparison.

| lookup | missing key | JSON null | other JSON type |
|---|---|---|---|
| `isnull=true` | match | match | no |
| `isnull=false` | no | no | match |
| `exact`, `ne`, `gt`, … | no | no | no |

`ne` means the key holds a value of that type that differs. A key-path test
is never NULL (JSON-valued `exact`, `ne` and `contains` included), so `exclude` returns exactly the rows `filter` does not. An empty `not_in` list matches every row.

Backend notes:

- `exact` and `ne` on strings are case-sensitive everywhere; the `i*` lookups fold case on both sides.
- MySQL stores a JSON decimal as a double, and SQLite reads every non-integer as a double; integers compare exactly on all backends. MySQL and MariaDB compare the bound number as `DECIMAL(65,30)`; one with more than 35 integer or 30 fractional digits is refused with an error instead of matching rounded.
- SQLite reads invalid JSON text as a missing key instead of raising.
- String ranges (`gt` on a string) follow the column collation on PostgreSQL and byte order elsewhere.

Indexes that serve these lookups:

| backend | `exact` | ranges and `in` |
|---|---|---|
| PostgreSQL | `CREATE INDEX ON event USING gin (data)` | `CREATE INDEX ON event ((data -> 'user' -> 'age'))`; strings: `((data -> 'user' ->> 'name'))` |
| MySQL / MariaDB | no index matches the key path; add an indexed generated column for the key and filter on that column | same |
| SQLite | `CREATE INDEX ON event (json_extract(data, '$.user.age'))` | same |

Backends also differ in [what `json_contains` finds](#what-json_contains-finds) and here:

- `Event::data.contains(..)` / `icontains(..)` and admin `search_fields` match the stored JSON text. That agrees only inside one key or string value (`icontains("alice")`): SQLite stores `{"a":1}`, PostgreSQL and MySQL print `{"a": 1}`, keys ordered shortest first, then bytewise; SQLite keeps the text rustango wrote.

---

## Soft delete

Mark a row as deleted by setting a timestamp instead of removing it. Mark the timestamp column with the `#[rustango(soft_delete)]` attribute (a derive annotation that tells the macro how to treat the field):

```rust
#[derive(Model)]
pub struct Post {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub title: String,
    #[rustango(soft_delete)]
    pub deleted_at: Option<DateTime<Utc>>,
}
```

Use:

```rust
let mut post = Post::find_or_fail(1, &pool).await?;
post.soft_delete(&pool).await?;        // sets deleted_at = NOW()
post.restore(&pool).await?;            // sets deleted_at = NULL
post.force_delete(&pool).await?;       // real DELETE

let live = Post::objects().fetch(&pool).await?;                  // soft-deleted rows hidden
let all = Post::objects().with_trashed().fetch(&pool).await?;    // every row
let trash = Post::objects().only_trashed().fetch(&pool).await?;  // soft-deleted rows only
```

These take the `&Pool` and run on all three backends; `soft_delete_on` / `restore_on` are the executor forms, on every backend (pass a transaction). The admin's "Delete" button soft-deletes any model that has the column. Forms never write the column: `ModelForm`, the admin and the HTML views leave it to a delete and `restore`.

A soft-delete model hides its soft-deleted rows from every query by default. The column adds an implicit global scope named `"soft_delete"` (`GlobalScope::SOFT_DELETE`), so the rule is the global-scope rule: it applies to every `QuerySet` (fetch, `count`, `exists`, aggregates, bulk `update` and `delete`), to the `Model` shortcuts built on one (`all`, `find`, `count`, `destroy`, `delete_where`, …), and to relation filters and counts into the model (`where_has`, `annotate_count`, a reverse-relation accessor, prefetched children). `.with_trashed()` lifts it, `.only_trashed()` keeps only soft-deleted rows, and `.active()` brings the filter back even after `.without_global_scopes()`; the last of the three wins. `.without_global_scope("soft_delete")` and `.without_global_scopes()` lift it too.

Lookups that start from a row you already hold still see a soft-deleted row: the instance methods keyed by the primary key (`fresh`, `refresh_from_db`, `save`, `save_partial`, `delete`, `increment`, `soft_delete`, `restore`), a forward `ForeignKey`'s `get` and `select_related`. The admin, the `ViewSet` and the template views hide soft-deleted rows the same way.

A find-or-create (`get_or_create`, `first_or_create`, `update_or_create`, their `_tx` forms, `find_or_insert`) that finds no live row but a soft-deleted one returns `ExecError::SoftDeleted` and writes nothing, so it never duplicates or overwrites that row. Restore it, or look it up with `.with_trashed()`.

Global scopes apply to every `QuerySet` and to the `Model` shortcuts built on one (`count`, `exists`, `destroy`, `delete_where`, …). They do not apply to `Model::truncate`, which empties the whole table, or to the instance methods keyed by the primary key (`save`, `save_partial`, `delete`, `soft_delete`, `restore`): those act on the row you already hold.

---

## Audit trail

Record who changed which fields and when, automatically on every save and delete. Annotate the model with the fields to track:

```rust
#[derive(Model)]
#[rustango(audit(track = "title, body, status"))]
pub struct Post { ... }
```

Every save/delete writes a row to `rustango_audit_log` with a `before / after` JSONB diff for the listed fields. Set the source per-request:

```rust
use rustango::orm::audit::{with_source, AuditSource};

with_source(
    AuditSource::User { id: user_id.to_string() },
    async {
        post.save(&pool).await
    },
).await?;
```

The admin's per-row history panel reads from this table; the cross-model feed is at `<admin prefix>/__audit` (`Builder::audit_url` changes it; the tenant admin uses `RouteConfig::audit_url`, default `/audit`).

Audited rows an FK `on_delete = "cascade"` removes get a `delete` entry, read before the delete in its transaction. Rows changed by `set_null` / `set_default` get an `update` entry, and `Model::truncate` / `truncate_cascade` write one bulk entry per audited table they change. It runs on pool and transaction paths (`delete`, `PoolTx`, `PoolConn`), 500 deleted rows at a time: each chunk's cascaded rows are read with `FOR UPDATE` and held in memory with their entries until the chunk is deleted. On a raw sqlx executor (`delete_on(&mut pg_conn)`) such a delete is refused with `ExecError::AuditUnsupported`. A `DEFERRABLE INITIALLY DEFERRED` FK cascades only at commit, so its rows get no entries.

Cleanup:

```rust
rustango::orm::audit::cleanup_older_than(&pool, 90).await?;  // delete > 90 days
rustango::orm::audit::cleanup_keep_last_n(&pool, 50).await?; // keep most recent 50/row
```

```bash
manage audit-cleanup --days 90
manage audit-cleanup --keep-last 50 --tenant acme
```

The helpers take `&Pool` and run on all three backends. The `audit-cleanup` verb trims the app's audit log. Under tenancy it trims the registry's log and every active tenant's; `--tenant <slug>` or `--registry` (both need the `tenancy` feature) narrows it, and an `N` of 0 or less needs `--yes`.

---

## Raw SQL escape hatch

Drop to hand-written SQL when the query builder can't express what you need. Is the only problem that you do not know the table name or its columns until the app runs? Then you need no SQL: use a [dynamic model](runtime-models.md). The `sqlx` macros run a query and decode the result into a tuple, a typed `Model`, or nothing:

```rust
use rustango::sql::sqlx;

// sqlx runs on one driver's pool. Take it with `as_sqlite()` (or
// `as_postgres()` / `as_mysql()`) and write that backend's SQL.
let db = pool.as_sqlite().ok_or("not a SQLite pool")?;

// Raw query → typed rows
let rows = sqlx::query_as::<_, (i64, String)>("SELECT id, title FROM posts WHERE views > ? ORDER BY views DESC")
    .bind(1000)
    .fetch_all(db)
    .await?;

// Raw with model decoding
let posts: Vec<Post> = sqlx::query_as::<_, Post>("SELECT * FROM posts WHERE complicated_condition")
    .fetch_all(db)
    .await?;

// Raw without rows (DDL / DML)
sqlx::query("VACUUM").execute(db).await?;
```

sqlx 0.9 takes a string literal as is. SQL text built at run time must be wrapped:
`sqlx::query(sqlx::AssertSqlSafe(sql))`. Build only names into such text, and keep every value in a bind.

For programmatic raw SQL within the **Rustango** query layer (tri-dialect; takes the SQL, a `Vec<SqlValue>` of binds, then the pool LAST, and returns `Vec<T>`). Its write twin takes the pool last too: `raw_execute_pool(sql, binds, &pool)` returns the rows affected.

```rust
use rustango::sql::raw_query_pool;

let rows = raw_query_pool::<(i64,)>(
    "SELECT COUNT(*) FROM posts WHERE complicated",
    vec![],
    &pool,
).await?;
let count = rows.first().map(|r| r.0).unwrap_or(0);
```

`raw_query_on` and `raw_execute_on` take the same arguments but run on whatever you pass last: a `&Pool`, a `&mut PoolTx`, or a `&mut PoolConn` you hold from `pool.acquire().await?`. Use a held connection when statements must share one session without a transaction: an advisory lock or MySQL `GET_LOCK` around DDL, `SET` variables, temp tables. The connection is yours to keep; nothing else runs on it between your calls.

### Rows without a struct

A report often runs SQL that is put together at run time, so there is no Rust struct to read it into. `raw_query_rows` reads each cell by the type the database reports, and gives you the column names too:

```rust
use rustango::sql::raw_query_rows;

let report = raw_query_rows("SELECT id, email FROM users", vec![], &pool).await?;
println!("{}", report.columns().join(","));   // the names, even when no row came back
for row in report.rows() {
    println!("{:?}", row.get("email"));        // Some(String("ada@example.com"))
    println!("{}", row.to_json());             // {"id":1,"email":"ada@example.com"}
}
```

Each cell is a `SqlValue`: a whole number stays a whole number, a `DECIMAL` is a `Decimal`, a `DATETIME` is a UTC time, and `NULL` is `SqlValue::Null`. Two databases know less than you may hope: MySQL has no true boolean, so you get `0` or `1`, and SQLite has no decimal type, so you get the number or text it stored. A type with no Rust value (a PostgreSQL `interval`) is an error that names the column: cast it to text in the SQL.

### The id of the new row

`raw_insert_id(sql, binds, "id", &pool)` runs one `INSERT` of one row and returns its new id. Do not write `RETURNING` yourself; it is added where the database has it.

```rust
use rustango::sql::raw_insert_id;

let d = pool.dialect();
let sql = format!("INSERT INTO notes (body) VALUES ({})", d.placeholder(1));
let id = raw_insert_id(&sql, vec!["hello".into()], "id", &pool).await?;
```

An insert that skipped its row (`ON CONFLICT DO NOTHING`, `INSERT IGNORE`) has no id: the error answers `true` to `is_not_found()`.

### Time by the database clock

A *lease* is a claim that ends by itself: "this job is mine for 30 seconds". If each server used its own clock, two servers could disagree about when it ends, like two people with watches that differ. `now_plus_secs` lets the database do the sum, so there is one clock:

```rust
use rustango::core::funcs::{now, now_plus_secs};
use rustango::core::Column as _;
use rustango::sql::UpdaterPool as _;

Job::objects()
    .where_(Job::lease_until.lt_expr(now()))          // the old lease is over
    .update()
    .set_expr("lease_until", now_plus_secs(30_i64))   // mine for 30 seconds
    .execute(&pool)
    .await?;
```

A negative number goes back in time. In raw SQL, write the same thing with `pool.dialect().utc_now_sql()` and `pool.dialect().utc_now_plus_secs_sql(&placeholder)`.

---

## Lazy FK loading

A foreign key starts out holding just the related key, and you fetch the full related row only when you ask for it. `key()` is always there; `value()` is `Some` once the row is loaded. Call `.get(&pool)` to load it on demand. For a whole batch, use `select_related` (above) to preload them in one query and skip the per-row fetch.

```rust
let mut comment = Comment::objects().find_or_fail(1, &pool).await?;

// A fetched FK holds just the key; `value()` is `Some` once loaded.
match comment.post.value() {
    Some(post) => println!("post = {}", post.title),
    None => println!("post id = {}", comment.post.key()),
}

// Force-load
let post = comment.post.get(&pool).await?;     // fetches if not loaded yet
```

`ForeignKey<T, K, On>` is a struct with private fields. Its methods:

| Method | What it does |
|---|---|
| `ForeignKey::new(key)` (or `key.into()`) | an unloaded reference |
| `ForeignKey::from_parent(row)` | a loaded one, keyed by the row; an unsaved row returns `UnsavedRow`, which names the column it missed |
| `key()` / `into_key()` | the key, by reference / by value |
| `is_loaded()` | whether the parent row is held |
| `value()` / `into_value()` | the parent row as an `Option`, by reference / by value |
| `get(&pool)` / `get_on(executor)` | load the parent on demand; `get_on` takes a connection or transaction |

Two foreign keys are equal when their keys are equal, loaded or not; `Hash` uses the key too.

A foreign key to a unique column that is not the primary key names that column in its type. Use the Rust field name: `ForeignKey<Country, String, rustango::col!(Country::code)>`. The key type must be the column's type (`i32` for an `i32` key); anything else is a compile error at the model. `col!` names only a `primary_key` or `unique` field of the target, and `on = "…"` on a `ForeignKey` field is a compile error: name the column in the type instead. `get` and `get_on` load by the column the key's type names, so two foreign keys to one model on different columns both load.

Use `select_related("author")` on the queryset to pre-load a batch.

---

## Four ways to filter

There are four ways to express a filter; pick by context. Typed columns are checked at compile time and best for app code; the `field__lookup` string form suits admin and generic CRUD, where the field name is only known at runtime; `filter_op` is for when you already hold an `Op`; the HTTP query string drives the public API.

```rust
// 1. HTTP query string (set via ViewSet filter_fields)
//    GET /api/posts?author_id=42&status__ne=archived

// 2. String lookup (the same `field__lookup` grammar your
//    URL parser uses, but inside Rust). Suffix decides the operator
//    and value-shape; bare key is exact-eq. Field name is validated
//    at `.compile()`.
Post::objects()
    .filter("status", "published")                 // exact-eq
    .filter("title__icontains", "rust")            // ILIKE %rust%
    .filter("views__gt", 100_i64);

// 3. Explicit operator (legacy 3-arg shape — when you want to pass
//    an Op directly without parsing a suffix)
Post::objects().filter_op("author_id", Op::Eq, SqlValue::I64(42));

// 4. Typed columns (compile-time field check; preferred in app code)
Post::objects().where_(Post::author_id.eq(42));
```

**Convention:** typed in app code, `field__lookup` strings in admin / generic CRUD code, `filter_op` only when you've already computed an `Op` (e.g. from a request parser), HTTP query for the public API surface. Ordering, updates, expressions, relations and aggregates follow the same split; [Strict and relaxed flavours](#strict-and-relaxed-flavours) has the table.

### Supported lookup suffixes

| Suffix | SQL operator | Value shape | Notes |
|---|---|---|---|
| *(none)* / `__exact` | `=` | scalar | bare key is exact-eq; `None` → `IS NULL` |
| `__ne` | `<>` | scalar | `None` → `IS NOT NULL` |
| `__gt` / `__gte` / `__lt` / `__lte` | `>` `>=` `<` `<=` | scalar | |
| `__contains` | `LIKE` | string | wraps value as `%v%`; case-sensitive everywhere (MySQL `COLLATE utf8mb4_bin`, SQLite `GLOB`) |
| `__icontains` | `ILIKE` | string | wraps value as `%v%`; MySQL emulated via `LOWER()` |
| `__startswith` | `LIKE` | string | wraps as `v%` |
| `__istartswith` | `ILIKE` | string | wraps as `v%` |
| `__endswith` | `LIKE` | string | wraps as `%v` |
| `__iendswith` | `ILIKE` | string | wraps as `%v` |
| `__iexact` | `ILIKE` | string | no wildcard wrapping: exact case-insensitive match |
| `__in` | `IN (…)` | `SqlValue::List` | rejects non-list values |
| `__isnull` | `IS NULL` / `IS NOT NULL` | `bool` | `true` → IS NULL, `false` → IS NOT NULL |
| `__between` / `__range` | `BETWEEN … AND …` | 2-elt `SqlValue::List` | inclusive on both ends |
| `__regex` / `__iregex` | PG `~` / `~*`, MySQL/SQLite `REGEXP` | string | case flag inline as `(?i)` / `(?-i)` on MySQL/SQLite; SQLite needs a `regexp` user-function |

> **LIKE metacharacters are escaped.** `__contains` / `__startswith` / `__endswith` (and their `i` variants) treat the value as a **literal** substring: a `%` or `_` in it matches itself, not as a wildcard. The framework escapes them and emits `ESCAPE '!'`, honored on all three dialects. For a raw pattern where you place your own `%` / `_`, use `__like` / `__ilike`, which bind the value verbatim. In such a raw pattern a backslash is the database's own business: `100\%` finds `100%` on PostgreSQL and MySQL, but SQLite looks for the backslash itself. To find text as it is, on every database, use `__contains` and its friends.

**Errors surface at `.compile()`, not at `.filter()` call time**: value-shape mismatches (e.g. `__in` with a scalar, `__isnull` with a non-bool, `__between` with the wrong arity) and unknown suffixes (`status__nope`) return `QueryError::UnknownLookup` / `QueryError::InvalidLookupValue` from `.compile()` so the fluent chain stays type-clean. Relation-spanning keys (`author__name__icontains`) work on the SELECT path: `compile()` adds the FK-chain JOINs for you. Update, delete and aggregate paths do not support them and return an error.

Each filter call AND-joins to any preceding ones; mix string lookups, `filter_op`, and `where_` freely on the same queryset.

---

## Tenant-scoped queries

In a multi-tenant app, run each query against the current tenant's connection rather than the shared pool. Grab a per-request connection and pass it to `fetch_on` (which accepts any database executor) instead of `fetch` (which always uses `&pool`).

```rust
use rustango::sql::sqlx::Sqlite;
use rustango::tenancy::extractors::Tenant;

async fn handler(t: Tenant<Sqlite>) -> Result<usize, Box<dyn std::error::Error>> {
    // One connection from the tenant's own pool; it takes every `_on` call.
    // It runs outside any `atomic` block on the pool (`atomic_requests`):
    // to join the block, pass `t.pool()` itself, or on Postgres `t.conn()`.
    let mut conn = t.pool().acquire().await?;
    let posts = Post::objects().fetch_on(&mut conn).await?;
    Ok(posts.len())
}
```

Schema-mode tenants share the registry database, so passing the registry's
`&PgPool` would silently hit the wrong schema.

`t.pool()` is the tenant's own pool in both modes: a pool scoped to the
tenant's schema in schema mode, the tenant's database in database mode
(SQLite, MySQL or Postgres). Every pool method works on it, writes included.
A handler that only uses the pool should take `TenantScope`, which holds no
connection until a query runs. A connection from `t.pool().acquire()` holds
one connection and takes any `_on` method, outside any `atomic` block on the pool.

For example `post.insert(t.pool())` and `Post::objects().count(t.pool())`;
the `sqlite_tenant_demo` example does exactly this.

## One connection per request

Each `fetch(&pool)` checks out its own connection. To run a handler's queries
on one, take it with `let mut conn = pool.acquire().await?;` (a `PoolConn`) and
pass `&mut conn` to the `_on` methods, e.g. `Post::objects().fetch_on(&mut conn)`.
This works on all three backends. `conn.begin()` opens a `PoolTx` on the same
connection.

The `_on` methods are `fetch_on`, `first_on`, `count_on`, `exists_on`,
`fetch_paginated_on`, `in_bulk_on`, `explain_on`, `delete_on` on a queryset,
`execute_on` on `update()`, `ForeignKey::get_on`, `annotate_count_children_on`,
`fetch_aggregate_on`, and `fetch_on` on `values()`, `values_list()`, `values_list_flat()`
(plus `first_on`) and `aggregate()`. They take any `SqlExecutor`: `&mut PoolConn`,
`&mut PoolTx`, `&Pool`, or on Postgres any sqlx executor (`&PgPool`,
`&mut PgConnection`, `t.conn().await?`).

The executor is always the last argument: `qs.explain_on(options, &mut conn)`. `fetch_with_prefetch_related_on(qs, "tags", &mut conn)` is the executor form of `fetch_with_prefetch_related`.

A connection goes back to the pool with any session state you set on it
(`SET …`, MySQL `@vars`, SQLite `PRAGMA`); the next borrower inherits it, which
on a registry pool can be another tenant's request. After such a change call
`conn.close_on_drop()`, so the connection is closed instead of reused.

While you hold a `PoolConn`, pass it to every query: a `&Pool` method in the
same handler checks out a second connection. With `max_connections` such
requests at once, each holds one and waits for another, and all of them time
out. Drop the conn before calling code that takes `&Pool`.

### Temporary tables

A model marked `#[rustango(temporary, table = "tmp_…")]` is a table that lives on one connection. Load keys or an import into it and join it with real tables in SQL, instead of sending a long `IN` list. Open a `TempConn` on a connection you own (`let mut t = TempConn::open(pool.acquire().await?).await?;`), call `t.create::<ImportRow>().await?`, fill it with `ImportRow::bulk_insert_on(&rows, &mut t)` or straight from a query with `QuerySet::<ImportRow>::insert_from(&["id", "sku"], source).execute_on(&mut t)` (one `INSERT … SELECT`; `source` is a `values_list(...).compile()?` in the same order, and `execute(&pool)` does the same between real tables), and query it with any `_on` method on `&mut t`: `where_in_subquery("sku", QuerySet::<ImportRow>::new().values_list_flat("sku").compile()?)`, `where_not_exists`, or a `Join` on `ImportRow::SCHEMA`. `t.finish().await?` drops the tables and gives the connection back clean.

The table exists only on that connection. A query that names it anywhere else (`&pool`, another connection, a transaction) is refused before it is sent, with `ExecError::TempTable(TempTableError::OnWrongConnection)`. On PostgreSQL a `TempConn` is one transaction and its tables are `ON COMMIT DROP`, so it is safe behind PgBouncer in transaction mode; writes to real tables made on it commit at `finish()`. MySQL and SQLite keep the tables for the connection, and `finish()` drops them. Dropped without `finish()`, it rolls back or drops its tables on a background task, and closes the connection if that fails.

Limits: migrations, the admin and the model registry never see a temp model, and only it may use the `tmp_` prefix. Its foreign keys are plain columns with no constraint: follow them with a `Join`, not a lookup or `select_related`. `open` is refused inside an `atomic` block on the same pool. PostgreSQL and MySQL refuse a temp model named like a real table in the database (`TempTableError::ShadowsTable`); SQLite keeps the two apart. MySQL cannot name a temp table twice in one statement (a self-join, or a subquery over the table being read): that is `TempTableError::Reopened`. PostgreSQL schema-tenant logins may not create temp tables (`NotPermitted`). Each create adds catalog work on PostgreSQL: use one `TempConn` per request, not one per query, call `t.analyze::<ImportRow>()` after a large load, and cap temp space with `temp_file_limit`. For an anti-join use `where_not_exists`, not `NOT IN`, which matches nothing once the list holds a NULL.

---

## Signals

Run a callback when something happens. There are two independent registries: one for model writes, one for HTTP requests.

### Model lifecycle

Fire a hook before or after a model is saved or deleted: `pre_save`, `post_save`, `pre_delete`, `post_delete`. Register one with `connect_post_save::<Post, _, _>(...)`.

Saving does not send them: no ORM write fires these signals, so call `send_post_save(&post, PostSaveContext { created })` (and friends) yourself after the write.

```rust
use rustango::orm::signals::{connect_post_save, PostSaveContext};

connect_post_save::<Post, _, _>(|post, ctx| async move {
    if ctx.created {
        tracing::info!("new post #{}", post.id.get().copied().unwrap_or(0));
    }
});
```

`T: Clone + 'static` is required (the dispatcher hands each receiver an `Arc<T>` clone). Receivers run sequentially in registration order. Disconnect via the `ReceiverId` returned by `connect_*`. The four signal kinds + their context shapes are documented inline in `rustango::orm::signals`.

### Request lifecycle

Fire a hook around every HTTP request: `request_started`, `request_finished`, `got_request_exception`. Add the `RequestSignalsLayer` middleware to your router, then connect callbacks. Useful for tracing, audit, request-time metrics, and error reporting.

```rust
use axum::Router;
use rustango::orm::signals::request::{
    connect_request_started, connect_request_finished, RequestSignalsLayer,
};

connect_request_started(|ctx| Box::pin(async move {
    tracing::info!(method = %ctx.method, path = %ctx.path, "started");
}));
connect_request_finished(|ctx| Box::pin(async move {
    metrics::histogram!("http_request_ms").record(ctx.elapsed_ms);
}));

let app: Router = Router::new()
    .route("/", get(home))
    .layer(RequestSignalsLayer::new());  // outermost — sees request first / response last
```

| Signal | Context fields |
|---|---|
| `request_started` | `method`, `path`, `query` |
| `request_finished` | `method`, `path`, `status`, `elapsed_ms` |
| `got_request_exception` | `method`, `path`, `error` |

Receivers run sequentially in registration order; wrap a body in `tokio::spawn` for parallel fanout or panic isolation. The request and model registries are independent: connecting / disconnecting / clearing one doesn't touch the other.

---

## Performance tips

A quick checklist for keeping queries fast as the data grows:

- **Always use indexes for `WHERE` and `ORDER BY` columns.** Declare via `#[rustango(index)]` so they're in migrations.
- **`select_related` for FK display in lists**: eliminates N+1 in admin/list views.
- **`.limit()` / `fetch_paginated_on` instead of loading everything**: never load entire tables.
- **Cursor pagination for huge tables**: skips `COUNT(*)` per page.
- **`bulk_insert_on` or `bulk_upsert` for batches**: single round trip vs N.
- **`upsert_on` for idempotent imports**: `ON CONFLICT` is faster than SELECT-then-INSERT.
- **`transaction_pool` / `atomic` for related writes**: reduces commit overhead and keeps consistency.
- **Cache hot reads** with `cache::get_or_set`. Invalidate it yourself after the write (no ORM write fires `connect_post_save` handlers; see [Signals](#signals)).

---

## See also

- [Models](models.md): declaring a model: field types, primary keys, every attribute (the companion to this query guide).
- [Runtime models](runtime-models.md): dynamic models. Query tables that have no struct.
- [Serializers](serializers.md): shape model rows into JSON.
- [ViewSets](viewsets.md): turn a model into a JSON CRUD API.
- [The admin](admin.md): an auto-generated UI over the same models.
- [`manage` CLI](manage.md): `makemigrations` / `migrate` for schema changes.
