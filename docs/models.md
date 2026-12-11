# Models

A model is a Rust struct that maps to a database table. Add `#[derive(Model)]`,
annotate the fields, and **Rustango** generates the schema, a type-safe query
entry point, and `save`/`find`/`delete` methods, with the compiler checking your
columns. This is the **declaration** reference:
every field type, every primary-key option, and every `#[rustango(...)]`
attribute. For *querying* models once they're declared, see the
[ORM cookbook](orm.md).

[![Models in Rustango: a #[derive(Model)] struct maps Rust field types to per-dialect columns, the primary key can be an auto-increment Auto<i64> or a custom application-assigned key, and the derive generates SCHEMA + objects() + save/find](img/models.png)](img/models.png)

> **New to a term here?** *model*, *primary key*, *foreign key*, *migration*,
> *nullable* — see the [glossary](glossary.md).

> **Source:** `rustango::Model` (`#[derive(Model)]`), `rustango::core`
> (`Model` trait, `ModelSchema`, `FieldType`, `Auto`, `ForeignKey`), and the
> dialect type mappings in `rustango::sql::{dialect, mysql, sqlite}` — always
> compiled (pick a backend feature: `postgres` / `mysql` / `sqlite`).
>
> **Runnable version:** the field-type round-trips, custom-PK, and SCHEMA
> snippets are copied from
> [`models_doc.rs`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/tests/models_doc.rs)
> (`cargo test -p rustango --features sqlite --test models_doc`).

## Table of contents

- [Anatomy of a model](#anatomy-of-a-model)
- [Field types](#field-types) · [PostgreSQL-only types](#postgresql-only-types)
- [Primary keys](#primary-keys) — [custom PKs](#custom-primary-keys) · [composite](#composite-primary-keys)
- [Relationships](#relationships)
- [Common field attributes](#common-field-attributes)
- [Indexes & constraints](#indexes-and-constraints)
- [Common model attributes](#common-model-attributes)
- [The generated API](#the-generated-api) — [save vs insert](#save-vs-insert)
- [Full attribute reference](#full-attribute-reference)
- [See also](#see-also)

---

## Anatomy of a model

```rust
use rustango::{Auto, Model};
use chrono::{DateTime, Utc};

#[derive(Model, Clone, Debug)]
#[rustango(table = "posts", display = "title")]   // model-level attributes
pub struct Post {
    #[rustango(primary_key)]
    pub id: Auto<i64>,                            // field-level attributes

    #[rustango(max_length = 200)]
    pub title: String,

    pub body: String,

    #[rustango(fk = "authors", on = "id")]
    pub author_id: i64,

    #[rustango(auto_now_add)]
    pub created_at: Auto<DateTime<Utc>>,
}
```

From that one declaration the derive generates:

- the **schema** (`Post::SCHEMA` — table name, columns, types, the PK) that
  migrations and the admin read;
- a query entry point, **`Post::objects()`**, returning a `QuerySet<Post>`;
- **typed field constants** (`Post::title`, `Post::author_id`) for compile-checked
  filters — `Post::objects().where_(Post::author_id.eq(42))`;
- row methods — **`save`**, **`find`**, **`delete`**, and more (see
  [the generated API](#the-generated-api)).

The table name defaults to the model name if you omit `table`; column names
default to the snake-cased field name unless you set `column`.

---

## Field types

The field's Rust type determines its database column type. Rustango maps each
type per dialect, so the same model works on PostgreSQL, MySQL, and SQLite:

| Rust type | PostgreSQL | MySQL | SQLite |
|---|---|---|---|
| `i16` | `SMALLINT` | `SMALLINT` | `INTEGER` |
| `i32` | `INTEGER` | `INT` | `INTEGER` |
| `i64` | `BIGINT` | `BIGINT` | `INTEGER` |
| `f32` | `REAL` | `FLOAT` | `REAL` |
| `f64` | `DOUBLE PRECISION` | `DOUBLE` | `REAL` |
| `bool` | `BOOLEAN` | `TINYINT(1)` | `INTEGER` (0/1) |
| `String` | `TEXT` | `LONGTEXT` | `TEXT` |
| `String` + `max_length = N` | `VARCHAR(N)` | `VARCHAR(N)` | `TEXT` |
| `chrono::DateTime<Utc>` | `TIMESTAMPTZ` | `DATETIME(6)` | `TEXT` (ISO-8601) |
| `chrono::NaiveDate` | `DATE` | `DATE` | `TEXT` |
| `chrono::NaiveTime` | `TIME` | `TIME(6)` | `TEXT` |
| `uuid::Uuid` | `UUID` | `CHAR(36)` | `TEXT` |
| `serde_json::Value` | `JSONB` | `JSON` | `TEXT` |
| `rust_decimal::Decimal` | `NUMERIC` | `DECIMAL(65,28)` | `NUMERIC` |
| `Decimal` + `max_digits = P, decimal_places = S` | `NUMERIC(P,S)` | `DECIMAL(P,S)` | `NUMERIC(P,S)` |
| `Vec<u8>` | `BYTEA` | `LONGBLOB` | `BLOB` |
| `Option<T>` | `T NULL` | `T NULL` | `T` (nullable) |

`Option<T>` is how you make a column **nullable** — a non-`Option` field is
`NOT NULL`. All of these round-trip through `save` → `find`, verified end to
end:

```rust
#[derive(Model, Debug, Clone)]
#[rustango(table = "gadget")]
pub struct Gadget {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 100)]
    pub name: String,
    pub qty: i64,
    pub active: bool,
    pub note: Option<String>,        // nullable
    pub made_at: DateTime<Utc>,
    pub meta: serde_json::Value,     // JSON
}
```

> **Decimal precision.** PostgreSQL `NUMERIC` is arbitrary-precision; MySQL uses
> `DECIMAL(65,28)` (every `rust_decimal` value fits); SQLite
> uses `NUMERIC` affinity, which keeps about 15 significant digits: a longer value
> (`12345678901234567.89`) is rounded on write, with no error. It also drops trailing
> zeros: `12.50` reads back as `12.5`, `100.00` as `100`. MySQL reads back the same
> way: its column pads to 28 places, which rustango trims. PostgreSQL keeps the scale
> written, so format with `round_dp` or `{:.2}` where the digits matter. Use
> PostgreSQL or MySQL for wider values. Use `rust_decimal::Decimal` for money, never `f64`.
>
> A `Decimal` field needs `rust_decimal` in your own `Cargo.toml`
> (`rust_decimal = "1"`): rustango does not re-export it.
>
> **Fixed scale.** `#[rustango(max_digits = 10, decimal_places = 2)]` gives the
> column above and reads every value at 2 places on every backend: `12.5` reads as
> `12.50` in `find`, `values`, `SUM`/`MIN`/`MAX` and JSON. A write with more than
> 2 fraction digits or more than 8 whole digits is refused, not rounded. Set both or
> neither; `max_digits` is 1 to 28. Changing them is a migration.

### PostgreSQL-only types

These map to native PostgreSQL column types and have **no MySQL/SQLite
equivalent** — the migration writer emits `TEXT` there to stay valid, but
reading/writing them errors at runtime on those backends. Use them only in
PostgreSQL deployments:

| Rust type | PostgreSQL | Notes |
|---|---|---|
| `Array<T>` | `text[]` / `integer[]` / `bigint[]` | native arrays |
| `Range<T>` | `int4range` / `int8range` / `numrange` / `daterange` / `tstzrange` | range types |
| `HStore` | `hstore` | flat string→string map (needs the extension) |
| `Vector` + `#[rustango(vector(dims = N))]` | `vector(N)` | pgvector embeddings |
| `Point` + `#[rustango(geometry(srid = N))]` | `geometry(Point, N)` | PostGIS |

---

## Primary keys

Mark one field `#[rustango(primary_key)]`. A model with no primary key still
compiles and can be queried, but the derive skips every PK-based row method
(`save`, `find`, `delete`, `refresh_from_db`, …).

The **default and most common** PK is an auto-incrementing 64-bit integer,
declared as `Auto<i64>`:

```rust
#[rustango(primary_key)]
pub id: Auto<i64>,
```

**`Auto<T>` semantics.** An `Auto<T>` field is either `Unset` (the value the DB
will assign) or `Set(v)`. On insert, an `Unset` PK is omitted from the column
list so the database generates it, then the value is read back (`RETURNING` on
PostgreSQL/SQLite, `LAST_INSERT_ID()` on MySQL) and stored on your struct:

```rust
let mut g = Gadget { id: Auto::default(), /* … */ };   // Unset
g.save(&pool).await?;                              // DB assigns the id
let new_id = g.id.get().copied().unwrap();             // now populated
```

Supported `Auto<T>` inner types are `i32`, `i64`, `Uuid`, and
`DateTime<Utc>` (the database fills it with the current time, as on the
`auto_now_add` field above).

### Custom primary keys

The PK doesn't have to be an auto-increment integer. Any type that maps to a
column can be the PK; you assign the value yourself:

| PK declaration | Column type | Who assigns it |
|---|---|---|
| `Auto<i64>` *(default)* | `BIGSERIAL` / `BIGINT AUTO_INCREMENT` / `INTEGER … AUTOINCREMENT` | database |
| `Auto<i32>` | `SERIAL` / `INT AUTO_INCREMENT` / `INTEGER …` | database |
| `Auto<Uuid>` + `auto_uuid` | `UUID` | Rust-side (`uuid v4`) |
| `Auto<Uuid>` + `default_uuid_v7` | `UUID` | Rust-side (sortable `uuid v7`) |
| `String` + `primary_key` | `VARCHAR(N)` / `TEXT` | you (application) |
| `Uuid` + `primary_key` | `UUID` / `CHAR(36)` / `TEXT` | you (application) |
| `i64` / `i32` + `primary_key` | `BIGINT` / `INTEGER` | you (application) |

A **natural string key** (e.g. a coupon code) — note you provide the value and
insert with [`insert`](#save-vs-insert), since there's no `Auto::Unset` for
`save` to detect:

```rust
#[derive(Model, Debug, Clone)]
#[rustango(table = "coupon")]
pub struct Coupon {
    #[rustango(primary_key, max_length = 32)]
    pub code: String,        // you assign this
    pub discount: i64,
}

let c = Coupon { code: "SAVE10".into(), discount: 10 };
c.insert(&pool).await?;                       // explicit INSERT
let back = Coupon::find_or_fail("SAVE10".to_string(), &pool).await?;   // look up by the string PK
```

**Rename the PK column** with `column` (the Rust field stays `number`, the SQL
column is `account_no`):

```rust
#[rustango(primary_key, column = "account_no")]
pub number: i64,
```

```rust
// Introspect it via the schema:
let pk = Account::SCHEMA.primary_key().unwrap();
assert_eq!(pk.name, "number");        // Rust field
assert_eq!(pk.column, "account_no");  // SQL column
```

**UUID primary keys** generate the value Rust-side: `auto_uuid` gives a random
v4, `default_uuid_v7` a time-sortable v7 (better for index locality):

```rust
#[rustango(primary_key, auto_uuid)]
pub id: Auto<uuid::Uuid>,
```

A raw `INSERT` that omits an `auto_uuid` column gets its DB `DEFAULT`: a v4 on Postgres and SQLite,
but MySQL's `UUID()` is a v1 (time and host based). So are the values a MySQL migration
fills in when it adds such a column. Use `default_uuid_v7` for ids generated in Rust on every backend.

### Composite primary keys

Native multi-column primary keys are **not supported** — exactly one field may
be `primary_key`. The shipped pattern is a surrogate `Auto<i64>` PK plus a
declared composite-unique constraint, which is index-equivalent:

```rust
#[derive(Model)]
#[rustango(table = "line_item", unique_together = "invoice_id, line_no")]
pub struct LineItem {
    #[rustango(primary_key)]
    pub id: Auto<i64>,        // surrogate PK
    pub invoice_id: i64,
    pub line_no: i32,         // (invoice_id, line_no) is unique together
}
```

Look rows up with `.where_(LineItem::invoice_id.eq(..)).where_(LineItem::line_no.eq(..))`.

---

## Relationships

A foreign key column is named after its field, with no suffix added. A plain
`author_id: i64` field gives the column `author_id`; a typed
`author: ForeignKey<Author>` gives the column `author`:

```rust
use rustango::sql::ForeignKey; // not in the prelude

// Plain FK column — store the parent's id:
#[rustango(fk = "authors", on = "id")]
pub author_id: i64,

// Typed FK — lazy-loads the parent on demand. The column is `author`:
pub author: ForeignKey<Author>,
```

Use the column name wherever you name columns, for example
`unique_together = "author, slug"` for the typed field. Set `column = "author_id"`
on the field if you want the suffix. Querysets take the field name: `filter("author", 1)`,
`order_by`, `distinct_on` (see [Field names and column names](orm.md#field-names-and-column-names)).

`ForeignKey<T>` defaults its key type to `i64`; if the parent's PK is a
different type, name it: `ForeignKey<User, String>`. To point at a unique
column other than the PK, name it third, by its Rust field:
`ForeignKey<Country, String, rustango::col!(Country::code)>`. A model can point at itself:
`parent: Option<ForeignKey<Self>>` (or the model's own name). One-to-one uses
`#[rustango(o2o = "parent_table")]`; many-to-many is a separate table — see
[ORM cookbook → Many-to-many](orm.md#many-to-many). Eager-load related rows with
`select_related` (also in the ORM guide).

---

## Common field attributes

`#[rustango(...)]` on a field. The ones you'll use constantly:

| Attribute | Example | Effect |
|---|---|---|
| `primary_key` | `#[rustango(primary_key)]` | marks the PK |
| `max_length = N` | `#[rustango(max_length = 200)]` | `VARCHAR(N)` + write-time length check |
| `max_digits = P, decimal_places = S` | `#[rustango(max_digits = 10, decimal_places = 2)]` | `NUMERIC(P,S)` on a `Decimal`, read at scale `S`, refuses extra digits |
| `default = "…"` | `#[rustango(default = "'draft'")]` | DB column default (raw SQL: quote text as `'draft'`; a bare word or a non-number on a numeric field is a compile error) |
| `unique` | `#[rustango(unique)]` | unique constraint on the column |
| `choices = "…"` | `#[rustango(choices = "draft:Draft, published:Published")]` | enumerated values (`value:Label`); admin `<select>` + validation |
| `text_enum` | `#[rustango(text_enum, max_length = 16)]` | the field is a Rust enum stored as text; see [Enum fields](#enum-fields-stored-as-text) |
| `auto_now_add` | `#[rustango(auto_now_add)]` | set to now on **insert** (on an `Auto<DateTime<Utc>>`) |
| `auto_now` | `#[rustango(auto_now)]` | set to now on **every save** |
| `column = "…"` | `#[rustango(column = "account_no")]` | rename the SQL column |
| `Option<T>` | `pub note: Option<String>` | nullable column (there is no `null` attribute) |
| `min` / `max` | `#[rustango(min = 0, max = 100)]` | write-time range validation |
| `blank` / `editable` | `#[rustango(editable = false)]` | form/admin behavior |
| `db_comment = "…"` | `#[rustango(db_comment = "cents")]` | column COMMENT |

INSERT and UPDATE check these rules on literal values. A `set_expr(F(..))` value is
computed by the database, so it is not checked.

`choices`, `default`, `auto_now_add`, and soft-delete together (all verified):

```rust
#[rustango(max_length = 20, default = "'draft'", choices = "draft:Draft, published:Published")]
pub status: String,
#[rustango(auto_now_add)]
pub created_at: Auto<DateTime<Utc>>,
#[rustango(soft_delete)]
pub deleted_at: Option<DateTime<Utc>>,
```

### Enum fields stored as text

If code branches on the value, use an enum instead of `choices`. Derive
`TextEnum` on a fieldless enum and mark the field `text_enum`:

```rust
use rustango::core::TextEnum as _; // for `.as_str()`

#[derive(rustango::TextEnum, Clone, Copy, Debug, PartialEq, Eq)]
#[text_enum(rename_all = "snake_case")] // also lowercase, kebab-case, SCREAMING_SNAKE_CASE
pub enum Status {
    Draft,
    #[text_enum(rename = "live", alias = "published", label = "Published")]
    Live,
}

#[derive(Model)]
pub struct Post {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(text_enum, max_length = 16, default = "'draft'")]
    pub status: Status,
    #[rustango(text_enum, max_length = 16)]
    pub review: Option<Status>,
}

let live = Post::objects().where_(Post::status.eq(Status::Live)).fetch(&pool).await?;
```

- The column is plain text (`VARCHAR(max_length)`) on every backend; no migration
  beyond that. `max_length` is required and must fit the longest stored value; a
  `default` is a quoted stored name. Both are checked at compile time.
- The derive also gives `Display`, `FromStr` and serde as the stored string. Do not
  derive serde on the enum as well.
- The admin form, form validation and the OpenAPI `enum` offer the stored names
  (`choices` comes from the variants). `choices`, `blank`, `citext` and `validators`
  are refused on the field.
- A read refuses a stored value no variant names, exactly and case-sensitively: the
  row fails with a `ColumnDecode` error whose source is `UnknownVariant`. An empty
  string is such a value, not `None`. An `alias` is read as its variant; a save writes
  the stored name back.
- MySQL's default collation is case-insensitive, so a filter there matches `Draft`
  for `draft`, and the read of that row then fails.
- To add a variant to a live system, ship the reading code first and the writing code
  in a later release, so older processes never meet a value they cannot read.

---

## Indexes and constraints

Declared on the **model**:

```rust
#[rustango(
    table = "posts",
    index("status, published_at"),                 // composite btree index
    unique_together = "author_id, slug",           // multi-column unique
    check(name = "qty_nonneg", expr = "qty >= 0"), // CHECK constraint
)]
```

- **`index(...)`** — a btree index by default; choose a method for PostgreSQL
  with `index("body", method = "gin")` (also `gist`, `brin`, `hash`,
  `bloom`, `spgist`).
- **`unique_together` / `index_together`** — multi-column unique / non-unique.
- **Partial indexes** — `unique_when(...)` / `index_when(...)` add a `WHERE`
  condition.
- **`check(name, expr)`** — a CHECK constraint; **`exclude(...)`** is a
  PostgreSQL EXCLUDE constraint.

---

## Common model attributes

`#[rustango(...)]` on the struct:

| Attribute | Example | Effect |
|---|---|---|
| `table = "…"` | `table = "posts"` | table name (defaults to the struct name) |
| `display = "…"` | `display = "title"` | the field shown when a row is referenced (FK labels, admin) |
| `app = "…"` | `app = "blog"` | groups the model under an app |
| `default_order = "…"` | `default_order = "-created_at"` | default sort for queries |
| `default_permissions` | `default_permissions = "add, change"` | which auto-permissions to create |
| `soft_delete` *(field)* | `#[rustango(soft_delete)] deleted_at: Option<…>` | enable soft delete (mark, don't remove) |
| `audit(track = "…")` | `audit(track = "title, status")` | record per-row change history |
| `scope = "…"` | `scope = "tenant"` | multi-tenancy scope (registry vs tenant) |
| `admin(...)` | `admin(list_display = "…")` | admin UI config — see [the admin](admin.md) |

---

## The generated API

`#[derive(Model)]` implements the `Model` trait (`Post::SCHEMA`) and generates:

- **`Post::objects()`** → a `QuerySet<Post>` to filter,
  order, and fetch (the [ORM cookbook](orm.md) covers the query API).
- **Typed field constants** — `Post::title`, `Post::author_id` — used in
  `.where_(Post::author_id.eq(42))` for compile-checked filters.
- **Writers** — `save` (insert-or-update), `insert` (explicit insert),
  `save_if` and `delete`, with `_on` / `_tx` forms, all taking
  `rustango::sql::Pool` on every backend. These are inherent methods.
- **Shortcuts**, on traits in `rustango::prelude` (`use rustango::prelude::*;`):
  - `ModelShortcuts`, every model: `all`, `count`, `exists`, `first`,
    `paginate`, `bulk_insert`, `bulk_upsert` …
  - `PkShortcuts`, models with a primary key: `find(pk, &pool)` → `Option<Self>`;
    `find_or_fail(pk, &pool)` → `Self` (errors if absent); `find_many(pks, &pool)`;
    `find_or_insert(...)`; `refresh_from_db`; `save_partial(&["title"], &pool)`
    (update only some columns) …
  - `SoftDeleteShortcuts`, when soft delete is on: `soft_delete`, `restore`,
    `force_delete`; see also `QuerySet::active()` / `with_trashed()` / `only_trashed()`.

  A field or your own method of the same name wins: with a `count` field,
  `Post::count` is the column and `<Post as ModelShortcuts>::count(&pool)` the shortcut.

### save vs insert

This trips people up, so it's worth stating plainly:

| Method | Behaviour |
|---|---|
| `save(&mut self, &pool)` | **INSERT** if the `Auto` PK is `Unset`, otherwise **UPDATE** |
| `insert(&mut self, &pool)` (`&self` with no `Auto` field) | always **INSERT** |

For the default `Auto<i64>` PK, `save` does the right thing automatically.
For an **application-assigned PK** (a `String`/`Uuid` you set yourself), there's
no `Unset` state — so `save` would UPDATE a (possibly non-existent) row.
Use **`insert`** to insert a brand-new row with a custom PK (verified in the
backing test).

---

## Full attribute reference

Every `#[rustango(...)]` key the derive accepts. The common ones are covered
above; this is the complete list, including advanced/PostgreSQL-specific ones.

### Model-level (on the struct)

| Attribute | Value | Effect |
|---|---|---|
| `table` | `"name"` | table name |
| `display` | `"field"` | human label for a row |
| `app` | `"name"` | app grouping |
| `default_order` | `"-field"` | default sort |
| `default_permissions` | `"add, change, delete, view"` | auto-permissions to create |
| `default_related_name` | `"posts"` | reverse-accessor name on the parent |
| `base_manager_name` | `"all_objects"` | name of the base (unfiltered) manager |
| `manager_fn` | `"published"` | add a manager accessor beyond `objects()` |
| `get_latest_by` | `"created_at"` | default column for `latest()`/`earliest()` |
| `order_with_respect_to` | `"parent"` | keep a manual row order within each parent |
| `index(...)` | `"cols"`, then `unique`, `name`, `method` | secondary index (btree/gin/gist/brin/hash/bloom/spgist) |
| `unique_together` | `"a, b"` | composite unique constraint |
| `index_together` | `"a, b"` | composite non-unique index |
| `unique_when(...)` / `index_when(...)` | columns + `condition` | partial (conditional) index |
| `check(...)` | `name`, `expr` | CHECK constraint |
| `exclude(...)` | operator spec | PostgreSQL EXCLUDE constraint |
| `audit(track = "…")` | field list | per-row change history |
| `scope` | `"tenant"` / `"registry"` | multi-tenancy scope |
| `proxy` | flag | proxy model (shares another's table) |
| `temporary` | flag | a temporary table on one connection; its `table` must start with `tmp_` (see [temporary tables](orm.md#temporary-tables)) |
| `access` | `"open"` / `"admin_only"` / `"never"` | which generic surfaces may serve the table: any (admin, ViewSet, template view), the admin only, or none |
| `global_scope(name, apply = fn)` | name + fn | filter auto-applied to querysets and shortcuts, not to PK-keyed instance methods or `truncate` |
| `through(...)` | relation spec | custom through-relation accessor |
| `reverse_has(...)` / `generic_has(...)` | relation spec | reverse has-many / reverse generic-FK accessor |
| `required_db_features` / `required_db_vendor` | list / vendor | deployment validation constraints |
| `db_table_comment` | `"…"` | table COMMENT (Postgres, MySQL; SQLite has none) |
| `admin(...)` | admin opts | admin UI config (see [admin.md](admin.md)) |
| `fk_composite(...)` / `generic_fk(...)` | spec | composite FK / generic (content-type) FK |
| `m2m(...)` / `generic_m2m(...)` | spec | many-to-many / generic many-to-many relation |
| `managed` | `true` / `false` | `false` = the table is yours; migrations skip it |
| `schema` | `"other_db"` | the table is in another database (MySQL) or schema on the same server; queries name it `other_db.table`. With `[tenancy.schema_aliases]` it is a logical name each tenant resolves; see [Tables in another database](#tables-in-another-database) |
| `view` | flag | the model reads a database view |
| `permissions` | flag / `true` / `false` | opt in to (or out of) the generated permissions |
| `extra_permissions` | `"codename:Label, …"` | extra permission codenames |
| `verbose_name` / `verbose_name_plural` | `"Label"` | human model name in admin/forms |

### Tables in another database

A tenant's connection points at one database. When some of its tables
live in a sibling database on the same MySQL server, name it with
`schema`:

```rust
#[derive(Model)]
#[rustango(table = "metadata_entity_types", schema = "entity_config", managed = false)]
pub struct MetadataEntityType {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 255)]
    pub name: String,
}
```

Every query names the table `` `entity_config`.`metadata_entity_types` ``
wherever it is the FROM, JOIN or write target, so querysets, relations
(`select_related`, FKs from your own tables), ViewSets, the admin and
permissions work on it like on any other model. Columns keep the bare
`metadata_entity_types.column` form; a qualified table is still exposed
under its own name. Postgres reads `schema` as a schema and SQLite as an
attached database, with the same SQL.

Without a rule the name is fixed: every tenant reads the same
`entity_config`. That suits deployments where each tenant's server has
the same database names.

#### Per-tenant names: `[tenancy.schema_aliases]`

When each tenant has its own siblings (`app_<hex>_web` next to
`app_<hex>_dw`), make `schema` a logical name and give the rule that
turns a tenant's database name into the physical one:

```toml
[tenancy.schema_aliases]
pattern = '^(?P<prefix>app_[0-9a-f]{12})_web$'
no_tenant = "error"            # or "logical"
[tenancy.schema_aliases.map]
data_warehouse = "{prefix}_dw"
```

```rust
#[derive(Model)]
#[rustango(table = "facts", schema = "data_warehouse")]   // managed: migrations create it
pub struct Fact { /* … */ }
```

The rule is matched against the database the query's connection is in
(Postgres schema mode: the tenant's schema). Tenant `app_0123456789ab_web`
reads `app_0123456789ab_dw`.`facts`; another tenant reads its own. Querysets,
`select_related`, relation filters, inserts, updates, deletes, bulk writes,
ViewSets, the admin and permissions all resolve it, and so do transactions
and connections taken from a tenant pool, `with_tenant` / `for_each_tenant`,
jobs and the scheduler (the job context carries the tenant). Names are
resolved once per database name and cached.

- `no_tenant`: a database the pattern does not match (the registry, a
  tool's own pool) gets an error on any aliased query with `"error"`, the
  logical name with `"logical"`. Boot refuses a registry whose database
  name matches the pattern.
- The pattern matches the whole name: `app_0123456789ab_web_old` does
  not match the pattern above, with or without `^` and `$`.
- A template with captures must use every named capture of the pattern,
  so two tenants never get one name. A template with no capture is one
  name all tenants share. A tenant whose name leaves a capture empty is
  refused.
- No shared name, and with `no_tenant = "logical"` no map key, may match
  the pattern: a tenant's own database could have that name. A per-tenant
  name the pattern matches, other than the tenant's own, is refused for
  that tenant, and a template may not put two captures side by side.
- One table name takes one schema: two models on one table with
  different `schema` values are refused at startup and by the
  migration commands.
- Checked at startup (`Cli::with_settings`, or
  `rustango::tenancy::install_schema_aliases` with a `SchemaAliasRule` in code): the pattern compiles, every `{name}` is a named capture, the
  templates and logical names are identifiers, and every logical name a
  model uses is in the map. Rendered names are checked per tenant.
- The rule is installed once per process; a second install is refused.
  Changing the rule for existing tenants is not supported: the operator
  must not do it. The claims check refuses a run whose names differ from the
  claimed ones (see [tenant databases](tenant-databases.md#changing-the-rule)).
- With no `[tenancy.schema_aliases]` nothing changes: `schema` is the
  literal name.
- Raw SQL and code outside a tenant scope: see
  [names in your own code](#names-in-your-own-code).
- **Shared names** (a map entry with no capture) are one database for every
  tenant: only `managed = false` models may sit there, tenants read the same
  rows, and they get `SELECT` only. The ORM refuses every insert, update and
  delete on such a model (`SchemaAliasError::SharedReadOnly`), whatever the
  login may do; both migration engines refuse a managed model there or an
  FK into one.
- **Managed tables** need the rule: migrations create, alter and drop
  them in the physical database (see [migrations](migrations.md#tables-in-another-database)).
  Without a rule, a managed model with `schema` is refused when migrations
  run; mark it `managed = false` instead.
- **SQLite** is not supported with a rule: an aliased query fails with a
  clear error.

#### Names in your own code

- Raw SQL: `rustango::sql::tenant_schema("data_warehouse", &pool)` gives
  the physical name for a pool, transaction, `PoolConn`, `Tenant`,
  `TenantScope` or `SchemaNames`; `tenant_schema(…, &CurrentTask)` reads the
  task's tenant; `tenant_schema_on(…, &mut conn)` asks the connection.
  A raw `&mut PgConnection` inside another tenant's request takes the
  request's names: use `&mut TenantConn` or the tenant's pool.
- A name read from data: `rustango::sql::tenant_schema_strict(name, &pool)`
  takes a map key or one of the tenant's own databases and refuses any
  other; `tenant_databases(&pool)` lists them (see
  [names from stored data](tenant-databases.md#names-from-stored-data)).
- Code no tenant scope wraps (a CLI task, a test, a connection you opened):
  run it inside `rustango::sql::with_schema_names(names, fut)`. Under a
  rule, bare connections and `CurrentTask` in `fut` use `names`.
- `rustango::sql::compile_with_names(names, || dialect.compile_select(&q))`
  compiles one statement with `names`, for SQL you run yourself.
- `tenant_schema` takes any `SchemaSource`: a pool, a transaction, a tenant
  extractor, `SchemaNames` or `CurrentTask`. `source.own_name()` is the
  tenant's own database name (Postgres schema mode: its schema), or `None`
  when the source is not a tenant's.
- `SchemaNames::mapped(tenant, [(logical, physical)])` builds names by
  hand; `names.physical(logical)` reads one.
- A rule built in code: `SchemaAliasRule::new(pattern, NoTenant::Error, map)`,
  then `rustango::tenancy::install_schema_aliases(rule)` before the first
  query.
- Every refusal is a typed `SchemaAliasError`.

Limits:

- **No `truncate`.** `Model::truncate` and `truncate_cascade` return
  `ExecError::QualifiedTableUnsupported` instead of emptying a
  same-named table in the connection's database. This stays with a rule.
  On MySQL, `truncate_cascade` on a tenant table also empties its child
  tables in the sibling databases.
- M2M junction tables live in the tenant's own database.
- The connection's login needs rights on the other database (MySQL:
  for example ``GRANT ALL ON `deep\_0123456789ab\_dw`.*``, on that exact name).

### Field-level (on a field)

| Attribute | Value | Effect |
|---|---|---|
| `primary_key` | flag | marks the PK |
| `column` | `"name"` | rename the SQL column |
| `max_length` | `N` | `VARCHAR(N)` + length validation |
| `max_digits` / `decimal_places` | `P` / `S` | `NUMERIC(P,S)` on a `Decimal`: read at scale `S`, extra digits refused |
| `default` | `"sql literal"` | column DEFAULT |
| `unique` | flag | unique constraint |
| `index` / `index(...)` | flag, or `unique`, `name`, `method` | single-column index on this field |
| `choices` | `"v:Label, …"` | enumerated values |
| `text_enum` | flag | the field's type is a `TextEnum`, stored as text; needs `max_length` |
| `min` / `max` | number | range validation |
| `blank` | flag | allow empty in forms/admin |
| `editable` | `true`/`false` | form/admin editability |
| `secret` | flag, or `= false` | credential: template views show it only when a view lists it, the admin always masks it. Sealed casts and names like `password`, `passwd`, `token`, `api_key`, `encryption_key`, `*_secret`, `*_token` count too; `secret = false` opts a name out (not a sealed cast) |
| `verbose_name` | `"Label"` | human label for the field in forms/admin |
| `help_text` | `"…"` | help string rendered under the form/admin widget |
| `validators` | `"name, name"` | named validators to run on this field |
| `related_name` | `"posts"` | reverse-accessor name on the FK's target; `"+"` for none (a target from another crate) |
| `auto_now` | flag | set to now on every save |
| `auto_now_add` | flag | set to now on insert |
| `soft_delete` | flag | marks the soft-delete timestamp (`Option<DateTime<Utc>>`) |
| `auto_uuid` | flag | Rust-side UUID v4 (on `Auto<Uuid>`) |
| `default_uuid_v7` | flag | Rust-side sortable UUID v7 |
| `fk` + `on` | `"table"`, `"col"` | foreign key column |
| `on_delete` | `"cascade"` / `"restrict"` / `"set_null"` / `"set_default"` / `"no_action"` | FK `ON DELETE` action |
| `o2o` | `"table"` | one-to-one FK to that table |
| `generated_as` | `"expr"` | DB-computed (generated) column |
| `citext` | flag | case-insensitive text: `CITEXT` on PostgreSQL, `TEXT COLLATE NOCASE` on SQLite, a case-insensitive collation on MySQL |
| `vector(dims = N)` | `N` | pgvector dimension |
| `geometry(srid = N)` | `N` | PostGIS spatial reference id |
| `db_comment` | `"…"` | column COMMENT |

---

## See also

- [ORM cookbook](orm.md) — querying, filters, aggregations, joins, transactions
  (what to do with a model once it's declared).
- [Serializers](serializers.md) — shape a model into JSON for an API.
- [The admin](admin.md) — the `admin(...)` block and the generated UI.
- [Scaffolding](scaffolding.md) · [`manage` CLI](manage.md) — generate a model
  and its migration.
