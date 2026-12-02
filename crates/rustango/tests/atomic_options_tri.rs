//! `atomic_with`: isolation levels and PG transaction settings, applied
//! when the outermost block begins; `in_atomic`.

#![cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]

use rustango::sql::{
    atomic_with, in_atomic, outside_atomic, raw_query_pool, set_in_atomic, AtomicOptions,
    ExecError, Isolation, Pool, SqlError, TxSetting,
};
use rustango::test_assertions::QueryCounter;
use rustango::{tri_dialect_test, Model};

#[derive(Model, Debug, Clone)]
#[rustango(table = "aopt_note")]
#[allow(dead_code)]
pub struct Note {
    #[rustango(primary_key)]
    pub id: i64,
}

fn dialect(pool: &Pool) -> rustango::sql::DialectKind {
    pool.dialect().kind()
}

/// A second, one-connection pool on the same database.
async fn one_conn(pool: &Pool) -> Pool {
    match pool {
        #[cfg(feature = "postgres")]
        Pool::Postgres(p) => Pool::Postgres(
            rustango::sql::sqlx::postgres::PgPoolOptions::new()
                .max_connections(1)
                .connect_with((*p.connect_options()).clone())
                .await
                .unwrap(),
        ),
        #[cfg(feature = "mysql")]
        Pool::Mysql(p) => Pool::Mysql(
            rustango::sql::sqlx::mysql::MySqlPoolOptions::new()
                .max_connections(1)
                .connect_with((*p.connect_options()).clone())
                .await
                .unwrap(),
        ),
        #[cfg(feature = "sqlite")]
        Pool::Sqlite(p) => Pool::Sqlite(
            rustango::sql::sqlx::sqlite::SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with((*p.connect_options()).clone())
                .await
                .unwrap(),
        ),
    }
}

/// PG's current transaction isolation level.
async fn pg_level(pool: &Pool) -> String {
    let rows: Vec<(String,)> = raw_query_pool("SHOW transaction_isolation", vec![], pool)
        .await
        .unwrap();
    rows[0].0.clone()
}

/// Rows `pool` sees before and after `other` commits one more, inside one
/// block: a repeatable read sees no change.
async fn sees_a_concurrent_commit(
    p: &Pool,
    other: &Pool,
    id: i64,
    opts: AtomicOptions,
) -> (usize, usize) {
    let (q, other) = (p.clone(), other.clone());
    atomic_with(p, opts, |_tx| {
        Box::pin(async move {
            use rustango::sql::FetcherPool as _;
            let before = Note::objects().fetch(&q).await?.len();
            Note { id }.insert(&other).await?;
            let after = Note::objects().fetch(&q).await?.len();
            Ok((before, after))
        })
    })
    .await
    .unwrap()
}

/// The level is the block's own; MySQL's does not reach the next transaction.
async fn isolation_level_is_read_back_in_the_block(pool: &Pool) {
    let p = one_conn(pool).await;
    match dialect(pool) {
        rustango::sql::DialectKind::Postgres => {
            let q = p.clone();
            let opts = AtomicOptions::new().isolation(Isolation::Serializable);
            let inside = atomic_with(&p, opts, |_tx| {
                Box::pin(async move { Ok(pg_level(&q).await) })
            })
            .await
            .unwrap();
            assert_eq!(inside, "serializable");
            let q = p.clone();
            let next = rustango::atomic!(&p, |_tx| { Ok::<_, ExecError>(pg_level(&q).await) })
                .await
                .unwrap();
            assert_ne!(next, "serializable", "the level leaked");
        }
        rustango::sql::DialectKind::Mysql => {
            // Proven by behaviour: performance_schema may not be readable.
            let other = one_conn(pool).await;
            let rc = AtomicOptions::new().isolation(Isolation::ReadCommitted);
            assert_eq!(sees_a_concurrent_commit(&p, &other, 1, rc).await, (0, 1));
            // The next block on that connection is back to repeatable read.
            let next = sees_a_concurrent_commit(&p, &other, 2, AtomicOptions::new()).await;
            assert_eq!(next, (1, 1), "the level leaked");
        }
        // SQLite is always serializable: any level is accepted.
        rustango::sql::DialectKind::Sqlite => {
            let opts = AtomicOptions::new().isolation(Isolation::ReadCommitted);
            atomic_with(&p, opts, |_tx| Box::pin(async move { Ok(()) }))
                .await
                .unwrap();
        }
    }
}

