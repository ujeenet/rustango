//! A signed-in request reads its session and its user's revocation
//! generation in one statement, and `DatabaseCache::get_many` is one statement.

#![cfg(all(
    feature = "sessions",
    any(feature = "postgres", feature = "mysql", feature = "sqlite")
))]

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::Request;
use axum::routing::get;
use rustango::auth::session_store::{CurrentSession, Session, SessionLayer, SessionStore};
use rustango::cache::{BoxedCache, Cache, DatabaseCache};
use rustango::sql::Pool;
use rustango::testkit::assertions::QueryCounter;
use rustango::tri_dialect_test;
use tower::ServiceExt as _;

async fn noop(_: &Pool) {}

async fn fresh(pool: &Pool, table: &str) -> DatabaseCache {
    let cache = DatabaseCache::new(pool.clone(), table);
    let _ = cache.drop_table().await;
    cache.ensure_table().await.expect("ensure_table");
    cache
}

fn app(store: SessionStore) -> axum::Router {
    axum::Router::new()
        .route(
            "/me",
            get(|s: CurrentSession| async move {
                s.user().map(|u| u.as_str().to_owned()).unwrap_or_default()
            }),
        )
        .layer(SessionLayer::new(store).allow_global())
}

/// The user the request saw and the statements it ran.
async fn me(app: &axum::Router, sid: &str) -> (String, usize) {
    QueryCounter::scope(async {
        let req = Request::get("/me")
            .header("cookie", format!("rustango_sid={sid}"))
            .body(Body::empty())
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        let body = axum::body::to_bytes(res.into_body(), 1 << 16)
            .await
            .unwrap();
        (
            String::from_utf8(body.to_vec()).unwrap(),
            QueryCounter::current(),
        )
    })
    .await
}

/// One statement per signed-in request; a revoke still ends it at once.
async fn signed_in_request_runs_one_statement(pool: &Pool) {
    let table = "rustango_cache_session_stmts";
    let cache: BoxedCache = Arc::new(fresh(pool, table).await);
    let store = SessionStore::new(cache.clone());
    let sid = store.login("u1", &Session::new()).await.unwrap();
    let app = app(store.clone());
    assert_eq!(me(&app, &sid).await, ("u1".to_owned(), 1));
    assert_eq!(me(&app, &sid).await, ("u1".to_owned(), 1));

    // Another replica: the first request reads twice, then once.
    let cold = self::app(SessionStore::new(cache.clone()));
    assert_eq!(me(&cold, &sid).await, ("u1".to_owned(), 2));
    assert_eq!(me(&cold, &sid).await, ("u1".to_owned(), 1));

    // Revoked elsewhere: both replicas see it on the next request.
    SessionStore::new(cache)
        .revoke_all("u1", None)
        .await
        .unwrap();
    assert_eq!(me(&app, &sid).await.0, "");
    assert_eq!(me(&cold, &sid).await.0, "");

    // A session kept by `revoke_all` stays signed in.
    let kept = store.login("u1", &Session::new()).await.unwrap();
    let other = store.login("u1", &Session::new()).await.unwrap();
    store.revoke_all("u1", Some(&kept)).await.unwrap();
    assert_eq!(me(&app, &kept).await, ("u1".to_owned(), 1));
    assert_eq!(me(&app, &other).await.0, "");
    let _ = DatabaseCache::new(pool.clone(), table).drop_table().await;
}

/// A remembered owner that no longer matches the session never lends its
/// generation: the session's real user was revoked, so it stays out.
async fn stale_owner_hint_reads_the_real_generation(pool: &Pool) {
    let table = "rustango_cache_session_hint";
    let cache: BoxedCache = Arc::new(fresh(pool, table).await);
    let store = SessionStore::new(cache);
    let sid = store.login("u1", &Session::new()).await.unwrap();
    let u2_sid = store.login("u2", &Session::new()).await.unwrap();
    let as_u2 = store.load(&u2_sid).await.unwrap().unwrap();
    store.save_with_id(&sid, &as_u2).await.unwrap();
    store.revoke_all("u2", None).await.unwrap();
    assert!(store.load(&sid).await.unwrap().is_none());
    let _ = DatabaseCache::new(pool.clone(), table).drop_table().await;
}

/// `get_many` is one statement; it skips missing and expired keys and
/// finds a long (hashed) key.
async fn get_many_is_one_statement(pool: &Pool) {
    let table = "rustango_cache_get_many_stmts";
    let cache = fresh(pool, table).await;
    let long = "k".repeat(300);
    cache.set("a", "1", None).await.unwrap();
    cache.set(&long, "2", None).await.unwrap();
    cache
        .set("old", "3", Some(Duration::from_millis(1)))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    let (got, statements) = QueryCounter::scope(async {
        let got = cache.get_many(&["a", &long, "missing", "A"]).await.unwrap();
        (got, QueryCounter::current())
    })
    .await;
    assert_eq!(statements, 1);
    assert_eq!(got.len(), 2, "{got:?}");
    assert_eq!(got["a"], "1");
    assert_eq!(got[&long], "2");
    let expired = cache.get_many(&["old", "a"]).await.unwrap();
    assert_eq!(expired.len(), 1, "{expired:?}");
    assert!(cache.get_many(&[]).await.unwrap().is_empty());
    let _ = cache.drop_table().await;
}

tri_dialect_test! {
    setup: noop,
    scenarios: [
        signed_in_request_runs_one_statement,
        get_many_is_one_statement,
        stale_owner_hint_reads_the_real_generation,
    ],
}
