# Schema aliases

A model can live in a database (MySQL) or a schema (Postgres) next to each tenant's own. Mark it with `#[rustango(schema = "…")]`. With `[tenancy.schema_aliases]` the name is logical: each tenant resolves it to its own physical name.

Where to read more:

- Grants, logins, purge and the "Changing the rule" section: [tenant databases](tenant-databases.md).
- Schema or database names read from stored data: [names from stored data](tenant-databases.md#names-from-stored-data).
- Migrations: [engine v2](migrations-v2.md#tables-in-another-database) and [engine v1](migrations.md#tables-in-another-database).
- The model attribute itself: [models](models.md#tables-in-another-database).

## Per-tenant names: `[tenancy.schema_aliases]`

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
- **Moving a tenant**: [`migrate-tenant-storage`](manage.md#migrate-tenant-storage)
  cannot move sibling schemas. It refuses a tenant that has them, before it
  changes anything. Keep the tenant where it is, or create a new tenant in the
  other mode and copy the data of all its schemas into it.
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

## Names in your own code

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

- **No `truncate_cascade`.** `Model::truncate` empties the model's own
  table (a shared name refuses it like any write); `truncate_cascade`
  returns `ExecError::QualifiedTableUnsupported`, since it cannot find the
  tables that reference one in another database. On MySQL,
  `truncate_cascade` on a tenant table also empties its child tables in
  the sibling databases.
- M2M junction tables live in the tenant's own database.
- The connection's login needs rights on the other database (MySQL:
  for example ``GRANT ALL ON `app\_0123456789ab\_dw`.*``, on that exact name).

## Errors

Every refusal is a `SchemaAliasError`. It is `#[non_exhaustive]`: end a `match` with `_`. The ones you meet most:

- `NoMatch` / `NoTenant` / `NoMapEntry`: the database name does not match the pattern, no tenant is known and `no_tenant = "error"`, or the map lacks the logical name.
- `SharedReadOnly`: a write to a model on a shared name.
- `NotOwn`: the strict resolver got a name that is not the tenant's own.
- `RuleChanged`: the rule now gives another name than the one claimed. Restore the rule (see [changing the rule](tenant-databases.md#changing-the-rule)).
- `AlreadyInstalled`: a second rule in one process.
- `TwoSchemas`, `Collision`, `Reserved`, `BadSiblingName`, `EmptyCapture`: the rule or a model breaks one of the rules above.

## Rolling back

`rustango::migrate::downgrade_plan(&pool, dir, steps)` (engine v1; also `Builder::downgrade_plan`) returns the SQL a rollback would run, without running it. Aliased tables show the physical names this database resolves. A rollback drops tables, never a sibling database. For engine v2 see [rollback](migrations-v2-rollback.md).
