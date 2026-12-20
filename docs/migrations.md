# Migrations & the migration engine

> **Engine v1.** This page covers migrations engine v1, which MariaDB projects and projects not yet
> switched use. A project from `cargo rustango new` starts on [engine v2](migrations-v2.md) (`manage dbmigrate`).

> **Moving to engine v2?** See [Switching from engine v1 to v2](migrations-v2-switch.md).

> **Frozen for 1.x.** Engine v1 gets bug fixes only. New features land in [engine v2](migrations-v2.md).
> MariaDB projects stay on engine v1, since engine v2 does not support MariaDB.

**Rustango** ships a model-driven migration engine: you edit your models,
run `makemigrations` to generate a versioned JSON file describing the
schema change, and `migrate` to apply it. Since **0.48** the framework
even migrates **its own** `rustango_*` tables through the same engine —
no hand-shipped bootstrap DDL. This page explains the moving parts that
make an upgrade safe: the two migration chains, squash reconciliation,
and the guarded fake-initial that lets a pre-existing database adopt the
engine without collisions.

> **New to migrations?** The day-to-day CLI verbs — `makemigrations`,
> `migrate`, `migrate --squash`, `migrate --fake`, `downgrade`,
> `showmigrations` — are covered command-by-command in the
> [manage guide](manage.md#migrations). This page is the conceptual
> model behind them.

> **Source:** `rustango::migrate` (`runner`, `make`, `file`), the CLI in
> `rustango::manage::migrate`, and `rustango::tenancy::migrate` — the runner's reconciliation lives in
> `migrate::runner::reconcile`.

---

## Two migration chains

A migration belongs to one of two independent chains, each with its own
ledger table (the row of applied names the runner consults to skip work):

| Chain | What it manages | Ledger table |
|---|---|---|
| **Project** | your `#[derive(Model)]` tables, in `migrations/` | `__rustango_migrations__` |
| **System** | the framework's own `rustango_*` tables (`Org`, `User`, roles/permissions, agents, media, …), in `system/migrations/` | `__rustango_system_migrations__` |

The **system chain** is what makes framework schema self-describing.
Its files are generated from the compiled framework models — and they're
**`#[cfg(feature = …)]`-aware**: a feature-gated column or table is
compiler-stripped when the feature is off, so enabling a feature makes
`makemigrations` emit an `AddColumn` / `CreateTable` and disabling it
emits a `DropColumn` / `DropTable`. A scaffolded MariaDB project (engine v1) ships an
**empty** `system/migrations/`; the first `cargo run -- migrate`
generates and applies it (see [scaffolding](scaffolding.md)). On engine v2 the
framework's tables ship inside the binary and this folder stays empty.

**Commit `system/migrations/` and deploy it with the binary**, as the
scaffolded `Dockerfile` does. Regenerated names depend on features and
version, so when the folder is empty `migrate` ignores the ledger names:
it creates the framework tables and columns the database lacks, then
records the new chain. It never drops anything on that path.

`migrate` applies the system chain **before** your project's migrations.
In tenancy mode the two scopes deliberately overlap on the shared
framework tables, so the tenant-scope chain is the one that runs; the
registry-only tables (`rustango_orgs`, `rustango_operators`) mean nothing
without tenancy. Non-tenancy apps that use a framework subsystem (e.g.
`media`) get the system chain applied too.

---

## Squash reconciliation — `Migration.replaces`

> **Single-database only.** The tenancy `migrate` (`Cli::tenancy()`) refuses
> `--squash`.

A **squash** collapses a run of migrations into one freshly generated file
that recreates the same end state — handy when a stack of half-finished
migrations is easier to regenerate than to fix.

**It only ever collapses *pending* migrations.** `migrate --squash` filters
the directory to the files the ledger has not applied, so anything already
run on this database is left alone; with nothing pending it is a no-op. The
word "historical" is misleading here — a squash is a dev-iteration tool for
migrations you have not shipped yet.

The catch: the generated file's `CREATE TABLE`s would still collide on any
database that *had* applied the migrations it collapsed (a colleague's
checkout, staging, CI).

`migrate --squash` solves this by stamping the new file's **`replaces`**
list with the names it collapsed:

```jsonc
{
  "name": "0007_squashed_0001_0006",
  "replaces": ["0001_initial", "0002_add_status", "0003_add_slug", "…"],
  "forward": [ /* recreates the end state */ ]
}
```

With `replaces` set, the runner **reconciles** the squash against the
database's actual state instead of blindly running it. The decision is
automatic and depends entirely on what's already there:

| Database state | What the runner does |
|---|---|
| fresh — no history, no tables | runs the squash for real |
| every replaced migration is in the ledger | records it, tombstones the predecessors, **no DDL** |
| tables exist but the ledger has no history | records it, **no DDL** (the [guarded fake-initial](#the-guarded-fake-initial-reconcile)), once their columns match |
| only *some* replaced rows / tables present | **refused** — names what's missing, tells you to resolve by hand |

The **partial** case is a hard error on purpose: no automatic choice is
safe there, so the runner stops and reports what it found rather than
guessing. Resolve it with `migrate --fake` (below).

Migrations superseded by an applied squash count as applied, so you can
leave the collapsed files on disk for a release or two — deployments that
never ran them still migrate forward correctly. Ordinary (non-squash)
migrations are unaffected: a plain migration whose table already exists
still fails loudly, because that's a real conflict, not a
known-equivalent history.

---

## The guarded fake-initial reconcile

This is the mechanism that lets an **existing** database adopt the system
chain seamlessly. Before 0.51 the framework built some of its tables via
lazy `ensure_table` raw DDL; those tables exist but aren't recorded in
the `__rustango_system_migrations__` ledger, so a fresh `CREATE TABLE`
from the new system migration would collide (`relation "rustango_media"
already exists`, MySQL 1050, …).

The system chain reconciles this itself. A pending **system** migration is
inspected: the operations that make up *creating its tables* —
`CreateTable`, plus `CreateIndex` / `CreateM2MTable` targeting a table the
same migration creates — are the accepted set. If **every** table it
creates already exists, the migration is **recorded into the ledger
without running any DDL**, and existing data is left untouched. If only
*some* of its tables exist, the chain creates just the missing ones
(`CREATE TABLE IF NOT EXISTS` semantics) and leaves the rest alone.

Before it records a migration over existing tables (here, and for a squash),
the runner reads each table's columns and compares them with the
migration's snapshot: every column must be there, with the same type and
nullability. If not, `migrate` stops with `MigrateError::DefinitionMismatch`,
which lists each difference. Make the tables match, or `migrate --fake` the
migration once you have checked them.

The guard is deliberately narrow:

- **Scoped to the framework's own system chain.** User migrations use the
  plain runner and never auto-fake — table-existence faking is opt-in to
  the system path only.
- **Anything that isn't table-creation disqualifies faking** — an index
  on a pre-existing table, an alter / drop / data op / callback falls
  through to a real run, so genuine work is never skipped.
- **Existence is asked of the current namespace only** — Postgres
  `current_schema()`, MySQL `DATABASE()`, SQLite `sqlite_master` — not
  through the `search_path`, so in schema-mode multi-tenancy a same-named
  table in `public` can't fool a tenant into skipping its own tables.

A squash's partial state is still refused (see above); only the
framework's system chain does the piecemeal "create the missing ones"
repair.

---

## Repairing drift by hand — `migrate --fake`

> `--fake` and `--system` work on every build. `--all-tenants` needs the
> `tenancy` feature.

When the database is already in the target state but the ledger doesn't
know it (a DB set up out-of-band, a dropped ledger, a partially-succeeded
migration, a refused partial squash), stamp a migration as applied
**without running its SQL**:

```bash
cargo run -- migrate --fake 0004_add_indexes
cargo run -- migrate --fake 0001_rustango_registry_initial --system       # framework's own chain
cargo run -- migrate --fake 0001_rustango_registry_initial --all-tenants  # every active tenant
```

- `--system` stamps the framework's system chain
  (`system/migrations/` → `__rustango_system_migrations__`) instead of
  your project's.
- `--all-tenants` fans the stamp across every active tenant, reporting
  each and continuing past failures — the framework tables live per
  tenant, so repairing them is a per-tenant job. Combine with `--system`
  for the framework's tables across all tenants.

The name is validated against the migration directory first, so a typo
can't land a bogus row; stamping is idempotent, and the flag can be
repeated to repair a stretch of rows in one command.

---

## Partly applied migrations

A migration can fail after part of it committed: an `"atomic": false` file
commits each operation on its own on every backend, and MySQL commits at each
DDL statement. The error is `MigrateError::PartiallyApplied`. The runner
records the migration as unfinished (table `__rustango_migrations_unfinished`),
and the next `migrate` refuses it with `MigrateError::Unfinished` instead of
running its first operations twice. To recover, finish its remaining work by
hand (`sqlmigrate <name>` prints it), then `migrate --fake <name>`, which
records it and clears the mark. To run it from the top instead, undo what it
did and delete its row from the unfinished table.

## Rolling back a drop

`downgrade` and `migrate <target>` undo a `DropTable` or `DropColumn` by
creating the table or column again, **empty**: its data is gone. So they
refuse with `MigrateError::DataLoss`, naming each table and column, and run
nothing. Pass `--accept-data-loss` (`downgrade --accept-data-loss`,
`migrate <target> --accept-data-loss`) or, in code,
`Builder::new().accept_data_loss(true)` to roll back anyway.

## Dropping a table that others reference

On PostgreSQL, engine v1 drops a table with `CASCADE`. A foreign key from one of your own tables into the dropped table is removed without a warning, and no later migration adds it back. On MySQL the drop fails with an error. Use [engine v2](migrations-v2.md), which refuses the drop and names the foreign key, or drop that foreign key in an earlier migration first.

## Migrate signals

`rustango::orm::signals::migrate::connect_pre_migrate` and `connect_post_migrate`
receivers run before and after a migrate run. Their context carries
the run's `pool` and its `tenant` slug (`None` for the registry or a
single-database run). A tenant run sends once per tenant with that tenant's
pool, on every backend, so a `post_migrate` receiver can seed each tenant.

The signals are engine v1's, and a receiver cannot fail the run. For work that each tenant must get, on both engines,
use [`Cli::on_tenant_migrated`](tenancy.md#do-something-after-a-tenant-migrates).

## Running from code

`migrate(&pool, dir)` applies a folder from code. `rustango::migrate::Builder` runs the same verbs with options.

- `Builder::new().ledger("__myapp_migrations__")` keeps an app's applied names in its own table, so two apps in one
  database do not collide.
- `.fake_initial(true)` records a pending migration without running it when it only creates tables and every one of
  them already exists with the columns of its snapshot. It is for a subsystem whose tables an older release made
  outside migrations. Any other pending migration runs as usual.
- `.accept_data_loss(true)` lets `downgrade`, `migrate_to` and `unapply` re-create dropped tables and columns empty.
- `Builder::migrate_with_progress(&pool, dir, &observer)` calls the observer with a `MigrationEvent`: `Planned`, then
  `Started` and `Finished` per migration, or `Failed`. `Finished` carries an `Outcome` (`Ran`, `RanPartial`, `Faked`)
  and the time it took. The observer is any `Fn(MigrationEvent)` or a `MigrationObserver`. It runs while the migrate
  lock is held, so it must not block: send to a bounded channel that drops when full. It never changes what the run
  applies.

Engine v2 errors are in [Errors in code](migrations-v2.md#errors-in-code).

## Lock timeout

Every statement a migration runs waits at most `[migrate] table_lock_timeout_secs` (5 s) for a lock another session holds, such as an open transaction that read the table. Then the migration fails with `MigrateError::TableLocked`, naming the table; an atomic migration rolls back (MySQL: see partial applies). Retry once that session ends, or raise the timeout: `manage migrate --table-lock-timeout 30`, or `rustango::migrate::with_table_lock_timeout(TableLockTimeout::from_secs(30)?, migrate(&pool, dir))` in code. PostgreSQL uses `lock_timeout`, MySQL `lock_wait_timeout` and `innodb_lock_wait_timeout`; SQLite waits its pool's busy timeout. A data operation of an `"atomic": false` migration runs with no lock timeout on PostgreSQL: such a file is for `CREATE INDEX CONCURRENTLY`, which a timeout would leave INVALID. The setting takes 1 to 2147483 seconds.

## Index, CHECK and EXCLUDE names

Two models may not declare one index, CHECK or EXCLUDE name with different definitions: `makemigrations` and `check` refuse it with `MigrateError::NameClash`, naming both models. Give one of them another `name`.

## A new unique key over duplicate rows

Before a migration adds a unique index or a unique column to an existing table, `migrate` checks that no two rows share the key (rows with a NULL in it are ignored). If some do, it stops before any DDL and prints a `SELECT … GROUP BY … HAVING COUNT(*) > 1` that lists them. The check scans the table once per new key, so on a large table it costs one full scan. It is skipped after a data step in the same migration, which may be the one removing the duplicates, and for tables or columns the migration itself creates or renames.

---

## Tables in another database

A managed model with `#[rustango(schema = "data_warehouse")]` and a
[`[tenancy.schema_aliases]`](models.md#per-tenant-names-tenancyschema_aliases)
rule is migrated like any other model. The file keeps the **logical**
name (`"schema": "data_warehouse"` on the table), so one file serves every
tenant; the runner resolves it for the database it migrates.

- **Sibling databases are made by tenant runs.** Before a tenant's run
  (`migrate`, `migrate-tenants`, `create-tenant`) the runner claims the
  tenant's names in the registry, creates its siblings with `CREATE
  DATABASE IF NOT EXISTS` (Postgres: `CREATE SCHEMA IF NOT EXISTS`) outside
  any transaction, and grants them (see
  [tenant databases](tenant-databases.md#mysql-notes)). A run outside
  tenancy creates nothing: make the database yourself.
- **DDL is qualified** with the physical names: `CREATE TABLE`, `ALTER`,
  indexes, `DROP`, and FKs both ways. On MySQL an FK from a sibling table
  names its parent in the tenant database, since MySQL would otherwise look
  in the sibling. FKs are added after every table exists, as always.
- **A table does not move.** Changing `schema` on a model whose table is in
  an earlier migration is refused by `makemigrations` with
  `MigrateError::MovedTable`, which names both places. Engine v1 never moves
  a table between databases. Keep the `schema`, or switch the project to
  [engine v2](migrations-v2.md) (`manage dbmigrate adopt`), whose
  `move_table` op does it.
- **Rollback** (`downgrade`, `migrate <target>`) qualifies its reverse
  DDL with the same names. It drops tables, never a sibling database: an
  emptied sibling stays until the tenant is purged.
- **Plans show both names.** `migrate --dry-run` and `downgrade --plan`
  (also `downgrade --tenant <slug> --plan` under tenancy) start a migration
  with placed tables with `-- places: data_warehouse = app_0123456789ab_dw`;
  `sqlmigrate`, which has no database, shows `-- places: logical`.
- **Half-run migrations** are not resumed. MySQL commits each DDL statement
  on its own, so a migration over two databases can fail halfway. As with
  every engine v1 migration on MySQL, the failure is
  `MigrateError::PartiallyApplied`: make the database match the migration by
  hand, then `migrate --fake` it. Engine v2 resumes instead. See
  [partly applied migrations](#partly-applied-migrations).
- **No per-tenant names, no run.** A tenant run with no rule installed, or
  under `no_tenant = "logical"`, is refused before any DDL: every tenant
  would share one literal database. Configure the rule, or mark the model
  `managed = false`. The same goes for `apply_all` (the model-walk
  bootstrap), which refuses a managed `schema` model in every case.
- **A changed rule is refused.** The registry records the names each tenant
  was migrated with, and a run whose names differ from them stops before it
  creates anything. The rule is never changed once tenants exist (see
  [tenant databases](tenant-databases.md#changing-the-rule)).
- **Idempotent**: `create-tenant --resume` and `migrate` across tenants
  can run again at any point. One tenant failing never stops the others;
  the report names the tenant and its databases:
  `✗ acme [app_0123456789ab_web, app_0123456789ab_dw]: …`.
- Shared siblings (a map entry with no capture) hold unmanaged models only:
  no migration creates them.

## Upgrading to 0.51.2

> **0.51.0 and 0.51.1 were yanked** — the reconcile they promised never
> actually fired against real 0.46–0.50 databases (0.51.0 moved the media
> tables onto system migrations and collided; 0.51.1's guard demanded a
> migration be *purely* `CreateTable`, which no generated migration is).
> **Upgrade straight to 0.51.2**, which fixes both.

For an existing deployment, the upgrade is a plain deploy — no
reprovision, no manual DDL:

```bash
cargo run -- migrate
```

The guarded fake-initial handles the pre-existing framework tables: the
first `migrate` records the system migration whose tables already exist
into the ledger without touching them, creates only what's genuinely
missing, and leaves your data alone. If a database is in a truly
inconsistent partial state the runner stops and tells you what it found;
resolve it with `migrate --fake` rather than forcing.

---

## See also

- [`manage` guide](manage.md#migrations) — every migration CLI verb, with
  examples.
- [Scaffolding](scaffolding.md) — where `migrations/` and
  `system/migrations/` come from.
- [Models](models.md) — the derive the migrations are generated from.
