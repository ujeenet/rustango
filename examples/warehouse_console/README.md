# Warehouse console

Three companies use one app. Each company is a **tenant**: it has its own tables, its own users and its own jobs, and it
never sees the others. You do everything in the rustango admin.

It shows [runtime tables](../../docs/runtime-models.md) (tables your code does not know), [tenants](../../docs/tenancy.md),
[background jobs](../../docs/jobs.md) and [schedules](../../docs/schedules.md) working together.

**Not finished yet:** the app cannot *make* a table such as `ud_orders`. rustango gets this feature, with pages for tables
and rows, in `rustango-dynmodels`. Until then an import says that the table was not found.

## Start

You need Rust and Docker.

```bash
cd examples/warehouse_console
cp .env.example .env
docker compose up -d
cargo run -- dbmigrate apply   # makes the app's tables
cargo run -- setup             # makes the tenants and users
cargo run                      # starts the site and the job workers
```

| Tenant | Address | Where its data is |
|---|---|---|
| acme | <http://acme.localhost:8099/admin> | A schema in the shared database |
| globex | <http://globex.localhost:8099/admin> | A database of its own |
| initech | <http://initech.localhost:8099/admin> | A schema in the shared database |

| User | What they can do |
|---|---|
| `admin` | Everything |
| `editor` | Add and start imports and summaries |
| `viewer` | Only look |
| `nobody` | Sign in, and see nothing |

The password of all four is `password`. It is in `.env`, for this local demo only.

## What to click

1. **Tables** lists the tables of this tenant. All three have an `ud_orders`, each with other columns.
2. **CSV imports**, then "First orders", then **Start import**. A job reads the file. Load the page again to see how many
   lines are done and which ones are bad.
3. **Summaries**, open one, then **Build summary**. The result is in **Summary lines**. It runs again every night: see
   **Schedules**.
4. **Jobs** shows what ran, and what failed.

The rows are also there as JSON:

```bash
curl -u viewer http://acme.localhost:8099/api/tables/ud_orders
```

## How it works

- An import saves 200 lines at a time, together with how far it got. If the server dies, the job goes on from there after
  about a minute. No line is lost and none is there twice.
- Table names must start with `ud_`, so nobody can reach the app's own tables.
- To run the jobs in a process of their own: `cargo run -- run-workers`.
