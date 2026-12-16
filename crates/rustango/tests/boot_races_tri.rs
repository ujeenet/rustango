//! Boot-time DDL and seeders run by several processes at once, as replicas
//! booting together do. Every call must succeed, on every backend.
//!
//! Postgres's `IF NOT EXISTS` is not atomic, so a racing `CREATE TABLE`
//! loses on a catalog row; a seeder that selects then inserts loses on
//! the unique key. Each scenario races a few callers over many rounds and
//! reports how many rounds had a failed call.

#![cfg(all(feature = "testkit", feature = "tenancy", feature = "sqlite"))]

use rustango::core::Model as _;
use rustango::sql::{Auto, Pool};
use rustango::Model;

#[cfg(any(feature = "postgres", feature = "mysql"))]
#[path = "support/scratch_db.rs"]
mod scratch_db;

const ROUNDS: usize = 20;
const RACERS: usize = 4;

#[derive(Model, Debug, Clone)]
#[rustango(table = "boot_race_row", app = "boot_races")]
pub struct BootRow {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub name: String,
}

async fn setup(_: &Pool) {}

/// A database of the scenario's own on `backend`'s server, and its guard.
async fn private(backend: &Pool) -> (Pool, Box<dyn std::any::Any>) {
    #[cfg(any(feature = "postgres", feature = "mysql"))]
    let var = match backend {
        #[cfg(feature = "postgres")]
        Pool::Postgres(_) => Some("DATABASE_URL"),
        #[cfg(feature = "mysql")]
        Pool::Mysql(_) => Some("MYSQL_TEST_URL"),
        _ => None,
    };
    #[cfg(any(feature = "postgres", feature = "mysql"))]
    if let Some(var) = var {
        let db = scratch_db::ScratchDb::create(&std::env::var(var).unwrap(), "rustango_race").await;
        let pool = Pool::connect(db.url()).await.expect("scratch pool");
        return (pool, Box::new(db));
    }
    (backend.clone(), Box::new(()))
}

