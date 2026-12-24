# Warehouse console

Three companies use one app. Each company is a **tenant**: it has its own tables, its own users and its own jobs, and it
never sees the others. You do everything in the rustango admin.

It shows [runtime tables](../../docs/runtime-models.md) (tables your code does not know), [tenants](../../docs/tenancy.md),
[background jobs](../../docs/jobs.md) and [schedules](../../docs/schedules.md) working together.

People make their own tables here, in the browser. The app has no code for that: the console of `rustango-dynmodels`
does it, see [Build a data warehouse](../../docs/data-warehouse.md).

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
| `editor` | Make and change tables, work with rows, start imports and summaries |
| `viewer` | Only look |
| `nobody` | Sign in, and see nothing |

Who makes a table may work in it at once. Nobody else sees it until you share it: choose what each role may do under
**Who may see and edit this**. You find it on the form of a new table, and later on the page of the table. Only `admin`
can drop a table.

The password of all four is `password`. It is in `.env`, for this local demo only.

## What to click

1. Sign in as `admin` and open **Warehouse**, then **New table**. Give it a name and some columns, such as a text and a
   date. Then add rows. Now look at another tenant: your table is not there. All three have a table **Orders**, each with
   other columns.
2. Make a second table with a column of the type "Link to a table". When you add a row, you pick the other row from a
   list. On the page of the table you can also add, change, rename and drop columns.
3. Open the rows of a table and click **Import**. Choose a CSV file and say which column goes where. A job saves the
   rows, and a second file can change them.
4. **CSV imports**, then "First orders", then **Start import**. A job reads the file. Load the page again to see how many
   lines are done and which ones are bad.
5. **Summaries**, open one, then **Build summary**. The result is in **Summary lines**. It runs again every night: see
   **Schedules**.
6. **Jobs** shows what ran, and what failed.

The rows are also there as JSON:

```bash
curl -u viewer http://acme.localhost:8099/api/tables/ud_orders
```

## How it works

- An import saves 200 lines at a time, together with how far it got. If the server dies, the job goes on from there after
  about a minute. No line is lost and none is there twice.
- Files that people import wait in the folder `var/files`. Do you run more than one server? Then give
  `Console::storage` a place that all of them reach.
- Table names must start with `ud_`, so nobody can reach the app's own tables.
- To run the jobs in a process of their own: `cargo run -- run-workers`.
