//! The registry-backed spent-token store: single use, pruned, and closed
//! when the table cannot be read, on every backend.

#![cfg(feature = "tenancy")]

use rustango::auth::jti_store::JtiStore as _;
use rustango::sql::Pool;
use rustango::tenancy::{DbJtiStore, UsedJti};
use rustango::tri_dialect_test;

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// The first `mark_used` wins; every later one is a replay.
async fn a_token_id_is_spent_once(pool: &Pool) {
    let store = DbJtiStore::new(pool.clone());
    assert!(!store.is_used("a").await.unwrap());
    assert!(store.mark_used("a", now() + 60).await.unwrap());
    assert!(!store.mark_used("a", now() + 60).await.unwrap(), "a replay");
    assert!(store.is_used("a").await.unwrap());
    // Another store on the same database sees it: a restart or a replica.
    assert!(DbJtiStore::new(pool.clone()).is_used("a").await.unwrap());
    assert!(!store.is_used("b").await.unwrap());
}

/// One lookup answers for several ids: any spent one counts.
async fn any_used_checks_every_id_in_one_lookup(pool: &Pool) {
    let store = DbJtiStore::new(pool.clone());
    assert!(store.mark_used("fam:f", now() + 60).await.unwrap());
    assert!(store.any_used(&["a", "fam:f"]).await.unwrap());
    assert!(store.any_used(&["fam:f"]).await.unwrap());
    assert!(!store.any_used(&["a", "b"]).await.unwrap());
    assert!(!store.any_used(&[]).await.unwrap());
}

/// Rows expired past the margin go on a store's first write; a row just
/// expired stays, for a replica whose clock runs slower.
async fn expired_ids_are_pruned_past_a_margin(pool: &Pool) {
    let store = DbJtiStore::new(pool.clone());
    assert!(store.mark_used("old", now() - 400).await.unwrap());
    assert!(store.mark_used("recent", now() - 10).await.unwrap());
    // A fresh store (another process) prunes on its first write.
    assert!(DbJtiStore::new(pool.clone())
        .mark_used("new", now() + 60)
        .await
        .unwrap());
    assert!(!store.is_used("old").await.unwrap());
    assert!(store.is_used("recent").await.unwrap());
    assert!(store.is_used("new").await.unwrap());
    // `store` pruned on its first write; the next prune waits its interval.
    assert!(store.mark_used("old2", now() - 400).await.unwrap());
    assert!(store.mark_used("later", now() + 60).await.unwrap());
    assert!(
        store.is_used("old2").await.unwrap(),
        "one prune per interval"
    );
}

/// An id longer than the column is refused, never truncated onto another.
async fn an_overlong_id_is_refused(pool: &Pool) {
    let store = DbJtiStore::new(pool.clone());
    let long = "x".repeat(129);
    assert!(!store.mark_used(&long, now() + 60).await.unwrap());
}

/// Two replicas refreshing one token at once: the insert picks one winner.
async fn concurrent_refreshes_of_one_token_one_wins(pool: &Pool) {
    use rustango::tenancy::jwt_lifecycle::JwtLifecycle;
    use std::sync::Arc;
    let replica = || {
        let store: Arc<dyn rustango::auth::jti_store::JtiStore> =
            Arc::new(DbJtiStore::new(pool.clone()));
        Arc::new(
            JwtLifecycle::new(rustango::auth::signed_cookie::SessionSecret::from_bytes(
                vec![7; 32],
            ))
            .with_jti_store(store),
        )
    };
    for round in 0..5 {
        let refresh = replica()
            .issue_pair(rustango::auth::UserId::new(round))
            .refresh;
        let tasks: Vec<_> = (0..8)
            .map(|_| {
                let (jwt, token) = (replica(), refresh.clone());
                tokio::spawn(async move { jwt.refresh(&token).await.is_some() })
            })
            .collect();
        let mut won = 0;
        for t in tasks {
            won += usize::from(t.await.unwrap());
        }
        assert_eq!(won, 1, "round {round}: exactly one refresh wins");
    }
}

