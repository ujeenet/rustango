//! Raw-credential bearer (epic #1013) — the copy-paste key path.
//!
//! A user-owned key's show-once `prefix.secret` token works directly as the
//! Bearer credential: [`rustango::mcp::verify_raw_agent_credential`] verifies
//! the secret (argon2, cached), re-checks liveness, and resolves grants
//! **per request** — so capabilities always track the owner's live RBAC and
//! revocation is immediate. Exercised end-to-end on SQLite:
//!
//!   create user → grant permission → skill(+tool) → map skill↔perm
//!     → create_user_key → verify raw credential → scope reflects RBAC
//!     → permission change reflects immediately → revoke → refused
//!
//! Run: `cargo test -p rustango --no-default-features --features sqlite,mcp,testkit --test mcp_raw_key`.
#![cfg(all(feature = "sqlite", feature = "mcp", feature = "testkit"))]
#![allow(irrefutable_let_patterns)] // Pool is single-variant in sqlite-only builds

use rustango::auth::permissions::set_user_perm;
use rustango::mcp::verify_raw_agent_credential;
use rustango::sql::{sqlx, Pool};
use rustango::tenancy::{
    create_skill, create_user_key, map_skill_to_permission, revoke_user_key, rotate_agent_secret,
};

async fn world() -> Pool {
    let pool = Pool::Sqlite(
        rustango::sql::SqlitePool::connect("sqlite::memory:")
            .await
            .expect("sqlite"),
    );
    rustango::testkit::migrate_framework(&pool)
        .await
        .expect("migrate framework");
    pool
}

async fn make_user(pool: &Pool, name: &str) -> i64 {
    let Pool::Sqlite(sq) = pool else {
        unreachable!()
    };
    sqlx::query(
        "INSERT INTO rustango_users (username, password_hash, is_superuser, active, created_at) \
         VALUES (?, '', 0, 1, datetime('now'))",
    )
    .bind(name)
    .execute(sq)
    .await
    .expect("insert user");
    let (id,): (i64,) = sqlx::query_as("SELECT id FROM rustango_users WHERE username = ?")
        .bind(name)
        .fetch_one(sq)
        .await
        .expect("fetch id");
    id
}

async fn skill_world(pool: &Pool) {
    create_skill(
        pool,
        "editor",
        "Editor",
        "edits things",
        "You edit.",
        &["edit_thing".into()],
    )
    .await
    .expect("skill");
    map_skill_to_permission(pool, "editor", "thing.edit")
        .await
        .expect("map");
}

#[tokio::test]
async fn raw_credential_resolves_live_rbac_scope() {
    let pool = world().await;
    skill_world(&pool).await;
    let uid = make_user(&pool, "alice").await;
    set_user_perm(
        rustango::auth::permissions::Grantor::System,
        rustango::auth::permissions::UserId::new(uid),
        "thing.edit",
        true,
        &pool,
    )
    .await
    .expect("grant perm");

    let issued = create_user_key(&pool, uid, "alice's key", &[])
        .await
        .expect("key");

    // The raw show-once token authenticates directly.
    let agent = verify_raw_agent_credential(
        &pool,
        &rustango::core::tenant::TenantSlug::new(1, "acme"),
        &issued.token,
    )
    .await
    .expect("check runs")
    .expect("raw credential verifies");
    assert_eq!(agent.user_id, Some(rustango::auth::UserId::new(uid)));
    assert_eq!(agent.tenant, "acme");
    assert_eq!(agent.skills, vec!["editor"]);
    assert_eq!(agent.tools, vec!["edit_thing"]);
    assert!(agent.jti.starts_with("raw:"));

    // RBAC change reflects on the very next request (grants are never
    // cached), including through the argon2-skip cache-hit path.
    set_user_perm(
        rustango::auth::permissions::Grantor::System,
        rustango::auth::permissions::UserId::new(uid),
        "thing.edit",
        false,
        &pool,
    )
    .await
    .expect("deny perm");
    let narrowed = verify_raw_agent_credential(
        &pool,
        &rustango::core::tenant::TenantSlug::new(1, "acme"),
        &issued.token,
    )
    .await
    .expect("check runs")
    .expect("still authenticates");
    assert!(narrowed.skills.is_empty(), "denied perm drops the skill");
    assert!(narrowed.tools.is_empty());
}

