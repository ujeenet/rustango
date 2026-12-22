# Database tuning

Every database connection your app makes comes from a **pool** — a set of
connections kept open and handed out to requests. The pool's defaults are
chosen by the driver, not by your workload, and the defaults are wrong for
most production deployments in at least one way.

This page explains what each knob does, what goes wrong when it is left
alone, and where to set it. For the bigger picture (allocator, worker threads,
middleware, how to measure), see [Making Rustango fast on axum](speed-tuning.md).

## Where the database is

Before the pool can open anything, the app needs an address. Give it in parts,
as environment variables or in `[database]`:

| variable | `[database]` key | what it is |
|---|---|---|
| `DB_DRIVER` | `driver` | `postgres` (the default), `mysql` (MariaDB too) or `sqlite` |
| `DB_HOST` | `host` | The server's name or IP address. A value that starts with `/` is a socket: a folder for PostgreSQL, a file for MySQL |
| `DB_PORT` | `port` | Unset: 5432 for PostgreSQL, 3306 for MySQL |
| `DB_USER` | `user` | The login |
| `DB_PASSWORD` | `password` | Written as it is, `@` and `/` too: nothing to escape |
| `DB_PASSWORD_FILE` | `password_file` | A file that holds the password, as Docker and Kubernetes secrets do. Set this or the password, not both |
| `DB_NAME` | `name` | The database. For SQLite, the path of the file |
| `DB_PARAMS` | `params` | Extra options, such as `sslmode=require` |

Or give it in one line: `DATABASE_URL`, or `url` in `[database]`. In that form
you must escape special characters in the password yourself.

**Which one is used?** Rustango looks in three places and takes the first one
that has an address:

1. `DB_*` and `DATABASE_URL`
2. `RUSTANGO__DATABASE__HOST`, `RUSTANGO__DATABASE__URL` and the others
3. `[database]` in the settings files. The prod tier refuses an address here,
   and next to `RUSTANGO__DATABASE__*` it takes only the `driver` from the file

If one place has both the parts and a URL, the parts win when they are
**complete**:

| the URL is for | complete means |
|---|---|
| PostgreSQL | `DB_HOST`, `DB_USER` and `DB_NAME` |
| MySQL or SQLite | the same three and `DB_DRIVER` |
| anything, and you want SQLite | `DB_DRIVER=sqlite` and `DB_NAME` |

The parts must also cover what the URL has:

- a password in the URL: set `DB_PASSWORD` or `DB_PASSWORD_FILE` too;
- a URL that requires TLS (`sslmode=require` or stricter, or a certificate):
  put the TLS option in `DB_PARAMS` too.

If a part is missing, the URL stays in use, and the warning names the part. So one forgotten `DB_HOST` cannot
send your app, or your migrations, to another database. Both ways the log has
one warning that names the address in use, without the password, and
`check --deploy` shows it too. `cargo run -- db:info` tells you where you are
connected.

With no URL at all, `DB_USER` and `DB_NAME` are enough, and the host is
`localhost`.

**And the `.env` file?** `rustango::env::load_dotenv()` reads it at start. What
you set in the shell, or in the container, is stronger than the file:

| in the shell | in `.env` | used |
|---|---|---|
| `DATABASE_URL` | the parts | `DATABASE_URL` |
| all the parts | `DATABASE_URL` | the parts |
| `DB_NAME=other` | all the parts | the parts, with the name `other` |
| `DB_PASSWORD` | the other parts | all of them together |

So `DATABASE_URL=… cargo run -- migrate` changes the database you name, whatever
the `.env` file says.

> **Loading `.env` with another crate?** Then Rustango cannot see which values
> came from the file, and treats all of them as set in the shell. Parts from the
> file then win over a `DATABASE_URL` you type.

## Why tune at all

Four failures, each caused by a different default:

**Your tenth concurrent request waits.** The driver's default pool holds
**10** connections. Request eleven does not fail — it *queues*, and your
p99 latency climbs while CPU sits idle. Nothing in the logs says "pool
exhausted"; you see slow requests.

**One unreachable database takes down the whole server.** When a
connection cannot be acquired, the caller waits. The driver's default is
30 seconds, which is a batch-tool number: on a request path it means a
worker is pinned for half a minute per request, so an outage of one
database saturates every worker and takes down surfaces that never touch
it. Rustango defaults this to **5 seconds** for that reason.

