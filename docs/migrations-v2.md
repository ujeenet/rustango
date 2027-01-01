# Migrations engine v2: `manage dbmigrate`

Engine v2 is the migrations engine to use. Every migration command runs through `manage dbmigrate <verb>`.
A project from `cargo rustango new` starts on engine v2 (its `migrations/0001_initial.json` is the first v2 file).
An older project switches once with `adopt`; after that the engine v1 verbs refuse it.

Engine v1 (`manage migrate`, `makemigrations`) is frozen at 1.0: it gets bug fixes only. New features land in
engine v2 only.

Engine v2 runs on PostgreSQL 11+, SQLite and MySQL 8.0.16+. It does not support MariaDB: every verb, `adopt`
included, refuses a MariaDB server, or an older one, before it writes anything. A MariaDB project stays on engine v1.

Engine v2 was led by [Aleksandr Pastukhanov](https://github.com/apastukhanov). Thank you, Aleksandr.

## Why engine v2

- **Resumable runs.** A run records each unit it finishes. A crash, SIGTERM or `--max-duration` stops it
  cleanly (exit 75) and the next run continues where it stopped.
- **Expand and contract.** `make` splits drops, renames, moves and NOT NULL on an existing column into a second
  `phase: contract` file, so old and new code can run side by side during a rolling deploy. A new NOT NULL
  column keeps its `--fill` value as a default until the contract file (see [Adding a required column](#adding-a-required-column)).
- **Rust data steps.** A data change is a `#[data_step]` function with batches, undo, resume and a test. See
  [Rust data steps](migrations-v2-data-steps.md).
- **Planned rollbacks.** `down` plans the whole rollback before it runs anything, `--plan` prints it, and resume
  probes check where each unit really wrote. See [Rolling back](migrations-v2-rollback.md).
- **Drift check.** `check --drift` compares the database with the state at its applied files.
- **Three backends.** PostgreSQL 11+, MySQL 8.0.16+ and SQLite, with defaults that must read the same on all of them
  (`--backends`, [portable defaults](#portable-defaults)).
- **Tenancy fleet runs.** One `apply` migrates the registry, then every tenant, with canaries, parallelism and a
  failure budget. See [Under tenancy](#under-tenancy).
- **Schema aliases.** A model can live in another schema or database that each tenant resolves by name. See
  [Tables in another database](#tables-in-another-database).
- **Kubernetes Jobs.** One exit code per outcome, boot modes and probes. See
  [Deploying on Kubernetes](deploying-kubernetes.md).

Coming from engine v1? See [Switching from engine v1 to v2](migrations-v2-switch.md).

More pages on engine v2:

- [Every operation](migrations-v2-operations.md): each op a file can hold, with its fields and an example.
- [Rust data steps](migrations-v2-data-steps.md): `#[data_step]`, batches, undo, resume and tests.
- [Switching from engine v1](migrations-v2-switch.md): `adopt`, the pre-checks, tenancy and rollback limits.
- [A table you made by hand](migrations-v2-adopt.md): `adopt_table` and `adopt_column`, the replacement for `--fake`.
- [Rolling back](migrations-v2-rollback.md): `down N`, `down --to`, going to zero, `--cascade`.
- Release testing: the [test matrix](https://github.com/ujeenet/rustango/blob/main/docs/migrations-v2-test-matrix.md) and the [hands-on runbook](https://github.com/ujeenet/rustango/blob/main/docs/migrations-v2-test-runbook.md).

## Verbs

| Verb | What it does |
|---|---|
| `make [name]` | Writes the next file from your models. Contract ops (drops, renames, moves, NOT NULL on an existing column, the drop of a `--fill` default) go in a second `phase: contract` file. |
| `apply [<id>]` | Applies pending files, resuming a run that stopped. With an id, applies that file and its ancestors (parents, `depends_on`) only. `--plan` prints the SQL and runs nothing. `<app>:<id>` names the app; see [Targeted apply](#targeted-apply). |
| `down [N]` / `down --to <id>` | Rolls back the last N files, or the descendants of `<id>`. Planned in full before anything runs; `--plan` prints that plan and runs nothing. |
| `status` | Lists applied, pending and partial files; a pending contract file shows how many days ago its expand file ran. |
| `check` | Checks files, defaults and data steps; online it also warns about long moves and a contract file shipped with its expand file (`MV2-W012`). |
| `check --drift` | Compares the database with the state at its applied files, and notes each temporary `--fill` default a pending contract file still has to drop. |
| `sql <id>` | Prints the SQL a file runs on this database's backend (under tenancy, on each backend in use); `--dialect pg\|mysql\|sqlite\|all` picks others. |
| `adopt` | Switches an engine v1 project: one checkpoint per app and target, then the v1 files go. |
| `squash <app> <from>..<to>` | Replaces an app's chain from its root with one checkpoint. |
| `squash --prune <checkpoint>` | Deletes the replaced files once every database (every tenant, under tenancy) ran the checkpoint. |

An `<id>` is `<app>:<id>` (`orders:0002_fields`) or a bare id. A bare id that several apps have is refused, naming each `<app>:<id>`.

## Flags

| Flag | Verb | Meaning |
|---|---|---|
| `--app <app>` | `make`, `squash --prune` | Work in that app's folder. |
| `--rename t.old:new` / `--no-rename` | `make` | A drop and an add of one type: keep the data, or drop and add. |
| `--rename old_table:new_table` | `make` | A table that goes while one with a shared column comes: `rename_table` keeps the rows (the table keeps its constraint names). Without it, or `--no-rename`, `make` refuses. |
| `--fill t.c=<value>` | `make` | Value for the existing rows of a new NOT NULL column. It stays as the column's default until the contract file; see [Adding a required column](#adding-a-required-column). A `--fill` for a column that already exists is refused. |
| `--no-split` | `make` | Keep contract ops in the one file; a `--fill` is then the one-step `fill` (old code fails to insert at once). |
| `--merge` | `make` | Write a merge file over two leaves. Branches that do not commute are refused (`MV2-E033`). |
| `--rebase <id> [--force]` | `make` | Move a leaf on top of the other one. Refused once a database ran it or a remote branch has it. |
| `--data-rust <name> [--tables a,b] [--write a,b]` | `make` | Write a `data_rust` op, its step stub and a test. `--tables` is the read list, `--write` the write list. See [Rust data steps](migrations-v2-data-steps.md). |
| `--check` | `make` | Fail when the models have changes no file has. |
| `--backends pg,mysql,sqlite` | `make`, `check` | The backends the project runs on; every default must be one string on all of them. Default: the connected one. |
| `--plan` / `--dry-run` | `apply`, `down` | Print what would run; write nothing. |
| `--allow-rollback` | `apply` | Allow `apply <earlier id>` to roll back. |
| `--resume-forward` | `apply` | Take a half rolled back file forward again. |
| `--accept-drift <reason>` | `apply` | Record an adopt checkpoint over a database that differs from it. Under tenancy it is for one database: add `--tenant <slug>` or `--registry`. |
| `--accept-step-change <step id> --reason <why>` | `apply` | Resume a partial or failed `data_rust` step whose code changed. |
| `--accept-archive-size` | `apply` | Allow a `"restore": "archive"` drop to archive more than 256 MiB. |
| `--accept-failover <reason>` | `apply` | Resume after a MySQL failover without ending the recorded DDL session. |
| `--accept-data-loss` | `down` | Allow a rollback that re-creates dropped tables or columns empty. |
| `--cascade` | `down --to` | Roll back dependents in other apps too. |
| `--max-duration <secs>` | `apply` | Stop between batches after this long; the next run resumes. |
| `--offline` | `check` | Skip the checks that need a database. |
| `--assume-all-applied` | `squash --prune` | Prune without checking the databases. |
| `--database <alias>` | `apply`, `down`, `status` | Work on that configured database's `database` chain. |
| `--registry`, `--tenant <slug>`, `--all-tenants` | `down` (tenancy) | What to roll back; one is required. Tenants roll back before the registry. |
| `--registry`, `--tenant <slug>` | `apply` (tenancy) | Only the registry, or only that tenant. Without them, every database. |
| `--abandon-fleet-run` | `apply`, `down` (tenancy) | Replace an unfinished fleet run instead of refusing. |
| `--table-lock-timeout <secs>` | any verb that migrates | How long a statement waits for a lock; beats `[migrate] table_lock_timeout_secs` (5 s). |

A flag a verb does not know is refused; nothing runs.

SIGTERM or Ctrl-C during `apply` or `down` (or an engine v2 boot) finishes the unit in flight, records a `stopped`
event, and exits 75; the next run resumes (a stopped `down` leaves its row `rolling_back`). `--max-duration` and
`max_batches_per_run` stop the same way, also with 75, never 0. The exit codes are in
[manage.md](manage.md#exit-codes): 0 done, 65 refused, 69 lock lost or lock wait timed out, 75 resumable, 1 any other
error. A rollback refreshes its heartbeat as an `apply` does. A booting replica waits on the migrate lock as long as the
holder's heartbeat is fresh (refreshed every 30 s) and exits non-zero only when it is older than
`[migrate] boot_stale_after_secs` (120 s); `[server] migrate_lock_timeout_secs` applies to engine v1 only. On SQLite
a long unit holds the one write lock, so the holder also beats in a file next to the database (`<db file>-rgo-beat`,
removed when the run ends); the waiter reads that one.

The run checks its lock's session every 2 s; a check with no answer in 10 s (a network path gone silent) counts as a
lost lock and the run stops; the next run resumes. On PostgreSQL the check asks `pg_locks` whether the lock's own
backend still holds it, and the server drops a silent lock session after about a minute (TCP keepalive). On MySQL
the lock session's `wait_timeout` is 60 s, so the server ends a silent client's session, and frees the lock, about a
minute later. The migrate lock is a session lock, so the migrator needs a session of its own: behind PgBouncer in
transaction mode (or another transaction-mode pooler) the run is refused with `MigrateError::TransactionPooler`
before it takes the lock.

Give the migrator its own URL with `[migrate] database_url` (or `RUSTANGO__MIGRATE__DATABASE_URL`), pointing at the
server itself or a session-mode pool; the app keeps its pooled URL. Boot migrate, wait mode's head check and the
migrate verbs (`migrate`, `downgrade`, `forget-pending`, `dbmigrate`, `migrate-tenants`, `migrate-registry`) connect
through it. Under tenancy it is the registry's URL for migrations: the registry and schema-mode tenants, which share
the registry's server, migrate through it. A database-mode tenant migrates through its own stored `database_url`, so
point that at its server or a session-mode pool; behind a transaction-mode pooler that tenant is refused and the
others go on. Migrations a running server starts (tenant provisioning, the operator console) use the app's pools.

### Statement timeouts

A schema unit runs with no statement timeout (PostgreSQL `statement_timeout = 0`, MySQL `max_execution_time = 0`),
so a role or database default cannot kill a long DDL or index build. A data unit's statement runs at most 300 s.

### Boot modes

`[migrate] boot = "migrate"` (the default) applies at boot; `"wait"` never migrates and keeps `/ready` at 503 until
the database, each configured database a `database` file targets, and under tenancy the registry and every tenant
hold every migration of this binary (rows a newer
release added do not hold it back); `"off"` does neither. With `"wait"`, run `manage dbmigrate apply` as a Job or
initContainer. `[migrate] engine = "v2"` makes boot refuse a missing migrations dir or engine v1 files; without it,
a missing dir still refuses when the database holds an engine v2 ledger. See [manage.md](manage.md#runserver--run-server),
and [Deploying on Kubernetes](deploying-kubernetes.md) for Jobs, probes and exit codes in a cluster.

### Targeted apply

`apply <app>:<id>` (or a bare id no other app has) applies that file and its ancestors only; a typo is refused and
nothing runs. For a file with a `database` alias, the run goes to that alias's own database, with or without
`--database`; the other chains run nothing. Two refusals:

- The target is already applied and later files follow it: `apply` would roll them back, so it asks for
  `--allow-rollback` (or use `down`).
- `--database <alias>` with a file of another database: refused, nothing runs.

### Lock timeout

Every unit waits at most `[migrate] table_lock_timeout_secs` (5 s) for a lock another session holds, such as an open
transaction that read the table; `--table-lock-timeout <secs>` overrides it for one run. Then the run stops with
`MigrateError::TableLocked`, naming the table, and the next run resumes. PostgreSQL uses `lock_timeout`, MySQL
`lock_wait_timeout` and `innodb_lock_wait_timeout`. On SQLite data steps set `busy_timeout` from it; schema units wait
the pool's busy timeout. Two models declaring one
index, CHECK or EXCLUDE name with different definitions are refused by `make` and `check` (`MigrateError::NameClash`).

### Rolling deploys

During a rolling deploy an older pod can meet ledger rows that a newer rustango release wrote.

- A row whose plan a newer release wrote: boot, `status` and a plain `down` keep working. Resuming that row, or
  finishing its rollback, is refused.
- A row in a state a newer release added: boot leaves the row alone with a warning, but refuses (and runs nothing)
  when this release's own files would run past it. `status` marks it `[?]`. `down` over it, `squash --prune` over it
  and `check --drift` are refused.

Each refusal names the row and the release that wrote it, and says to upgrade rustango.

## Targets

A file's `target` picks where it runs. `tenant` runs on the single database or on every tenant; `registry` runs once
on the tenancy registry. `every_database` runs once per physical database, before the tenant chain: the single or
registry database and each database-mode tenant database (schema-mode tenants share the registry's). Use it for
extensions a database-mode tenant needs. `database` runs once on the configured database named by `"database"`:
register it with `rustango::orm::databases::register` before migrating; an app's files name one database.

Under tenancy `make` writes `scope = "registry"` models to a `registry` file and the other models to a `tenant` file. A
table never moves between the two: `make` and `check` refuse a chain that has a table whose model now has the other
scope, and name the file. If no database applied it, delete the file and run `make` again; otherwise write a migration
that drops the table from the wrong chain after moving its rows.

## Under tenancy

Run `dbmigrate` from the tenancy CLI (`Cli::tenancy()`). A placed model (a schema alias) is migrated in each
tenant's own run; see [Tables in another database](#tables-in-another-database). There `apply`, `down`, `status`, `check --drift` and `sql`
work per database: the registry first, then every tenant (inactive ones included). The engine v1 verbs
(`migrate`, `migrate-tenants`, `migrate-registry`, `downgrade`) refuse a v2 project and name the `dbmigrate` verb.

- `apply` runs the registry chain once, then each tenant's, under one fleet lock. Flags: `--max-failures N`,
  `--fail-fast`, `--parallel K`, `--canary a,b`, `--active-only`, `--phase expand`, `--allow-mixed-heads`,
  `--abandon-fleet-run`, `--plan`. Contract files run only after every tenant reached its expand head.
- `apply --tenant <slug>` or `--registry` runs one database only. The `--accept-…` flags and `--resume-forward` work
  as on one database; without `--tenant` or `--registry` they count for every database, except `--accept-drift`,
  which needs one of the two.
- `apply --plan` makes the same checks as `apply` and counts what the registry would have after its own files, so a
  tenant file that waits for one of them is planned too.
- `check` reads the registry's ledger, not the tenants': it does not warn about pending tenant files. See `status`.
- `down` needs `--registry`, `--tenant <slug>` or `--all-tenants`. With both tenants and `--registry`, the tenants
  roll back first; the first failure stops it, so the registry is never rolled back past a tenant.
- `down N` counts N in each database's own ledger, read once when the run starts. If it fails part way, run the
  same command again: it stops at the same targets, so tenants already rolled back do not lose another file.
  A different `down N` is refused until that run finishes; `--to <id>` or `--abandon-fleet-run` replaces it, and
  `apply` abandons it.
- Rolling back a `create_table` drops the table with its rows; `--accept-data-loss` only guards re-creating a
  dropped table or column empty.
- `status` and `check --drift` list the registry, then each tenant.
- A failed tenant is listed with its error, and a warning of a file with its database's name. Every refusal (another plan's unfinished run, a blocker in any tenant,
  an unknown `--canary`) comes before any write; boot's `[migrate] fleet_canaries` warns about an unknown slug and skips it. Canaries run first, in the order given.
- SIGTERM or Ctrl-C during `apply` or `down`: each tenant finishes its unit in flight, no other database starts,
  and the command exits 75. The next run resumes.
- Database-mode tenants are reached through short-lived connections, never the app's tenant pools: about three
  per tenant in flight, so the peak follows `--parallel`.

The registry keeps one row per fleet run in `__rustango_fleet_runs__` (direction, state, heartbeat; `down` runs
also store their targets) and one row per tenant in `__rustango_tenant_migrations__` (state, head, error class).
Query them to see a run's progress; the error text itself is only in the command output and the log.

### Boot under tenancy

Boot runs the registry chain, then the fleet, with `[migrate] fleet_parallel` tenants at once (1 by default; raise
it so a long rollout fits your deploy timeout). Another replica booting meanwhile waits on the fleet lock as long
as the run's heartbeat is fresh (refreshed every 30 s); it exits non-zero only when the heartbeat is older than
`[migrate] boot_stale_after_secs` (120 s). `[server] migrate_lock_timeout_secs` does not apply here. A SIGTERM
during the boot fleet stops it as above, and the server exits without opening `/ready`.

A fleet run that was killed (a SIGKILLed Job) leaves its record `running`. The next run with the same plan resumes
it. One with another plan takes it over, marking it `taken_over`, once its heartbeat has stayed older than
`[migrate] boot_stale_after_secs` (120 s for the CLI); before that it refuses, since the run may still be alive.
`--abandon-fleet-run` replaces it at once.

A tenant that failed at boot answers 503 maintenance on every request that opens its database (a handler that
never touches the tenant database still answers) until a run applies it. A running server, also one you build by
hand, reads the registry every 5 s, so a tenant that a later CLI run leaves failed or rolled back (`down --tenant`) answers 503 there too.

### Rights

- The login that runs the fleet on the registry (Postgres) needs `CREATE` on the database, `CREATE` on schema
  `public` (PG 15+) and `CREATEROLE` while schema tenant roles are on; the database owner runs
  `REVOKE TEMPORARY ON DATABASE <db> FROM PUBLIC` once.
- Set `RUSTANGO_TENANT_MIGRATOR=user:password` to migrate database-mode tenants as a separate login; the tenant
  login then cannot write the ledger. A value without a user or a `:` is refused, and nothing is migrated. On Postgres the migrator owns every object in the tenant database and the
  tenant login keeps rows only, also in tables added later. The tenant login must not own its database: make the
  migrator the owner (`ALTER DATABASE <db> OWNER TO <migrator>`) or run as a superuser, else the tenant is refused
  with that fix. To take over objects the login made, the migrator needs its rights (`GRANT <login> TO <migrator>`).
  On MySQL the migrator needs `SELECT` on the `mysql` schema and `GRANT OPTION`.

## Single database: expand, then contract

`apply` on one database has no `--phase`. Deploy the expand file first with `apply <expand id>`, then run `apply`
again (all files) once the code no longer needs what the contract file drops. `apply <id>` refuses an id no file
has; nothing runs.

Configured databases run after the default one, each before any database whose files `depends_on` its files;
databases that depend on each other are refused when the project loads. With `--database`, a file whose
`depends_on` names a file still pending on another database is refused before anything runs.

## Adding a required column

`make --fill t.c=<value>` for a new NOT NULL column writes two files on PostgreSQL and MySQL:

- the expand file adds the column with `<value>` as its default, so existing rows get it and code that does not
  know the column yet keeps inserting;
- the contract file drops that default (an `alter_column` alone in its file). After it, an insert without the
  column fails, so ship it only once no old code runs. To go back, roll the app back before this step, not after.

The value must be a literal of the column's type that reads the same on every configured backend: a number,
`true`/`false`, or a quoted string, date or time with no backslash. On MySQL a string without `max_length`, a
JSON value or `now()` is refused, as MySQL would copy the whole table to add it. A value `make` cannot keep as a
default (an expression, another column) is refused with the fix: `--no-split` writes the one-step `fill` instead,
which sets every row and leaves no default, so old code fails to insert from the expand file on. The same refusal
comes when the other changes in the run cannot split into two files.

On SQLite alone (`--backends sqlite`) `make` writes the one-step `fill`: dropping a default there rebuilds the
table, and a SQLite project runs on one node. Under tenancy a contract file waits for every tenant's expand head, so
one lagging or failed tenant holds every contract file back.

## Renaming a column with no downtime

`rename_column` is one native rename in the contract file: old code that reads the old name fails once it runs.
For a rename old and new code both survive, use five steps over three releases:

1. Add the new column as nullable (`make`), and backfill it from the old one in batches (a `data_sql` op with
   `batch`, or a [Rust data step](migrations-v2-data-steps.md)).
2. Release code that writes both columns and still reads the old one.
3. Once that code runs everywhere, backfill again for rows the oldest code wrote, then release code that reads
   and writes only the new column.
4. Make the new column NOT NULL if it should be, in a contract file.
5. Remove the old field from the model and run `make`: the drop goes in a contract file.

## Writing a file by hand

`make` writes schema ops. Write data and raw SQL ops by hand in a new file (the next number, `parents` set to the
current leaf), then run `check`.

```json
{"engine": 2, "format": 1, "id": "0012_fill_slug", "app": "project", "target": "tenant",
 "parents": ["0011_add_slug"],
 "operations": [
  {"op": "data_sql", "v": 1, "id": "fill_slug_v1",
   "tables": {"read": ["post"], "write": ["post.slug"]},
   "up": {"any": "UPDATE {{t:post}} SET {{c:slug}} = {{c:title}} WHERE {{c:slug}} IS NULL"},
   "down": {"any": "UPDATE {{t:post}} SET {{c:slug}} = NULL"},
   "batch": {"table": "post", "key": "id", "size": 1000}},
  {"op": "raw_sql", "v": 1, "id": "post_title_trgm",
   "up": {"postgres": "CREATE INDEX post_title_trgm ON post USING gin (title gin_trgm_ops)"},
   "down": {"postgres": "DROP INDEX post_title_trgm"},
   "state": [{"op": "add_index", "v": 1, "table": "post", "name": "post_title_trgm",
              "columns": ["title"], "method": "gin", "skipped_on": ["mysql", "sqlite"]}]}
 ]}
```

- `data_sql`: `up` and `down` map a backend (`postgres`, `mysql`, `sqlite`) or `any` to one statement. Write
  `{{t:table}}` and `{{c:column}}` for names (quoted per backend, checked against `tables`), and `{{?}}` for a
  value from `binds`. `down` is SQL, `{"noop": "<why>"}` or `{"irreversible": "<why>"}`. `on_fresh: "skip"` leaves
  the step out of a fresh install, also when a stopped install resumes; a rollback leaves that step's data alone.
- `batch: {table, key, size}` runs the step in batches of `size` rows by the unique `key`, each batch its own
  transaction; the statement must use `{{batch_range}}` where the key range goes. A killed run resumes mid-move.
- `raw_sql`: one statement per backend; a backend with no entry runs nothing. `state` lists the schema ops the SQL
  performs, so replay and drift know about it; rollback runs `down` and reverses `state`. MySQL DDL, and anything
  with `"tx": "autocommit"`, needs `"probe": "state"` (or a probe SQL) so a cut-off run can resume.
- `skipped_on: [backend]` on an index (or an extension) says that backend does not have it: render, probe and drift
  skip it there. `make` writes it for a partial, `INCLUDE` or non-btree index on the backends that cannot build one.

## Rollback walls

- Dropping a NOT NULL column with no default cannot be rolled back, even with `--accept-data-loss`: the column
  cannot come back empty. Give the drop `"restore": "archive"`: the forward run copies the values into an archive
  table, and rollback adds the column back, indexes the archive and refills it.
- `drop_table` and other `drop_column`s roll back only with `--accept-data-loss` (empty), or with a data op that
  declares `restores` and puts the values back.
- Rollback probes the rows before it runs anything: NULLs where NOT NULL comes back, duplicates for a unique index
  (a partial one too), orphans for an FK, values too long or out of range for a narrower type, and broken checks.
  Every blocker is printed, with the query that finds the rows.

## Squash

- `squash <app> <from>..<to>` starts at the app's root (the adopt checkpoint or the first file); another `from` is
  refused (`MV2-E015`). To squash further later, squash again from the checkpoint: `squash <app> 0023_squash..0030_x`.
  The new checkpoint replaces the files the old one did. A squash from the adopt checkpoint replaces that file too:
  switch every engine v1 database before you prune it.
- The checkpoint is named after `<to>`'s number: `0023_squash.json`.
- A database that ran every replaced file records the checkpoint with no SQL; rollback and `check --drift` treat it
  as sitting where the last replaced file ran, so `down` and `down --to <checkpoint>` work as on a fresh install.
  While the replaced files are on disk, rollback below the checkpoint uses them; after `--prune` it stops there.
- A database that ran only part of the replaced files runs the rest from the files kept on disk, then records the
  checkpoint. After `--prune` it is refused: migrate it with the last release of your app from before the squash (it
  runs them one by one), then deploy this one.
- `irreversible_below` is set when a replaced op could not be rolled back (or an older checkpoint was replaced):
  rollback stops at the checkpoint.
- The checkpoint keeps, in order, what its state cannot hold: `create_extension`, `raw_sql` with `"state": []`
  (triggers, functions, views) and data ops with `on_fresh: "run"`. A fresh install creates the extensions first,
  then the tables, then runs the rest on the final schema. A `raw_sql` that declares state is folded into the state.
  `squash` refuses (`MV2-E015`) a later op in the range that renames, drops or moves a table or column, or adds an
  expression (check, non-literal default, partial index), after a kept `raw_sql`: squash before that change.

## Many-to-many fields

A many-to-many junction table is a plain table in v2 files: `make` writes `create_table` (two NOT NULL columns typed
as each end's primary key, both the primary key, a `CASCADE` FK each) and `drop_table`.

## Portable defaults

A column's `default` is SQL text, written as is on every backend. For a value each backend spells its own way,
write `portable_default` instead: `now`, `true`, `false`, `empty_object` or `empty_array`. `make` writes it when a
model default maps to one. A JSON model default spelled `'{}'::jsonb` or `'[]'::jsonb` maps to one when several
backends are configured.

## Framework tables

The framework's system chain owns every `rustango_*` table. A project file may declare one with `extern_table`
and write its rows, but a file that creates, alters, drops or renames one is refused (`MV2-E034`).
`adopt_table` takes over an existing table: it verifies the full definition and runs no DDL, or creates the table on a fresh database. See [a table you made by hand](migrations-v2-adopt.md).
`adopt_column` takes over one column the same way, and its `indexes` list takes over indexes on it: each is verified if present and created if missing.
The system apps run before your project, on their own ledger `__rustango_system_v2`.

### System steps

Each framework table is owned by a system app with its own `0001_initial`. A column added after its table shipped
gets an app of its own, so a deployed ledger keeps its ids. One is `rustango_tenancy_role_managed`: it adds
`rustango_roles.managed`, false on existing rows. A run after upgrading to 0.95.0 applies it on its own, before
your files; you do not write or edit it. Existing roles stay unmanaged, and seeds and SSO role maps refuse an
unmanaged role. After the run, mark each role they name with
[`manage adopt-role <tenant> <name>`](manage.md#adopt-role-tenant-name) (or tick Managed as a superuser in the admin).
`status` lists system steps with the others.

## Library chains

A library crate can ship its own chain. It keeps the files as an ordinary app folder in its repo, embeds them,
and calls `rustango::register_library!(FILES)`. Its sync command (`manage cms sync` for rustango-cms) calls
`migrate::library::Library::sync_on`, which writes the files into `<project>/<app>/migrations/` with a
`library.marker` file (JSON, format 1: crate, version, app, owned tables, file ids and checksums; not `*.json`, so
no migration reader takes it for a file). Commit both, and sync again after each upgrade of the crate. The files
run as project files on the project ledger.

- **The folder is the library's.** `make --app <app>`, `squash`, `make --rebase` and `make --merge` on it are
  refused (`MV2-E016`), naming the crate.
- **The files must match the marker.** A changed file is refused (`MV2-E021`); a missing or extra file is refused
  (`MV2-E001`). `sync` refuses a hand-edited file, a file the library does not ship, and a release that changes a
  file an earlier one shipped. `check` and `apply` warn when the marker is of another release than the linked crate.
- **Engine v1 projects.** On a project with v1 files `sync` writes only the marker and lists the library's tables
  the v1 chain holds. `adopt` then leaves those tables out of the project checkpoint and links the checkpoint with
  `depends_on` to the library file that first has each table. Sync again to write the files. A project with
  no migration file yet gets the files at once.
- **Tables that are there already.** `apply` compares the library's live tables with its chain. The files the tables
  already match are recorded with no DDL, and the later ones run. Tables that match no file are refused
  (`MV2-E025`) with the difference: on the commit before `adopt`, run `makemigrations` and `migrate`, then come
  back. A rollback never drops a table the library did not make.
- **MariaDB.** `sync_on` asks the server. When it does not run engine v2, only the marker is written, and
  `server_v1_only` in the report says so: tell the user to run `makemigrations`, then `migrate`. Plain `sync` asks
  no server.
- **A project that owns a library table** (in a checkpoint or its own ops) is refused (`MV2-E034`). Keep those tables
  in your chain and leave the library's folder out.
- **Removing a library.** While the crate is linked, rows of its app with no files in this build only warn. Once it
  is gone, its rows count like any project app's: keep the files, or keep the crate linked.
- **Registry files** in a library run only under tenancy; a single-database `apply` refuses them.
- **Embedded deploys** (`migrate_embedded_v2`) embed `<app>/migrations` like any app folder. They check no marker,
  so run `check` in CI before you build.

## Tables in another database

A model with `#[rustango(schema = "data_warehouse")]` and a
[`[tenancy.schema_aliases]`](models.md#per-tenant-names-tenancyschema_aliases)
rule is placed: `make` writes `"schema": "data_warehouse"` on its `create_table`, the **logical** name, so one file
serves every tenant. Changing a model's `schema` writes a [`move_table`](migrations-v2-operations.md#move_table).

- **Format stamps.** A file stays `format` 1 and its ops `v` 1 unless it needs more: an op with a `schema` is `v` 2,
  and a file with a `move_table` or a placed squash checkpoint is `format` 2. An older release refuses those with
  "upgrade rustango"; every other file is unchanged.
- **Each tenant's run** claims the tenant's names in `rustango_tenant_siblings`, creates its siblings, grants them
  and then runs; the first fleet run claims every tenant's names before any tenant runs. See
  [multi-tenancy](tenancy.md#per-tenant-sibling-databases).
- **Plans.** `apply --plan` and `down --plan` print `-- places: data_warehouse = app_0123456789ab_dw` per database,
  then the SQL with the physical names. Resume probes look where each unit wrote, even if the rule changed since.
- **A changed rule is refused** before any write: the run's names must equal the claimed ones. Changing the rule for
  existing tenants is not supported: the operator must not do it, and no verb accepts new names. The tenant's
  report shows `MV2-E036`.
- **`adopt`** keeps a table's `schema` from the engine v1 snapshot.
- Refusals:

| Code | When |
|---|---|
| `MV2-E035` | A file that places a table (or moves one), loaded for a SQLite database, or an `every_database` file that does. |
| `MV2-E036` | A placed model the rule cannot serve: a `schema` its map lacks, a managed model on a shared name, an FK into a shared name, or a tenancy project with no rule. |
| `MV2-E037` | A `create_table` or `move_table` into a schema that already holds a name it needs (the table; on Postgres its key, sequence and indexes; on MySQL its checks and FKs), or a MySQL move of a table with triggers. Refused before any statement. |
| `MV2-E038` | MySQL only: a pending `raw_sql` that creates a trigger or function, run by a login without `SUPER` while `@@log_bin` is on and `log_bin_trust_function_creators` is off (the server's error 1419). Nothing runs. Fix: `SET PERSIST log_bin_trust_function_creators = ON` (on RDS or Azure, the managed parameter group), or run as a login with `SUPER`. |

## `[migrate]` settings

| Key | Default | Meaning |
|---|---|---|
| `engine` | from files | `"v1"` or `"v2"`: the engine boot runs. A missing migrations dir or files of the other engine refuse boot. |
| `boot` | `"migrate"` | `"migrate"`, `"wait"` or `"off"`. See [Boot modes](#boot-modes). |
| `boot_stale_after_secs` | 120 | A waiting replica exits when the lock holder's heartbeat is older than this. |
| `fleet_parallel`, `fleet_canaries`, `fleet_max_failures`, `fleet_active_only` | one by one | The boot fleet under tenancy. |
| `table_lock_timeout_secs` | 5 | How long a statement waits for a lock. See [Lock timeout](#lock-timeout). |
| `database_url` | the app's URL | The URL migrations connect to, for a pooler in transaction mode. Also `RUSTANGO__MIGRATE__DATABASE_URL`. |

## Embedding

`embed_migrations!` bakes one folder into the binary. Embed each app folder and apply them together; the run
is `dbmigrate apply`'s: the system apps first, then every folder, and it returns an `EmbeddedReport`.

```rust
rustango::migrate::migrate_embedded_v2(&pool, &[
    rustango::embed_migrations!("migrations"),
    rustango::embed_migrations!("blog/migrations"),
]).await?;
```

It migrates one database. Registry files are refused: a tenancy project migrates with `manage dbmigrate apply`.

### Errors in code

A run from code returns a `MigrateError`, which is `#[non_exhaustive]`: end a match with `_ =>`. These variants matter here.

- `MigrateError::V2 { code, at, msg }`: a file or the project is refused. `code` is a `rustango::migrate::v2::Code`
  (also `#[non_exhaustive]`); `code.as_str()` and its `Display` give the stable `MV2-E…` id. `at` is the file and JSON
  pointer, or `project`.
- `MigrateError::Stopped(why)`: a planned stop (a shutdown signal, `--max-duration`, a batch cap), a failed unit or a
  lost lock. The next run resumes.
- `MigrateError::TableLocked`: see [Lock timeout](#lock-timeout).
- `MigrateError::DataStep(msg)`: a data step's code or statement errored, or a retryable error outlived its
  retries. It is a failed run, not a refusal: exit 1.
- `MigrateError::LockLost` and `MigrateError::HungLockHolder`: the migrate lock was lost, or its holder stopped
  beating. Exit 69; retry.
- `MigrateError::Usage(ArgError)`: a command got wrong arguments. Exit 65.
- `MigrateError::MigrationsDirMissing`: the migrations folder is missing. A refusal: exit 65.
- `MigrateError::TenantsFailed { failed, total, skipped }`: some tenants of a fleet run failed; each is in the
  report. Exit 1.

### Exit codes

`rustango::migrate::MigrateExit::of(&err)` maps a `MigrateError` to a class, and `.code()` gives its process
exit code. `rustango::manage::exit_code(&*e)` does both for a `manage` run.

| `MigrateExit` | Code | Errors |
|---|---|---|
| `Done` | 0 | Everything applied. |
| `Failed` | 1 | Any other error, `DataStep` and `TenantsFailed` included. |
| `Refused` | 65 | A refusal or wrong arguments: `V2`, `Validation`, `Usage`, `MigrationsDirMissing`, `UnsupportedServer` and the like. A rerun changes nothing. |
| `Lock` | 69 | `LockTimeout`, `LockLost`, `HungLockHolder`, `TableLocked`. Retry. |
| `Resumable` | 75 | `Stopped`: SIGTERM, `--max-duration`, a batch cap. The next run resumes. |

`MigrateExit` is `#[non_exhaustive]`. See also [Deploying on Kubernetes](deploying-kubernetes.md#exit-codes).

## Switching from engine v1

Run `manage dbmigrate adopt` once. The full steps, checks and limits are in
[Switching from engine v1 to v2](migrations-v2-switch.md).