/// Drop `jti`'s row, as a prune would, so only a cache still knows it.
async fn forget(pool: &Pool, jti: &str) {
    let row = UsedJti::new(jti.to_owned(), 0);
    row.delete(pool).await.expect("delete");
}

/// A spent id read once is answered from the cache; a live one is not
/// cached, so a revocation on another replica shows at once.
async fn the_spent_cache_keeps_only_spent_ids(pool: &Pool) {
    let cached = DbJtiStore::new(pool.clone()).with_spent_cache(16);
    let other = DbJtiStore::new(pool.clone());
    assert!(cached.mark_used("a", now() + 60).await.unwrap());
    assert!(!cached.is_used("b").await.unwrap());
    assert!(cached.is_used("a").await.unwrap());
    forget(pool, "a").await;
    assert!(!other.is_used("a").await.unwrap());
    assert!(
        cached.is_used("a").await.unwrap(),
        "answered from the cache"
    );
    assert!(cached.any_used(&["x", "a"]).await.unwrap());
    assert!(other.mark_used("b", now() + 60).await.unwrap());
    assert!(
        cached.is_used("b").await.unwrap(),
        "a live answer was cached"
    );
    assert!(cached.any_used(&["b"]).await.unwrap());
    forget(pool, "b").await;
    assert!(cached.is_used("b").await.unwrap());
}

/// An id is cached until its row may be pruned, and never past capacity.
async fn the_spent_cache_is_bounded(pool: &Pool) {
    let roomy = DbJtiStore::new(pool.clone()).with_spent_cache(16);
    let small = DbJtiStore::new(pool.clone()).with_spent_cache(1);
    let other = DbJtiStore::new(pool.clone());
    // Rows go 300 s past `exp`: "old" is already past that, "soon" in 5 s.
    assert!(other.mark_used("old", now() - 400).await.unwrap());
    assert!(other.mark_used("soon", now() - 295).await.unwrap());
    assert!(other.mark_used("a", now() + 60).await.unwrap());
    assert!(other.mark_used("c", now() + 60).await.unwrap());
    assert!(roomy.is_used("old").await.unwrap());
    assert!(roomy.is_used("soon").await.unwrap());
    assert!(small.any_used(&["a"]).await.unwrap());
    assert!(small.is_used("c").await.unwrap());
    for jti in ["old", "soon", "a", "c"] {
        forget(pool, jti).await;
    }
    assert!(!roomy.is_used("old").await.unwrap(), "past its prune time");
    assert!(roomy.is_used("soon").await.unwrap());
    assert!(small.is_used("a").await.unwrap());
    assert!(!small.is_used("c").await.unwrap(), "over capacity");
    tokio::time::sleep(std::time::Duration::from_secs(6)).await;
    assert!(
        !roomy.is_used("soon").await.unwrap(),
        "kept past its prune time"
    );
}

/// A table that cannot be read is an error, which refuses the token.
async fn a_missing_table_refuses_tokens(pool: &Pool) {
    rustango::testkit::matrix::drop_table(pool, "rustango_used_jti").await;
    let store = DbJtiStore::new(pool.clone());
    assert!(store.is_used("a").await.is_err());
    assert!(store.mark_used("a", now() + 60).await.is_err());
    assert!(store.any_used(&["a", "b"]).await.is_err());
}

