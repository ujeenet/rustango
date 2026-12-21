//! `ClusterEventBus::table` on the `rustango_events` table `migrate` makes
//! for each tenant: every dialect, both tenant modes.

#![cfg(all(feature = "tenancy", feature = "sse", feature = "testkit"))]

use std::sync::Arc;
use std::time::Duration;

use rustango::auth::signed_cookie::SessionSecret;
use rustango::core::SqlValue;
use rustango::http::sse::{ClusterEventBus, EventChannel, EventScope, Recv, Subscription};
use rustango::sql::{atomic, raw_execute_pool, raw_query_pool, DialectKind, ExecError, Pool};
use rustango::tenancy::TenantDb;
use rustango::testkit::two_tenants::{Side, TwoTenants};
use rustango::two_tenants_test;

type Bus = ClusterEventBus<i64, String>;

fn secret(b: u8) -> SessionSecret {
    SessionSecret::from_bytes(vec![b; 32])
}

async fn bus<DB: TenantDb>(tt: &TwoTenants<DB>, side: Side, app: &str, key: u8) -> (Pool, Bus) {
    let pool = tt.pool(side).await.unwrap();
    let bus = Bus::table(&pool, orders(tt, side, app, key)).unwrap();
    (pool, bus)
}

fn orders<DB: TenantDb>(tt: &TwoTenants<DB>, side: Side, app: &str, key: u8) -> EventChannel {
    let scope = EventScope::tenant(app, &tt.tenant_slug(side));
    EventChannel::new(scope, "orders", &secret(key)).capacity(16)
}

async fn run(pool: &Pool, sql: &str) {
    raw_execute_pool(sql, vec![], pool).await.unwrap();
}

async fn count(pool: &Pool) -> i64 {
    let sql = "SELECT COUNT(*) FROM rustango_events";
    let rows: Vec<(i64,)> = raw_query_pool(sql, vec![], pool).await.unwrap();
    rows[0].0
}

/// `n` rows of a channel nobody reads, written `ago` seconds ago.
async fn fill(pool: &Pool, n: usize, ago: u32) {
    let at = pool.dialect().utc_now_plus_secs_sql(&format!("-{ago}"));
    let row = format!("('nobody', '{{}}', 'x', {at})");
    let rows = vec![row; n].join(", ");
    run(
        pool,
        &format!("INSERT INTO rustango_events (channel, payload, mac, created_at) VALUES {rows}"),
    )
    .await;
}