async fn exec(pool: &Pool, sql: &str) {
    rustango::sql::raw_execute_pool(sql, Vec::new(), pool)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// Run `call` from [`RACERS`] callers at once, [`ROUNDS`] times, each round
/// after `reset`. Panics with the failed-round count.
async fn race<F, Fut, T>(what: &str, pool: &Pool, reset: &[String], call: F) -> Vec<Vec<T>>
where
    F: Fn(Pool, usize) -> Fut,
    Fut: std::future::Future<Output = Result<T, String>>,
{
    race_n(what, pool, reset, (ROUNDS, RACERS), |p, round, _| {
        call(p, round)
    })
    .await
}

/// [`race`] with `(rounds, racers)` given; `call` also gets the racer's index.
async fn race_n<F, Fut, T>(
    what: &str,
    pool: &Pool,
    reset: &[String],
    (rounds, racers): (usize, usize),
    call: F,
) -> Vec<Vec<T>>
where
    F: Fn(Pool, usize, usize) -> Fut,
    Fut: std::future::Future<Output = Result<T, String>>,
{
    let mut failed_rounds = 0;
    let mut first = None;
    let mut results = Vec::new();
    for round in 0..rounds {
        for sql in reset {
            exec(pool, sql).await;
        }
        let calls = (0..racers).map(|i| call(pool.clone(), round, i));
        let outs = futures_util::future::join_all(calls).await;
        let mut oks = Vec::new();
        let mut failed = false;
        for out in outs {
            match out {
                Ok(v) => oks.push(v),
                Err(e) => {
                    failed = true;
                    first.get_or_insert(e);
                }
            }
        }
        failed_rounds += usize::from(failed);
        results.push(oks);
    }
    assert_eq!(
        failed_rounds,
        0,
        "{what}: {failed_rounds}/{rounds} rounds had a failed call; first: {}",
        first.unwrap_or_default()
    );
    results
}

fn drop_sql(pool: &Pool, table: &str) -> String {
    format!("DROP TABLE IF EXISTS {}", pool.dialect().quote_ident(table))
}

#[cfg(feature = "cache")]
async fn cache_ensure_table_survives_a_concurrent_boot(backend: &Pool) {
    let (pool, _guard) = private(backend).await;
    let reset = [drop_sql(&pool, "boot_race_cache")];
    race(
        "DatabaseCache::ensure_table",
        &pool,
        &reset,
        |p, _| async move {
            rustango::cache::DatabaseCache::new(p, "boot_race_cache")
                .ensure_table()
                .await
                .map_err(|e| e.to_string())
        },
    )
    .await;
}

#[cfg(not(feature = "cache"))]
async fn cache_ensure_table_survives_a_concurrent_boot(_: &Pool) {}

#[cfg(not(feature = "runserver"))]
async fn bootstrap_survives_a_concurrent_boot(_: &Pool) {}

#[cfg(feature = "runserver")]
async fn bootstrap_survives_a_concurrent_boot(backend: &Pool) {
    let (pool, _guard) = private(backend).await;
    let reset = [drop_sql(&pool, BootRow::SCHEMA.table)];
    race("AppBuilder::bootstrap", &pool, &reset, |p, _| async move {
        rustango::server::AppBuilder::from_pool(p)
            .bootstrap(&[BootRow::SCHEMA])
            .await
            .map(drop)
            .map_err(|e| e.to_string())
    })
    .await;
}

/// Staggered racers make a PG `CREATE TABLE IF NOT EXISTS` lose on the row
/// type with 42710, which reads like a type holding the name.
async fn create_tables_survives_staggered_racers(backend: &Pool) {
    let (pool, _guard) = private(backend).await;
    let reset = [drop_sql(&pool, BootRow::SCHEMA.table)];
    race_n(
        "testkit::create_tables",
        &pool,
        &reset,
        (60, 8),
        |p, _, i| async move {
            tokio::time::sleep(std::time::Duration::from_millis(i as u64 % 4)).await;
            rustango::testkit::create_tables(&p, &[BootRow::SCHEMA])
                .await
                .map_err(|e| e.to_string())
        },
    )
    .await;
}

async fn content_types_seed_survives_a_concurrent_run(backend: &Pool) {
    let (pool, _guard) = private(backend).await;
    rustango::orm::contenttypes::ensure_table(&pool)
        .await
        .expect("table");
    let reset = [format!(
        "DELETE FROM {}",
        pool.dialect().quote_ident("rustango_content_types")
    )];
    let inserted = race(
        "contenttypes::ensure_seeded",
        &pool,
        &reset,
        |p, _| async move {
            rustango::orm::contenttypes::ensure_seeded(&p)
                .await
                .map_err(|e| e.to_string())
        },
    )
    .await;
    // Exactly one row per model, however the inserts were split.
    let models = rustango::core::inventory::iter::<rustango::core::ModelEntry>
        .into_iter()
        .filter(|e| e.schema.table != "rustango_content_types")
        .count();
    for round in inserted {
        assert_eq!(round.iter().sum::<usize>(), models, "{round:?}");
    }
}

/// A second boot does not queue behind an open write: on Postgres
/// `CREATE INDEX IF NOT EXISTS` takes a SHARE lock before it looks.
async fn content_types_ensure_does_not_wait_behind_a_writer(backend: &Pool) {
    let (pool, _guard) = private(backend).await;
    rustango::orm::contenttypes::ensure_table(&pool)
        .await
        .expect("table");
    let d = pool.dialect();
    let insert = format!(
        "INSERT INTO {} ({}, {}, {}) VALUES ('w', 'w', 'w')",
        d.quote_ident("rustango_content_types"),
        d.quote_ident("app_label"),
        d.quote_ident("model_name"),
        d.quote_ident("table")
    );
    let mut writer = rustango::sql::transaction_pool(&pool).await.expect("tx");
    rustango::sql::raw_execute_tx(&insert, Vec::new(), &mut writer)
        .await
        .expect("write");
    let ensured = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        rustango::orm::contenttypes::ensure_table(&pool),
    )
    .await;
    writer.rollback().await.expect("rollback");
    ensured
        .expect("ensure_table waited for the writer")
        .expect("ensure");
}