/// A PG setting reaches joined reads and is gone after the block; the other
/// backends refuse settings before they begin.
async fn settings_are_transaction_local(pool: &Pool) {
    let p = one_conn(pool).await;
    let q = p.clone();
    let opts = AtomicOptions::new().setting(TxSetting::new("app.account_id", "42").unwrap());
    let read = |pool: Pool| async move {
        let rows: Vec<(Option<String>,)> = raw_query_pool(
            "SELECT current_setting('app.account_id', true)",
            vec![],
            &pool,
        )
        .await
        .unwrap();
        rows.into_iter().next().and_then(|(v,)| v)
    };
    let res = atomic_with(&p, opts, |_tx| Box::pin(async move { Ok(read(q).await) })).await;
    if dialect(pool) != rustango::sql::DialectKind::Postgres {
        assert!(
            matches!(
                res,
                Err(ExecError::Sql(
                    SqlError::OperatorNotSupportedInDialect { .. }
                ))
            ),
            "got {res:?}"
        );
        return;
    }
    assert_eq!(res.unwrap().as_deref(), Some("42"));
    let after = read(p.clone()).await;
    assert_ne!(
        after.as_deref(),
        Some("42"),
        "the setting outlived the block"
    );
}

/// Only a custom `prefix.name` is a setting.
async fn setting_names_are_checked(pool: &Pool) {
    let _ = pool;
    for bad in [
        "search_path",
        "role",
        "app",
        "app.",
        ".x",
        "app..x",
        "app.x; DROP",
        "app.1x",
        "transaction_isolation",
    ] {
        assert!(
            matches!(
                TxSetting::new(bad, "v"),
                Err(ExecError::InvalidTxSetting { .. })
            ),
            "`{bad}` was accepted"
        );
    }
    assert!(TxSetting::new("app.account_id", "v").is_ok());
    assert!(
        TxSetting::new("app.tenant.id", "v").is_ok(),
        "more dots are fine"
    );
}

/// A nested block cannot change the level or settings; without them it is a
/// plain savepoint.
async fn nested_options_are_refused(pool: &Pool) {
    let q = pool.clone();
    rustango::atomic!(pool, |_tx| {
        let r = q.clone();
        let opts = AtomicOptions::new().isolation(Isolation::Serializable);
        let nested = atomic_with(&r, opts, |_sp| Box::pin(async move { Ok(()) })).await;
        assert!(
            matches!(nested, Err(ExecError::InAtomic { .. })),
            "got {nested:?}"
        );
        let opts = AtomicOptions::new().setting(TxSetting::new("app.x", "1").unwrap());
        let nested = atomic_with(&r, opts, |_sp| Box::pin(async move { Ok(()) })).await;
        assert!(
            matches!(nested, Err(ExecError::InAtomic { .. })),
            "got {nested:?}"
        );
        let opts = AtomicOptions::new();
        atomic_with(&r, opts, |_sp| Box::pin(async move { Ok(()) })).await?;
        Ok(())
    })
    .await
    .unwrap();
}

async fn in_atomic_tells_the_block_apart(pool: &Pool) {
    assert!(!in_atomic(pool));
    let q = pool.clone();
    let inside = rustango::atomic!(pool, |_tx| { Ok::<_, ExecError>(in_atomic(&q)) })
        .await
        .unwrap();
    assert!(inside);
    let other = one_conn(pool).await;
    let q = pool.clone();
    let elsewhere = rustango::atomic!(&other, |_tx| { Ok::<_, ExecError>(in_atomic(&q)) })
        .await
        .unwrap();
    assert!(!elsewhere, "another pool's block");
    // A spawned task and `outside_atomic` work are outside the block.
    let (q, r) = (pool.clone(), pool.clone());
    let (seen_tx, seen) = tokio::sync::oneshot::channel();
    let spawned = rustango::atomic!(pool, |_tx| {
        let spawned = tokio::spawn(async move { in_atomic(&q) }).await.unwrap();
        outside_atomic(async move {
            let _ = seen_tx.send(in_atomic(&r));
            Ok::<_, ExecError>(())
        })
        .await?;
        Ok::<_, ExecError>(spawned)
    })
    .await
    .unwrap();
    assert!(!spawned, "a spawned task");
    assert!(!seen.await.unwrap(), "outside_atomic work");
}

fn three_settings() -> AtomicOptions {
    AtomicOptions::new()
        .setting(TxSetting::new("app.a", "1").unwrap())
        .setting(TxSetting::new("app.b", "2").unwrap())
        .setting(TxSetting::new("app.c", "3").unwrap())
}