#[tokio::test]
async fn revoked_key_is_refused_immediately() {
    let pool = world().await;
    skill_world(&pool).await;
    let uid = make_user(&pool, "bob").await;
    set_user_perm(
        rustango::auth::permissions::Grantor::System,
        rustango::auth::permissions::UserId::new(uid),
        "thing.edit",
        true,
        &pool,
    )
    .await
    .expect("grant");
    let issued = create_user_key(&pool, uid, "bob's key", &[])
        .await
        .expect("key");
    let agent_id = issued.agent.id.get().copied().unwrap();

    // Warm the verification cache with a successful call…
    assert!(verify_raw_agent_credential(
        &pool,
        &rustango::core::tenant::TenantSlug::new(1, "acme"),
        &issued.token
    )
    .await
    .expect("check runs")
    .is_some());
    // …then revoke: the liveness check runs per request, so even a cached
    // verification is refused straight away.
    revoke_user_key(&pool, uid, agent_id).await.expect("revoke");
    assert!(
        verify_raw_agent_credential(
            &pool,
            &rustango::core::tenant::TenantSlug::new(1, "acme"),
            &issued.token
        )
        .await
        .expect("check runs")
        .is_none(),
        "revoked key must be refused despite the warm cache"
    );
}

/// Rotation, which nothing covered.
///
/// This is the case #1539 was filed for and the only one the
/// verification cache could actually get wrong: deletion and
/// deactivation are caught by the liveness check on every request, so
/// `revoked_key_is_refused_immediately` above passes with or without
/// any cache handling — it deletes the agent. Rotation leaves the row
/// active with a new hash, so a warm entry is the only thing that can
/// keep the *old* secret working.
#[tokio::test]
async fn a_rotated_secret_stops_working_even_with_a_warm_cache() {
    let pool = world().await;
    skill_world(&pool).await;
    let uid = make_user(&pool, "carol").await;
    set_user_perm(
        rustango::auth::permissions::Grantor::System,
        rustango::auth::permissions::UserId::new(uid),
        "thing.edit",
        true,
        &pool,
    )
    .await
    .expect("grant");
    let issued = create_user_key(&pool, uid, "carol's key", &[])
        .await
        .expect("key");
    let name = issued.agent.name.clone();

    // Warm the cache, so a subsequent call would skip Argon2 and take
    // whatever the entry says.
    assert!(
        verify_raw_agent_credential(
            &pool,
            &rustango::core::tenant::TenantSlug::new(1, "acme"),
            &issued.token
        )
        .await
        .expect("check runs")
        .is_some(),
        "precondition: the freshly issued token authenticates",
    );

    let rotated = rotate_agent_secret(&pool, &name).await.expect("rotate");

    assert!(
        verify_raw_agent_credential(
            &pool,
            &rustango::core::tenant::TenantSlug::new(1, "acme"),
            &issued.token
        )
        .await
        .expect("check runs")
        .is_none(),
        "the OLD secret must stop working the moment the row records a \
         rotation — the first attempt at this cleared a process-local \
         cache from the `manage` CLI, which never reaches the serving \
         process, so the old secret kept working for the whole TTL",
    );
    assert!(
        verify_raw_agent_credential(
            &pool,
            &rustango::core::tenant::TenantSlug::new(1, "acme"),
            &rotated.token
        )
        .await
        .expect("check runs")
        .is_some(),
        "control: the NEW secret must authenticate, or the assertion \
         above would pass on a rotation that simply broke the key",
    );
}

#[tokio::test]
async fn deactivated_owner_is_refused() {
    let pool = world().await;
    let uid = make_user(&pool, "carol").await;
    let issued = create_user_key(&pool, uid, "carol's key", &[])
        .await
        .expect("key");
    assert!(verify_raw_agent_credential(
        &pool,
        &rustango::core::tenant::TenantSlug::new(1, "acme"),
        &issued.token
    )
    .await
    .expect("check runs")
    .is_some());

    let Pool::Sqlite(sq) = &pool else {
        unreachable!()
    };
    sqlx::query("UPDATE rustango_users SET active = 0 WHERE id = ?")
        .bind(uid)
        .execute(sq)
        .await
        .expect("deactivate");
    assert!(
        verify_raw_agent_credential(
            &pool,
            &rustango::core::tenant::TenantSlug::new(1, "acme"),
            &issued.token
        )
        .await
        .expect("check runs")
        .is_none(),
        "a deactivated owner's keys must be refused"
    );
}

