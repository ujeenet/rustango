# Transactions

`atomic` runs several database calls as one: all are saved, or none. It is part of the core and needs no cargo feature; other names: transaction, commit, rollback, savepoint, deadlock retry, `on_commit`.

## When to use

- Use `atomic` when two or more writes belong together.
- Use `atomic_retry` when two requests may fight for the same rows (deadlocks).
- Don't use it for one `save`: a single write is already safe. For a counter use `F("views") + 1`, see [queries](queries.md).

## Cargo feature

None.

## Example

```rust
use rustango::prelude::*;
use rustango::sql::{atomic, atomic_retry, ExecError, Pool, RetryOptions};

#[derive(Model, Debug, Clone)]
#[rustango(table = "accounts")]
pub struct Account {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub balance: i64,
}

async fn transfer(pool: &Pool, from: i64, to: i64, amount: i64) -> Result<(), ExecError> {
    let p = pool.clone(); // the block must own what it uses
    atomic(pool, move |_tx| {
        Box::pin(async move {
            let mut a = Account::find_or_fail(from, &p).await?;
            a.balance -= amount;
            let mut b = Account::find_or_fail(to, &p).await?;
            b.balance += amount;
            a.save(&p).await?;
            b.save(&p).await.map(|_| ()) // Ok commits, Err undoes both saves
        })
    }).await
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let pool = Pool::connect("sqlite::memory:").await?;
    rustango::testkit::create_tables_for::<Account>(&pool).await?;
    let mut two = [10, 10].map(|balance| Account { id: Auto::Unset, balance });
    Account::bulk_insert(&mut two, &pool).await?;
    transfer(&pool, 1, 2, 5).await?;
    assert!(transfer(&pool, 1, 99, 5).await.is_err()); // rolled back
    // Run again after a deadlock, 3 runs at most. Clone inside the closure.
    atomic_retry(&pool, RetryOptions::new(3), |_tx| {
        let p = pool.clone();
        Box::pin(async move { Account::find_or_fail(1, &p).await?.save(&p).await })
    }).await?;
    assert_eq!(Account::find_or_fail(1, &pool).await?.balance, 5);
    Ok(())
}
```

## Options

- `atomic_with(&pool, AtomicOptions::new().isolation(Isolation::Serializable), ..)`. `RetryOptions::new(n)` (1 to 20), `.backoff(first, max)`; the default pause is about 50 ms, doubled up to 2 s.
- The block can end with your own error, any `E: From<ExecError>`; `atomic_retry` also needs `impl RetryError`: `exec_error()` gives the `ExecError` inside, or `None` (never retried). On "type annotations needed" end the block with `Ok::<_, ExecError>(())`.
- A nested `atomic` is a savepoint. `on_commit` runs work after the commit, such as an email. Row locks: `.select_for_update()` on rows you will change, `.for_share()` on rows that must stay as they are; read them with `.fetch_on(..)` on the block's transaction.

## Errors

- `ExecError::NestedAtomic`: two calls at once in the block. `InAtomic`: a second transaction on its pool.
- `err.is_transient()` is true for deadlocks, busy databases and a lock wait that ran out. `InsertQuery::table_lock_wait(limit)`, also on `UpdateQuery`, limits one statement's wait for a table that `ALTER TABLE` holds (MySQL, MariaDB; PostgreSQL refuses it).

## Traps

- Every ORM call with the same pool, or a clone, joins the block. `tokio::spawn`, `pool.acquire()` and another pool do not.
- An email or an API call inside the block cannot be undone. Do it after the commit.
- MySQL commits on `CREATE TABLE` and other schema changes.

## Full guide

[Transactions](https://github.com/ujeenet/rustango/blob/main/docs/transactions.md)
