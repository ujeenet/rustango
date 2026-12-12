//! Backing test for `docs/auth-jwt-api.md` — the access+refresh token engine
//! (`JwtLifecycle`) behind the built-in `/api/auth/{login,refresh,logout,me}`
//! router. Pure (in-memory JTI store), no DB. The HTTP endpoints themselves are
//! tenant-scoped and exercised end-to-end by the framework's
//! `crates/rustango/tests/tenant_auth_live.rs`.
//!
//! Run: `cargo test -p auth_demo --test auth_jwt_api`

use std::sync::Arc;

use rustango::auth::jti_store::{InMemoryJtiStore, JtiStore};
use rustango::tenancy::jwt_lifecycle::JwtLifecycle;

fn jwt() -> JwtLifecycle {
    // No registry here, so the in-memory store is chosen explicitly.
    JwtLifecycle::new(rustango::auth::signed_cookie::SessionSecret::from_bytes(
        b"a-signing-secret-at-least-32-bytes-long!!".to_vec(),
    ))
    .with_jti_store(Arc::new(InMemoryJtiStore::new()))
}

#[tokio::test]
async fn login_issues_a_pair_and_the_token_types_are_distinct() {
    let j = jwt();
    let pair = j.issue_pair(rustango::auth::UserId::new(42)); // what POST /api/auth/login returns

    let claims = j
        .verify_access(&pair.access)
        .await
        .expect("access verifies");
    assert_eq!(claims.sub, 42);
    assert_eq!(claims.typ, rustango::tenancy::jwt_lifecycle::TokenType::Access);

    // An access token is rejected where a refresh is required, and vice versa —
    // so a stolen short-lived access token can't be used to mint new ones.
    assert!(j.verify_refresh(&pair.access).await.is_none());
    assert!(j.verify_access(&pair.refresh).await.is_none());
}

#[tokio::test]
async fn refresh_rotates_and_blacklists_the_old_refresh_token() {
    let j = jwt();
    let pair = j.issue_pair(rustango::auth::UserId::new(7));

    let rotated = j
        .refresh(&pair.refresh)
        .await
        .expect("POST /api/auth/refresh");
    assert_ne!(pair.access, rotated.access);
    assert_eq!(j.verify_access(&rotated.access).await.unwrap().sub, 7);

    // Sliding refresh: the old refresh token is single-use — replay is rejected.
    assert!(j.refresh(&pair.refresh).await.is_none());
}

#[tokio::test]
async fn logout_revokes_the_token() {
    let j = jwt();
    let pair = j.issue_pair(rustango::auth::UserId::new(1));
    assert!(j.verify_access(&pair.access).await.is_some());

    assert!(j.revoke(&pair.access).await); // what POST /api/auth/logout does
    assert!(j.verify_access(&pair.access).await.is_none());
}

#[tokio::test]
async fn custom_claims_ride_in_the_token_and_survive_refresh() {
    let j = jwt();
    let custom = serde_json::json!({ "roles": ["admin"], "plan": "pro" })
        .as_object()
        .unwrap()
        .clone();

    let pair = j.issue_pair_with(rustango::auth::UserId::new(99), custom).unwrap();
    let claims = j.verify_access(&pair.access).await.unwrap();
    assert_eq!(
        claims.get_custom::<Vec<String>>("roles").unwrap(),
        vec!["admin".to_string()]
    );

    // refresh() carries the same custom payload onto the new pair (use
    // refresh_with() to re-evaluate permissions instead).
    let rotated = j.refresh(&pair.refresh).await.unwrap();
    let rc = j.verify_access(&rotated.access).await.unwrap();
    assert_eq!(rc.get_custom::<String>("plan").as_deref(), Some("pro"));
}

#[tokio::test]
async fn revocation_is_visible_across_handles_via_a_shared_store() {
    // The default in-memory store is single-process. In production pass a
    // Redis/DB-backed `JtiStore` so a logout on one replica is seen by all —
    // here two handles share one in-memory store to prove the wiring.
    let secret = b"shared-signing-secret-32-bytes-long-xx!!".to_vec();
    let shared: Arc<dyn JtiStore> = Arc::new(InMemoryJtiStore::new());
    let a = JwtLifecycle::new(rustango::auth::signed_cookie::SessionSecret::from_bytes(
        secret.clone(),
    ))
    .with_jti_store(Arc::clone(&shared));
    let b = JwtLifecycle::new(rustango::auth::signed_cookie::SessionSecret::from_bytes(
        secret,
    ))
    .with_jti_store(Arc::clone(&shared));

    let pair = a.issue_pair(rustango::auth::UserId::new(5));
    assert!(b.verify_access(&pair.access).await.is_some());
    a.revoke(&pair.access).await;
    assert!(
        b.verify_access(&pair.access).await.is_none(),
        "instance B must see the revocation made on instance A"
    );
}
