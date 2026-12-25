#![cfg(all(feature = "postgres", feature = "sse"))]
//! `PgEventBus` against a live PostgreSQL: keyed delivery across buses,
//! commit-bound publish, schema scoping and resync after a lost connection.

use std::time::Duration;

use rustango::auth::signed_cookie::SessionSecret;
use rustango::core::SqlValue;
use rustango::http::sse::{EventChannel, EventScope, PgEventBus, Recv, Subscription};
use rustango::sql::Pool;

fn secret() -> SessionSecret {
    SessionSecret::from_bytes(vec![9; 32])
}

async fn pool() -> Option<Pool> {
    let url = std::env::var("DATABASE_URL").ok()?;
    Some(Pool::connect(&url).await.expect("connect"))
}

fn channel() -> String {
    format!("t{}", uuid::Uuid::new_v4().simple())
}

fn on(name: &str, secret: &SessionSecret) -> EventChannel {
    EventChannel::new(EventScope::global("app"), name, secret).capacity(16)
}

async fn next(sub: &mut Subscription<String>) -> Option<Recv<String>> {
    tokio::time::timeout(Duration::from_secs(5), sub.recv())
        .await
        .ok()
        .flatten()
}

async fn nothing_within(sub: &mut Subscription<String>, ms: u64) -> bool {
    tokio::time::timeout(Duration::from_millis(ms), sub.recv())
        .await
        .is_err()
}

/// One bus publishes, another on the same channel (as another process
/// would) delivers to that key's subscribers only.
#[tokio::test]
async fn an_event_reaches_the_keys_subscribers_on_every_bus() {
    let Some(pool) = pool().await else {
        eprintln!("DATABASE_URL not set — skipping");
        return;
    };
    let ch = channel();
    let web: PgEventBus<i64, String> = PgEventBus::connect_postgres(&pool, on(&ch, &secret()))
        .await
        .unwrap();
    let worker: PgEventBus<i64, String> = PgEventBus::connect_postgres(&pool, on(&ch, &secret()))
        .await
        .unwrap();
    let (mut alice, mut bob) = (web.subscribe(1), web.subscribe(2));
    let mut own = worker.subscribe(1);
    worker.publish(&1, &"hello".to_owned()).await.unwrap();
    assert_eq!(next(&mut alice).await, Some(Recv::Event("hello".into())));
    assert_eq!(next(&mut own).await, Some(Recv::Event("hello".into())));
    assert!(nothing_within(&mut bob, 300).await, "another key got it");
}

/// Inside `atomic` the event goes out at the commit, never on a rollback.
#[tokio::test]
async fn a_publish_in_a_block_waits_for_the_commit() {
    let Some(pool) = pool().await else {
        eprintln!("DATABASE_URL not set — skipping");
        return;
    };
    let bus: PgEventBus<i64, String> =
        PgEventBus::connect_postgres(&pool, on(&channel(), &secret()))
            .await
            .unwrap();
    let mut sub = bus.subscribe(1);
    let b = bus.clone();
    let rolled: Result<(), _> = rustango::sql::atomic(&pool, move |_tx| {
        Box::pin(async move {
            b.publish(&1, &"rolled back".to_owned()).await.unwrap();
            Err(rustango::sql::ExecError::AtomicAborted)
        })
    })
    .await;
    assert!(rolled.is_err());
    let b = bus.clone();
    rustango::sql::atomic(&pool, move |_tx| {
        Box::pin(async move {
            b.publish(&1, &"committed".to_owned()).await.unwrap();
            Ok::<_, rustango::sql::ExecError>(())
        })
    })
    .await
    .unwrap();
    assert_eq!(next(&mut sub).await, Some(Recv::Event("committed".into())));
}

/// A pool scoped to another schema does not hear the event.
#[tokio::test]
async fn another_schemas_bus_does_not_hear_it() {
    let Some(pool) = pool().await else {
        eprintln!("DATABASE_URL not set — skipping");
        return;
    };
    let opts = pool
        .as_postgres()
        .unwrap()
        .connect_options()
        .as_ref()
        .clone()
        .options([("search_path", "tenant_b")]);
    let other = Pool::Postgres(
        rustango::sql::PgPool::connect_with(opts)
            .await
            .expect("connect"),
    );
    let ch = channel();
    let a: PgEventBus<i64, String> = PgEventBus::connect_postgres(&pool, on(&ch, &secret()))
        .await
        .unwrap();
    let b: PgEventBus<i64, String> = PgEventBus::connect_postgres(&other, on(&ch, &secret()))
        .await
        .unwrap();
    let (mut on_a, mut on_b) = (a.subscribe(1), b.subscribe(1));
    a.publish(&1, &"for a".to_owned()).await.unwrap();
    assert_eq!(next(&mut on_a).await, Some(Recv::Event("for a".into())));
    assert!(nothing_within(&mut on_b, 300).await, "crossed schemas");
}