/// The statements a boot's `audit::ensure_table` runs on `pool`.
async fn audit_ensure_statements(pool: &Pool) -> usize {
    use rustango::testkit::assertions::QueryCounter;
    QueryCounter::scope(async {
        rustango::orm::audit::ensure_table(pool)
            .await
            .expect("ensure");
        QueryCounter::current()
    })
    .await
}

/// An index already there costs no `CREATE INDEX` at boot (PG locks the
/// table for one): dropping one adds exactly one statement.
async fn an_ensure_skips_the_indexes_it_finds(backend: &Pool) {
    let (pool, _guard) = private(backend).await;
    let d = pool.dialect();
    let table = "rustango_audit_log";
    rustango::orm::audit::ensure_table(&pool)
        .await
        .expect("table");
    let all = audit_ensure_statements(&pool).await;
    let names: Vec<(String,)> = rustango::sql::raw_query_pool(
        d.index_names_sql(),
        vec![rustango::core::SqlValue::String(table.to_owned())],
        &pool,
    )
    .await
    .expect("indexes");
    let name = names
        .into_iter()
        .map(|(n,)| n)
        .find(|n| n.starts_with(table) && !n.ends_with("_pkey"))
        .expect("an audit index");
    let drop = match d.kind() {
        rustango::sql::DialectKind::Mysql => {
            format!(
                "DROP INDEX {} ON {}",
                d.quote_ident(&name),
                d.quote_ident(table)
            )
        }
        _ => format!("DROP INDEX {}", d.quote_ident(&name)),
    };
    exec(&pool, &drop).await;
    assert_eq!(audit_ensure_statements(&pool).await, all + 1, "{name}");
    assert_eq!(
        audit_ensure_statements(&pool).await,
        all,
        "{name} came back"
    );
}

async fn get_or_create_role_survives_concurrent_callers(backend: &Pool) {
    use rustango::auth::permissions::{get_or_create_role, Role};
    let (pool, _guard) = private(backend).await;
    rustango::testkit::create_tables(&pool, &[Role::SCHEMA])
        .await
        .expect("roles table");
    // A created role leaves an audit row.
    rustango::orm::audit::ensure_table(&pool)
        .await
        .expect("audit table");
    let ids = race("get_or_create_role", &pool, &[], |p, round| async move {
        get_or_create_role(&format!("pool{round}"), "", &p)
            .await
            .map_err(|e| e.to_string())
    })
    .await;
    for round in ids {
        assert!(
            round.windows(2).all(|w| w[0] == w[1]),
            "one role: {round:?}"
        );
    }
}

/// The Postgres-typed entry point read a stale snapshot under the race.
async fn pg_get_or_create_role_survives_concurrent_callers(backend: &Pool) {
    #[cfg(feature = "postgres")]
    if let Pool::Postgres(_) = backend {
        let (pool, _guard) = private(backend).await;
        rustango::testkit::create_tables(&pool, &[rustango::auth::permissions::Role::SCHEMA])
            .await
            .expect("roles table");
        rustango::orm::audit::ensure_table(&pool)
            .await
            .expect("audit table");
        let Pool::Postgres(pg) = &pool else {
            unreachable!()
        };
        let ids = race("get_or_create_role", &pool, &[], |_, round| {
            let pg = pg.clone();
            async move {
                rustango::auth::permissions::get_or_create_role(
                    &format!("pg{round}"),
                    "",
                    &pg.clone().into(),
                )
                .await
                .map_err(|e| e.to_string())
            }
        })
        .await;
        for round in ids {
            assert!(
                round.windows(2).all(|w| w[0] == w[1]),
                "one role: {round:?}"
            );
        }
    }
    let _ = backend;
}

rustango::tri_dialect_test! {
    setup: setup,
    sqlite: file,
    scenarios: [
        cache_ensure_table_survives_a_concurrent_boot,
        bootstrap_survives_a_concurrent_boot,
        create_tables_survives_staggered_racers,
        content_types_seed_survives_a_concurrent_run,
        content_types_ensure_does_not_wait_behind_a_writer,
        an_ensure_skips_the_indexes_it_finds,
        get_or_create_role_survives_concurrent_callers,
        pg_get_or_create_role_survives_concurrent_callers,
    ],
}
