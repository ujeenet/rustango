//! Framework writes that open their own transaction, inside a caller's
//! `atomic` block on the same pool: fixtures join it and roll back with
//! it; the registry and the cache stay independent and survive it.

#![cfg(all(
    any(feature = "postgres", feature = "mysql", feature = "sqlite"),
    feature = "tenancy",
    feature = "cache",
    feature = "testkit"
))]

use rustango::cache::{Cache as _, DatabaseCache};
use rustango::core::Column as _;
use rustango::orm::fixtures::{load_all_pool, Fixture};
use rustango::sql::{Auto, ExecError, FetcherPool as _, Pool, SqlError};
use rustango::tenancy::Operator;
use rustango::{tri_dialect_test, Model};

#[derive(Model, Debug, Clone)]
#[rustango(table = "asite_item")]
#[allow(dead_code)]
pub struct Item {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_length = 32)]
    pub label: String,
}

async fn setup(pool: &Pool) {
    rustango::testkit::matrix::fresh_table::<Item>(pool).await;
    // Shared with other suites: create what is missing, never drop.
    rustango::testkit::migrate_framework(pool)
        .await
        .expect("framework tables");
}

fn bail() -> ExecError {
    ExecError::Sql(SqlError::EmptyInList)
}

async fn items(pool: &Pool) -> Vec<i64> {
    let rows: Vec<Item> = Item::objects()
        .order_by(&[("id", false)])
        .fetch(pool)
        .await
        .unwrap();
    rows.into_iter().map(|r| r.id).collect()
}

/// SQLite takes the write lock for the whole block, so a write of its own
/// on the same database waits for the block: there is nothing to survive.
fn one_writer(pool: &Pool) -> bool {
    pool.dialect().kind() == rustango::sql::DialectKind::Sqlite
}

/// `load_all_pool` joins the caller's block and rolls back with it.
async fn fixtures_roll_back_with_the_callers_block(pool: &Pool) {
    let row = |id: i64| {
        serde_json::json!({ "id": id, "label": format!("f{id}") })
            .as_object()
            .unwrap()
            .clone()
    };
    let fixture = Fixture::new("items").with_row(row(1)).with_row(row(2));
    let q = pool.clone();
    let res: Result<(), ExecError> = rustango::atomic!(pool, |_tx| {
        let n = load_all_pool(&[("asite_item", &fixture)], &q)
            .await
            .expect("fixture");
        assert_eq!(n, 2);
        Err(bail())
    })
    .await;
    assert!(res.is_err());
    assert_eq!(
        items(pool).await,
        Vec::<i64>::new(),
        "the fixture committed"
    );
}

async fn seed_operator(pool: &Pool, name: &str) -> Operator {
    let mut op = Operator {
        id: Auto::default(),
        username: name.to_owned(),
        password_hash: "x".into(),
        active: true,
        created_at: chrono::Utc::now(),
        password_changed_at: None,
        sessions_revoked_at: None,
    };
    op.insert(pool).await.expect("seed operator");
    op
}

/// A registry change commits on its own: the caller's rollback keeps it.
async fn registry_survives_the_callers_rollback(pool: &Pool) {
    if one_writer(pool) {
        return;
    }
    let tag = format!(
        "{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    seed_operator(pool, &format!("keep-{tag}")).await;
    let mut gone = seed_operator(pool, &format!("gone-{tag}")).await;
    let id = *gone.id.get().unwrap();
    let q = pool.clone();
    let res: Result<(), ExecError> = rustango::atomic!(pool, |_tx| {
        Item {
            id: 1,
            label: "mine".into(),
        }
        .insert(&q)
        .await?;
        rustango::tenancy::operators::set_active(&q, &mut gone, false, None)
            .await
            .expect("deactivate");
        Err(bail())
    })
    .await;
    assert!(res.is_err());
    assert_eq!(items(pool).await, Vec::<i64>::new(), "the block's own row");
    let after = Operator::objects()
        .where_(Operator::id.eq(id))
        .fetch(pool)
        .await
        .unwrap()
        .remove(0);
    assert!(
        !after.active,
        "the registry change rolled back with the caller"
    );
}

/// A cache write commits on its own: the caller's rollback keeps it.
async fn cache_survives_the_callers_rollback(pool: &Pool) {
    if one_writer(pool) {
        return;
    }
    let cache = DatabaseCache::new(pool.clone(), "asite_cache");
    cache.ensure_table().await.expect("cache table");
    cache.clear().await.expect("clear");
    let (c, q) = (cache.clone(), pool.clone());
    let res: Result<(), ExecError> = rustango::atomic!(pool, |_tx| {
        Item {
            id: 1,
            label: "mine".into(),
        }
        .insert(&q)
        .await?;
        c.set("k", "v", None).await.expect("set");
        Err(bail())
    })
    .await;
    assert!(res.is_err());
    assert_eq!(items(pool).await, Vec::<i64>::new(), "the block's own row");
    assert_eq!(cache.get("k").await.unwrap().as_deref(), Some("v"));
}

/// Permission checks read through the block, so in-memory SQLite does not
/// wait on the block's own lock.
async fn permission_reads_join_the_block(pool: &Pool) {
    use rustango::auth::permissions::{
        create_role_pool, grant_role_perm_pool, has_perm_pool, user_roles_qs_pool,
    };
    let q = pool.clone();
    let block = rustango::atomic!(pool, |_tx| {
        // Writes into the tables the checks read: in-memory SQLite locks them.
        let role = create_role_pool("asite-role", "", &q).await.expect("role");
        grant_role_perm_pool(role, "asite.view", &q)
            .await
            .expect("grant");
        let uid = i64::MAX;
        assert!(!has_perm_pool(
            rustango::auth::permissions::UserId::new(uid),
            "asite.view",
            &q
        )
        .await
        .unwrap());
        assert!(
            user_roles_qs_pool(rustango::auth::permissions::UserId::new(uid), &q)
                .await
                .unwrap()
                .is_empty()
        );
        Err::<(), _>(bail())
    });
    let res = tokio::time::timeout(std::time::Duration::from_secs(10), block)
        .await
        .expect("a permission read waited for a second connection");
    assert!(res.is_err());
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
        _ => unreachable!("unhandled variant"),
    }
}