fn refused_by_dialect<T: std::fmt::Debug>(r: &Result<T, ExecError>) -> bool {
    matches!(
        r,
        Err(ExecError::Sql(
            SqlError::OperatorNotSupportedInDialect { .. }
        ))
    )
}

/// PG sets every setting in one statement after BEGIN; the others refuse
/// before any. A repeated name keeps only its last value.
async fn settings_are_one_statement(pool: &Pool) {
    let p = one_conn(pool).await;
    let (res, sent) = QueryCounter::scope(async {
        let r = atomic_with(&p, three_settings(), |_tx| Box::pin(async move { Ok(()) })).await;
        (r, QueryCounter::current())
    })
    .await;
    if dialect(pool) == rustango::sql::DialectKind::Postgres {
        res.unwrap();
        assert_eq!(sent, 1, "one set_config statement for three settings");
    } else {
        assert!(refused_by_dialect(&res), "got {res:?}");
        assert_eq!(sent, 0);
    }
    let twice = three_settings().setting(TxSetting::new("app.a", "secret-4").unwrap());
    let shown = format!("{twice:?}");
    assert_eq!(shown.matches("\"app.a\"").count(), 1, "{shown}");
    assert!(
        !shown.contains("secret-4"),
        "a setting's value was shown: {shown}"
    );
}

/// The current value of `app.account_id` on `pool` (`None` when unset).
async fn account_id(pool: &Pool) -> Option<String> {
    let rows: Vec<(Option<String>,)> = raw_query_pool(
        "SELECT current_setting('app.account_id', true)",
        vec![],
        pool,
    )
    .await
    .unwrap();
    rows.into_iter().next().and_then(|(v,)| v)
}

fn account(v: &str) -> TxSetting {
    TxSetting::new("app.account_id", v).unwrap()
}

/// `set_in_atomic` lasts until the block ends; a nested block's rollback
/// undoes it, its release keeps it. The next block on the connection reads ''.
async fn set_in_atomic_lasts_for_the_block(pool: &Pool) {
    let p = one_conn(pool).await;
    if dialect(pool) != rustango::sql::DialectKind::Postgres {
        // The dialect refuses first, inside a block or not, with no query.
        let q = p.clone();
        let (inside, sent) = QueryCounter::scope(async {
            let r = rustango::atomic!(&p, |_tx| {
                Ok::<_, ExecError>(set_in_atomic(&q, &account("1")).await)
            })
            .await
            .unwrap();
            (r, QueryCounter::current())
        })
        .await;
        assert!(refused_by_dialect(&inside), "got {inside:?}");
        assert_eq!(sent, 0);
        let outside = set_in_atomic(&p, &account("1")).await;
        assert!(refused_by_dialect(&outside), "got {outside:?}");
        return;
    }
    let outside = set_in_atomic(&p, &account("1")).await;
    assert!(
        matches!(outside, Err(ExecError::InAtomic { .. })),
        "got {outside:?}"
    );
    let q = p.clone();
    rustango::atomic!(&p, |_tx| {
        set_in_atomic(&q, &account("42")).await?;
        assert_eq!(account_id(&q).await.as_deref(), Some("42"));
        let r = q.clone();
        let undone: Result<(), ExecError> = rustango::atomic!(&q, |_sp| {
            set_in_atomic(&r, &account("7")).await?;
            Err(ExecError::Sql(SqlError::EmptyInList))
        })
        .await;
        assert!(undone.is_err());
        assert_eq!(
            account_id(&q).await.as_deref(),
            Some("42"),
            "rollback undoes it"
        );
        let r = q.clone();
        rustango::atomic!(&q, |_sp| { set_in_atomic(&r, &account("8")).await }).await?;
        assert_eq!(
            account_id(&q).await.as_deref(),
            Some("8"),
            "release keeps it"
        );
        Ok::<_, ExecError>(())
    })
    .await
    .unwrap();
    // One connection, so this is the next block on the same one.
    let q = p.clone();
    let next = rustango::atomic!(&p, |_tx| { Ok::<_, ExecError>(account_id(&q).await) })
        .await
        .unwrap();
    assert_eq!(
        next.as_deref(),
        Some(""),
        "the setting reached the next block"
    );
}

tri_dialect_test! {
    model: Note,
    scenarios: [
        isolation_level_is_read_back_in_the_block,
        settings_are_transaction_local,
        setting_names_are_checked,
        nested_options_are_refused,
        in_atomic_tells_the_block_apart,
        settings_are_one_statement,
        set_in_atomic_lasts_for_the_block,
    ],
}
