# `manage` CLI reference

This is **Rustango**'s command-line tool. In a project scaffolded via `cargo rustango new`, one binary
runs every command ("verb"):

```bash
cargo run                          # runserver (no args = boot the HTTP server)
cargo run -- migrate               # any other verb
cargo run -- --help                # full subcommand list
```

[![One binary runs every manage verb — server, migrations, scaffolders, database utilities, and system commands](img/manage.png)](img/manage.png)

> **Source:** `rustango::manage` (`Cli`, the verb dispatcher) — behind the
> `manage` feature (on by default).
>
> **Runnable version:** every verb here runs in a scaffolded project; the
> [`getting_started_blog`](https://github.com/ujeenet/rustango/tree/main/crates/rustango/examples/getting_started_blog)
> example is driven by `cargo run -- migrate` and friends.

> **New to a term here?** *scaffold*, *migration*, *tenant* — see the
> [glossary](glossary.md).

The command router lives in [`rustango::manage::Cli`](https://docs.rs/rustango/latest/rustango/manage/struct.Cli.html);
your `src/main.rs` wires it up like this:

```rust
#[rustango::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    rustango::env::load_dotenv();
    rustango::manage::Cli::new().api(urls::api()).run().await
}
```

Multi-tenant projects add `.tenancy()` to the chain. That switches the
router to [`rustango::tenancy::manage`](https://docs.rs/rustango/latest/rustango/tenancy/manage/index.html)
and unlocks the multi-tenant commands.

> **Older shape** — projects scaffolded by `manage startapp --with-manage-bin`
> (or pre-v0.16 ones) still ship `src/bin/manage.rs`. Those use
> `cargo run --bin manage -- <verb>`. Both forms accept the same verbs.

Two hooks run only for `runserver`, after migrations and before the
port is bound; an error stops the start. `.seed(|pool| ..)` inserts
demo rows (it runs on every start, so make it idempotent), and
`.before_serve(|pool| ..)` checks the app can serve, such as "the master
key opens every tenant key". Both get the registry pool under
`.tenancy()`, else the app's pool; `seed` runs first.

Every command prints to stdout and exits with a non-zero code on
validation or I/O errors. Run `cargo run -- --help` (or `<verb> --help`)
for inline usage.

---

## Table of contents

- [Migrations](#migrations)
- [Data migrations](#data-migrations)
- [Project / app scaffolders](#project--app-scaffolders)
- [File generators (`make:*`)](#file-generators-make)
- [Database utilities](#database-utilities)
- [System commands](#system-commands)
- [Tenancy commands](#tenancy-commands)
- [Running several replicas](#running-several-replicas)
- [Custom subcommands](#custom-subcommands)
- [Common workflows](#common-workflows)
- [Every verb](#every-verb)

---

## Every verb

The sections below explain the commonly used verbs in depth. This table is
the **complete** list, taken from the two dispatchers
(`manage/migrate/mod.rs` and `tenancy/manage/mod.rs`) rather than from the
prose — so a verb missing from the guide is still findable here. Run
`<verb> --help` for its flags; the help text is authoritative and this
page is not.

Verbs marked **T** need the `tenancy` feature and are reached through
`Cli::tenancy()`.

### Migrations and schema

A project from `cargo rustango new` runs on [engine v2](migrations-v2.md): its migration verbs are
`dbmigrate <verb>`. Under tenancy each one covers the registry and every tenant.

| Verb | What it does |
|---|---|
| `dbmigrate make [name] [--app <app>]` | Write the next migration from the models |
| `dbmigrate apply [<id>] [--plan]` | Apply pending migrations; `--plan` prints them and runs nothing. With `<app>:<id>`, only that file and its ancestors: see [targeted apply](migrations-v2.md#targeted-apply) |
| `dbmigrate down [<n> \| --to <id>] [--plan]` | Roll back; under tenancy add `--registry`, `--tenant <slug>` or `--all-tenants` |
| `dbmigrate status` | Applied and pending migrations |
| `dbmigrate check [--offline \| --drift]` | Validate the files; `--drift` compares the database |
| `dbmigrate sql <id> [--dialect <db>\|all]` | Print a migration's SQL |
| `dbmigrate adopt` | Switch an engine v1 project to engine v2 (one way) |
| `dbmigrate squash <app> <from>..<to>` | Write a checkpoint; `--prune <id>` deletes the replaced files |

The verbs below are **engine v1**: MariaDB projects and projects not yet switched. They refuse an engine v2
project and name the `dbmigrate` verb to use.

| Verb | What it does |
|---|---|
| `makemigrations [name]` / `--empty <name>` | Generate a migration from the model diff |
| `migrate [target]` / `--dry-run` / `--squash` / `--fake` | Apply pending migrations (`--squash` single-database only, `--fake --all-tenants` tenancy only) |
| `downgrade [N \| <target>] [--plan] [--accept-data-loss]` | Roll back the last N applied migrations, or those of `<target>`'s folder applied after it (tenant scope); `--plan` prints the SQL only; a drop rolls back only with `--accept-data-loss` |
| `showmigrations` / `status` | List migrations and their applied state |
| `sqlmigrate <name>` | Print the SQL a migration would run, without running it |
| `forget-pending <name>` | Delete an un-applied migration JSON no later file builds on |
| `add-data-op --sql <SQL> [--reverse-sql <SQL>] [--scope <s>]` | Append a hand-written data operation |
| `inspectdb [--schema <s>] [--table <t>] [--crate <name>]` | Read a live schema and emit `#[derive(Model)]` source. `--crate <name>` renames the framework crate in the emitted `use` lines. |

### Data

| Verb | What it does |
|---|---|
| `dumpdata [--model <name>]... [--exclude <name>]... [--indent <N>] [--output <file>]` | Export rows as JSON fixtures. Floats keep every bit; a JSON column holding JSON `null` is written `{"$json": null}`, apart from SQL NULL (`null`). `--model` and `--exclude` take `app.Model` or a bare model name and can repeat. `--indent 0` writes one line (default 2). `--output` writes UTF-8 to a file. With tenancy, `--tenant <slug>` picks one tenant's models; without it you get the registry's. |
| `loaddata <fixture.json> [--fail-fast]` | Load JSON fixtures back in. A failed or partial load is not rolled back. With tenancy, `--tenant <slug>` loads into that tenant; without it the registry's models are loaded. |
| `flush [--yes] [--app <label>] [--model <name>]` | Wipe every model table; the flags limit the set, and a name that does not exist is refused. Unmanaged models and views are skipped. Postgres uses `TRUNCATE … RESTART IDENTITY` and fails if a table outside the filter references a target (an `ON DELETE CASCADE` link from it still empties it on MySQL / SQLite); MySQL / SQLite delete rows in one transaction, children first, and keep id counters. A tenancy project needs `--tenant <slug>` and clears only that tenant |
| `prune [--model <table>]... [--except <table>]... [--batch <N>] [--pretend]` | Delete old rows; `--batch` does it N rows at a time, `--pretend` only counts. See [`prune`](#prune---batch-n) |
| `db:dump` / `db:restore` / `db:info` | PostgreSQL dump (`pg_dump`) / restore (`psql`) / show the configured database |
| `dbshell` | Exec the native client (`psql` / `mysql` / `sqlite3`). Needs only the database address, not a working pool — it is handled before the pool is built, so it works when sqlx cannot connect |

### Scaffolders and generators

| Verb | What it does |
|---|---|
| `startapp <name>` | Scaffold an app module |
| `make:viewset` / `make:serializer` / `make:form` | Generate a ViewSet, Serializer or Form |
| `make:views <Model>` | Generate the HTML pages of a model: list, detail, create, edit and delete |
| `make:job` / `make:scheduled` / `make:worker` / `make:middleware` / `make:notification` / `make:test` | Generate a queue job, a timer task, a worker binary, middleware, notification or test |
| `make:api_routes <app> [--tenant \| --no-tenant]` | Generate an app's API route module; a tenancy project gets the tenant form by itself |

### Cache, sessions and mail

| Verb | What it does |
|---|---|
| `createcachetable` / `create-cache-table` `[--table <name>]` | Create the cache table (and the session table when sessions go to the DB) |
| `createeventstable` | Create the table of [`ClusterEventBus::table`](websockets.md#across-processes), for an app that never runs `migrate` |
| `clear-cache [--table <name>]` / `clearsessions` | Empty it; returns the number of rows deleted. With no table yet, reports that nothing needs clearing |
| `sendtestemail --to <addr> [--from <addr>] [--subject <text>]` | Send a fixed test email through the configured backend. `--from` defaults to `[mail] from_address`, `--subject` to `rustango: test email`. |

The two cache verbs need the `cache` feature; without it they are left out of `--help` and say so when run.

### Jobs and workers

| Verb | What it does |
|---|---|
| `run-workers` | Run what `Cli::jobs`, `Cli::scheduler` or `Cli::tenant_jobs` registered, with no HTTP server. See [`run-workers`](#run-workers) |
| `reseal-jobs [--apply]` | Re-seal sealed job payloads with the current `RUSTANGO_SECRET_KEY` (`jobs-postgres`); a dry run without `--apply`. Under tenancy it covers the registry and every tenant |

### Introspection

| Verb | What it does |
|---|---|
| `showmodels [--format plain\|json] [--app <label>]` | Every registered model, sorted for deterministic output |
| `showurls [--format plain\|json]` | Every named route, sorted |
| `check [--deploy]` | Health checks, model changes no migration holds, and migrations not yet applied; `--deploy` adds the production audits |
| `create-admin` | Bootstrap an `AdminUser` row for projects using `admin::Builder::with_session_auth`. **Not** tenancy-gated — it takes a plain `&Pool` and writes `rustango_admin_users`, creating the table if absent. The only way to get a first admin login on a non-tenancy project. Set the password with `--password <p>`, `--password-stdin` (keeps it out of shell history) or `--generate`, or get a prompt. `--skip-validation` skips the strength rules; `--superuser` makes a superuser. |
| `reset-password <username>` / `change-password <username>` | Set a single-database admin user's password; `change-password` checks the current one first. Same password flags as `create-admin` |
| `set-admin-active <username> --on\|--off` | Turn an admin user off (their sessions end) or back on |
| `reset-admin-totp <username>` | Remove an admin user's two-factor device after a lost phone. Audited with source `cli` |
| `create-admin-role <name> [--perm <codename>]...` | (`admin-staff`) Create a staff role with these permissions. Unknown codenames are refused. Re-running it is a no-op |
| `grant-admin-role <username> <role>` / `revoke-admin-role <username> <role>` | (`admin-staff`) Add an admin user to a role or take them out. `create-admin --role <name>` does the same at creation |
| `list-admin-roles [--user <username>]` | (`admin-staff`) Print each role and its permissions, or one user's roles |
| `about` / `version` / `--version` | Build and version information |
| `docs` | Open the documentation |

### Users and access **T**

| Verb | What it does |
|---|---|
| `create-superuser <slug> <username>` / `set-superuser <slug> <username> [--on\|--off]` | Create a superuser, or promote an existing user. `--off` demotes the user; `--on` is the default. |
| `create-user` / `create-operator` | Create a tenant user or an operator |
| `reset-password` / `change-password` | Tenant-user password recovery. `change-password` takes the current password from `--current-stdin` or `RUSTANGO_CURRENT_PASSWORD` off a terminal; `--current` in argv warns |
| `set-password-link <slug> <username>` | Print a single-use link for the user to set their own password |
| `reset-operator-password` / `change-operator-password` | Operator password recovery; `change-operator-password` reads the current password like `change-password` |
| `set-operator-active` | Enable or disable an operator |
| `reset-operator-totp <username>` | Remove an operator's two-factor device after a lost phone. Audited on the registry with source `cli` |
| `create-role` / `adopt-role` / `assign-role` / `revoke-role` / `list-roles` | Roles |
| `grant-perm` / `revoke-perm` | Permissions by codename |
| `clear-builtin-grants [<slug>]` | Under `GrantSource::replace`, empty the framework grant tables of a tenant (no slug on a single database) |
| `seed-permissions [--slug <s>]` | Add missing permission and content-type rows to each tenant; safe to run again |
| `create-api-key` | Issue an API key |
| `revoke-passkey <slug> <username> [--credential <id>]` | Delete one of a tenant user's passkeys, or all of them (`passkey` feature) |
| `reset-user-totp <slug> <username>` | Remove a tenant user's two-factor device after a lost phone and end their sessions (`totp` feature). Audited with source `cli` |

### Tenants **T**

| Verb | What it does |
|---|---|
| `create-tenant` / `edit-tenant` / `list-tenants` | Provision, edit, list |
| `check-tenants` / `repair-tenant <slug> [--storage-mode <m>] [--backend <b>]` | List registry rows whose storage mode or backend cannot be read / rewrite one of those values (moves no data) |
| `drop-tenant` / `purge-tenant` | Deactivate (reversible) / destroy (not) |
| `migrate-tenants` / `migrate-registry` | Engine v1: apply migrations across tenants, or to the registry. On engine v2, `dbmigrate apply` does both |
| `migrate-tenant-storage <slug> --to schema\|database [--database-url <s>] [--schema-name <s>] [--allow-extension <name>]... [--drain-secs <n>] [--dry-run]` | Move a tenant between storage modes. Postgres only. See [`migrate-tenant-storage`](#migrate-tenant-storage). |
| `add-host` / `remove-host` / `list-hosts` / `set-host-enabled` | Host routing |
| `add-db-server` / `edit-db-server` / `list-db-servers` / `test-db-server` / `remove-db-server` | Saved database servers |
| `test-tenant-connection` | Verify a tenant's database is reachable |
| `reseal-tenant-secrets [--apply]` | Re-seal stored tenant URLs, server passwords, operator TOTP, SSO secrets and `Cast<EncryptedString>` columns with the current `RUSTANGO_SECRET_KEY`; a dry run without `--apply` |
| `prewarm-pools` | Open tenant pools ahead of first request |
| `ensure-tenant-roles [--tenant <slug>] [--check \| --adopt \| --rotate \| --rotate-generation \| --discard-old]` | Each tenant's own login: create, check, adopt or rotate it |
| `run-server` / `runserver` | Run the multi-tenant server |
| `run-workers` | Run the job queues and the scheduler without an HTTP server |
| `init` / `init-tenancy` / `wizard` / `menu` / `actions` | Setup and interactive entry points |

**First admin.** `create-tenant <slug> … --admin-email <e> [--admin-username <u>]`
creates a superuser after the migrations, before the tenant goes live; if that
fails, the run rolls back. The admin gets no password. The verb prints a
set-password link once: it works once, expires in 72 hours, and only on this
tenant. Give it to the admin. It is signed with the server's tenant session key
(`RUSTANGO_SESSION_SECRET`, or the dev key file), so run the CLI with the same
key as the server. Off the prod tier, a missing `./var/.rustango_tenant_session.key`
is created the way the server creates it, so this works before the first server
run. `set-password-link <slug> <username>` prints a fresh one.

### Audit **T**

| Verb | What it does |
|---|---|
| `audit-log` | Read the audit trail |
| `audit-cleanup` | Trim it |
| `sso-deactivate-idle` | Switch off idle SSO-made users in every tenant |

### MCP **T**

Documented in full in [the MCP guide](mcp.md).

| Verb | What it does |
|---|---|
| `create-agent` / `list-agents` / `rotate-agent-secret` | Agents |
| `create-skill` / `update-skill` / `list-skills` / `grant-skill` / `revoke-skill` | Skills |
| `map-skill-permission` / `unmap-skill-permission` | Bind a skill to a permission |
| `create-user-key` / `list-user-keys` / `revoke-user-key` | Per-user MCP credentials |
| `list-runs` / `show-run` | Run history |

---

## Migrations

> **Engine v1.** This section covers the engine v1 verbs (MariaDB projects and projects not yet switched).
> A project from `cargo rustango new` runs on engine v2: see [`manage dbmigrate`](migrations-v2.md).

### `makemigrations [name]`

Generates a migration file from changes to your models. It compares your
registered models against the last saved schema snapshot in `migrations/`
and writes a new JSON file with whatever changed.

```bash
cargo run -- makemigrations                          # auto-name (e.g. 0004_add_slug_to_posts)
cargo run -- makemigrations rename_status_to_state   # custom suffix
```

**Auto-detected changes:**
- `CreateTable` / `DropTable`
- `AddColumn` / `DropColumn`
- `AlterColumnType` / `AlterColumnNullable` / `AlterColumnDefault` / `AlterColumnMaxLength`
- `AlterColumnUnique`
- `CreateIndex` / `DropIndex`
- `AddCheckConstraint` / `DropCheckConstraint`
- `CreateM2MTable` / `DropM2MTable`

**NOT auto-detected** (rename vs drop+add is ambiguous):
- `RenameTable`, `RenameColumn` — use `--empty` and edit the JSON. One
  exception: a changed M2M `src_col` / `dst_col` with the same `through` is
  written as `RenameColumn`, so the junction keeps its rows.

A column dropped beside a new column of the same type on one table looks like
a renamed field, and a drop + add would delete its data. `makemigrations`
refuses it and names the columns; write the `RenameColumn` as below, or pass
`--drop-and-add` to drop and add on purpose. A table dropped beside a new table
with the same columns (a changed `table =`) is refused the same way; write a
`RenameTable` instead. Every other `DropColumn` or `DropTable` prints a warning
that its data goes.

### `makemigrations --app <app>`

Scopes the migration to a single app. It writes to that app's own
`<project_root>/<app>/migrations/` directory and only looks at models
belonging to that app.

```bash
cargo run -- makemigrations --app blog
cargo run -- makemigrations --app blog backfill_slugs
```

### `makemigrations --scope <registry|tenant>`

Multi-tenant only. Writes a single migration for just the models in one
scope — those whose `#[rustango(scope = "...")]` attribute matches.
("Registry" tables are shared across all tenants; "tenant" tables live
per tenant.) Without this flag, a plain `makemigrations` in a tenancy
project automatically splits the changes into TWO files — one for
registry models, one for tenant models — so shared framework tables
(`Org`, `Operator`) don't leak into the per-tenant migrations that
`migrate-tenants` runs.

```bash
cargo run -- makemigrations                       # tenancy: writes 0NN_<auto>.json (registry) + 0MM_<auto>.json (tenant) as needed
cargo run -- makemigrations --scope tenant        # explicit single-scope diff
cargo run -- makemigrations --scope registry      # explicit single-scope diff
```

Why the split matters: before v0.24.2, a plain `makemigrations` on a
tenancy project bundled operations on `rustango_operators` (a registry
table) into a tenant migration. When `migrate-tenants` ran that file,
`rustango_operators` resolved via `search_path` to the registry copy
and clashed with the constraint already there.

### `makemigrations --empty <name>`

Creates a blank migration (no `forward` operations) for you to fill in
by hand. Use it when you need to write data operations or rename
operations the auto-detector can't generate. Edit the resulting JSON
yourself.

```bash
cargo run -- makemigrations --empty rename_status_to_state
# Then edit migrations/0005_rename_status_to_state.json:
#   "forward": [
#     {"schema": {"RenameColumn": {"table": "posts", "old_column": "status", "new_column": "state"}}}
#   ]
```

### `makemigrations --merge`

Fixes a migration history that has split into two branches.
This happens when two people each run `makemigrations` on their own
feature branch, so both new files point at the same parent. After both branches merge, the
history has two "leaves" (end points), and `makemigrations` refuses to
run until they are merged.

`--merge` detects this and writes an empty `NNNN_merge.json` whose parent
points at the last leaf alphabetically and whose `merges` names the
others, reuniting the history into one chain. Its schema snapshot joins
the branches' snapshots, so model edits not yet migrated still show up
in the next `makemigrations`.

```bash
cargo run -- makemigrations --merge
# wrote migrations/0004_merge.json
#     merge node — empty `forward`, anchors the chain after divergent leaves
```

- **Already a single chain** → prints `no merge needed` and exits
  cleanly. Safe to run on a healthy history.
- **Genuinely separate histories** (not a branch collision) → errors
  out instead of inventing a parent.
- **Cannot be combined** with `--empty`, `--app`, `--scope`, or a
  positional name.

### `migrate`

Applies all pending migrations to the database, in order. This is the command you run after `makemigrations`
to actually change your schema.

```bash
cargo run -- migrate
cargo run -- migrate --dry-run                       # print SQL without writing
```

Each file runs inside a transaction by default, so a failure rolls the
whole file back. Set `"atomic": false` in the JSON to opt out — you need
that for statements like `CREATE INDEX CONCURRENTLY` that can't run in a
transaction.

A statement waits at most `[migrate] table_lock_timeout_secs` (5 s) for a lock
another session holds, then the migration fails with `MigrateError::TableLocked`.
`--table-lock-timeout <secs>` overrides it for one run of any verb that migrates,
`runserver` included. See [Lock timeout](migrations.md#lock-timeout).

In **tenancy mode** (`Cli::tenancy()`), `migrate` is scope-aware: it
first applies registry migrations to the shared registry database, then
applies tenant migrations across every active tenant. For finer control,
use [`migrate-registry`](#migrate-registry) /
[`migrate-tenants`](#migrate-tenants). All three also apply the `<app>/migrations/` folders beside
`migrations/`, as the server does at boot.

### `migrate <target>`

Migrates to a specific point in the history, forward or backward. Name a
migration to move to it; the special target `zero` undoes everything.

```bash
cargo run -- migrate 0003_add_slug      # forward to 0003
cargo run -- migrate 0001_initial       # roll back to 0001 (unapply 0002+)
cargo run -- migrate zero               # unapply EVERY migration
```

A target that an applied squash replaced is refused: moving to it would undo
the squash and its rows. Target the squash or a migration outside it. Rolling
back refuses a migration the ledger has not applied.

### `migrate --squash`

> **Single-database only.** The tenancy `migrate` (`Cli::tenancy()`) refuses
> `--squash`.

Collapses every **pending** (un-applied) migration into one freshly
generated diff — the dev-iteration escape hatch for when a stack of
half-finished migrations is easier to regenerate than to fix. It refuses
to touch anything already applied.

```bash
cargo run -- migrate --squash
```

The regenerated file records the names it collapsed in its `replaces`
list. That matters the moment another database is involved: your
colleague's checkout, staging, or CI may already have applied some of the
files you just deleted. Without `replaces` the new file's `CREATE TABLE`
would collide there; with it, the runner **reconciles** instead (see
below).

### Squash reconciliation

A squash recreates the end state of the migrations it replaces, so what
the runner should do depends entirely on what the target database already
contains. It decides automatically:

| database state | what happens |
|---|---|
| fresh — no history, no tables | the squash runs for real |
| every replaced migration is in the ledger | recorded, predecessors tombstoned, **no DDL** |
| tables exist but the ledger has no history | recorded, **no DDL** (adopts the existing tables) |
| only *some* replaced rows / tables present | **refused**, naming what's missing |

The partial case is deliberately a hard error: no automatic choice is
safe there, so the runner stops and tells you what it found instead of
guessing. Resolve it with `migrate --fake` (below).

Migrations superseded by an applied squash are treated as applied, so you
can leave the old files on disk for a release or two — deployments that
never ran them still migrate forward correctly.

Ordinary (non-squash) migrations are unaffected: a plain migration whose
table already exists still fails loudly, because that is a real conflict
rather than a known-equivalent history.

### `migrate --fake <name>`

`--all-tenants` needs a tenancy project (`Cli::tenancy()`); `--fake` and
`--system` work on a single database too.

Stamps a migration as applied **without running its SQL** — the operator
escape hatch when the database is already in the target state but the
ledger doesn't know it (a DB set up out-of-band, a dropped ledger table, a
partially-succeeded migration, a refused partial squash). Repeat the flag
to repair several rows at once.

```bash
cargo run -- migrate --fake 0004_add_indexes
cargo run -- migrate --fake 0004_add_indexes --system        # framework's own chain
cargo run -- migrate --fake 0004_add_indexes --all-tenants   # every active tenant
```

The name is validated against the migration directory first, so a typo
can't land a bogus row. Stamping is idempotent.

`--system` targets the framework's own migration chain
(`system/migrations/`, recorded in `__rustango_system_migrations__`)
rather than your project's. `--all-tenants` fans the stamp out across
every active tenant, reporting each one and continuing past failures —
the framework's tables live per tenant, so repairing them is a per-tenant
job.

### `downgrade [N | <target>]`

`<target>` works in a tenancy project only; the single-database `downgrade`
takes a step count.

Rolls back the last N applied migrations (default 1). Each migration must be reversible: schema changes
reverse automatically, but data operations need a `reverse_sql` defined
or the rollback fails.

```bash
cargo run -- downgrade                  # one step
cargo run -- downgrade 3                # three steps
```

In a tenancy project `downgrade` rolls back registry-scoped migrations.
Tenant-scoped ones live in each tenant's ledger:

```bash
cargo run -- downgrade --tenant acme    # one tenant
cargo run -- downgrade 2 --all-tenants  # every active tenant, two steps each
```

Tenants can sit at different versions. `--all-tenants` prints each
tenant's plan and changes nothing; add `--yes` to run it. Name a
migration instead of N to roll back everything applied after it:

```bash
cargo run -- downgrade 0001_initial --all-tenants        # the plan
cargo run -- downgrade 0001_initial --all-tenants --yes  # run it
```

`--plan` prints the rollback's SQL, with each logical schema's physical
name, and runs nothing:

```bash
cargo run -- downgrade 2 --plan                 # single database
cargo run -- downgrade 2 --tenant acme --plan   # one tenant
```

### `showmigrations` / `status`

Lists every migration and whether it's been applied. `[X]` means
applied, `[ ]` means still pending.

```bash
cargo run -- showmigrations
cargo run -- status                     # alias
```

Output:

```
Migrations in ./migrations:
  [X] 0001_initial
  [X] 0002_add_status
  [ ] 0003_add_slug
System migrations in ./system/migrations:
  [X] 0001_create_rustango_audit_log_and_rustango_content_types
```

A row superseded by an applied squash shows `[X] <name> (replaced by a squash)`.

---

## Data migrations

> **Engine v1.** `add-data-op` writes engine v1 files. On engine v2, a data change is a `data_sql` op or a
> [Rust data step](migrations-v2-data-steps.md).

### `add-data-op`

Adds a raw-SQL data step to a migration without editing JSON by hand.
Reach for this when you need to transform existing rows — backfill a
column, clean up data — as part of a migration. The SQL runs as one step
of the migration, and the command writes the JSON for you.

```bash
# New migration with up + down
cargo run -- add-data-op \
    --sql "UPDATE posts SET slug = lower(title)" \
    --reverse-sql "UPDATE posts SET slug = NULL" \
    --name backfill_post_slugs

# Append to an existing migration
cargo run -- add-data-op \
    --to 0003_add_slug \
    --sql "UPDATE posts SET slug = id::text"

# Irreversible (no rollback)
cargo run -- add-data-op \
    --sql "DELETE FROM legacy_data" \
    --name purge_legacy
```

| Flag | Required | Description |
|---|:-:|---|
| `--sql <SQL>` | yes | Forward SQL to run on `migrate` |
| `--reverse-sql <SQL>` | no | Rollback SQL on `unapply`; omit for irreversible |
| `--name <name>` | no | New-migration name suffix; defaults to `data_op` |
| `--to <migration>` | no | Append to an existing migration instead of creating one |

Leave off `--reverse-sql` and the step is marked `reversible: false` —
any attempt to roll it back fails immediately.

---

## Project / app scaffolders

### `cargo rustango new <name>` *(separate binary)*

Creates a brand-new **Rustango** project. This is a
separate tool, so install it first with `cargo install cargo-rustango`.
Pick from three templates:

```bash
cargo rustango new myblog                          # default = fullstack (ORM + admin)
cargo rustango new myapi --template api            # JSON-only, no admin
cargo rustango new shop --template tenant          # multi-tenancy
```

Writes:

```
<name>/
  Cargo.toml
  .env.example
  .gitignore
  rust-toolchain.toml
  docker-compose.yml
  Dockerfile                                (deploy image — multi-stage, release, non-root)
  Dockerfile.dev                            (cargo-watch image docker-compose.yml builds)
  .dockerignore
  README.md
  config/default.toml                       (shared knobs)
  config/{dev,staging,prod}_settings.toml   (per-tier overrides)
  migrations/                               (your app's migrations)
  system/migrations/                        (engine v1 only: framework tables, generated — commit them)
  src/{lib,main,models,views,urls}.rs
```

The `config/` tier is the settings source: `default.toml` holds what every
environment shares and one `<env>_settings.toml` overrides it, selected at
runtime by **`RUSTANGO_ENV`** (default `dev`), so a fresh `cargo run` works with
no TOML edits. Between them they carry `[database]` pool tuning, `[admin]`,
`[mcp]` and the `secure_cookies` policy — and they are what
[`check --deploy`](#check---deploy)'s settings audit reads. See
[Scaffolding](scaffolding.md) for the per-tier contents.

Every template ships an **empty** `system/migrations/` folder. On engine v2
it stays empty: the framework's own tables ship in rustango, and the image
does not copy the folder. On engine v1 (MariaDB) the framework's tables
(`rustango_orgs`, `rustango_users`, roles/permissions, …) are generated into
it from the compiled models on the first `cargo run -- migrate`; commit them.
See [`migrate`](#migrate) / [`migrate-registry`](#migrate-registry).

### `startapp <name> [flags]`

Creates a new app (a feature module) under `src/<name>/`. Use it to keep
models, views, and URLs for one part of your project grouped together.

```bash
cargo run -- startapp blog
cargo run -- startapp shop --with-manage-bin             # also writes src/bin/manage.rs
cargo run -- startapp shop --into apps                   # write under src/apps/shop/ instead
```

Creates:

```
src/<name>/
  mod.rs
  models.rs      (a starter model named after the app)
  views.rs
  urls.rs
  tests.rs
```

Safe to re-run — existing files are left alone. It also registers the
module: `pub mod <name>;` in `src/lib.rs` (or `mod <name>;` in
`src/main.rs` when there is no `lib.rs`), plus a
`.merge(crate::<name>::urls::api())` line in the `api()` aggregator of
`src/urls.rs`. When it cannot patch a file, it prints the line to add.

---

## File generators (`make:*`)

These create starter files for common building blocks. Each
generator writes to `src/<snake_name>.rs` (or `tests/<snake_name>.rs`
for `make:test`) and:

- Checks the name is valid (PascalCase, letters/digits/underscore) — these
  generators emit a **type**, so the name is a type name. `make:test` is the
  exception: it emits a file of test functions, so it takes any Rust
  identifier and `make:test post_smoke` works as shown below.
- Converts it to snake_case for the filename (`PostViewSet` →
  `post_view_set.rs`).
- Won't overwrite an existing file.
- Adds `pub mod X;` to `src/lib.rs` (`mod X;` to `src/main.rs` when there is no
  `lib.rs`). `make:viewset` and `make:serializer` do so only when the model is
  already compiled in; otherwise they print the line, because the file would not
  compile yet.

### `make:viewset <Name> [--model <Model>] [--tenant | --no-tenant] [--crate <path>]`

Generates a full REST endpoint for a model — list, create, retrieve, update, delete.

**Two templates, chosen for you.** The single-pool `#[derive(ViewSet)]` captures
one pool at mount time, which is wrong for a tenancy project, so the generator
picks between two shapes. Resolution order: `--no-tenant` wins, then `--tenant`,
then **auto-detection** — `tenancy` in the `rustango` dep's feature list in
`Cargo.toml` — and otherwise the pool template. When auto-detection picks tenant
mode it says so on stdout and names `--no-tenant` as the override.

```bash
cargo run -- make:viewset PostViewSet --model Post
cargo run -- make:viewset PostViewSet --model Post --no-tenant   # force pool shape
```

Pool template — generated `src/post_view_set.rs`:

```rust
#[derive(ViewSet)]
#[viewset(model = Post, fields = "id, title, body", filter_fields = "", search_fields = "", page_size = 20, read_only)]
pub struct PostViewSet;
```

`fields` lists the model's fields. Secrets (a sealed field, `#[rustango(secret)]`, or a
name like `password_hash` or `api_token`) are left out, and the command names them. If the
model is not compiled in yet, the list holds only `id`.

It starts `read_only`. To serve writes, guard them first: with `tenancy`, add
`permissions(create = "...", ...)` behind an auth layer and drop `read_only`; on
a single-database app, put your own auth layer in front and swap `read_only` for
`allow_anonymous` (codenames there refuse to mount); [Getting started, Step 14](getting-started.md#step-14-add-sign-up-login-and-jwt-authentication)
shows such a layer. `--model Post` finds
`Post` in `src/models.rs` or an app's `models.rs` and imports it from there;
`--model blog::models::Post` names the path outright.

The command mounts it for you in `src/main.rs`, before `.with_health()`:
`.nest_with("/api", |pool| myapp::post_view_set::PostViewSet::router("/posts", pool))`. The path is the model's table (here `posts`); the model's snake name if it isn't compiled in yet. **From then on anyone can read these
fields**, so remove what should stay private. If `main.rs` already nests `/api`, or has no
`.with_health()` line, nothing is changed and you add the line yourself: nest `/api` once
and merge more ViewSets in the same closure.

Tenant template — **not a derive**. It emits a `pub fn router() -> Router<()>`
built from `ViewSet::for_model(Post::SCHEMA, &["id", "title", "body"])`, with
`.permissions_for_model::<Post>()` on and the rest of the builder chain
(`filter_fields` / `search_fields` / `ordering` / `ordering_fields` /
`page_size` / `read_only`) stubbed out as commented lines, ending in
`.tenant_router("/api/posts")`. The connection is resolved per request
through the `Tenant` extractor rather than captured once at mount time, so one
`router()` serves every tenant.

The command adds the mount to `src/urls.rs`: `.merge(crate::post_view_set::router())` — **not** the
`PostViewSet::router(path, pool)` line above.

`--crate <path>` renames the framework crate in the generated `use` lines, for
projects that import `rustango` under a different name.

### `make:views <Model> [--tenant | --no-tenant] [--crate <path>]`

Generates five HTML pages for a model: a list, a detail page, and the forms to
create, edit and delete a row. Think of it as `make:viewset` for people instead
of programs.

```bash
cargo run -- make:views Post
cargo run -- make:views blog::models::Post   # two models are named Post
```

It writes:

| File | What is in it |
|---|---|
| `src/post_views.rs` | The five [views](html-views.md) and their names: `post-list`, `post-detail`, `post-create`, `post-update`, `post-delete` |
| `templates/posts_list.html`, `posts_detail.html`, `posts_form.html`, `posts_confirm_delete.html` | One template per page; both forms share one |
| `templates/views_base.html` | The layout around them. All models share it, so a second run keeps yours |

It also adds the module to `src/lib.rs`, mounts the pages at `/posts` (the table
of the model), and adds `COPY templates /app/templates` to the `Dockerfile`. Then
it prints what it did. When it finds no place for a line, it prints the line, and
you add it.

**Who gets in.** Pages that write are never open to everybody:

| Project | Read | Create, edit, delete |
|---|---|---|
| One database (`fullstack`) | Everybody | A superuser who is signed in to the admin |
| Tenants (`tenant`) | A signed-in user with `posts.view` | A signed-in user with `posts.add`, `posts.change` or `posts.delete` |

A visitor without a login goes to the login page first. The mode comes from
`Cargo.toml`, as for `make:viewset`; `--tenant` and `--no-tenant` override it.

**Which fields.** Secrets are left out of every page, and the command names them.
The forms ask for the fields a user can set, so not for `created_at` or a
generated column. The three lists at the top of the file (`LISTED`, `SHOWN`,
`EDITABLE`) are yours to change.

**How they look.** The pages use the theme of the admin, so they look good from
the start. The texts go through [`translate`](i18n.md#translating-in-templates-tera).
Without a catalog you see the English text.

It refuses, and writes nothing, when:

- the model is not compiled in, or has no single primary key, or a secret one;
- one of the files is there already;
- a route name such as `post-list` is taken;
- the project cannot serve HTML. The `api` template has no templates and no
  login: use `make:viewset` there, or start with `--template fullstack`.

### `make:serializer <Name> [--model <Model>]`

Generates a `#[derive(Serializer)]` struct — controls how a model is
converted to and from JSON.

```bash
cargo run -- make:serializer PostSerializer --model Post
```

### `make:form <Name>`

Generates a `#[derive(Form)]` struct for validating and processing form
input.

```bash
cargo run -- make:form ContactForm
```

### `make:job <Name>`

Generates a `jobs::Job` — a payload struct plus the trait impl, with
`NAME`, `MAX_ATTEMPTS` and `async fn run(&self)`. This is work you
enqueue from a handler and a worker executes later.

`run` receives **only the payload**: no pool, no tenant, no request
context. Carry what the job needs in its fields.

```bash
cargo run -- make:job SendReceipt
```

For work that runs on a timer rather than from a queue, see
`make:scheduled`.

### `make:scheduled <Name>`

Generates a fixed-interval task for `scheduler::Scheduler` — the shape
`make:job` used to emit before it scaffolded an actual job.

```bash
cargo run -- make:scheduled NightlySweep
```

Start it from a worker binary (`make:worker`): `main.rs` has no pool, and
code before `Cli::run()` would run for every CLI verb.

### `make:worker <Name>`

Generates a standalone worker binary for `src/bin/` — a process that
drains the job queue and serves no HTTP. Run it beside the web process,
or as its own container.

The shape is short and easy to get wrong in a way that only appears in
production: a worker that awaits `tokio::signal::ctrl_c()` handles
SIGINT but **not** SIGTERM, which is what `docker stop`, Kubernetes and
systemd send. The drain then never runs, the container is killed after
its grace period, and in-flight jobs are lost with nothing logged. The
generated worker awaits `server::shutdown::shutdown_signal()`, which takes both.

It also keeps a [run history](jobs.md#run-history-when-did-it-run-and-how-long): when each job
started, when it finished and how it went. Remove the `.run_history(..)` line if you do not want it.

```bash
cargo run -- make:worker JobsWorker
```

It takes the database from the environment or `.env` and does not read `config/*.toml`. To use the settings and jobs
of `main.rs`, add `Cli::jobs` there and run `run-workers`. A tenancy project keeps a queue per tenant, so
`make:worker` is refused there: use `Cli::tenant_jobs` and `run-workers`.

### `make:notification <Name>`

Generates a notification struct that builds an email.

```bash
cargo run -- make:notification WelcomeEmail
```

### `make:middleware <Name>`

Generates a middleware function — code that runs before and after each
request (auth checks, logging, and so on). "axum" is the web framework
**Rustango** is built on, so the stub matches axum's middleware shape.

```bash
cargo run -- make:middleware AuditLog
```

### `make:test <Name>`

Generates an integration test in `tests/` that uses `TestClient` to
make requests against your app.

```bash
cargo run -- make:test post_smoke
```

---

## Database utilities

### `db:info`

Shows which database this build is configured to talk to, without
connecting. It prints the framework version, which database drivers
(`postgres`/`mysql`/`sqlite` Cargo features) are compiled in, the connection URL
with the password hidden, and the detected backend. Because it never
opens a connection, it's handy in CI or containers where the database
isn't up yet but you want to confirm the settings are right.

```bash
cargo run -- db:info
```

### `db:dump [--out <path>] [--data-only|--schema-only] [--no-owner]`

Backs up a **PostgreSQL** database by running `pg_dump` against your app's database; there is no MySQL or SQLite form, so use that database's own dump tool. By default the SQL goes to stdout (so you
can pipe it); pass `--out <path>` (`-o`) to write a file instead.
`--data-only` and `--schema-only` map straight to `pg_dump`'s flags, and
`--no-owner` drops the OWNER lines. You need `pg_dump` installed and on
your `PATH`.

```bash
cargo run -- db:dump > backups/before-migrate.sql    # stdout → file
cargo run -- db:dump --out backups/before-migrate.sql
```

The `running: pg_dump …` status line goes to **stderr**, so it stays out
of the redirect and out of a pipe. Older releases
sent it to stdout, which put it on the first line of the `.sql` file.

### `db:restore <path> [--clean --yes]`

Loads a dump file back into your PostgreSQL database — the counterpart to
`db:dump`. It runs the file through `psql` against your app's database with
`ON_ERROR_STOP=1` in one transaction, so it stops at the first error and
loads nothing. Add `--clean --yes` to wipe the existing schema first (it
prepends `DROP SCHEMA IF EXISTS public CASCADE; CREATE SCHEMA public;`) so
the restore lands on an empty database; a failed load rolls the drop back.
With `--clean` the dump must be a non-empty regular file, checked before
anything runs; a plain restore also reads a pipe. A tenancy project refuses
`--clean`, because `public` holds the registry. You need `psql` on your
`PATH`.

```bash
cargo run -- db:restore backups/before-migrate.sql
cargo run -- db:restore backups/before-migrate.sql --clean --yes
```

### `prune [--batch <N>]`

Deletes old rows you no longer need. Each model says which of its rows are old:

```rust
use rustango::orm::prunable::Prunable;
use rustango::query::QuerySet;

impl Prunable for Visit {
    fn prune_queryset() -> QuerySet<Self> {
        let month_ago = chrono::Utc::now() - chrono::Duration::days(30);
        Visit::objects().filter("seen_at__lt", month_ago)
    }
}
rustango::register_prunable!(Visit);
```

```bash
cargo run -- prune --pretend       # count only, delete nothing
cargo run -- prune --batch 5000    # delete 5000 rows at a time
```

```text
prune: deleted 12000 row(s):
  - visit: 12000 row(s)
```

Without `--batch`, each model is **one** `DELETE`. That is fine for small tables. On a big table it holds
its locks for a long time, and requests wait. `--batch 5000` is like carrying boxes in many small trips:
it deletes 5000 rows, commits, and takes the next 5000, in primary-key order, until no old row is left.

| Flag | What it does |
|---|---|
| `--model <table>` | Only this table. Can repeat |
| `--except <table>` | Not this table. Can repeat; beats `--model` |
| `--batch <N>` | At most N rows per `DELETE`, from 1. Default: all in one |
| `--pretend` | Count the rows, delete nothing |
| `--tenant <slug>` / `--registry` **T** | One tenant, or only the registry |

Good to know:

- A `--model` or `--except` table that no prunable model has is refused, and nothing is deleted.
- `prune_queryset` is asked once per run, so rows that get old meanwhile wait for the next run.
  Its own `order_by` and `limit` hold for the whole run, not for each batch.
- Ctrl-C or SIGTERM stops a batched run after the running batch. It prints how much it deleted and exits
  with an error. What is deleted stays deleted; run it again for the rest.
- An error (such as a row another table still points at) stops the run and tells how many rows went before.
- Batches need a model with one primary-key column. On a composite key `--batch` is an error.
- An [audited](admin.md) model writes one audit row per deleted row, also in batches.

From code, for example in a nightly job:

```rust
use rustango::orm::prunable::{prune_all, PruneOptions};
use std::num::NonZeroU32;

let opts = PruneOptions::default().with_batch(NonZeroU32::new(5000));
let reports = prune_all(&pool, &opts).await?;
```

`prune_each_batch` does the same and calls you after each batch, so you can log it or stop in time.
With many tenants, see [scheduled sweeps](jobs.md#scheduled-sweeps-under-multi-tenancy).

---

## System commands

### `version` / `--version`

Prints the **Rustango** framework version.

```bash
$ cargo run -- version
rustango 0.99.6
```

### `about`

Prints a snapshot of your environment: framework version, registered
models and apps, whether the database is reachable, and key environment
variables. Drop this into support tickets when something's wrong.

```bash
$ cargo run -- about
rustango
  version:        0.99.6
  models:         3 registered
  apps:           1 (blog)
  RUSTANGO_ENV:   local
  database:       postgres://***@localhost:5433/myblog
  db_connect:     ok
```

### `check [--deploy]`

Runs health checks on your project. Add `--deploy` for the stricter
production-readiness checks.

**Always-on checks:**
- ≥ 1 model registered via `inventory`
- DB reachable (`SELECT 1`)
- Models registered but **no** migrations on disk (it does not compare counts — an existing `migrations/` directory is reported as info, whatever the number)
- Migrations the ledger has not applied. In a tenancy project: registry-scoped files against the registry, tenant-scoped ones against each active tenant's ledger (the tenants behind are named, ten in full), `<app>/migrations/` folders included. Eight tenants are read at once, each for at most 5 s; a slower one is reported as unreadable. `check --no-tenants` skips the tenant ledgers. The framework's `system/migrations/` steps are compared with the system ledger too (in tenancy, the registry-scoped ones against the registry)

**With `--deploy`:**
- `RUSTANGO_ENV` is `prod` or `production`
- Tenancy: no `[tenancy]` pool cap is smaller than the number of active tenants ([Tenant-pool tuning](#tenant-pool-tuning))
- `RUSTANGO_SESSION_SECRET` set and decoding to a ≥ 32-byte key, the same check the runtime applies (the HMAC key for
  cookies + JWTs; `SECRET_KEY` is never read by the framework)
- A database address set: `DB_HOST` + `DB_USER` + `DB_NAME`, or `DATABASE_URL`. A warning when both are, naming the one in use
- `RUSTANGO_APEX_DOMAIN` set — the warning fires for **every** project when unset or `localhost`, and says so; single-tenant projects can ignore it
- Tenancy: the registry database is PostgreSQL (warning — other databases need a database per tenant)
- The database address pointing at `localhost` / `127.0.0.1` (warning — usually a managed hostname in production)
- `RUSTANGO_BIND`, or `[server] bind` when it is unset, on a loopback address such as `127.0.0.1` or `[::1]` (warning — it won't accept external traffic)
- With `[server] runtime = "per-core"`: the database pool is big enough to split between the CPU cores of this machine ([Switch and switch back](speed-tuning.md#switch-and-switch-back))
- A settings-tier audit over your TOML, flagging dev defaults left in a prod tier (needs the `config` feature)
- `Meta.required_db_vendor` / `required_db_features` on every registered model, checked against the dialect you are actually connected to

```bash
$ cargo run -- check --deploy
running rustango system check (deploy mode)...
  [info]    3 models registered via inventory
  [info]    database reachable
  [info]    4 migration(s) on disk
  [info]    RUSTANGO_ENV is set to a production value
  [info]    RUSTANGO_SESSION_SECRET decodes to a valid ≥32-byte key
  [info]    database address set
  [info]    RUSTANGO_APEX_DOMAIN set to a non-localhost value
all checks passed
```

Exits non-zero if any error-level check fails. Warnings alone don't
cause a failure.

`check --settings` needs no database. It prints every settings key with
where its value comes from (a bare env var, `RUSTANGO__SECTION__KEY`, a
settings file, or the default), the value unless it is a secret, keys
nothing reads, and a missing or invalid database address. It reads `config/`
for the `RUSTANGO_ENV` tier, which can differ from the settings the app
passes to `with_settings`.

`check --templates` needs no database either. It loads the built-in
templates and every file under `templates/` (and the `[errors] templates`
dir), or each `--dir <path>` you name, the way `html_tera_from_glob` does.
Each syntax error and unknown filter, function, test or included template
is printed with its file and line, and the command exits non-zero, so it
fits a CI step. It knows rustango's filters, the i18n `translate` tags, `asset_url` /
`asset_integrity`, and the ones you register with
`register_template_filter!` / `register_template_function!`; one you add
with `tera.register_filter` by hand is reported as unknown.

```bash
cargo run -- check --templates --dir templates --dir email_templates
```

### `docs`

Opens the **Rustango** docs (<https://docs.rs/rustango>) in your browser. It
always prints the URL too, so it still works on a headless server.

```bash
cargo run -- docs
```

### `--help` / `help`

Lists every command with a one-line description. In tenancy mode, the
multi-tenant commands listed below are added too.

---

## Tenancy commands

These commands exist only in multi-tenant projects (one app serving many
isolated customers/orgs). They show up only when the project is built
with `features = ["tenancy"]` AND `Cli::new()` is chained with
`.tenancy()`.

Everything the operator console can do, these can do too — so an action
can run in a deploy hook, a cron, or on a box where nobody can open a
browser.

### `menu` / `actions`

There are more than forty tenancy verbs. `--help` tells you they exist;
the menu helps you run one you have never run before.

```bash
cargo run -- menu
```

```text
  rustango manage — pick an action

  TENANTS
     1) list-tenants             every tenant in the registry
     2) create-tenant            provision a new tenant
     3) edit-tenant              change routing and display config
     …
  HOSTNAMES
     7) list-hosts               every hostname a tenant answers on
     …
     q  quit
     ?  every other verb: cargo run -- --help
```

Pick a number (or type the verb) and it asks only for what that verb
will not ask for itself, echoes the command line it is about to run,
runs it, and comes back for the next action. It re-enters the same
dispatcher the flags go through, so it cannot drift from them.

Related but different: [`wizard`](#wizard--init) is a one-time setup
walk-through; `menu` is the standing list of what you can do afterwards.

### `wizard` / `init`

Walks a fresh project from "I just scaffolded this" to a working tenant,
an operator, and a tenant superuser. Every step is opt-in — press `n` to
skip one. Passwords are not shown while you type. If the two entries differ, it
asks again. A script can pipe its answers in, one per line, the password too.

```bash
cargo run -- wizard
```

### `init-tenancy`

**No-op — retained for compatibility.** The framework no longer ships
hand-built bootstrap migrations. On engine v2 its own tables (`rustango_orgs`,
`rustango_operators`, `rustango_users`, roles/permissions, …) ship inside the
binary and `dbmigrate apply` runs them first. On engine v1 they are generated
into `system/migrations/` from the compiled models and applied by
[`migrate`](#migrate) / [`migrate-registry`](#migrate-registry).

```bash
cargo run -- init-tenancy   # does nothing now; kept so old scripts don't break
```

Older versions wrote `0001_rustango_*_initial.json` here; that hardcoded
flow is gone. **To provision, just run `cargo run -- dbmigrate apply`** (engine v1: `migrate`). A custom
user model declared on `rustango_users` flows through the same generated
`system/migrations/` — see
[Custom user model](#custom-user-model-extra-columns-on-rustango_users).

### `migrate-registry`

Engine v1 only; on engine v2, `dbmigrate apply` runs the registry chain first.
Applies only the registry migrations — the shared, cross-tenant tables.
The registry holds `rustango_orgs` and `rustango_operators` plus any
registry-scoped tables you define. Tenant tables are untouched.

```bash
cargo run -- migrate-registry
```

`--dry-run` shows the SQL that would run and changes nothing.

```bash
cargo run -- migrate-registry --dry-run
```

### `migrate-tenants`

Engine v1 only; on engine v2, `dbmigrate apply` migrates every tenant,
inactive ones too (`--active-only` leaves them out).
Applies tenant migrations to every active tenant, one after another.
Each tenant uses its own connection (its own schema or database), and if
one tenant fails, the rest still run — the command reports the outcome
per tenant at the end.

```bash
cargo run -- migrate-tenants
```

For the common case, plain `migrate` already does registry first, then
tenants — reach for `migrate-tenants` only when you need that step on
its own.

### `runserver` / `run-server`

Starts the multi-tenant web server. In a tenancy project this is the
same as bare `cargo run`; the named form exists so custom binaries that
parse their own arguments can still trigger it.

```bash
cargo run                        # implicit
cargo run -- runserver           # explicit
```

`--bind <addr>` beats `RUSTANGO_BIND` and `[server] bind`; `--no-scheduler` leaves the scheduler from `Cli::scheduler` off; in a tenancy project `--apex <domain>` beats `RUSTANGO_APEX_DOMAIN` and `[tenancy] apex_domain`. Any other flag is refused. The server logs the address it listens on at INFO.

On SIGTERM it stops accepting and gives open connections
`[server] shutdown_timeout_secs` (default 20) to finish, then closes the rest.
A `WsHub` WebSocket gets Close 1001 and an SSE stream wrapped in `Shutdown::cut`
ends; long-poll and other streams run to the deadline. Provisioning and migration runs
left `running` by a stopped process for over an hour are marked failed at the
next boot, and a webhook retry with the same `event_id` runs again.

`[migrate] boot` (`RUSTANGO__MIGRATE__BOOT`) or `Cli::migrate_on_boot(..)` says
what `runserver` does with migrations at boot:

| Mode | What boot does |
|---|---|
| `"migrate"` (default) | Applies pending migrations, then serves. |
| `"wait"` | Engine v2 only. Never migrates. Serves `/health` 200 and `/ready` 503 until the database, each configured database a `database` file targets, and under tenancy the registry and every tenant hold every migration of this binary, then opens. |
| `"off"` | Neither migrates nor waits. |

`[server] migrate_on_boot = false` still means `"off"`; setting both keys refuses
boot. Use `"wait"` when a Kubernetes Job or initContainer runs
`manage dbmigrate apply` and the app pods only wait for it.

An engine v2 project binds first: `/health` answers 200 and `/ready` and every
other route 503 with `Retry-After` until boot has migrated (or, in wait mode,
until another process has). A replica that finds another run holding the
migrate lock waits as long as the holder's heartbeat is fresh, and exits only
when it is older than `[migrate] boot_stale_after_secs` (120 s). The tenancy
server runs the fleet at boot the same way: the registry, then every tenant.
Boot refuses, and never falls back to engine v1, when the migrations dir is
missing while the database holds an engine v2 ledger, other app folders hold
v2 files, or `[migrate] engine = "v2"` says so. Boot creates no directory, so a
read-only image works.

An engine v1 single-database `runserver` applies pending migrations before it
binds, firing `pre_migrate` / `post_migrate` like `migrate`. It waits up to
`[server] migrate_lock_timeout_secs` (default 300) for another run's lock, then
exits. An engine v1 tenancy server never migrates on boot; run `migrate` yourself.

For a rolling deploy with several replicas, run `manage dbmigrate apply` (engine
v1: `migrate`) once as a pre-deploy job and start the pods with `"wait"` (or
`"off"`), so a pod never migrates while old pods still serve. [Deploying on
Kubernetes](deploying-kubernetes.md) has the Job, the probes and the rollout order.

#### Exit codes

Every `manage` command exits with one code per outcome
(`rustango::migrate::MigrateExit`). A generated `main` returns
`rustango::manage::exit_code(&*e)`; an older `main` that returns
`ExitCode::FAILURE` exits 1 for every error.

| Code | Meaning | What to do |
|---|---|---|
| 0 | Done, or `--help`. | Nothing. |
| 1 | Any other error, such as a tenant that does not exist. | Read the log. |
| 65 | Wrong arguments to any command, your own `ArgSpec` commands too. Or a migration is refused. | Fix the flags or files; a rerun changes nothing. |
| 69 | The migrate lock was lost, a wait for it timed out, or its holder hung. | Retry. |
| 75 | Stopped with work pending: SIGTERM, `--max-duration`, `max_batches_per_run`. | Run again; it resumes. |

A Job reads them in its `podFailurePolicy`: see [Deploying on Kubernetes](deploying-kubernetes.md#exit-codes).

### `run-workers`

Runs what `Cli::jobs` and `Cli::scheduler` (single database) or `Cli::tenant_jobs` (tenancy) register, with no
HTTP listener. It waits for migrations like `[migrate] boot = "wait"` (engine v2;
`"off"` skips the wait), never applies them, and stops on SIGTERM.
`--probe-addr <addr>` answers `/health` and `/ready` there, for Kubernetes. See [Jobs](jobs.md#run-workers-the-same-binary-no-http).

```bash
cargo run -- run-workers
```

### `create-tenant <slug | "Name"> [options]`

Sets up a new tenant (customer/org) and applies the tenant migrations to
it. The `<slug>` is its short identifier. Give a name instead, such as
`"Acme Corp"`, and the slug is made from it (`acme-corp`, or `acme-corp-2`
when taken); see [Create a tenant from its name](tenant-databases.md#7-create-a-tenant-from-its-name). **Not** safe to re-run: calling it
again on an existing slug is refused up front with ``tenant slug `<slug>`
already exists`` (`tenancy::provision::provision_tenant`), before anything else happens.

```bash
cargo run -- create-tenant acme --display-name "ACME Corp"
cargo run -- create-tenant beta --mode database --database-url postgres://...
cargo run -- create-tenant gamma --mode database --server main
cargo run -- create-tenant "Delta Labs"        # slug delta-labs, default server
```

| Flag | Description |
|---|---|
| `--display-name <name>` | Human-readable label shown in admin sidebars |
| `--slug <s>` | The slug, when the first argument is a name |
| `--mode schema \| database` | Storage mode (default for a slug: schema, or database when `--database-url` or `--server` is given; default for a name such as `"Acme Corp"`, and on MySQL and SQLite: database on the default saved server. With no server saved, a name on PostgreSQL gets a schema) |
| `--database-url <url>` | An existing database for the tenant |
| `--server <name>` | Create the database on this [saved server](#database-servers) instead |
| `--host-pattern <pattern>` | Override the host pattern used by `SubdomainResolver` |
| `--no-migrate` | Skip applying tenant-scoped migrations after provisioning |
| `--backend postgres \| mysql \| sqlite` | Must be the registry's backend, which is the default |
| `--schema-name <s>` | Override the generated schema name in schema mode |
| `--port <n>` | Port in the tenant's links; alone it routes nothing (see below) |
| `--path-prefix <s>` | Path prefix the tenant is reachable under, for routing |
| `--admin-email <e>` / `--admin-username <u>` | Create the tenant's first superuser (see **First admin** above) |
| `--resume` | Finish a tenant an earlier run left inactive because its migrations failed; give the same flags again, and the slug |

If the tenant's migrations fail, `create-tenant` exits non-zero and the
tenant stays inactive. Fix the migration, then rerun the same command
with `--resume`: it migrates and activates that tenant.

The same works when the process was killed. Its run counts as dead one hour
after its last step; until then `--resume` and an activation are refused and
say when to try again. To start over at once, use `purge-tenant`.
The registry admin and a REST API over `rustango_orgs` refuse to set `active`
on such a tenant too.

Each mode checks its rights before anything is made and, when one is
missing, names it and prints the statements that fix it: schema mode needs
the registry login's `CREATE` on the registry database, `--server` needs the
admin rights below, `--database-url` needs none. See
[Rights](tenant-databases.md#rights). With `[tenancy.schema_aliases]`,
`--database-url` also checks that the login can migrate each sibling, and
prints the `GRANT` for each one it may not use; see
[MySQL notes](tenant-databases.md#mysql-notes).

With `--server`, the server's admin rights are checked first, then a
database named exactly as the slug is created with its own login (password
derived from `RUSTANGO_TENANT_ROLE_SECRET`, granted that database only); SQLite creates `<dir>/<slug>.db`.
An existing database of that name is refused, never reused. The new login
must then sign in (a pg_hba rule or a shadowing MySQL account fails here). On
MySQL the database copies the registry's utf8mb4 collation. The tenant URL
is stored sealed and the database is recorded in `rustango_tenant_databases`.
If registering, migrating or activating fails, the new database, login and
tenant row are dropped again, so the same command can simply be re-run.
Should that drop fail, the inactive tenant and its record stay: a
resuming retry (webhook, `create_tenant_if_missing`) migrates it in place.
The record is written before the `CREATE`, so a run killed midway leaves
a database rustango can find: a retry after ten minutes drops it and
starts again, and refuses a database it cannot prove it made.

### `edit-tenant <slug> [options]`

Changes a tenant's routing and display config — the same fields the
operator console's edit page offers.

```bash
cargo run -- edit-tenant acme --host-pattern shop.example.com
cargo run -- edit-tenant acme --display-name "ACME Inc" --deactivate
cargo run -- edit-tenant acme --clear host-pattern
```

| Flag | Description |
|---|---|
| `--display-name <name>` | Human-readable label |
| `--host-pattern <host>` | Bare hostname the tenant answers on |
| `--path-prefix <path>` | One leading-slash segment, e.g. `/acme` |
| `--port <n>` | Port in the tenant's links |
| `--database-url <url>` | Rotate the tenant's connection URL |
| `--activate` / `--deactivate` | Put the tenant in or out of service |
| `--clear <field>` | Empty one of `host-pattern`, `path-prefix`, `port` |

**Only the fields you name are touched.** "Leave alone" and "clear it"
are different instructions, which is what `--clear` is for — it avoids
relying on `--host-pattern ""`, which some shells and CI runners eat.

Values are validated the way `create-tenant` validates them, so a host
pattern carrying a port, or a path prefix the resolver could never
produce, is refused rather than stored to silently never match.

A tenant needs a host or a path prefix. The built-in server does not route
by port, so an edit that leaves only a port is refused, and so is a
port-only create when no apex is set; with an apex, the create gets the
default host `<slug>.<apex>`. To route by port, build your own resolver
chain with `PortResolver` and serve your own router on one listener per
port (the server builder has no hook for it), then set
`RUSTANGO_TENANT_PORT_ROUTING=1`.

Rotating `--database-url` changes the stored URL. Every server switches
within 30 s, when its tenant cache refreshes; other edits leave warm
connections alone. A secret rotated behind the **same** reference (vault,
env var) changes nothing stored: restart the servers, or invalidate the
tenant's pool on each one.

### `test-tenant-connection <url> [flags]`

Probes a database URL before you commit to it — connects, and by default
writes and rolls back, so a read-only credential is caught here rather
than on the first tenant request.

```bash
cargo run -- test-tenant-connection postgres://user:pw@host/db
cargo run -- test-tenant-connection "$URL" --no-write-probe --timeout 5
```

### `drop-tenant <slug> [--confirm <slug>]`

Deactivates a tenant by setting `active = false`. This is the soft,
reversible option — the tenant's data stays on disk, and reactivate it with
`edit-tenant <slug> --activate`. Re-running `create-tenant` does **not** work:
the `Org` row still exists, so it is refused as a duplicate slug. When you're not running interactively
(no terminal attached), you must pass `--confirm <slug>` with the slug
typed again to confirm.

```bash
cargo run -- drop-tenant acme --confirm acme
```

### `purge-tenant <slug> [--confirm <slug>] [--purge-database]`

**Permanently deletes a tenant.** It drops the tenant's schema and
removes its row from `rustango_orgs`, with no undo. When you're not
running interactively (no terminal attached), you must pass
`--confirm <slug>` with the slug typed again. For database-mode tenants the command
**refuses outright** unless you also pass `--purge-database` — it does not
remove the `Org` row and leave the database behind, it does nothing at all.

```bash
cargo run -- purge-tenant acme --confirm acme
cargo run -- purge-tenant beta --confirm beta --purge-database   # database-mode: also DROP DATABASE
```

Each step prints as it ends and the purge is recorded as a run of kind
`purge` (`list-runs --kind purge`). A database rustango made on a saved
server is dropped by that server's admin, with its login and record; every
refusal runs before anything changes. A purge that cannot tell which database
the tenant uses is refused, because another tenant may use it too. When another session holds a lock on the
schema or database, the purge stops after a short wait and says it is in use:
end that session and run it again. If something is gone by then, the message
says what. Media files are deleted only after the database or schema is dropped. See
[Tenant databases on a saved server](tenant-databases.md#6-purge-a-tenant).

With several servers, deactivate first (`drop-tenant`) and wait 30 s. A
server whose tenant cache still holds a schema-mode tenant keeps
its pool until the cache refreshes; once the schema is dropped, its queries
fail, or read `public` when an extension (citext, say) keeps `public` on its
`search_path`.

### `list-tenants`

Lists every tenant with its storage mode and active/inactive status.

```bash
cargo run -- list-tenants
```

### Hostnames

A tenant is reachable at its subdomain and, optionally, at extra
hostnames you bind to it. One hostname routes to exactly one tenant.

```bash
cargo run -- list-hosts acme
cargo run -- add-host acme shop.example.com
cargo run -- set-host-enabled acme shop.example.com --off   # park it
cargo run -- remove-host acme shop.example.com
```

| Verb | What it does |
|---|---|
| `list-hosts <slug>` | Every hostname the tenant answers on, base host first |
| `add-host <slug> <hostname>` | Bind one. Refused if another tenant already claims it |
| `remove-host <slug> <hostname>` | Unbind one |
| `set-host-enabled <slug> <hostname> --on\|--off` | Serve or park it |

Parking (`--off`) keeps the row while taking the host out of service —
useful while DNS propagates, or when retiring a domain you may want
back.

Hostnames are normalized on the way in (lowercased, no scheme, no port,
no path), because the stored value is compared byte-for-byte against the
`Host` header. The verbs echo what was **stored**, not what you typed.

The **base host** comes from the tenant's `host_pattern` and has no row
of its own, so it cannot be removed here — change it with
[`edit-tenant --host-pattern`](#edit-tenant-slug-options). There is
deliberately no `rename-host`: remove and add instead, so the change
reaches other running pods.

### `migrate-tenant-storage`

Moves one tenant between a schema in the shared database and a database of its own. Think of moving house: the boxes go first and the old flat stays until you hand back the keys. It is Postgres only and shells out to `pg_dump` and `psql`, so both must be on `PATH`. It checks for them first, while the tenant is still online.

```bash
cargo run -- migrate-tenant-storage acme --to database --database-url "$NEW_DB_URL" --dry-run
```

| Flag | What it does |
|---|---|
| `--database-url <s>` | The target database. Needed with `--to database`, refused with `--to schema`. It must exist already |
| `--schema-name <s>` | The new schema's name. Only with `--to schema` |
| `--allow-extension <name>` | Let the move create this untrusted extension. Repeat it for more |
| `--drain-secs <n>` | Seconds to wait after switching the tenant off, so servers stop writing. Default: the tenant cache lifetime |
| `--dry-run` | Run every check of the move and print the plan. Nothing changes. It connects to both databases and needs `pg_dump` and `psql` |

A tenant with sibling schemas (from [`[tenancy.schema_aliases]`](schema-aliases.md)) cannot move: the command knows only the tenant's own schema or database, so it refuses before it changes anything. The same goes for `--to schema` when the tenant's database has tables in a schema besides `public`: only `public` moves, and the message names the others.

The tenant is switched off during the move and comes back on when it ends, fails or is cancelled. If the process dies, run `edit-tenant <slug> --activate`. A failed move to a schema drops the new schema it made, so you can run it again. A failed move to a database leaves your target database alone: if the error says that it holds a copy of the data, recreate it before you run the move again. The old schema or database is **not** dropped: do that by hand once the new side is healthy.

The old schema's login role is dropped after the move, because nobody logs in with it any more. The command first takes back the rights the role holds, then drops it; it never deletes data to do so. Sometimes the role stays, and the command prints why:

- Another tenant still uses the schema, and so the role. It keeps working for that tenant.
- Another login gave the role rights that the registry's login may not take back. The role can no longer log in, so its old password is worth nothing. The message lists each right with its database, who gave it, and the SQL to paste. Paste it as a superuser, or as the login that gave the right, connected to that database. The `SET ROLE` it needs is already in it. Then drop the role.
- The role owns a database or data elsewhere. Another app may use it, so it stays on, and the message says so. If nothing uses it, run the SQL from the message to turn it off.

### Database servers

Save a database server's admin login once, so tenant databases can be
created on it without SQL. The backend is the registry's.

```bash
cargo run -- add-db-server main --host db.internal --user admin --tls require
cargo run -- test-db-server main
cargo run -- list-db-servers
cargo run -- edit-db-server main --port 6432
cargo run -- remove-db-server main
```

| Verb | What it does |
|---|---|
| `add-db-server <name> --host <h> [--port <n>] --user <u> [--tls <mode>] [--maintenance-db <db>] [--inactive]` | Save a server. SQLite: `--sqlite-dir <dir>` instead. `--inactive` saves it switched off. |
| `list-db-servers` | Every saved server, without secrets |
| `test-db-server <name>` | Log in and list the version and the admin login's rights, one line each; fails naming what is missing and the `GRANT` to run |
| `edit-db-server <name> [same flags] [--prompt-password \| --clear-password] [--on\|--off]` | Change a server; `none` clears `--tls` or `--maintenance-db` |
| `remove-db-server <name>` | Delete it; refused while a tenant's database is on it |

The password is asked at a hidden prompt, or read from the variable named
by `--password-env <VAR>`; `--no-password` saves none. It is never taken
from argv and never printed. It is stored sealed, so `RUSTANGO_SECRET_KEY`
must be set. `--tls` takes `disable`, `prefer`, `require`, `verify-ca` or
`verify-full`; a new server gets `require` unless you pass another.
`edit-db-server --prompt-password` keeps the saved password on a blank
answer. Removal is refused while a tenant's URL points at the server, or
cannot be resolved or parsed. Hosts are compared ignoring case, IPv6
brackets and a trailing dot; `localhost` and `127.0.0.1` count as
different hosts. `reseal-tenant-secrets` re-seals server passwords too.

### `create-operator <username> --password <pwd>`

Creates an operator — a global admin who can manage every tenant from a
cross-tenant console. Operators live in the shared registry, not inside
any one tenant.

```bash
cargo run -- create-operator admin --password correct-horse-42
cargo run -- create-operator admin --generate     # print a random one instead
```

Omit `--password` on a terminal and it prompts without echoing.

### `list-operators`

Every operator, with whether they are active and when they were created,
plus a count of how many are still active.

```bash
cargo run -- list-operators
```

### `set-operator-active <username> --on|--off`

Turns an operator's access off or back on. The row stays either way, so
"who did this?" still resolves later — and the console re-reads it on
every request, so a deactivation takes effect on their next click rather
than whenever their cookie expires.

```bash
cargo run -- set-operator-active grace --off   # offboarding
cargo run -- set-operator-active grace --on
```

Two things it refuses, for the same reason the console refuses them:

- **Deactivating the last active operator.** That locks everyone out of
  the console, and only a shell on the registry could undo it.
- **Deactivating yourself**, when the request comes from the console.
  The CLI has no session to lock itself out of, so only the first rule
  applies there.

The direction is required — guessing would either revoke access or
restore it, and both are wrong to do silently. Setting the state it
already has reports that and succeeds, so a re-run provisioning script
does not go red.

### `create-user <tenant> <username> --password <pwd> [--superuser]`

Creates a user inside one tenant. The account exists only in that
tenant. Instead of `--password` you can pass `--password-stdin` or
`--generate` (prints a random one); omit all three on a terminal and it
prompts. The password must pass the same rules as the web forms: at
least 12 characters, a digit or a symbol, not a well-known weak password.
`--skip-validation` skips them. There is no `--staff` flag.

```bash
cargo run -- create-user acme alice --password Hunter2-alice-pw --superuser
```

`--superuser` sets `is_superuser = true` for that user inside the
tenant. That makes them an admin of the tenant (full write access in the
tenant admin), but it never grants access to the cross-tenant operator
console.

`--email <e>` stores the user's email. With
`[auth] login_field = "email"` users sign in with it, so give every user
one; the verb prints which field the user signs in with.

### `create-role <tenant> <name>`

Creates a role (a named bundle of permissions) inside one tenant. The role
is managed: seeds and SSO role maps may use it by name.

```bash
cargo run -- create-role acme editor
```

### `adopt-role <tenant> <name>`

Marks an existing role managed, so seeds and SSO role maps may use it by
name. Run it once for each role they name after upgrading from a version
without `managed`.

```bash
cargo run -- adopt-role acme editor
```

### `clear-builtin-grants <tenant>`

Empties the framework grant tables (on a single database: `clear-builtin-grants`, no tenant) while `GrantSource::replace` is set: they
grant nothing then. Each row removed is audited. `check --deploy` names the
tenants that need it.

```bash
cargo run -- clear-builtin-grants acme
```

### `list-roles <tenant>`

Lists the roles defined in a given tenant.

```bash
cargo run -- list-roles acme
```

### `assign-role <tenant> <username> <role>`

Gives a user one of the tenant's roles.

```bash
cargo run -- assign-role acme alice editor
```

### `revoke-role <tenant> <username> <role>`

Removes a role from a user — the reverse of `assign-role`.

```bash
cargo run -- revoke-role acme alice editor
```

### `grant-perm <tenant> <role-name|username> <codename> [--role]`

Grants a single permission. By default the second argument is a
**username**, so the permission goes straight to that user; add `--role`
to grant it to a role instead. Model codenames use the
`<table>.<action>` format (`posts.add`, `posts.change`, `posts.delete`,
`posts.view`). `migrate` seeds these four for every model; opt a model out
with `#[rustango(permissions = false)]`.

```bash
cargo run -- grant-perm acme alice posts.change           # grant to user alice
cargo run -- grant-perm acme editor posts.change --role   # grant to role editor
```

### `revoke-perm <tenant> <role-name|username> <codename> [--role]`

Removes a permission — the reverse of `grant-perm`. Targets a user by
default; add `--role` to revoke it from a role instead.

```bash
cargo run -- revoke-perm acme alice posts.change
cargo run -- revoke-perm acme editor posts.change --role
```

### `create-api-key <tenant> <username> [--label <s>]`

Issues an API key for a tenant user. The full token is printed **once**
and never again — copy it now, because only its prefix and a hash are
stored.

```bash
cargo run -- create-api-key acme alice --label "ci-bot"
```

### `audit-cleanup`

Prunes old entries from the audit log (`rustango_audit_log`) to keep it
from growing forever. Trim by age (`--days`) or by count (`--keep-last`),
and optionally limit it to one tenant. With neither flag it deletes entries
older than `[audit] retention_days`, and fails if that is unset.

```bash
cargo run -- audit-cleanup                                 # older than [audit] retention_days
cargo run -- audit-cleanup --days 90                       # delete > 90 days old
cargo run -- audit-cleanup --keep-last 50                  # keep most recent 50 per row
cargo run -- audit-cleanup --keep-last 50 --tenant acme    # scoped
cargo run -- audit-cleanup --registry --days 90            # the registry's log only
```

By default it sweeps the registry's own log **and** every active
tenant's. The registry log is where the operator console records what
operators did, so it grows with console use. Naming one tenant
(`--tenant`) asks for that tenant and leaves the registry alone. One
broken tenant is reported and counted rather than ending the sweep.

A single-database project has the same verb with `--days`, `--keep-last` and
`--yes`; it trims the one audit log.

### Inspecting what happened

Three read-only verbs that print what the console renders — the answers
you want during an incident, without a browser or a SQL client.

```bash
cargo run -- list-runs                        # recent provisioning + migration runs
cargo run -- list-runs --kind migrate --limit 50
cargo run -- show-run 42                      # one run's steps
cargo run -- audit-log                        # who changed what, and when
cargo run -- audit-log --pk acme --limit 100
```

| Verb | Flags |
|---|---|
| `list-runs` | `--limit <n>`, `--kind provision\|migrate\|purge\|rotate_password`, `--state pending\|running\|succeeded\|failed` |
| `show-run <id>` | — |
| `audit-log` | `--limit <n>`, `--table <t>`, `--pk <v>`, `--operation <o>`, `--source <s>` |

`list-runs` is newest-first and its filters run in the query, so asking
for a `migrate` run finds one even when the most recent runs are all
provisions. `show-run` prints the run's header and every step it
recorded, which is what tells you *where* a failure happened.

Tenants created from the CLI are recorded too, tagged `requested_by =
cli`, so the history covers both surfaces.

The commands that change a tenant, a hostname or a saved server also write one
row to the registry's audit log, with the source `cli`:
`audit-log --source cli`. The row names what changed, never a password or a
database URL.

### `ensure-tenant-roles`

Creates or refreshes the login role of every schema tenant and grants it its
schema. Run it once before traffic when you upgrade a registry from a release
before 0.66.0: otherwise each tenant's first request sets its role up. It needs `CREATEROLE` on the registry
login and `RUSTANGO_TENANT_ROLE_SECRET`. See
[schema mode](tenancy.md#schema-mode-postgres-only).

```bash
cargo run -- ensure-tenant-roles
```

If one tenant fails, the others still run. The command then names every failed
tenant and exits non-zero. One case stops it at the start: a plain run with a
tenant whose database URL cannot be read, because it must know every database to
keep the logins apart.

It also covers database tenants: one on its own derived login gets it created
and granted through its saved server; a shared login is listed, never
changed. `--check` only reads and exits non-zero while a tenant is shared or
not isolated. `--adopt --tenant <slug>` moves a tenant to its own login,
`--rotate-generation --tenant <slug>` gives it a new password, and `--rotate`
/ `--discard-old` follow a new `RUSTANGO_TENANT_ROLE_SECRET`: set it with the
old value in `RUSTANGO_TENANT_ROLE_SECRET_PREVIOUS`, roll every pod, run
`--rotate`, unset `_PREVIOUS`, roll again, run `--discard-old`. Passwords are
derived, never stored. A SQLite tenant has no login. A shared login is the
operator's choice: it is listed, never changed or refused. On MySQL, adopt
needs `log_bin_trust_function_creators = ON` when it recreates triggers or
functions. Adopt and rotate are recorded runs; an adopt keeps the original
SQL of the objects it recreates. An adopt waits 30 seconds after the switch, so
every server uses the new login before the old one goes. See
[a tenant's own login](tenant-databases.md#5-a-tenants-own-login).

### `prewarm-pools`

Opens a connection for every active database-mode tenant, up front.
Worth running after a deploy, a registry restart, or a credential
rotation: it turns "the first request to each tenant pays the connect"
into one deliberate wait, and surfaces an unreachable tenant before a
user finds it.

```bash
cargo run -- prewarm-pools
```

The operator console has a button for this too, on the tenant list.

---

## Custom user model (extra columns on `rustango_users`)

This is how you add your own fields to the user table. The built-in
tenant `User` has ten fixed columns: `id`, `username`, `password_hash`, a unique nullable `email`, `is_superuser`,
`active`, `created_at`, `password_changed_at`, `sessions_revoked_at`, plus a
`data` JSONB column (a flexible JSON blob) for any extra per-user metadata.
**For most apps that JSONB
column is all you need** — no migration, no override, no surprises.

When you want **typed, indexable** columns on `rustango_users` instead,
there are two approaches. They're not interchangeable; pick the one that
fits where your project is in its life.

### Option 1 — Sibling profile model with FK *(works on any project)*

Best when the project already exists, or when you'd rather leave the
framework's `User` table as the single source of truth.

```rust
#[derive(rustango::Model)]
pub struct UserProfile {
    #[rustango(primary_key)] pub id: rustango::sql::Auto<i64>,
    #[rustango(fk = "rustango_users")] pub user_id: i64,
    #[rustango(max_length = 128, default = "''")] pub display_name: String,
    #[rustango(max_length = 64, default = "'UTC'")] pub timezone: String,
}
```

Run `cargo run -- makemigrations` then `cargo run -- migrate`, and you
have a typed extras table linked to the user by foreign key. Read it
with the ORM:

```rust
let profile = UserProfile::objects()
    .where_(UserProfile::user_id.eq(user.id.get().copied().unwrap()))
    .first(&pool).await?;            // Option<UserProfile>
```

Tradeoff: one extra row and a JOIN on every access. Upside: zero risk of
breaking framework auth.

### Option 2 — `Cli::user_model::<AppUser>()` *(greenfield only)*

Use this only on a fresh project where you want the extra fields right
on the `rustango_users` table itself. Because `AppUser` *is* the
`rustango_users` model, its columns flow through the ordinary
`makemigrations` → `migrate` engine: the framework's tables are generated
into `system/migrations/`, so `AppUser`'s columns land in the generated
`CREATE TABLE rustango_users`.

**Step 1.** Define your model. It has to declare every framework-required
column exactly (`id`, `username`, `password_hash`, `is_superuser`,
`active`, `created_at`, `data`,
`password_changed_at`, `sessions_revoked_at`), plus your extras. Each extra column must
either allow `NULL` or have a `default = "…"`.

```rust
use rustango::sql::Auto;

#[derive(rustango::Model, Debug, Clone)]
#[rustango(table = "rustango_users")]
pub struct AppUser {
    #[rustango(primary_key)] pub id: Auto<i64>,
    #[rustango(max_length = 64, unique)] pub username: String,
    #[rustango(max_length = 255)] pub password_hash: String,
    pub is_superuser: bool,
    pub active: bool,
    pub created_at: chrono::DateTime<chrono::Utc>,
    #[rustango(default = "'{}'")] pub data: serde_json::Value,
    pub password_changed_at: Option<chrono::DateTime<chrono::Utc>>,
    pub sessions_revoked_at: Option<chrono::DateTime<chrono::Utc>>,
    // extras —
    #[rustango(max_length = 128, default = "''")] pub display_name: String,
    #[rustango(max_length = 64, default = "'UTC'")] pub timezone: String,
}
impl rustango::tenancy::TenantUserModel for AppUser {}
```

**Step 2.** Wire the override into `main.rs`:

```rust
#[rustango::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    rustango::manage::Cli::new()
        .api(my_app::urls::api())
        .tenancy()
        .user_model::<AppUser>()
        .run().await
}
```

`user_model` checks the model at startup and panics if a required column is
missing; declaring the model on `rustango_users` is what selects it.

**Step 3.** Register `AppUser` **instead of** the framework `User` — only
one model may claim `table = "rustango_users"`. The scaffolder ships no
static bootstrap JSON (just an empty `system/migrations/`), so there's
nothing to delete; just don't also register the framework `User`.

**Step 4.** Generate + apply:

```bash
cargo run -- makemigrations       # generates system/migrations/ with AppUser's columns
cargo run -- migrate              # creates rustango_users with your extras
```

**Caveats:**

- Changing `AppUser` later is a normal schema change: re-run
  `makemigrations` to emit the `AddColumn` migration, then `migrate`.
- Only one model may map to `rustango_users`. Registering **both** the
  framework `User` and your `AppUser` makes `makemigrations` ambiguous —
  register `AppUser` alone. This is the main reason Option 2 is for fresh
  projects only; on an existing project, Option 1 avoids the problem.
- Framework auth and admin code reads the ten core columns by name;
  your extra columns are reachable only through
  `AppUser::objects().fetch(...)`.

`Builder::user_model::<AppUser>()` does the same thing for code that
builds the server `Builder` directly, without going through `Cli`.

---

## Running several replicas

Some state lives in one process. Behind a load balancer with two or more
replicas, each pod keeps its own copy:

- **Cache.** The default `[cache] backend = "memory"` is one map per process.
  Use Redis or the database cache ([caching](caching.md)), so counters, locks
  and single-use marks are shared.
- **Rate limits, login throttle, lockout, HMAC nonces.** `RateLimitLayer`,
  [ViewSet throttles](viewsets.md#permissions-and-throttling), the
  per-IP and global login limits, the username lock and the HMAC nonce store
  count in the app's shared cache: `[cache] backend = "redis"` (the `Cli` connects
  it at `runserver`) or `cache::configure_shared(cache)` at boot. Without one they
  count per process, so the real limit is the limit times the replica count, and
  boot logs a warning naming each such store. A store given its own cache keeps it.
  On the prod tier the account lockout must be shared: `runserver` and
  `server::Builder::serve` refuse to start when it counts per process or in a
  `NullCache`. Install the cache before `run()`, not in a boot hook.
- **Locks.** A `DistributedLock` on the in-memory cache locks one process only.
- **Cache outages.** On a cache error these checks let the request through, logged.
  `.on_store_error(OnStoreError::Deny)` on `RateLimitLayer`, `CacheRateLimitLayer`,
  `LoginThrottle`, `HmacAuthLayer` or `IdempotencyLayer` refuses instead: `429`
  from a limiter, `503` otherwise. Deny trades availability for protection: an
  attacker who can break the cache then blocks those requests.
- **JWT revocation.** Shared by default: `auth_routes` and the MCP router keep
  revoked tokens in the registry. An `InMemoryJtiStore` you install does not
  tell other replicas, so the prod tier refuses it in `auth_routes::JwtAuth` and
  as the tenant admin's `impersonation_jti_store`, which also keeps the used
  hand-offs of the central SSO host.
- **Mail and jobs.** `Cli::mailer` (else `[mail] backend`) is one mailer per
  process, given to handlers as `Extension<BoxedMailer>` and to `Cli::jobs`; the
  prod tier refuses a `console` or `memory` one. `Cli::jobs` (not with `Cli::tenancy`) builds the app's
  queue on the serving pool after boot migrates it ([jobs](jobs.md#a-job-that-reads-the-database)).
- **i18n overrides.** Each process holds its own copy. Other replicas see an
  edit after they call `refresh_overrides` ([i18n](i18n.md)).
- **MCP.** The notification bus and the cancel registry live in one process.
  A `list_changed` or progress frame reaches only SSE clients on the same pod,
  and a `notifications/cancelled` that lands on another pod is ignored
  ([MCP](mcp.md)).
- **Session keys.** Off prod, with `RUSTANGO_SESSION_SECRET` unset, the tenancy
  server keeps its tenant and operator session keys in `./var/` on each pod. A
  session made on one pod is then refused on another. Set
  `RUSTANGO_SESSION_SECRET` on every tier that runs more than one pod.
- **Brand files.** The operator console stores logos in a local dir by default
  ([operator console](operator-console.md)).

### Shutdown

On SIGTERM the server:

1. Stops accepting at once. The listener closes, so new connections to this
   pod are refused.
2. Asks each open connection to close after its current request.
3. Sends Close 1001 to each `WsHub` WebSocket and ends each SSE stream wrapped
   in `Shutdown::cut`, such as the MCP stream ([WebSockets](websockets.md)).
4. Waits for open connections up to `[server] shutdown_timeout_secs`
   (default 20; `server::Builder::drain_timeout` in code), then logs a warning
   and closes the rest. Permits that closed streams held are freed first, for up
   to five seconds.
5. Stops the scheduler, the `Cli::jobs` queue and the `Cli::tenant_jobs` workers, in that order, then runs
   `Cli::on_shutdown`.

Kubernetes takes a stopping pod out of its Service a moment after it sends
SIGTERM, so a few new connections still arrive and are refused. Add a short
`preStop` sleep, so the pod keeps serving until it is removed. Set
`terminationGracePeriodSeconds` above the sum of what may run:

| Step | At most |
|---|---|
| The `preStop` sleep | 5 s in the example |
| Open requests | `shutdown_timeout_secs`, 20 s |
| Freeing the permits of closed streams | 5 s |
| The scheduler, if you run one | its `shutdown_grace`, 10 s |
| The job queue, if you run one | its `shutdown_grace`, 5 s |
| Freeing the permits of stopped jobs | 5 s |
| Your `on_shutdown` | up to you |

That is about 50 s for a server with everything on, so the Kubernetes default of
30 is too low:

```yaml
spec:
  terminationGracePeriodSeconds: 60
  containers:
    - name: web
      lifecycle:
        preStop:
          sleep:
            seconds: 5 # Kubernetes 1.30+; older: exec: { command: ["sleep", "5"] }
```

`/ready` pings the database with `SELECT 1`. When every pool connection is
busy within 30 seconds of a passed ping, it reports the database up without a
ping, so a traffic spike does not fail every replica at once. After 30 seconds
it pings again, so a hung database still gives `503`. Each process tracks its
own last ping.

One `/ready` answer is reused for 1 second, so a probe flood runs the checks once
a second; `HealthRouter::ready_cache(d)` changes it. The server holds at most
`[server] max_connections` (10 000) connections; the next waits in the backlog.
`RUSTANGO_MAX_CONNECTIONS` wins over the setting. See
[Connection limits](speed-tuning.md#connection-limits).

Run `manage dbmigrate apply` once as a pre-deploy Job and start the app with
`[migrate] boot = "wait"`: `/ready` stays 503 until the Job has applied every
migration (see `runserver` above). A Job exit of 75 resumes on a rerun.

---

## Custom subcommands

A crate can add its own verbs, and so can the app. They are listed in
`--help` under the crate that registered them, and run like built-in ones.

**From a crate** — `register_command!` registers the verb at link time, so
the host app does not change `main`:

```rust
use std::io::Write as _;
use rustango::manage::CommandContext;

// In any crate the binary links, e.g. a CMS library.
rustango::register_command!(
    "reset-link",
    "Print a password-reset link for a user",
    |mut ctx: CommandContext, args: Vec<String>| async move {
        let user = args.first().ok_or("usage: reset-link --tenant <slug> <user>")?;
        let pool = ctx.tenant_pool().ok_or("pass --tenant <slug>")?.clone();
        // ... look the user up on `pool` with the ORM ...
        writeln!(ctx.stdout(), "link for {user}")?;
        Ok(())
    },
);
```

**From the app** — the `Cli::command` builder method:

```rust
rustango::manage::Cli::new()
    .tenancy()
    .command("import-csv", "Import a CSV file", |ctx, args| async move {
        my_csv_importer::run(ctx.pool(), &args).await?;
        Ok(())
    })
    .run()
    .await
```

The handler gets a `CommandContext` and the arguments after the verb:

- `ctx.pool()` — the app's database; in a tenancy project, the registry.
- `ctx.tenant_pool()` / `ctx.tenant()` — with `Cli::tenancy()`,
  `--tenant <slug>` is taken out of the arguments and opens that tenant's
  pool (schema or database mode, any backend). `ctx.tenant_by_slug(slug)`
  opens any other one.
- `ctx.settings()` — the settings given to `Cli::with_settings*`.
- `ctx.stdout()` — where output goes.

```bash
cargo run -- reset-link --tenant acme alice
```

#### Reading the arguments

`args` is a plain list of words. `ArgSpec` reads it for you. You say what the
command accepts, like the list of fields on a paper form, and it fills them in:

```rust
use rustango::manage::{ArgSpec, Cli};

Cli::new().command("remind", "Mail a reminder", |_ctx, args| async move {
    let a = ArgSpec::new("remind <user> [--days <n>] [--tag <t>]... [--dry-run]")
        .positionals(1)
        .option("--days")
        .option("--tag")
        .switch("--dry-run")
        .parse(&args)?;

    let user = a.required(0)?;                                  // "alice"
    let days: u32 = a.value("--days")?.unwrap_or("7").parse()?; // 3
    let tags = a.values("--tag");                               // ["vip", "new"]
    if a.has("--dry-run") {
        println!("would remind {user} after {days} days, tags {tags:?}");
        return Ok(());
    }
    // ... send the mail ...
    Ok(())
})
```

```bash
cargo run -- remind alice --days 3 --tag vip --tag=new --dry-run
```

| Declare | Read | Meaning |
|---|---|---|
| `.positionals(n)` | `required(i)`, `positional(i)` | Up to `n` words that are not flags, counted from 0 |
| `.switch("--dry-run")` | `has("--dry-run")` | A flag that is there or not |
| `.option("--days")` | `value("--days")`, `values("--tag")` | A flag with a value: `--days 3` or `--days=3` |

Anything you did not declare is refused, so a typo never runs the command by
accident:

| You type | Answer |
|---|---|
| `remind alice --dry-rnu` | ``remind: unknown flag `--dry-rnu` `` and the usage |
| `remind alice bob` | ``remind does not take `bob` `` and the usage |
| `remind alice --days` | `--days requires a value` |
| `remind` | `usage: remind <user> …` (from `required(0)`) |
| `remind --help` | Prints the usage, exit code 0 |

A wrong argument exits with code 65, like in every built-in command. `ArgSpec`
does not know what a value means, so check that yourself and return an
`ArgError`. It gives the same exit code; a plain error gives 1:

```rust
use rustango::manage::ArgError;

let days: u32 = a
    .value("--days")?
    .unwrap_or("7")
    .parse()
    .map_err(|_| ArgError::new("--days needs a number"))?;
```

`value` refuses a flag given twice; use `values` for one that can repeat. Reading
a flag you never declared panics, so you find that mistake on the first run.

#### One command, every tenant

`--all-tenants` runs the command for every active tenant, one after the
other. Think of a postman with one letter for each house: your handler is
called once per tenant, and each call gets that tenant in `ctx.tenant()` and
`ctx.tenant_pool()`. You write the handler once; it does not loop.

```bash
cargo run -- reset-link --tenant acme alice     # one tenant
cargo run -- reset-link --all-tenants alice     # every active tenant
```

A tenant that fails does not stop the others. At the end the command fails
(exit code 1) and lists each failed tenant with its reason. A wrong argument is
wrong for every tenant, so it is said once, with exit code 65:

```text
reset-link failed for 1 of 3 tenant(s):
  globex: sweep failed: no user alice
```

| You type | What happens |
|---|---|
| `--tenant acme` | Runs once, on `acme` |
| `--all-tenants` | Runs once per active tenant; inactive ones are left out |
| neither flag | Runs once; `ctx.tenant()` is `None` |
| both flags | Refused: `--tenant and --all-tenants: pick one` |

rustango prints no line per tenant, so your output stays clean for scripts.
Print `ctx.tenant()`'s slug yourself when you want it. Both flags need
`Cli::tenancy()`; without it they stay in the arguments.

A name that clashes with a built-in verb, or one registered twice, makes
`Cli::run` fail at startup with both names in the error.

`Cli::run_with_args(args)` runs the CLI on the arguments you give it (no
program name) instead of the process's, for example from a test.

**Database connection.** Every verb, the server and custom commands read
the database from `DB_DRIVER`, `DB_HOST`, `DB_PORT`, `DB_USER`,
`DB_PASSWORD` (or `DB_PASSWORD_FILE`, a file holding it), `DB_NAME` and
`DB_PARAMS`, or from one `DATABASE_URL`. For SQLite set `DB_DRIVER=sqlite` and
`DB_NAME` to the file path. Setting both `DB_PASSWORD` and
`DB_PASSWORD_FILE` is an error. When both styles are set, a complete `DB_*`
set wins, one warning (password hidden) says so, and `check --deploy` lists
it, so keep one style. A `DATABASE_URL` you type before the command wins over
everything in the `.env` file. The full rule is in
[Where the database is](database-tuning.md#where-the-database-is).

---

## Common workflows

### First-time project setup (single-tenant)

```bash
cargo rustango new myapp
cd myapp
cp .env.example .env             # edit the DB_* lines
docker compose up -d
cargo run -- dbmigrate apply     # engine v1 (MariaDB): makemigrations, then migrate
cargo run                        # serve at :8080
```

### First-time project setup (tenancy)

```bash
cargo rustango new myapp --template tenant
cd myapp
cp .env.example .env             # edit DB_* + RUSTANGO_APEX_DOMAIN
docker compose up -d
cargo run -- dbmigrate make                               # files for your models
cargo run -- dbmigrate apply                              # registry + every tenant
cargo run -- create-operator admin --password correct-horse-42
cargo run -- create-tenant acme --display-name "ACME Inc" \
                  --host-pattern acme.localhost
cargo run -- create-user acme alice --password Tenant-pw-2026 --superuser
cargo run                        # serve at :8080
```

### Adding tenants after the app is already running

A real tenancy app usually builds up models and migrations long before
its first tenant signs up. This flow works at any point in the project's
life:

```bash
# 1. (any time) develop user models — define structs with #[derive(Model)],
#    add `pub mod ...;` to src/lib.rs.
# 2. Generate scope-aware migrations. In a tenancy project this writes
#    up to TWO files: one for the registry, one for the tenants.
#    (Engine v1: `makemigrations`.)
cargo run -- dbmigrate make

# 3. Apply migrations: the registry chain once, then every tenant's,
#    inactive tenants too. (Engine v1: `migrate`, active tenants only.)
cargo run -- dbmigrate apply

# 4. Provision a NEW tenant whenever (could be days, weeks, many
#    migrations later). The tenancy code applies every accumulated
#    tenant-scoped migration to the new tenant's schema in one pass —
#    the new tenant arrives at the same schema state as existing ones.
cargo run -- create-tenant acme --display-name "ACME Inc" \
                  --host-pattern acme.localhost
cargo run -- create-user acme alice --password Tenant-pw-2026 --superuser
```

Why this is safe:
- `#[rustango(scope = "registry")]` on `Org`/`Operator` keeps changes to
  shared tables out of the per-tenant migrations.
- Each tenant runs only the tenant migrations; registry files run once,
  on the registry.
- `create-tenant` runs the tenant migrations against the new tenant's
  schema or database, so it starts fully up to date with no manual fixup.

### Add a model

```bash
cargo run -- startapp blog        # if not done yet
# Edit src/blog/models.rs — rename the starter `Blog` to `Post`
#   (table = "posts") and add its fields
# (startapp already added `pub mod blog;` to src/lib.rs)
cargo run -- dbmigrate make       # engine v1: makemigrations
cargo run -- dbmigrate apply      # engine v1: migrate
```

### Add a JSON API for that model

```bash
cargo run -- make:viewset PostViewSet --model Post
# It lists the model's fields and mounts itself in src/main.rs.
# Anyone can read them now: edit `fields` in src/post_view_set.rs.
cargo run                        # GET /api/posts now works
```

### Add a data backfill

```bash
# Engine v1. On engine v2, write a `data_sql` op by hand (migrations-v2.md).
cargo run -- add-data-op \
    --sql "UPDATE posts SET slug = lower(title) WHERE slug IS NULL" \
    --reverse-sql "UPDATE posts SET slug = NULL" \
    --name backfill_post_slugs
cargo run -- migrate
```

### Pre-deploy audit

```bash
cargo run --release -- check --deploy
```

### Roll back the last migration

```bash
cargo run -- dbmigrate down 1     # engine v1: downgrade 1
```

### Apply a tenancy migration to one specific scope

```bash
# Engine v1. Engine v2's `dbmigrate apply` runs the registry, then every tenant.
cargo run -- migrate-registry            # registry-scoped only
cargo run -- migrate-tenants             # tenant-scoped, fan-out across orgs
```

### Decommission a tenant

```bash
cargo run -- drop-tenant acme            # soft (reversible)
cargo run -- purge-tenant acme           # hard (drops schema/db)
```

---

## Tenant-pool tuning

Database-mode tenants get their own connection pool (a set
of reused database connections, on any backend), cached by slug in
[`TenantPools`](https://github.com/ujeenet/rustango/blob/main/crates/rustango/src/tenancy/pools.rs). By default a
pool is built **lazily, on the tenant's first request**, unless you turn
on pre-warming. The settings live on `TenantPoolsConfig`:

| Field | Default | Purpose |
|---|---|---|
| `max_cached_database_pools` | 64 | Pool cache cap. Once full, the least recently used tenant pool is closed to make room. |
| `database_pool_max_connections` | 16 | Per-pool `max_connections`. Keep small so a tenant fan-out doesn't exhaust PG `max_connections`. |
| `database_pool_min_connections` | 0 | Keeps N connections warm at all times. `≥1` drops first-request latency by paying the TCP/TLS/auth round-trip at boot. |
| `database_pool_acquire_timeout` | 30s | How long `pool.acquire()` waits before erroring `PoolTimedOut`. |
| `database_pool_idle_timeout` | 10 min | Close idle connections after this duration. Defends against load-balancer / `idle_in_transaction_session_timeout` cuts. |
| `database_pool_max_lifetime` | 30 min | Force-rotate connections so vault-leased credentials get refreshed. |
| `prewarm_active_tenants` | false | When true, `Server::Builder::serve` calls `prewarm_database_tenants()` at boot. |
| `max_cached_scoped_pools` | 16 | Cap on the cached per-tenant pools for schema-mode tenants. |
| `scoped_pool_max_connections` | 3 | `max_connections` of a schema-mode tenant's queries pool (`t.pool()`). |
| `scoped_held_pool_max_connections` | 1 | `max_connections` of a schema-mode tenant's held pool (`Tenant::conn`). Past it a request waits up to `database_pool_acquire_timeout`, then gets a 503 (`TenancyError::TenantConnBusy`). |
| `max_concurrent_pool_builds` | 16 | Database-mode pools built at once; a build waits up to `database_pool_acquire_timeout`, then 503. `0` = no limit. |
| `max_pool_builds_per_minute` | 600 | Database-mode pools built per minute; past it 503. `0` = no limit. With the default, job workers and sweeps have 600 of their own; another value is one total for all. |

Schema-mode tenants can open `max_cached_scoped_pools × (scoped_pool_max_connections + scoped_held_pool_max_connections)`
connections on the registry server (64 by default), sized with the registry pool for a
stock Postgres (`max_connections = 100`); boot warns when the server allows fewer
after its reserved slots, also before the first tenant exists.
Raise them on a bigger server or behind PgBouncer.

**In the settings.** Four of these can live in your config file, so you can change them
without a new build:

```toml
# config/prod_settings.toml
[tenancy]
max_cached_database_pools     = 200
database_pool_max_connections = 4
max_cached_scoped_pools       = 30
scoped_pool_max_connections   = 3
```

- A key you leave out keeps the default from the table.
- An environment variable wins over the file: `RUSTANGO__TENANCY__MAX_CACHED_DATABASE_POOLS=300`.
- `0`, a negative number or text stops the start, and the error names the key.
- They need `Cli::with_settings`.

**In code.** Pass a config with `Cli::with_tenant_pools(config)`. A number you change in code
wins over the settings, and the log tells you. A number you leave at its default takes
the setting. The order of the two calls does not matter.

**Is the cap big enough?** Think of a car park. With 64 places and 100 cars, someone has to
leave each time a new car comes. In the same way a small cap closes and opens pools all day.
`check --deploy` counts your active tenants and warns when a cap is smaller. When you raise
a cap, check that the database server allows that many connections.

### Pre-warm at boot

Two ways to trigger:

1. **Automatic** — set `prewarm_active_tenants = true` on the
   `TenantPoolsConfig` you hand `TenantPools::new(...).config(...)`.
   `Server::Builder::serve` runs the pre-warm before binding.

2. **CLI verb** — `cargo run -- prewarm-pools` builds pools for
   every active database-mode tenant and exits. Useful as a
   post-deploy hook (e.g. after credential rotation), or to
   validate every tenant is reachable before flipping a load
   balancer.

Pre-warm walks `Org::objects().where(active = true, storage_mode =
"database")` and short-circuits when the cache cap is reached
(reported as `skipped_cap` in the [`PrewarmReport`]). Per-tenant
build failures log a `tracing::warn!` but don't abort the loop.

### Tracing

`tenant_pool_init` is a `tracing::info_span!` that wraps the cold-path
pool build, and the events inside it carry the
`rustango::tenancy::pools` target. Subscribe to see per-tenant build
latency:

```text
INFO rustango::tenancy::pools: tenant pool connected (database mode)
     slug=acme elapsed_ms=42 min_conn=1 max_conn=4
```

Turn it on with `RUST_LOG=rustango::tenancy::pools=info`. A filter on
`crate::tenancy::pools` matches nothing — a target is a string, not a
path; see [Logging](logging.md#targets--naming-the-subsystem).

### Setup gotcha — macOS `.local` TLDs

If you hit the tenant admin via `http://acme.local:8080/admin/`
on macOS and see a 5-second pause on every request: that's
**Bonjour / mDNS**, not **Rustango**. macOS's resolver treats `.local`
specially and waits the full mDNS timeout before falling back to
`/etc/hosts`. Two fixes:

1. **Use a different TLD**: `127.0.0.1 acme.localhost` works
   without delay. `localhost` is reserved (RFC 6761) and skips
   mDNS.
2. **Run dnsmasq** with a `.local` zone pointing at 127.0.0.1
   so the OS gets an immediate answer.

Confirm with `curl -w "%{time_connect}\n"`: if `time_connect`
shows ~5s but it drops to milliseconds with
`--resolve acme.local:8080:127.0.0.1`, you're hitting mDNS.


---

## See also

- [ORM cookbook](orm.md)
- [Scaffolding](scaffolding.md)
- [ViewSets](viewsets.md)
- [Serializers](serializers.md)
- [Security guide](security.md)
