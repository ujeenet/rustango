# Contributing

Bug reports, fixes and better docs are all welcome. For a new feature, please open an issue first, so that nobody writes code we can't take.

## Set up

You need Rust 1.94 or newer. SQLite needs no server; PostgreSQL and MySQL are only for the tests that talk to them.

```bash
git clone https://github.com/ujeenet/rustango
cd rustango
bin/install-hooks.sh          # checks formatting and secrets before a commit
cargo test -p rustango --no-default-features --features sqlite,tenancy --lib
```

## Make a change

1. Branch from `develop`, and open the pull request against `develop`.
2. Write a test that fails without your change.
3. Run `cargo fmt` and the tests near your change, for example `cargo test -p rustango --all-features --test orm_dialect_tri`. CI runs everything on all databases.
4. Add a line to `CHANGELOG.md` under `[Unreleased]`. If existing code has to change, say how in `UPGRADING.md`.
5. Update the page in `docs/` when behaviour changes. The code on those pages is compiled by tests.

## House rules

- **Every feature works on PostgreSQL, MySQL and SQLite.** If a database can't do it, return a clear error.
- **No SQL written by hand.** Use the ORM. If it can't say what you need, extend the ORM.
- **Comments say why, in a line or two.** No issue numbers and no history; git keeps both.
- **No warnings.** CI fails on them, with each feature alone and with all together.

[API conventions](docs/api-conventions.md) and [architecture](docs/architecture.md) go deeper. [Testing](docs/testing.md) explains how to run the tests that need a database.

By contributing you agree that your work is licensed under MIT or Apache 2.0, as the project is.
