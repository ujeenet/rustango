# Runtime models

Some tables are only known while the app runs: per-tenant custom entities,
warehouse tables, a legacy database. `rustango::dynmodel` (feature
`dyn_models`, part of `batteries`) gives them the same ORM, query grammar
and REST endpoints as a `#[derive(Model)]`, without hand-written SQL.

## Reflect a table

```rust,ignore
use rustango::dynmodel::{DynIdent, DynModel, ReflectOptions};

let table = DynIdent::new("orders")?;
let orders = DynModel::reflect(&table, &pool).await?;

// Code-only options: hide, skip, freeze or retype columns.
let orders = DynModel::reflect_with(
    &table,
    ReflectOptions::default()
        .secret(&["card_token"])
        .read_only(&["created_at"])
        .soft_delete("deleted_at"),
    &pool,
).await?;
```

A model is built in this order, and stops at the first refusal:

1. **Names, no SQL.** Table and column names must be plain identifiers of at
   most 63 bytes without `__` (`DynIdent`). Framework (`rustango_*`),
   temporary (`tmp_*`), SQLite and junction tables, and tables a derived
   model owns, are refused (ASCII case-insensitive).
2. **The live catalog.** Each column type maps to a field type, the same
   map `inspectdb` uses. Types the ORM cannot carry (PostgreSQL enums,
   domains, `inet`, MySQL `SET`, an untyped SQLite column) are
   `UnsupportedType` unless you `skip` the column. PostgreSQL `timestamp`
   reads as UTC and is read-only; MySQL unsigned integers read in the next
   wider signed type.
3. **One primary key column**, else `NoSinglePrimaryKey`.
4. **Interning.** Each distinct shape becomes one `&'static ModelSchema`,
   shared by every pool with the same shape. New shapes stop at a 16 MiB
   budget (`InternLimit`); known shapes keep serving.

## From a spec

A spec is data, so it may come from a tenant's rows. It has no schema,
soft-delete or "not secret" field; those are code decisions.

```rust,ignore
use rustango::dynmodel::{DynColumn, DynIdent, DynModelSpec, DynType};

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

## Query and write

```rust,ignore
let rows = orders
    .objects()
    .filter("status", "open")
    .filter("data__customer__tier__gte", 2_i64) // JSON key path
    .search(&["note"], "50%")                   // `%` matches itself
    .order_by_desc("id")
    .limit(20)
    .fetch(&pool)
    .await?;

let row = orders.insert(&serde_json::json!({"status": "open"}).as_object().unwrap(), &pool).await?;
orders.update(row.get("id").unwrap().as_i64().unwrap(), &patch, &pool).await?;
orders.delete(7_i64, &pool).await?;
```

- Lookups are those of `QuerySet::filter`. A plain filter or order on a
  JSON, binary or PostgreSQL-only column is `NotFilterable`; JSON key paths
  work.
- Rows are `DynRow`s, decoded strictly: a cell that does not decode is an
  error, never `null`. Credential columns are left out, and cannot be
  filtered, searched or ordered on, unless you call `.with_secrets()`.
- Writes take JSON values as typed (`""` stays an empty string). Read-only,
  generated, credential and auto key columns are never written; naming one
  is an error. Send a fractional decimal as a string (`"12.50"`).
- Soft-deleted rows are hidden. Only `DynModel::delete(pk)` (and the REST
  DELETE) stamps the column; `DynQuerySet::delete` removes the matching rows
  for real, even on a soft-delete model.
- Every call checks that the pool is the one the model was read from
  (`WrongTarget`), before any SQL. The `_on` forms take a pool transaction
  or a tenant connection.

## REST endpoints

For a table your code names, `viewset` gives a `ViewSet` that mounts only
on the model's pool and answers a bad cell with a 500:

```rust,ignore
let api = orders.viewset(&["id", "status"])?.read_only().router("/api/orders", pool.clone());
```

For tables created while the app runs, a `DynRouter` resolves the name per
request:

```rust,ignore
use rustango::dynmodel::{DynRouter, DynSpecs, DynTables};

// Listed tables and columns only; a column added later is not served.
let tables = DynTables::allow(&[("orders", &["id", "status"])])?;
let api = DynRouter::new(tables).tenant_router("/api/data");