/// `transaction_pool` / `write_transaction` inside a block on their pool are
/// refused at once, never a hang on the connection the block holds.
async fn a_second_transaction_in_the_block_is_refused(pool: &Pool) {
    let within = std::time::Duration::from_secs(1);
    // A one-connection pool hangs; SQLite's `BEGIN IMMEDIATE` waits on the lock.
    for p in [one_conn(pool).await, pool.clone()] {
        let q = p.clone();
        rustango::atomic!(&p, |_tx| {
            let plain = tokio::time::timeout(within, rustango::sql::transaction_pool(&q))
                .await
                .expect("transaction_pool waited on the block's connection");
            assert!(
                matches!(
                    plain,
                    Err(ExecError::InAtomic {
                        op: "transaction_pool",
                        ..
                    })
                ),
                "got {:?}",
                plain.map(drop)
            );
            let write = tokio::time::timeout(within, rustango::sql::write_transaction(&q))
                .await
                .expect("write_transaction waited on the block's connection");
            assert!(
                matches!(
                    write,
                    Err(ExecError::InAtomic {
                        op: "write_transaction",
                        ..
                    })
                ),
                "got {:?}",
                write.map(drop)
            );
            Ok::<_, ExecError>(())
        })
        .await
        .unwrap();
    }
    // Outside a block both open as before; `own_transaction` too.
    rustango::sql::transaction_pool(pool)
        .await
        .unwrap()
        .rollback()
        .await
        .unwrap();
    rustango::sql::write_transaction(pool)
        .await
        .unwrap()
        .rollback()
        .await
        .unwrap();
    rustango::sql::own_transaction(pool)
        .await
        .unwrap()
        .rollback()
        .await
        .unwrap();
}

/// `own_transaction` and `Pool::acquire` stay open inside a block: the
/// explicit ways out.
async fn own_transaction_commits_outside_the_block(pool: &Pool) {
    if one_writer(pool) {
        // The block holds SQLite's one write lock: refused at once, not after busy_timeout.
        let q = pool.clone();
        let res: Result<(), ExecError> = rustango::atomic!(pool, |_tx| {
            rustango::sql::own_transaction(&q).await?;
            Ok(())
        })
        .await;
        assert!(
            matches!(
                res,
                Err(ExecError::InAtomic {
                    op: "own_transaction",
                    ..
                })
            ),
            "{res:?}"
        );
        return;
    }
    let q = pool.clone();
    let res: Result<(), ExecError> = rustango::atomic!(pool, |_tx| {
        drop(q.acquire().await?);
        let mut tx = rustango::sql::own_transaction(&q).await?;
        rustango::sql::raw_execute_tx(
            &mut tx,
            "INSERT INTO asite_item (id, label) VALUES (7, 'own')",
            vec![],
        )
        .await?;
        tx.commit().await?;
        Err(bail())
    })
    .await;
    assert!(res.is_err());
    assert_eq!(
        items(pool).await,
        vec![7],
        "own_transaction rolled back with the block"
    );
}

/// The MySQL counter's own transaction is not refused under a block on
/// another pool, and commits whatever that block does.
async fn cache_incr_under_another_pools_block(pool: &Pool) {
    if one_writer(pool) {
        return;
    }
    let cache = DatabaseCache::new(pool.clone(), "asite_cache_incr");
    cache.ensure_table().await.expect("cache table");
    cache.clear().await.expect("clear");
    let other = one_conn(pool).await;
    let c = cache.clone();
    let res: Result<(), ExecError> = rustango::atomic!(&other, |_tx| {
        assert_eq!(c.incr("n", 2, None).await.expect("incr"), 2);
        Err(bail())
    })
    .await;
    assert!(res.is_err());
    assert_eq!(cache.get("n").await.unwrap().as_deref(), Some("2"));
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        a_second_transaction_in_the_block_is_refused,
        own_transaction_commits_outside_the_block,
        cache_incr_under_another_pools_block,
        permission_reads_join_the_block,
        fixtures_roll_back_with_the_callers_block,
        registry_survives_the_callers_rollback,
        cache_survives_the_callers_rollback,
    ],
}
