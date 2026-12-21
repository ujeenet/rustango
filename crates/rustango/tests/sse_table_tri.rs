//! `ClusterEventBus::table` on the `rustango_events` table `migrate` makes
//! for each tenant: every dialect, both tenant modes.

#![cfg(all(feature = "tenancy", feature = "sse", feature = "testkit"))]

use std::sync::Arc;
use std::time::Duration;

use rustango::auth::signed_cookie::SessionSecret;
use rustango::core::SqlValue;
use rustango::http::sse::{ClusterEventBus, EventScope, Recv, Subscription};
use rustango::sql::{atomic, DialectKind, ExecError, Pool};
use rustango::tenancy::TenantDb;
use rustango::testkit::two_tenants::{Side, TwoTenants};
use rustango::two_tenants_test;

type Bus = ClusterEventBus<i64, String>;

fn secret(b: u8) -> SessionSecret {
    SessionSecret::from_bytes(vec![b; 32])
}

async fn bus<DB: TenantDb>(tt: &TwoTenants<DB>, side: Side, app: &str, key: u8) -> (Pool, Bus) {
    let pool = tt.pool(side).await.unwrap();
    let scope = EventScope::tenant(&tt.tenant_slug(side));
    let bus = Bus::table(&pool, &scope, app, "orders", 16, &secret(key)).unwrap();
    (pool, bus)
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
                    early.publish(&1, &"first".to_owned()).await.expect("publish A");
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
    assert_eq!(next(&mut sub, 5).await, event("first"), "a late commit was lost");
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
    assert_eq!(next(&mut sub, 5).await, event("real"), "a forged row came first");
    assert_eq!(next(&mut other, 3).await, None, "another app got it");
}

/// While the secret rotates, a bus on the new one still reads the old.
async fn a_previous_secret_is_still_read<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let (_, old) = bus(tt, Side::A, "app", 1).await;
    let (_, new) = bus(tt, Side::A, "app", 2).await;
    let new = new.previous_secret(&secret(1));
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
            inner.publish(&5, &"undone".to_owned()).await.expect("publish");
            Err(ExecError::Driver(rustango::sql::sqlx::Error::RowNotFound))
        })
    })
    .await;
    assert!(r.is_err());
    bus.publish(&5, &"kept".to_owned()).await.unwrap();
    assert_eq!(next(&mut sub, 5).await, event("kept"));
    assert_eq!(next(&mut sub, 2).await, None);
}

two_tenants_test! {
    scenarios: [
        events_reach_every_bus_of_the_tenant,
        a_late_commit_is_still_delivered,
        other_apps_and_forged_rows_get_nothing,
        a_previous_secret_is_still_read,
        a_rollback_sends_nothing,
    ],
}