/// A lost connection is re-opened and subscribers are told to resync.
#[tokio::test]
async fn a_lost_connection_resyncs_then_delivers() {
    let Some(pool) = pool().await else {
        eprintln!("DATABASE_URL not set — skipping");
        return;
    };
    let ch = channel();
    let bus: PgEventBus<i64, String> = PgEventBus::connect_postgres(&pool, on(&ch, &secret()))
        .await
        .unwrap();
    let mut sub = bus.subscribe(1);
    let killed: Vec<(bool,)> = rustango::sql::raw_query_pool(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
         WHERE query LIKE '%' || $1 || '%' AND query LIKE 'LISTEN%'",
        vec![SqlValue::String(bus.wire_channel().to_owned())],
        &pool,
    )
    .await
    .expect("terminate");
    assert_eq!(killed.len(), 1, "no listener connection found");
    assert_eq!(next(&mut sub).await, Some(Recv::Resync));
    bus.publish(&1, &"after".to_owned()).await.unwrap();
    assert_eq!(next(&mut sub).await, Some(Recv::Event("after".into())));
}

/// Over PostgreSQL's NOTIFY limit is refused before the database.
#[tokio::test]
async fn an_oversized_event_is_refused() {
    let Some(pool) = pool().await else {
        eprintln!("DATABASE_URL not set — skipping");
        return;
    };
    let bus: PgEventBus<i64, String> =
        PgEventBus::connect_postgres(&pool, on(&channel(), &secret()))
            .await
            .unwrap();
    let err = bus.publish(&1, &"x".repeat(9000)).await.unwrap_err();
    assert!(
        matches!(err, rustango::http::sse::BusError::TooLarge(_)),
        "{err}"
    );
}

/// SQL that knows the channel name but not the secret, such as a tenant
/// role's, neither hears the events nor injects one; nor does a bus on
/// another secret.
#[tokio::test]
async fn a_connection_without_the_secret_cannot_listen_or_inject() {
    let Some(pool) = pool().await else {
        eprintln!("DATABASE_URL not set — skipping");
        return;
    };
    let ch = channel();
    let bus: PgEventBus<i64, String> = PgEventBus::connect_postgres(&pool, on(&ch, &secret()))
        .await
        .unwrap();
    let other: PgEventBus<i64, String> =
        PgEventBus::connect_postgres(&pool, on(&ch, &SessionSecret::from_bytes(vec![8; 32])))
            .await
            .unwrap();
    let spy_pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy_with((*pool.as_postgres().unwrap().connect_options()).clone());
    let mut spy = sqlx::postgres::PgListener::connect_with(&spy_pool)
        .await
        .unwrap();
    spy.listen(&ch).await.unwrap();
    let (mut sub, mut on_other) = (bus.subscribe(1), other.subscribe(1));
    sqlx::query("SELECT pg_notify($1, $2)")
        .bind(&ch)
        .bind(r#"{"k":1,"e":"forged"}"#)
        .execute(pool.as_postgres().unwrap())
        .await
        .unwrap();
    // The spy hears only its own forgery on the name it knows.
    let forged = tokio::time::timeout(Duration::from_secs(5), spy.recv()).await;
    assert!(forged.is_ok_and(|n| n.is_ok_and(|n| n.payload().contains("forged"))));
    bus.publish(&1, &"real".to_owned()).await.unwrap();
    assert_eq!(next(&mut sub).await, Some(Recv::Event("real".into())));
    let heard = tokio::time::timeout(Duration::from_millis(300), spy.recv()).await;
    assert!(heard.is_err(), "the channel name alone heard {heard:?}");
    assert!(
        nothing_within(&mut on_other, 300).await,
        "another secret heard it"
    );
}

/// While the secret rotates, a bus on the new one still hears the old.
#[tokio::test]
async fn a_previous_secret_is_still_heard() {
    let Some(pool) = pool().await else {
        eprintln!("DATABASE_URL not set — skipping");
        return;
    };
    let (ch, new) = (channel(), SessionSecret::from_bytes(vec![8; 32]));
    let old: PgEventBus<i64, String> = PgEventBus::connect_postgres(&pool, on(&ch, &secret()))
        .await
        .unwrap();
    let both = on(&ch, &new).previous_secret(&secret());
    let bus: PgEventBus<i64, String> = PgEventBus::connect_postgres(&pool, both).await.unwrap();
    let mut sub = bus.subscribe(1);
    old.publish(&1, &"old".to_owned()).await.unwrap();
    assert_eq!(next(&mut sub).await, Some(Recv::Event("old".into())));
    bus.publish(&1, &"new".to_owned()).await.unwrap();
    assert_eq!(next(&mut sub).await, Some(Recv::Event("new".into())));
}

/// Another app's bus on the same channel name hears nothing.
#[tokio::test]
async fn another_apps_bus_does_not_hear_it() {
    let Some(pool) = pool().await else {
        eprintln!("DATABASE_URL not set — skipping");
        return;
    };
    let ch = channel();
    let mine: PgEventBus<i64, String> = PgEventBus::connect_postgres(&pool, on(&ch, &secret()))
        .await
        .unwrap();
    let theirs = EventChannel::new(EventScope::global("other"), &*ch, &secret());
    let theirs: PgEventBus<i64, String> =
        PgEventBus::connect_postgres(&pool, theirs).await.unwrap();
    let (mut sub, mut other) = (mine.subscribe(1), theirs.subscribe(1));
    mine.publish(&1, &"mine".to_owned()).await.unwrap();
    assert_eq!(next(&mut sub).await, Some(Recv::Event("mine".into())));
    assert!(nothing_within(&mut other, 300).await, "crossed apps");
}