#[tokio::test]
async fn garbage_and_wrong_secrets_are_refused() {
    let pool = world().await;
    let uid = make_user(&pool, "dave").await;
    let issued = create_user_key(&pool, uid, "dave's key", &[])
        .await
        .expect("key");

    // No dot → shape gate refuses without touching the DB.
    assert!(verify_raw_agent_credential(
        &pool,
        &rustango::core::tenant::TenantSlug::new(1, "acme"),
        "not-a-key"
    )
    .await
    .expect("check runs")
    .is_none());
    // Empty halves.
    assert!(verify_raw_agent_credential(
        &pool,
        &rustango::core::tenant::TenantSlug::new(1, "acme"),
        "."
    )
    .await
    .expect("check runs")
    .is_none());
    // Right prefix, wrong secret.
    let prefix = issued.token.split('.').next().unwrap();
    let forged = format!("{prefix}.deadbeefdeadbeefdeadbeefdeadbeef");
    assert!(verify_raw_agent_credential(
        &pool,
        &rustango::core::tenant::TenantSlug::new(1, "acme"),
        &forged
    )
    .await
    .expect("check runs")
    .is_none());
    // A JWT-shaped bearer (three dot-separated base64 parts) must not
    // authenticate as a raw credential either.
    assert!(verify_raw_agent_credential(
        &pool,
        &rustango::core::tenant::TenantSlug::new(1, "acme"),
        "eyJx.eyJy.sig"
    )
    .await
    .expect("check runs")
    .is_none());
}

/// A credential minted in one tenant must not authenticate against another —
/// end to end, and specifically not via a cache warmed by the owning tenant.
///
/// The primary control is the pool boundary: the agent row exists only in its
/// own tenant's database, so the prefix lookup finds nothing elsewhere. The
/// per-request liveness re-check backstops it even on a cache hit, which is
/// why this stays green regardless of whether the argon2-skip cache key
/// carries the tenant (it does — `sha256(tenant \0 token)` — but that is
/// defence in depth here, not the property under test).
#[tokio::test]
async fn credential_does_not_cross_tenants() {
    let acme = world().await;
    let globex = world().await;
    skill_world(&acme).await;
    skill_world(&globex).await;

    let uid = make_user(&acme, "alice").await;
    set_user_perm(
        rustango::auth::permissions::Grantor::System,
        rustango::auth::permissions::UserId::new(uid),
        "thing.edit",
        true,
        &acme,
    )
    .await
    .expect("grant perm");
    let issued = create_user_key(&acme, uid, "alice's key", &[])
        .await
        .expect("key");

    // Warm the cache on the owning tenant first.
    assert!(
        verify_raw_agent_credential(
            &acme,
            &rustango::core::tenant::TenantSlug::new(1, "acme"),
            &issued.token
        )
        .await
        .expect("check runs")
        .is_some(),
        "owning tenant must authenticate"
    );

    // Same token, other tenant's pool + slug: no such agent, and the warm
    // cache entry must not be reused across the slug boundary.
    assert!(
        verify_raw_agent_credential(
            &globex,
            &rustango::core::tenant::TenantSlug::new(2, "globex"),
            &issued.token
        )
        .await
        .expect("check runs")
        .is_none(),
        "credential must not authenticate against another tenant"
    );

    // The dangerous shape: the OWNING slug (so the warm cache entry is
    // found) against a FOREIGN pool. On a hit the agent id comes from
    // the entry, and everything else is then read by that id from
    // whichever pool was passed — so the foreign tenant must have a
    // row at the same id for this to test anything. Ids are per-tenant
    // sequences, so giving globex one key makes them collide at 1.
    //
    // Without that row this assertion passed for the wrong reason:
    // `agent_auth_state` returned `None` and the refusal proved
    // nothing about re-binding (#1604 review, tenancy-001).
    let g_uid = make_user(&globex, "mallory").await;
    let g_issued = create_user_key(&globex, g_uid, "mallory's key", &[])
        .await
        .expect("globex key");
    assert_eq!(
        issued.agent.id.get().copied(),
        g_issued.agent.id.get().copied(),
        "precondition: both tenants' first agent must share an id, or \
         the redemption below is not being exercised",
    );

    assert!(
        verify_raw_agent_credential(
            &globex,
            &rustango::core::tenant::TenantSlug::new(1, "acme"),
            &issued.token
        )
        .await
        .expect("check runs")
        .is_none(),
        "a warm entry must not be redeemable against another tenant's \
         storage: the cached id resolves to a different agent there, \
         whose owner and grants would otherwise be handed to the caller"
    );

    // The owning tenant still works afterwards — isolation must not have
    // poisoned the legitimate entry.
    assert!(
        verify_raw_agent_credential(
            &acme,
            &rustango::core::tenant::TenantSlug::new(1, "acme"),
            &issued.token
        )
        .await
        .expect("check runs")
        .is_some(),
        "owning tenant still authenticates after cross-tenant attempts"
    );
}
