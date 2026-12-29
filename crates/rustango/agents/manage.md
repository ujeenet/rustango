# The app and its commands

`Cli` builds your app: it reads the settings, starts the server, and gives the same binary commands such as `dbmigrate`, `create-admin` and `check`. Cargo features: `manage`, `runserver`, `config`, `runtime`, `http2`; other names: main function, manage.py-style commands, settings, scaffolding, code generators.

## When to use

- Every app: `cargo rustango new myshop`, then edit `src/urls.rs` and `src/main.rs`.
- Don't write files a generator writes: use `startapp`, `make:viewset`, `make:views`, `make:serializer`, `make:job`, `make:test`.

## Cargo feature

`manage`, `runserver`, `config` (default); `runtime` comes with `manage`; `http2` is extra.

## Example

```rust
use rustango::manage::{ArgSpec, Cli};

pub fn app() -> Cli {
    let api = axum::Router::new().route("/ping", axum::routing::get(|| async { "pong" }));
    Cli::new()
        .api(api)
        .with_health() // /health and /ready
        // Your own command: cargo run -- remind alice --days 3
        .command("remind", "Mail a reminder", |ctx, args| async move {
            let a = ArgSpec::new("remind <user> [--days <n>]")
                .positionals(1)
                .option("--days")
                .parse(&args)?;
            let days: u32 = a.value("--days")?.unwrap_or("7").parse()?;
            let _pool = ctx.pool();
            println!("remind {} in {days} days", a.required(0)?);
            Ok(())
        })
}
// In main: `app().run().await`
```

```bash
cargo run                            # start the server
cargo run -- startapp blog           # a new module
cargo run -- check                   # settings, models, migrations
cargo run -- check --deploy          # more checks, before production
cargo run -- showmodels              # every model; also showurls
cargo run -- --help                  # every command your features have
```

## Options

- The database: `DB_HOST`, `DB_USER`, `DB_NAME`, `DB_PASSWORD_FILE` and so on, or `DATABASE_URL`. A complete `DB_*` set wins, except over a `DATABASE_URL` typed in the shell when `DB_*` comes from `.env`.
- Settings: `config/default.toml`, then `config/<env>_settings.toml`, then `RUSTANGO__SECTION__KEY`. `RUSTANGO_ENV` picks the file.
- `RUSTANGO_SERVE_RUNTIME=per-core`: one runtime per CPU core, faster under load; handlers must never block, and the pool needs 2 × (cores + 1) connections. Default `shared`; an error on Windows.
- `Cli`: `.nest_with("/admin", f)` (`f` gets the pool), `.jobs(..)`, `.scheduler(..)`, `.mailer(..)`, `.tenancy()`, `.with_csrf()`, `.error_format(..)`.
- Tenants: `--tenant acme` or `--all-tenants` runs your own command for one or for all; read `ctx.tenant_pool()`.

## Errors

- Wrong arguments exit 65 in every command, `--help` exits 0, another failure exits 1. In your own command return `ArgError::new("..")` for a bad value.
- Two commands with one name stop the start with a message.

## Traps

- Don't open the database in `main` yourself: use `nest_with`, or commands such as `dbmigrate make` need a running database.
- `Cli` reads settings only when you call `.with_settings_from_env()`; a generated project does.
- Secrets go to the environment, not to `config/*.toml`.

## Full guide

[Commands](https://github.com/ujeenet/rustango/blob/main/docs/manage.md) · [Scaffolding](https://github.com/ujeenet/rustango/blob/main/docs/scaffolding.md)
