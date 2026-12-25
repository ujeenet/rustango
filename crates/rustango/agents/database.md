# Database, pools and raw SQL

`Pool` is the connection to PostgreSQL, MySQL or SQLite; the same code runs on all three, and raw SQL is there for the rare case the ORM cannot do. Cargo features: `postgres`, `mysql`, `sqlite`; other names: connection pool, `DATABASE_URL`, sqlx, raw query, SQL escape hatch.

## When to use

- The pool: everywhere, you pass `&pool` to each ORM call.
- Raw SQL: a query the ORM cannot write, such as a special database function.
- Don't use raw SQL for filters, joins, counts and upserts ([queries](queries.md)), nor for tables you find at run time ([dynamic models](dynamic-models.md)).

## Cargo feature

`postgres` (default), `mysql`, `sqlite`. To leave PostgreSQL out: `default-features = false` and name `batteries`.

## Example

```rust
use rustango::core::SqlValue;
use rustango::sql::{raw_execute_pool, raw_query_pool, Pool};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // An app gets its pool from `Cli`; a tenant handler from `t.pool()`.
    let pool = Pool::connect("sqlite::memory:").await?;
    raw_execute_pool("CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER)", vec![], &pool).await?;

    // Values go in the list, never into the text.
    let values = vec![SqlValue::I64(5)];
    let changed = raw_execute_pool("INSERT INTO t (n) VALUES (?)", values, &pool).await?;
    assert_eq!(changed, 1);

    let rows: Vec<(i64, i64)> =
        raw_query_pool("SELECT id, n FROM t WHERE n > ?", vec![SqlValue::I64(1)], &pool).await?;
    assert_eq!(rows, vec![(1, 5)]);
    Ok(())
}
```

## Options

- Address: `DB_DRIVER` (`postgres`, `mysql`, `sqlite`), `DB_HOST`, `DB_PORT`, `DB_USER`, `DB_PASSWORD` or `DB_PASSWORD_FILE`, `DB_NAME`, `DB_PARAMS`. SQLite: `DB_NAME` is the file. Or one `DATABASE_URL`; a complete `DB_*` set wins over it, but a URL from the shell wins over `DB_*` from `.env` (loaded with `rustango::env::load_dotenv()`).
- `[database]`: `pool_max_size` (10), `pool_min_size`, `pool_acquire_timeout_secs` (5), `sqlite_synchronous`. The environment names differ: `RUSTANGO_DB_MAX_CONNECTIONS`, `RUSTANGO_DB_MIN_CONNECTIONS`, `RUSTANGO_DB_ACQUIRE_TIMEOUT_SECS`, `RUSTANGO_DB_SQLITE_SYNCHRONOUS`.
- `raw_query_on(.., &mut conn)` with `pool.acquire()`: several statements on one connection.
- One driver only: `pool.as_postgres()`, `as_mysql()`, `as_sqlite()`.

## Errors

- `PoolError::Connect` names the cause without the password. `ExecError`: a statement failed.

## Traps

- PostgreSQL writes `$1`, MySQL and SQLite write `?`. The ORM hides this, raw SQL does not.
- Never put a value into the SQL text with `format!`: that is an SQL injection.
- Set the pool sizes before the first connection, and count: servers × pool size must stay below the database's limit.
- Raw SQL skips soft delete, validation and the audit log.

## Full guide

[Raw SQL](https://github.com/ujeenet/rustango/blob/main/docs/orm.md#raw-sql-escape-hatch) · [Pool tuning](https://github.com/ujeenet/rustango/blob/main/docs/database-tuning.md)