**Connections die quietly and the next request pays.** A load balancer,
a firewall, or PostgreSQL's own `idle_in_transaction_session_timeout`
will close a connection that has sat idle. Your pool does not know. The
next request to borrow it gets a broken pipe — intermittently, under low
traffic, which is the hardest kind of bug to reproduce.

**A failover or a credential rotation does not take effect.** Pooled
connections are long-lived by design. After a failover, or after a
rotated password, a pool can keep using connections opened against the
old server or the old credentials until something forces them closed.

## Where to set it

Three places. **Higher in this list wins**, so a deploy-time emergency
override never needs a config push and a restart of your config pipeline.

| | where | use it for |
|---|---|---|
| 1 | environment variables | per-deployment overrides, secrets managers, emergency retuning |
| 2 | `[database]` in your settings tier | the values your project normally runs with, in version control |
| 3 | framework defaults | what you get when you set nothing |

### In a settings tier

Settings live in `config/*_settings.toml`, one file per environment.
Put the values your project normally runs with in the tier they belong
to — development values in `dev_settings.toml`, production values in
`prod_settings.toml`:

```toml
[database]
pool_max_size             = 50
pool_min_size             = 5
pool_acquire_timeout_secs = 5
pool_idle_timeout_secs    = 600
pool_max_lifetime_secs    = 1800
```

### As environment variables

Every knob has an environment override, which takes precedence over the
TOML:

```bash
RUSTANGO_DB_MAX_CONNECTIONS=50
RUSTANGO_DB_MIN_CONNECTIONS=5
RUSTANGO_DB_ACQUIRE_TIMEOUT_SECS=5
RUSTANGO_DB_IDLE_TIMEOUT_SECS=600
RUSTANGO_DB_MAX_LIFETIME_SECS=1800
```

A value that is not a positive whole number is **ignored with a warning**
rather than obeyed — a typo should not silently take a bound to zero, and
should not fail a boot either.

### One ordering rule

Settings are applied to pools by `Cli::with_settings(...)`. Call it
**before** anything opens a database connection. A pool built earlier
runs on environment defaults, and the framework logs a warning naming how
many pools that happened to, rather than leaving you to discover it under
load.

## The parameters

| setting | environment variable | default | what it does |
|---|---|---|---|
| `pool_max_size` | `RUSTANGO_DB_MAX_CONNECTIONS` | 10 (driver) | Most connections the pool will open. Requests beyond this queue. |
| `pool_min_size` | `RUSTANGO_DB_MIN_CONNECTIONS` | 0 (driver) | Connections kept open even when idle. |
| `pool_acquire_timeout_secs` | `RUSTANGO_DB_ACQUIRE_TIMEOUT_SECS` | 5 | How long a caller waits for a connection before erroring. |
| `pool_idle_timeout_secs` | `RUSTANGO_DB_IDLE_TIMEOUT_SECS` | 10 min (driver) | Close a connection that has sat idle this long. |
| `pool_max_lifetime_secs` | `RUSTANGO_DB_MAX_LIFETIME_SECS` | 30 min (driver) | Close a connection this old regardless of use. |
| `pool_test_before_acquire` | `RUSTANGO_DB_TEST_BEFORE_ACQUIRE` | `false` | Ping each connection before a checkout. Off, only connections idle past `RUSTANGO_DB_IDLE_PING_SECS` are pinged. |
| `pool_idle_ping_secs` | `RUSTANGO_DB_IDLE_PING_SECS` | 30 | With the ping off, ping a connection idle at least this long before handing it out. |
| `sqlite_synchronous` | `RUSTANGO_DB_SQLITE_SYNCHRONOUS` | `normal` under WAL | SQLite only: `off`, `normal`, `full` or `extra`. See below. |
| `sqlite_memory_stats` | `RUSTANGO_DB_SQLITE_MEMORY_STATS` | `false` | SQLite only: keep SQLite's memory statistics. See below. |
| `sqlite_checkpoint_ms` | `RUSTANGO_DB_SQLITE_CHECKPOINT_MS` | 1000 | SQLite only: how often a file-backed pool checkpoints its WAL; `0` turns it off. See below. |

