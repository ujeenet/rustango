# Migrations engine v2: rolling back

`manage dbmigrate down` undoes applied migrations, newest first, using the file each one ran (stored in the
ledger), so a rollback still works after you edited or deleted the file. For the verbs and flags see
[engine v2](migrations-v2.md).

## Plan first

```sh
manage dbmigrate down 2 --plan
```

`down` plans every rollback before it runs anything. A blocker anywhere means no statement runs, and every
blocker is printed with the query that finds the rows. `--plan` (or `--dry-run`) prints that plan and runs
nothing. Make it a habit: a rollback can drop data.

## Go back N migrations

```sh
manage dbmigrate down        # one migration
manage dbmigrate down 3      # the last three
```

N counts applied migrations in the order the ledger recorded them, across all apps, not file order. A squash
checkpoint recorded over files that already ran does not count as a step of its own, nor does an adopt
checkpoint: `down` takes other apps' files on either side of it. A `down N` that reaches past them to an adopt
checkpoint is refused as a whole (`MV2-E022`): nothing is rolled back. `down --to <adopt id>` undoes everything
after it.

## Go back to a named migration

```sh
manage dbmigrate down --to 0004_rename
```

`--to <id>` keeps `<id>` applied and rolls back what descends from it: later files of the same app (through
`parents`) and files of any app that `depends_on` them. Files of unrelated apps that ran after it stay. The id
must be applied here, or the command stops with "is not applied here". `down 3` and `--to` together are refused.
Write `<app>:<id>` (`catalog:0004_rename`) when several apps have that id: a bare id they share is refused, naming
each `<app>:<id>`.

## Go back to zero

There is no `zero` keyword: `down --to zero` fails with "`zero` is not applied here". Count what is applied
(`manage dbmigrate status`) and give `down` at least that many. A larger number is fine; it stops at the
oldest applied file.

```sh
manage dbmigrate down 100 --plan
manage dbmigrate down 100 --accept-data-loss
```

What you get:

- Your tables are dropped, with their rows. Rolling back a `create_table` always drops the table.
- The ledger is empty afterwards, and `apply` builds everything again. The framework's own `rustango_*` tables
  stay: they have their own chain.
- A database with data usually has blockers. The plan lists each one (see below). `--accept-data-loss` clears the
  ones about dropped tables and columns by re-creating them empty. It does not clear the others.
- A `down` that reaches an adopt checkpoint (engine v2 never rolls back into engine v1) or, after
  `squash --prune`, the squash checkpoint is refused as a whole (`MV2-E022`) and rolls nothing back. On such a
  project use `down --to <checkpoint id>`: it undoes everything after the checkpoint.
- Under tenancy `down` needs `--registry`, `--tenant <slug>` or `--all-tenants`; see
  [engine v2](migrations-v2.md).

On a throwaway database, dropping the database and running `apply` is quicker.

## What blocks a rollback

- **Dropped data.** A `drop_table` or `drop_column` in a migration you roll back cannot bring its rows back. It
  needs `--accept-data-loss` (the table or column returns empty), or a data op that `restores` it, or an
  archive: a NOT NULL column with no default can only come back through `"restore": "archive"` on its drop.
- **Rows that do not fit the older schema.** Before it runs anything, the rollback checks the rows: NULLs where
  NOT NULL comes back, duplicates where a unique index comes back (a partial one too), orphans where an FK comes
  back, values too long or out of range for a narrower type, and rows that break a check. Each hit is printed with
  its query. Fix the rows and run the plan again. Rows made after an archived drop have no archived value, so a
  NOT NULL column cannot come back for them.
- **Steps with no way back.** A `raw_sql` op with no `down` for a backend it ran on, a data op whose `down` is
  `{"irreversible": ...}`, a data step the build does not register, a `create_extension`.
- **The floor.** An adopt checkpoint, or a squash checkpoint whose replaced files were pruned.
- **A newer release's row.** A ledger row in a state a newer rustango release added, or a half done row whose
  plan a newer release wrote. Upgrade rustango first; see [rolling deploys](migrations-v2.md#rolling-deploys).

Rolling back an `adopt_table`, an `adopt_column`, a `state_only` or an `extern_table` runs no SQL. See
[adopting a table by hand](migrations-v2-adopt.md).

## Cross-app dependencies and `--cascade`

`down --to <id>` refuses when migrations in other apps depend on `<id>`. It lists them and asks for `--cascade`,
which rolls them back too.

```sh
manage dbmigrate down --to 0003_fields_contract --cascade --accept-data-loss
```

A squash can make this appear where it did not before. A checkpoint stands for every file it replaces, and its
`depends_on` points at the other apps' files the replaced files depended on. So an app whose checkpoint depends on
yours is now a dependent of every file your checkpoint replaced. For example, rolling back `catalog` to
`0004_rename` needed no `--cascade` before the squash; after it, the `orders` checkpoint depends on `catalog`'s and the command asks for
`--cascade`.

A cascaded checkpoint that was recorded over files still on disk is only taken out of the ledger: no SQL, and its
tables and rows stay. A later `apply` records the checkpoint again, after running any replaced files that are no longer applied.

## If a rollback stops half way

A migration whose rollback failed or was killed is half rolled back. Run the same `down` again: it finishes that
one first, and it counts as one of your N. To go forward instead, run `apply --resume-forward`. A plain `apply`
refuses a half rolled back migration.

`apply <earlier id>` would also go backwards; it asks for `--allow-rollback`. Prefer `down`: it plans and
prints the blockers.
