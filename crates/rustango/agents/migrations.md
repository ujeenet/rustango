# Migrations

Migrations are files that change the database step by step until it fits your models; rustango writes them for you. Migrations are part of the core, and the commands need the cargo feature `manage`; other names: schema changes, `dbmigrate`, `makemigrations`, DDL, `ALTER TABLE`.

## When to use

- After every change of a model: `dbmigrate make`, read the file, `dbmigrate apply`.
- Don't write a schema migration file by hand, and don't run `CREATE TABLE` or `ALTER TABLE` yourself: the next `make` would not know about it.
- Tables your users create at run time are not migrations: see [dynamic models](dynamic-models.md).

## Cargo feature

`manage` (in `batteries`) for the commands.

## Example

```bash
cargo run -- dbmigrate make add_slug      # write the next file from the models
cargo run -- dbmigrate apply --plan       # print the SQL, run nothing
cargo run -- dbmigrate apply              # run it
cargo run -- dbmigrate status             # what ran, what waits
cargo run -- dbmigrate check --drift      # does the database fit the files?
cargo run -- dbmigrate down 1             # undo the last file
```

To ship the files inside the binary and run them from code (one database):

```rust
use rustango::migrate::{MigrateError, MigrateExit};
use rustango::sql::Pool;

async fn migrate(pool: &Pool) -> Result<(), MigrateError> {
    // In an app: &[rustango::embed_migrations!("migrations")]
    let report = rustango::migrate::migrate_embedded_v2(pool, &[]).await;
    if let Err(e) = &report {
        eprintln!("exit code {}", MigrateExit::of(e).code());
    }
    report.map(|_| ())
}
```

## Options

- `make --app <app>`; `make --fill table.column=<value>` for a new required column on a table with rows.
- `down --to <id>`; under tenancy add `--registry`, `--tenant <slug>` or `--all-tenants`.
- `[migrate] boot = "migrate"` (default), `"wait"` or `"off"`: what the server does at start.

## Errors

- Exit 65: a file is refused or a flag is wrong, a rerun changes nothing; read the message or its `MV2-E…` code. 69: a lock, try again. 75: stopped, the next run goes on. 1: a statement failed.

## Traps

- Two engines exist. New projects use engine v2, the `dbmigrate` verbs. Older projects and MariaDB use v1: `makemigrations`, `migrate`, `downgrade`. The wrong verb is refused and names the right one.
- Drops, renames and NOT NULL go to a second file with `phase: contract`. Ship it when no old code runs any more.
- Never edit a file that ran somewhere. Write a new one.
- Only data steps (`data_sql`, `raw_sql`) are written by hand, in a new file; then run `dbmigrate check`.

## Full guide

[Migrations v2](https://github.com/ujeenet/rustango/blob/main/docs/migrations-v2.md) · [Engine v1](https://github.com/ujeenet/rustango/blob/main/docs/migrations.md) · [Commands](https://github.com/ujeenet/rustango/blob/main/docs/manage.md)