/// Wait until the table holds `n` rows; the rows left after `secs`.
async fn shrinks_to(pool: &Pool, n: i64, secs: u64) -> i64 {
    let until = tokio::time::Instant::now() + Duration::from_secs(secs);
    loop {
        let left = count(pool).await;
        if left <= n || tokio::time::Instant::now() > until {
            return left;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// The next event within `secs`, or `None`.
async fn next(sub: &mut Subscription<String>, secs: u64) -> Option<Recv<String>> {
    tokio::time::timeout(Duration::from_secs(secs), sub.recv())
        .await
        .ok()
        .flatten()
}

fn event(s: &str) -> Option<Recv<String>> {
    Some(Recv::Event(s.to_owned()))
}

/// A subscriber's poller starts at now: wait out its first read.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(1300)).await;
}

/// Another bus on the tenant's table gets the event; the other tenant's
/// bus on the same channel name does not.
async fn events_reach_every_bus_of_the_tenant<DB: TenantDb>(tt: &TwoTenants<DB>) {
    tt.assert_not_in_registry("rustango_events").await;
    let (_, sender) = bus(tt, Side::A, "app", 1).await;
    let (_, reader) = bus(tt, Side::A, "app", 1).await;
    let (_, other) = bus(tt, Side::B, "app", 1).await;
    let mut sub = reader.subscribe(7);
    let mut theirs = other.subscribe(7);
    settle().await;
    sender.publish(&7, &"paid".to_owned()).await.unwrap();
    assert_eq!(next(&mut sub, 5).await, event("paid"));
    assert_eq!(next(&mut theirs, 3).await, None, "another tenant got it");
}

/// P3: A inserted, B inserted and committed, a poll, then A commits. Read
/// as plain `id > last`, A is lost.
async fn a_late_commit_is_still_delivered<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let (pool, reader) = bus(tt, Side::A, "app", 1).await;
    // SQLite has one writer: B would wait for A's commit, so ids commit in order.
    if pool.dialect().kind() == DialectKind::Sqlite {
        return;
    }
    let mut sub = reader.subscribe(1);
    settle().await;
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let block = {
        let (started, release) = (Arc::clone(&started), Arc::clone(&release));
        let (pool, early) = bus(tt, Side::A, "app", 1).await;
        tokio::spawn(async move {
            let r: Result<(), ExecError> = atomic(&pool, |_tx| {
                Box::pin(async move {
                    early
                        .publish(&1, &"first".to_owned())
                        .await
                        .expect("publish A");
                    started.notify_one();
                    release.notified().await;
                    Ok(())
                })
            })
            .await;
            r.expect("commit A");
        })
    };
    started.notified().await;
    let (_, late) = bus(tt, Side::A, "app", 1).await;
    late.publish(&1, &"second".to_owned()).await.unwrap();
    assert_eq!(next(&mut sub, 5).await, event("second"));
    // Polls pass the gap A left; then A commits.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    release.notify_one();
    block.await.unwrap();
    assert_eq!(
        next(&mut sub, 5).await,
        event("first"),
        "a late commit was lost"
    );
}

/// Another app's bus and a row with a bad MAC on the right channel get
/// nothing through.
async fn other_apps_and_forged_rows_get_nothing<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let (pool, mine) = bus(tt, Side::A, "one", 1).await;
    let (_, theirs) = bus(tt, Side::A, "two", 1).await;
    let mut sub = mine.subscribe(3);
    let mut other = theirs.subscribe(3);
    settle().await;
    let d = pool.dialect();
    let forge = format!(
        "INSERT INTO rustango_events (channel, payload, mac, created_at) VALUES ({}, {}, {}, {})",
        d.placeholder(1),
        d.placeholder(2),
        d.placeholder(3),
        d.placeholder(4)
    );
    let binds = vec![
        SqlValue::String(mine.wire_channel().to_owned()),
        SqlValue::String(r#"{"k":3,"e":"forged"}"#.to_owned()),
        SqlValue::String("0".repeat(64)),
        SqlValue::DateTime(chrono::Utc::now()),
    ];
    rustango::sql::raw_execute_pool(&forge, binds, &pool)
        .await
        .unwrap();
    mine.publish(&3, &"real".to_owned()).await.unwrap();
    assert_eq!(
        next(&mut sub, 5).await,
        event("real"),
        "a forged row came first"
    );
    assert_eq!(next(&mut other, 3).await, None, "another app got it");
}

/// While the secret rotates, a bus on the new one still reads the old.
async fn a_previous_secret_is_still_read<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let (_, old) = bus(tt, Side::A, "app", 1).await;
    let pool = tt.pool(Side::A).await.unwrap();
    let both = orders(tt, Side::A, "app", 2).previous_secret(&secret(1));
    let new = Bus::table(&pool, both).unwrap();
    let mut sub = new.subscribe(4);
    settle().await;
    old.publish(&4, &"from-old".to_owned()).await.unwrap();
    assert_eq!(next(&mut sub, 5).await, event("from-old"));
}

/// A rolled back block sends nothing.
async fn a_rollback_sends_nothing<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let (pool, bus) = bus(tt, Side::A, "app", 1).await;
    let mut sub = bus.subscribe(5);
    settle().await;
    let inner = bus.clone();
    let r: Result<(), ExecError> = atomic(&pool, |_tx| {
        Box::pin(async move {
            inner
                .publish(&5, &"undone".to_owned())
                .await
                .expect("publish");
            Err(ExecError::Driver(rustango::sql::sqlx::Error::RowNotFound))
        })
    })
    .await;
    assert!(r.is_err());
    bus.publish(&5, &"kept".to_owned()).await.unwrap();
    assert_eq!(next(&mut sub, 5).await, event("kept"));
    assert_eq!(next(&mut sub, 2).await, None);
}

/// A poller works off a backlog of old rows at once; the fresh ones stay.
async fn a_poller_purges_a_backlog<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let (pool, bus) = bus(tt, Side::A, "app", 1).await;
    fill(&pool, 5000, 3600).await;
    fill(&pool, 3, 60).await;
    let _sub = bus.subscribe(1);
    assert_eq!(shrinks_to(&pool, 3, 15).await, 3);
}