The pool is rustango's own (`rustango::sql::DbPool`), over sqlx's drivers. A
connection goes back to it without a ping; see [The pool types](#the-pool-types).

Leaving a knob unset is not the same as setting it to zero. Unset means
*the driver's own default applies* — the behaviour you had before the
knob existed.

### `pool_max_size`

The ceiling on concurrent database work. Raise it when requests are
queueing for connections; the symptom is latency that grows with traffic
while the database itself is not busy.

**It is a ceiling, not a target** — the pool opens connections on demand
and only up to this number.

The important constraint is on the *other* side: your database server has
its own connection limit (PostgreSQL's `max_connections`, typically 100).
The sum of every pool across every replica must stay under it, or new
connections are refused. Ten pods with `pool_max_size = 50` is 500
connections against a server that allows 100.

### `pool_min_size`

Connections kept open even when nothing is using them. The point is
latency: with `0`, the first request after a quiet period pays the full
TCP, TLS and authentication round-trip before any query runs.

Set it to cover your idle baseline, not your peak. Connections held open
cost resources on the server too.

### `pool_acquire_timeout_secs`

How long a caller waits for a connection before giving up — covering
**both** dialling a new connection and queueing for a free one.

This is the knob that decides how your app behaves when the database is
unreachable. Too high and workers pin waiting on a database that will
never answer; too low and a legitimate traffic spike, where queueing is
real and productive work, turns into errors.

The default of 5 seconds is deliberately tighter than the driver's 30.
Raise it if you have long-running queries and a saturated-but-healthy
pool; lower it if you would rather shed load quickly.

### `pool_idle_timeout_secs`

Closes connections that have sat unused. Set this **below** whatever the
shortest idle timeout is on the path between your app and the database —
a load balancer, a proxy, a firewall's connection table, or the database
server's own idle timeouts. If something else closes the connection
first, your pool hands out a dead one.

10 minutes is a common starting point.

### `pool_max_lifetime_secs`

Closes connections after a fixed age, whether or not they are healthy.
This is the knob that makes failovers and credential rotations actually
take effect: without it, a pool can keep talking to the server it
connected to at boot.

30 minutes is a common starting point. Shorter if you lease credentials
from a secrets manager with a short TTL.

## Backends differ

**SQLite is not a server**, and pool sizing does not mean the same thing.
SQLite serialises writers globally — one writer at a time, whatever the
pool size — so raising `pool_max_size` adds read concurrency but never
write concurrency. An in-memory database is one database shared by every
connection of the pool: `sqlite::memory:` and `?mode=memory` both turn on
the shared cache. Only `cache=private` gives each connection its own
empty database.

**SQLite commits under WAL use `synchronous = NORMAL`** unless you set
`sqlite_synchronous`. A commit then skips its `fsync`, so writes are much
faster. An app crash loses nothing. A power cut or OS crash can lose the
last commits, but does not corrupt the file. Set `full` when every
acknowledged write must survive a power cut.

**SQLite's memory statistics are off.** With them on, every SQLite
allocation takes one lock shared by the whole process, and a busy list
endpoint spends most of its time waiting on it. rustango turns them off at
boot, in `configure_pools` (which `Cli::with_settings` calls), unless a
SQLite pool was opened before. Set `sqlite_memory_stats = true` if you read
`sqlite3_memory_used`. An app that opens SQLite itself before that, or never
calls `configure_pools`, can build SQLite with
`LIBSQLITE3_FLAGS=-DSQLITE_DEFAULT_MEMSTATUS=0` instead. An app without `Cli`, such as
[one on actix-web](actix-web.md#step-3-pool-settings-come-first), calls
`configure_pools` itself before its first `Pool::connect`.

**SQLite reads `"x"` only as a name.** By default SQLite takes a
double-quoted name that is not a column as the string `'x'`, so a query
naming a dropped column would return the name as its value. rustango turns
that off on every SQLite connection the process opens once a rustango SQLite
pool is built: such a query fails with `no such column`. In raw SQL, quote
strings with single quotes.

**A file-backed SQLite pool checkpoints its WAL.** Under steady writes
SQLite's own checkpoint never finds a moment to reset the WAL, so the file
grows without limit. Every second, while the WAL is over 4 MB, the pool
copies it into the database without taking the write lock. Past 64 MB (the
`journal_size_limit` it sets) it truncates the WAL instead: that holds
writers back for at most 100 ms, and a busy truncate is retried on the next
tick. It costs one connection and one thread per pool while writes happen;
the connection closes after 30 idle ticks. Tenant pools on SQLite do the
same, and use WAL and `synchronous` like the registry pool.

**PostgreSQL and MySQL** both enforce a server-side connection limit.
Size your pools against that budget across all replicas, and remember
that connection poolers such as PgBouncer change the arithmetic.
PgBouncer keeps one server pool per user, and schema tenants log in as
their own roles, so cap the total with `max_db_connections`, not
`default_pool_size` alone.

**Naming the backend.** `[database] backend` takes `"postgres"`, `"mysql"` or `"sqlite"`. You rarely need it: left out, the backend is read from the URL scheme. It is a promise, not a switch. The URL still decides what the app connects to, and `check --deploy` reports a `backend` that disagrees with it. It also warns when `backend` is not `postgres` and the `tenancy` feature is on, because schema-mode tenants need Postgres.

```toml
[database]
backend = "postgres"
```

## The pool types

`rustango::sql::Pool`, the handle every ORM call takes, holds rustango's own
pool over sqlx's drivers. You need the typed pool only when you call sqlx
yourself, hold a raw connection, or build a pool by hand.

| Type | What it is |
|---|---|
| `DbPool<DB>` | The pool. Cloning is cheap and shares it. `&DbPool` runs sqlx queries. |
| `PgPool` / `MySqlPool` / `SqlitePool` | `DbPool` for one backend (feature `postgres` / `mysql` / `sqlite`). |
| `DbPoolOptions<DB>` (`PgPoolOptions`, …) | The builder. Same method names as sqlx's `PoolOptions`. |
| `DbConn<DB>` | One checked-out connection. Derefs to the driver connection (`sqlx::PgConnection`, …) and goes back to the pool on drop. |
| `DbTx<'_, DB>` | A transaction on one connection: `commit()` or `rollback()`. Derefs to the driver connection. |

`Pool::connect(url)` and `Pool::connect_from_env()` build the pool with the
`[database]` settings above. To build one yourself, use the options and turn
the result into a `Pool` with `From`:

```rust
use std::time::Duration;
use rustango::sql::{Pool, SqlitePool, SqlitePoolOptions};

let typed: SqlitePool = SqlitePoolOptions::new()
    .max_connections(4)
    .acquire_timeout(Duration::from_secs(5))
    // Runs on each new connection. An error drops it and tries again.
    .after_connect(|conn| Box::pin(async move {
        sqlx::query("PRAGMA foreign_keys = ON").execute(&mut *conn).await?;
        Ok(())
    }))
    .connect("sqlite::memory:")
    .await?;

// `&typed` is a sqlx executor.
let (one,): (i64,) = sqlx::query_as("SELECT 1").fetch_one(&typed).await?;

// One connection for several queries. Pass `&mut conn`, not `&mut *conn`.
let mut conn = typed.acquire().await?;
sqlx::query("CREATE TABLE note (id INTEGER PRIMARY KEY, body TEXT)").execute(&mut conn).await?;
drop(conn);

// A transaction: run its queries through `&mut *tx`.
let mut tx = typed.begin().await?;
sqlx::query("INSERT INTO note (body) VALUES ('hi')").execute(&mut *tx).await?;
tx.commit().await?;

// The ORM takes the `Pool`; `as_sqlite()` borrows the typed pool back.
let pool = Pool::from(typed);
assert!(pool.as_sqlite().is_some());
```

A pool built this way gets only what its URL says. `Pool::connect` and the
typed `Pool::connect_postgres` / `connect_mysql` / `connect_sqlite` also apply
the `[database]` settings, and on SQLite turn on foreign keys, a 5 s busy
timeout, WAL for a file and the `synchronous` setting. Use them unless you
need a hook or a size of your own.

**Options and their defaults.** `DbPoolOptions::new()` starts from these.
`Pool::connect` changes the acquire timeout to 5 s and applies the
`[database]` settings on top.

| Method | Default | What it does |
|---|---|---|
| `max_connections(n)` | 10 | Most connections open at once. `0` is read as 1. |
| `min_connections(n)` | 0 | Connections kept open while idle. Capped at `max_connections`. |
| `acquire_timeout(d)` | 30 s | How long a checkout waits, queueing and connecting included. |
| `idle_timeout(d)` | 10 min | Close a connection idle this long. `None` keeps it. |
| `max_lifetime(d)` | 30 min | Close a connection this old. `None` keeps it. |
| `test_before_acquire(on)` | `false` | Ping every connection before a checkout. |
| `idle_ping_after(d)` | 30 s | With the test off, ping only a connection idle this long. |
| `after_connect(f)` | none | Run `f(&mut conn)` on each new connection. |

`connect(url)` opens `min_connections` (at least one), so a bad address fails
there. `connect_lazy(url)` connects on first use. On the pool, `size()`,
`num_idle()`, `options()`, `connect_options()`, `set_connect_options(..)`
(new connections use new credentials), `try_acquire()` and `close()` work as
their names say.

**Returning a connection.** A connection goes back without a ping, which
halves the round trips of a short query. It is closed instead of reused when:

- its query was cancelled while the driver waited on the server;
- a `DbTx` was dropped while its `commit` or `rollback` was in flight;
- you called `conn.close_on_drop()`. Call it after a raw `BEGIN`, or after you
  change session state (`SET ...`) the next caller must not see.

One left between rows of a result, or used through a bare `&mut *conn`, is
pinged first, which drains it. A `DbTx` dropped without `commit` or `rollback`
is rolled back by that ping and kept, so a SQLite in-memory or attached
database on it survives; a failed rollback closes it. `conn.detach()` takes the driver connection out
of the pool for good.

**Errors.** `acquire` and `begin` return `sqlx::Error`: `PoolTimedOut` past
the acquire timeout, `PoolClosed` after `close()`, or the driver's connect
error. `Pool::connect` returns `PoolError`: `UnsupportedScheme`,
`FeatureNotEnabled` (the URL's backend is not compiled in) or `Connect`
(with a `ConnectDiagnosis`).

**What changed from sqlx's pool.** `after_connect` takes one argument
(`|conn|`). There is no `before_acquire` or `after_release`: use
`test_before_acquire` or `idle_ping_after`. `sqlx::Acquire` is not
implemented: call `pool.acquire()` or `conn.begin()`. `From<sqlx::PgPool> for
Pool` is gone. See [UPGRADING](https://github.com/ujeenet/rustango/blob/main/UPGRADING.md).

**Backends.**

- PostgreSQL: `sqlx::postgres::PgListener` needs a sqlx pool. Build a
  one-connection `sqlx::postgres::PgPoolOptions` pool from
  `pg.connect_options()` for it.
- MySQL: nothing differs.
- SQLite: an in-memory pool keeps one extra connection open, so the
  database outlives the connections you drop. A file-backed pool runs the
  WAL checkpoint described above.

**Tenancy.** Tenant pools are `DbPool`s too, built from `TenantPoolsConfig`
and `[tenancy]`, not from `[database]`. `TenantDb::into_pool` turns a `DbPool<DB>` into a
`Pool`. If you change session state on a raw tenant connection yourself,
call `close_on_drop()` so a later checkout does not inherit it.

## Connection options, which are a different thing

The knobs above are about the *pool*. Options about a single
*connection* — TLS, connection timeouts, the application name the server
sees — go in `DB_PARAMS` (`DB_PARAMS=sslmode=require&application_name=myapp`,
in quotes in a shell), or at the end of the connection URL:

```
postgres://user:pw@host:5432/db?sslmode=require&connect_timeout=10&application_name=myapp
mysql://user:pw@host:3306/db?ssl-mode=REQUIRED
sqlite://./dev.db?mode=rwc
```

These are passed through to the driver, so anything the driver's URL
parser accepts works.

**MySQL logins using `caching_sha2_password` (the MySQL 8 default) need
TLS**: rustango builds the driver without RSA key exchange, so with
`ssl-mode=DISABLED` a login the server has not cached (after a restart or a
password change) is refused. Keep the default `PREFERRED`, or `REQUIRED`. MySQL pools set the connection collation to
`utf8mb4_unicode_ci`; add `collation=…` to `DB_PARAMS` or the URL for another one.

## Tenant pools

In a multi-tenant app, each database-mode tenant gets its own pool, and
those are configured separately, under `[tenancy]` or through
`TenantPoolsConfig` — see [Tenant-pool tuning](manage.md#tenant-pool-tuning)
in the `manage` guide. Their defaults
differ from the primary pool's; in particular the tenant acquire timeout
is more generous (30 seconds), which is worth reviewing if you run many tenants
against databases that can become unreachable independently.
