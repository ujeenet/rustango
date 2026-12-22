# `tenant_user_extension` — extra columns on `rustango_users`

Minimal demo of the [`rustango::tenancy::TenantUserModel`](https://docs.rs/rustango/latest/rustango/tenancy/trait.TenantUserModel.html)
trait. The `AppUser` model in [`src/models.rs`](src/models.rs) replaces
the framework's `User` for tenant storage and adds two typed columns
(`display_name`, `timezone`) inline on `rustango_users`.

## What this example shows

- Implementing `TenantUserModel` on a `#[derive(Model)]` struct that
  declares all nine framework-required columns plus extras.
- Wiring the override through `Cli::user_model::<AppUser>()` in
  [`src/main.rs`](src/main.rs), which checks the schema at startup.
  Because `AppUser` names the `rustango_users` table, it replaces the
  framework's `User` in the generated system migration, so
  `CREATE TABLE rustango_users` carries the extras.
- Reading the extras via the ORM — see
  [`src/api.rs`](src/api.rs) for the `GET /users/{username}`
  handler. It answers 401 without a tenant session cookie.
- Schema-validation invariants — the test in
  [`tests/bootstrap_migration.rs`](tests/bootstrap_migration.rs)
  asserts the bootstrap migration includes the extras and the
  framework's required columns, with no DB needed.

## Run end-to-end

Requires Postgres reachable at `DATABASE_URL` (the standard
`docker compose up -d postgres` from any rustango project works).

```bash
cd crates/rustango/examples/tenant_user_extension

# Sanity check (no DB)
cargo test --test bootstrap_migration

# Export the URL first. Every verb below opens a pool — only `help`,
# `version`, `docs`, `startapp`, `showurls` and `showmodels` are
# pool-free, so anything else fails with `missing env var 'DATABASE_URL'`
# before it does any work.
export DATABASE_URL=postgres://rustango:rustango@localhost:5432/rustango_demo
# Login cookies work without HTTPS.
export RUSTANGO_ENV=dev

# Apply registry + tenant migrations. The framework tables are generated
# from the models and applied here — there is no separate materialize
# step any more (`init-tenancy` is now a no-op kept so old scripts keep
# working).
cargo run -- migrate

# Provision a tenant + user
cargo run -- create-operator admin --password Letmein-admin-1
cargo run -- create-tenant acme --display-name "ACME Inc" \
                  --host-pattern acme.localhost
cargo run -- create-user acme alice --password Tenant-pw-2026 --superuser

# Serve. Requests to acme.localhost:8080 land in the `acme` tenant.
cargo run

# In another terminal: GET the login form (seeds the CSRF cookie and
# token), log in with that token, then read the extras.
CSRF=$(curl -sc /tmp/c.txt -H "Host: acme.localhost" http://127.0.0.1:8080/login \
       | sed -n 's/.*name="_csrf" value="\([^"]*\)".*/\1/p' | head -1)
curl -sb /tmp/c.txt -c /tmp/c.txt -H "Host: acme.localhost" \
     -d "username=alice&password=Tenant-pw-2026&_csrf=$CSRF" \
     http://127.0.0.1:8080/login >/dev/null
curl -sb /tmp/c.txt -H "Host: acme.localhost" http://127.0.0.1:8080/users/alice
# → {"id":1,"username":"alice","display_name":"","timezone":"UTC","is_superuser":true}
```

`display_name` and `timezone` come up empty / `UTC` because
`create-user` doesn't write to extras (the framework command knows
only the core columns). Set them with a regular `UPDATE` or
through your own admin / form / API — they're application data.

### Admin

Browse to <http://acme.localhost:8080/admin/> after logging in. The
sidebar shows `Project → AppUser`; clicking through renders
`AppUser`'s `list_display` (with `display_name` and `timezone`
columns) and the detail view exposes every column on the row. The
admin's table-keyed lookup deduplicates by picking the richer schema
when two models share a table name — `AppUser` has more fields than
the framework's `User`, so it wins. See
[`crates/rustango/src/admin/helpers.rs::inventory_entries_dedup_by_table`](../../src/admin/helpers.rs)
for the dedup rule.

## Using a custom user model in a scaffolded project

A project from `cargo rustango new --template tenant` starts with an
empty `system/migrations/` folder. Add the `AppUser` model and the
`.user_model::<AppUser>()` call before the first `makemigrations` or
`migrate`, and the generated `CREATE TABLE rustango_users` carries
your extras. On a project that already ran `migrate`, the extras
arrive as `AddColumn` steps instead (see below).

## Constraints

- `AppUser` declares every framework column verbatim
  (`id, username, password_hash, is_superuser, active, created_at,
  data, password_changed_at, sessions_revoked_at`). Missing one trips
  `validate_tenant_user_schema` — covered by
  `tests/bootstrap_migration.rs::validate_accepts_app_user`.
- To add more extras later, add the field to `AppUser` and run
  `cargo run -- makemigrations`. Both `User` and `AppUser` declare
  `rustango_users`; the generator keeps your model and writes an
  `AddColumn` step to `system/migrations/` (the framework's own
  chain, next to `migrations/`). Review and commit that file, then
  `cargo run -- migrate`. `migrate` also generates the step itself if
  you skip `makemigrations`, but commit the file so every deploy runs
  the same chain.
- Extras must be `NULL`-able or carry `default = "…"` so the
  `AddColumn` step applies cleanly to tenants that already have users.
- Framework auth still reads the core columns by name; your code reads
  the extras through `AppUser` (e.g. `AppUser::objects().fetch_on(...)`).