/// A lifecycle access token checked by `JwtBackend` ends on logout-all
/// and on a password change: its `iat` meets the user's stamps.
async fn a_lifecycle_token_ends_with_the_session(pool: &Pool) {
    use rustango::tenancy::auth_backends::{AuthBackend as _, JwtBackend};
    use rustango::tenancy::jwt_lifecycle::JwtLifecycle;
    use std::sync::Arc;
    rustango::testkit::migrate_framework(pool)
        .await
        .expect("framework tables");
    let mut user = rustango::testkit::user();
    // Unique per run: the shared table keeps earlier runs' rows.
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    user.username = format!("jwt_iat_{nanos}");
    user.insert(pool).await.expect("user");
    let id = *user.id.get().unwrap();
    let store: Arc<dyn rustango::auth::jti_store::JtiStore> =
        Arc::new(DbJtiStore::new(pool.clone()));
    let backend = JwtBackend::new(rustango::auth::signed_cookie::SessionSecret::from_bytes(
        vec![7; 32],
    ))
    .with_jti_store(Arc::clone(&store));
    let access = JwtLifecycle::new(rustango::auth::signed_cookie::SessionSecret::from_bytes(
        vec![7; 32],
    ))
    .with_jti_store(store)
    .issue_pair(rustango::auth::UserId::new(id))
    .access;
    let auth = || async {
        let (parts, ()) = axum::http::Request::builder()
            .header("authorization", format!("Bearer {access}"))
            .body(())
            .unwrap()
            .into_parts();
        backend
            .authenticate(&parts, pool)
            .await
            .ok()
            .flatten()
            .map(|u| u.id().get())
    };
    assert_eq!(auth().await, Some(id));
    // Logout-all stamps a cut-off past every session issued so far.
    let cutoff = chrono::DateTime::from_timestamp(now() + 1, 0).unwrap();
    for (revoked, changed) in [(Some(cutoff), None), (None, Some(cutoff))] {
        user.sessions_revoked_at = revoked;
        user.password_changed_at = changed;
        user.save(pool).await.expect("save");
        assert_eq!(
            auth().await,
            None,
            "revoked={revoked:?} changed={changed:?}"
        );
    }
}

/// The cache store on a `DatabaseCache`: two stores, one spent id, and a
/// tenant's ids apart from the global ones.
async fn the_cache_store_is_single_use_on_a_database_cache(pool: &Pool) {
    use rustango::auth::jti_store::CacheJtiStore;
    use rustango::cache::{BoxedCache, Cache as _, CacheScope, DatabaseCache};
    let db = DatabaseCache::new(pool.clone(), "permjwt_jti_cache");
    db.ensure_table().await.expect("cache table");
    db.clear().await.expect("empty");
    let root: BoxedCache = std::sync::Arc::new(db);
    let (a, b) = (
        CacheJtiStore::new(root.clone()).unwrap(),
        CacheJtiStore::new(root.clone()).unwrap(),
    );
    assert!(a.mark_used("c1", now() + 60).await.unwrap());
    assert!(!b.mark_used("c1", now() + 60).await.unwrap(), "a replay");
    assert!(b.is_used("c1").await.unwrap());
    assert!(b.any_used(&["x", "c1"]).await.unwrap());
    let (x, y) = tokio::join!(
        a.mark_used("race", now() + 60),
        b.mark_used("race", now() + 60)
    );
    assert!(x.unwrap() ^ y.unwrap(), "exactly one wins");
    let acme = CacheScope::for_tenant(
        root.clone(),
        &rustango::core::tenant::TenantSlug::new(1, "acme"),
    );
    assert!(!CacheJtiStore::in_scope(&acme)
        .unwrap()
        .is_used("c1")
        .await
        .unwrap());
    assert!(CacheJtiStore::in_scope(&acme)
        .unwrap()
        .mark_used("c1", now() + 60)
        .await
        .unwrap());
    acme.purge().await.unwrap();
    assert!(!CacheJtiStore::in_scope(&acme)
        .unwrap()
        .is_used("c1")
        .await
        .unwrap());
    assert!(a.is_used("c1").await.unwrap(), "the purge keeps global ids");
}

tri_dialect_test! {
    model: UsedJti,
    scenarios: [
        a_token_id_is_spent_once,
        any_used_checks_every_id_in_one_lookup,
        expired_ids_are_pruned_past_a_margin,
        an_overlong_id_is_refused,
        concurrent_refreshes_of_one_token_one_wins,
        a_missing_table_refuses_tokens,
        the_spent_cache_keeps_only_spent_ids,
        the_spent_cache_is_bounded,
        a_lifecycle_token_ends_with_the_session,
        the_cache_store_is_single_use_on_a_database_cache,
    ],
}