/// With no subscriber anywhere a publish purges, after its commit.
async fn a_publish_purges_too<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let (pool, bus) = bus(tt, Side::A, "app", 1).await;
    fill(&pool, 5000, 3600).await;
    let inner = bus.clone();
    let probe = pool.clone();
    let r: Result<(), ExecError> = atomic(&pool, |_tx| {
        Box::pin(async move {
            inner.publish(&1, &"x".to_owned()).await.expect("publish");
            assert_eq!(count(&probe).await, 5001, "purged inside the block");
            Ok(())
        })
    })
    .await;
    r.unwrap();
    assert_eq!(shrinks_to(&pool, 1, 15).await, 1);
}

/// Over 1000 rows in one poll: a resync, and a second one for blocks that
/// commit after it.
async fn a_flood_resyncs_twice<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let (pool, bus) = bus(tt, Side::A, "app", 1).await;
    let mut sub = bus.subscribe(1);
    settle().await;
    fill(&pool, 1100, 0).await;
    assert_eq!(next(&mut sub, 5).await, Some(Recv::Resync));
    assert_eq!(next(&mut sub, 10).await, Some(Recv::Resync), "late commits");
    assert_eq!(next(&mut sub, 3).await, None, "and no more");
    bus.publish(&1, &"after".to_owned()).await.unwrap();
    assert_eq!(next(&mut sub, 5).await, event("after"));
}

/// A poller that finds no table says so once it is there.
async fn an_outage_ends_with_a_resync<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let (_, bus) = bus(tt, Side::A, "app", 1).await;
    // A schema tenant's own login does not own the table.
    let ddl = tt.pools().ddl_pool(tt.org(Side::A)).await.unwrap();
    run(&ddl, "ALTER TABLE rustango_events RENAME TO events_away").await;
    let mut sub = bus.subscribe(1);
    settle().await;
    run(&ddl, "ALTER TABLE events_away RENAME TO rustango_events").await;
    assert_eq!(next(&mut sub, 5).await, Some(Recv::Resync));
    bus.publish(&1, &"back".to_owned()).await.unwrap();
    assert_eq!(next(&mut sub, 5).await, event("back"));
}

/// A row read before its MAC is written is asked for again.
async fn an_unsigned_row_is_asked_for_again<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let (pool, bus) = bus(tt, Side::A, "app", 1).await;
    let mut sub = bus.subscribe(1);
    settle().await;
    let (inner, own) = (bus.clone(), pool.clone());
    let mac = Arc::new(std::sync::Mutex::new(String::new()));
    let out = Arc::clone(&mac);
    let r: Result<(), ExecError> = atomic(&pool, |_tx| {
        Box::pin(async move {
            inner
                .publish(&1, &"signed late".to_owned())
                .await
                .expect("publish");
            let sql = "SELECT mac FROM rustango_events";
            let rows: Vec<(String,)> = raw_query_pool(sql, vec![], &own).await.unwrap();
            *out.lock().unwrap() = rows[0].0.clone();
            run(&own, "UPDATE rustango_events SET mac = ''").await;
            Ok(())
        })
    })
    .await;
    r.unwrap();
    assert_eq!(next(&mut sub, 3).await, None, "delivered unsigned");
    let mac = mac.lock().unwrap().clone();
    run(&pool, &format!("UPDATE rustango_events SET mac = '{mac}'")).await;
    assert_eq!(next(&mut sub, 5).await, event("signed late"));
}

/// The MAC covers the id: a good row copied to another id is not an event.
async fn a_copied_row_is_refused<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let (pool, bus) = bus(tt, Side::A, "app", 1).await;
    let mut sub = bus.subscribe(1);
    settle().await;
    bus.publish(&1, &"once".to_owned()).await.unwrap();
    assert_eq!(next(&mut sub, 5).await, event("once"));
    run(
        &pool,
        "INSERT INTO rustango_events (channel, payload, mac, created_at) \
         SELECT channel, payload, mac, created_at FROM rustango_events",
    )
    .await;
    assert_eq!(count(&pool).await, 2);
    assert_eq!(next(&mut sub, 3).await, None, "a replay got through");
}

two_tenants_test! {
    scenarios: [
        a_poller_purges_a_backlog,
        a_publish_purges_too,
        a_flood_resyncs_twice,
        an_outage_ends_with_a_resync,
        an_unsigned_row_is_asked_for_again,
        a_copied_row_is_refused,
        events_reach_every_bus_of_the_tenant,
        a_late_commit_is_still_delivered,
        other_apps_and_forged_rows_get_nothing,
        a_previous_secret_is_still_read,
        a_rollback_sends_nothing,
    ],
}