// Tables declared by spec rows, under a required prefix.
let specs = DynSpecs::new::<TableSpec>("ud_")?;
let api = DynRouter::new(specs).tenant_router("/api/custom");
```

- A refused, unknown or missing table answers the same 404 as a path
  nothing serves. A name the allow list refuses reads no catalog; a
  missing table is remembered for a few seconds.
- Reads and writes need the `{table}.view` / `add` / `change` / `delete`
  codenames unless the view says otherwise (`DynView::permissions`,
  `public_reads`, `read_only`). Shape every view with a hook:
  `DynTables::view(|v| v.filter_fields(&["status"]))`.
- The router checks the caller before the resolver runs, so a refused
  caller reads no catalog: by default it needs the action's codename (401
  without a session, 403 without the codename). Views with other codenames
  take `.access(DynAccess::SignedIn)`; `public_reads` views take
  `.access(DynAccess::Public)`. `Public` runs the resolver for every
  caller, so put a rate limit in front of it.
- Views are cached per pool and table (`cache_cap`, default 1024). After an
  `ALTER TABLE`, call `DynRouter::invalidate`, or bump the spec row's
  version; an error from a changed table (a missing column, a cell that
  does not decode) also drops the entry. `invalidate` reaches only this
  process: other replicas see a new table within 5 seconds.
- `TableSpec` is your own model with `name`, `spec` (JSON or text) and
  `version` fields and `impl DynSpecSource for TableSpec {}`.

## Tenancy

- **Database mode**: the tenant pool is the tenant's database.
- **Schema mode** (PostgreSQL): the table is read in the tenant's schema,
  and every statement names it (`"tenant"."orders"`), so a dropped tenant
  table never falls through to `public`.
- **Schema aliases**: `ReflectOptions::in_schema("dw")` reads the table in
  the logical schema `dw`. A shared entry is read-only: mark every column
  read-only, else `SharedSchemaWrite`. SQLite refuses aliases.

Out of scope: DDL, views, composite keys, relation spans,
`select_related` / `prefetch_related` and OpenAPI for runtime tables.
Foreign keys render as ids.

## Reference

**Features.** `dyn_models` (in `batteries`). `DynRouter`, `DynView`,
`DynTables`, `DynSpecs` and `DynModel::viewset` also need `admin` or
`tenancy`; `DynRouter::tenant_router` and `DynView::owned_by` need `tenancy`.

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
| `in_schema(logical)` | Read the table in a logical schema (schema aliases). |

**Spec types** (`DynType`, written in snake case in JSON): `i16`, `i32`,
`i64`, `f32`, `f64`, `bool`, `string`, `date_time`, `date`, `time`, `uuid`,
`json`, `decimal`, `binary`. A `DynColumn` has `nullable`, `primary_key`,
`max_length` and `secret`.

**`DynQuerySet`**: `filter`, `exclude`, `filter_op`, `where_raw`, `search`,
`order_by_asc`, `order_by_desc`, `limit`, `offset`, `with_secrets`, then
`fetch`, `first`, `count`, `exists` or `delete` (each with an `_on` form).
`DynModel` adds `get`, `insert`, `update` and `delete` by key.

**`DynView`** (built with `DynView::new(&model, &fields)`):

| Method | Default | What it does |
|---|---|---|
| `filter_fields`, `search_fields`, `ordering_fields` | none | Query-string filters, `?search=`, `?ordering=`. |
| `filter_json_paths(&[(path, JsonAs)])` | none | JSON key paths open to the query string. |
| `permissions(ViewSetPerms)` | `{table}.view` / `add` / `change` / `delete` | Codenames per action. |
| `read_only()` | writes allowed | GET only. |
| `public_reads()` | reads need `view` | Reads with no codename. A view with no codename on an action fails to mount (`Undecided`) unless it is `read_only()` with `public_reads()`. |
| `owned_by(OwnedBy)` | none | Scope rows to their owner (`tenancy`). |
| `with_version(n)` | `0` | A new version remounts the view. |

**`DynRouter`**: `new(resolver)`, `access(DynAccess)` (default `Codenames`; `SignedIn`, `Public`), `cache_cap(n)` (default 1024 views, least
recently used goes), `invalidate(&pool, table)`, `router(prefix, pool)`,
`tenant_router(prefix)`. A missing table is remembered for 5 seconds.
`DynTables::allow`, `all_columns` (every non-credential column, new ones too)
and `view(hook)`; `DynSpecs::new::<S>(prefix)`, `options(..)` and `view(hook)`.
`DynSpecSource` reads the fields `name`, `spec` and `version`; override
`NAME_FIELD`, `SPEC_FIELD` or `VERSION_FIELD` for other names.

**Errors** (`DynModelError`, `#[non_exhaustive]`):

| Variant | When |
|---|---|
| `InvalidName` | A table, column or prefix that is not a plain identifier. |
| `NotFound` | No such table on this pool. |
| `RegisteredTable` / `ReservedTable` | A table a derived model owns, or a framework, temporary or SQLite table. |
| `UnsupportedType` | A column type no field type carries; `skip` it. |
| `NoSinglePrimaryKey` | No single-column primary key. |
| `SpecMismatch { column, why }` | A spec column or an option that disagrees with the live column (`why` is a `SpecMismatchKind`: `Missing`, `Duplicate`, `Type`, `Nullable`, `PrimaryKey`, `MaxLength`, `Spec`, `SoftDelete`). |
| `UnknownField` | A field the model does not have. |
| `InternLimit` | The 16 MiB budget for new shapes is spent. |
| `NotFilterable` | A plain filter or order on a JSON, binary or PostgreSQL-only column. |
| `WrongTarget` | The pool is not the one the model was read from. |
| `UntaggedTenantPool` | A schema-mode tenant pool that does not name its schema. |
| `CredentialField` | A view or write that names a credential column. |
| `SharedSchemaWrite` | A writable model in a shared schema alias. |
| `JsonPath` | A bad JSON key path. |
| `Undecided` | A view with an action that has no codename and is not public. |
| `SearchOnDelete` | `delete` on a query set that uses `search`. |
| `Catalog`, `Form`, `SchemaAlias`, `Query`, `Exec` | The catalog read, a write value, the alias map, the query or the SQL failed. |

Over REST, a refused or unknown table is the same 404 as a path nothing
serves, and a cell that does not decode is a 500, both in the app's
[error format](api-conventions.md#one-error-format).

**Backends.**

- PostgreSQL: schema-mode tenants; `timestamp` reads as UTC and is read-only;
  enums, domains and `inet` are unsupported.
- MySQL: database-mode tenants; unsigned integers read in the next wider
  signed type; `SET` is unsupported.
- SQLite: an untyped column is unsupported; schema aliases are refused.
