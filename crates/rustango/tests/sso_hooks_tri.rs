//! SSO signals and the pre-sign-up hook on every backend: signals follow the
//! real commit, receivers never hold up the sign-in, and the hook's veto,
//! timeout or panic rolls the whole sign-up back.

#![cfg(all(feature = "sso", feature = "tenancy"))]

use std::sync::{Mutex, Once, OnceLock};
use std::time::{Duration, Instant};

use rustango::auth::oauth2::NormalizedUser;
use rustango::auth::sso::hooks::{self, PreSignUp, SignUpVeto};
use rustango::auth::sso::policy::{
    admit, AdmitRequest, Admitted, Denied, Identity, Refusal, SsoInvite, Surface,
};
use rustango::auth::sso::signals::{
    self as sig, SignupRoles, SsoSignedInContext, SsoSignedUpContext,
};
use rustango::auth::sso::{resolve_by_slug, LinkSource, SsoLink, SsoProvider};
use rustango::auth::User;
use rustango::core::tenant::TenantSlug;
use rustango::core::SqlValue;
use rustango::sql::{Auto, FetcherPool as _, Pool, UpdaterPool as _};
use rustango::tenancy::member_auth::TenantAccounts;
use rustango::tri_dialect_test;
use tokio::sync::mpsc;

/// What a receiver saw, sent back to the test.
#[derive(Debug)]
struct Seen {
    kind: &'static str,
    user_id: i64,
    created: bool,
    /// The user was readable on a fresh connection when the receiver ran.
    found: bool,
    tenant: Option<String>,
    roles: Vec<String>,
    claims: serde_json::Map<String, serde_json::Value>,
}

/// The pool the hook's pool-write branch writes through.
fn hook_pool() -> &'static Mutex<Option<Pool>> {
    static P: OnceLock<Mutex<Option<Pool>>> = OnceLock::new();
    P.get_or_init(Mutex::default)
}

/// What the hook was called with, last call first.
fn hook_calls() -> &'static Mutex<Vec<(Surface, Option<String>, String, i64, bool)>> {
    static C: OnceLock<Mutex<Vec<(Surface, Option<String>, String, i64, bool)>>> = OnceLock::new();
    C.get_or_init(Mutex::default)
}

const VETO: SignUpVeto = SignUpVeto::new("not_allowed");

/// One hook per process; the email's local part picks what it does.
fn install_hook() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let hook = hooks::pre_sign_up_hook(|p: PreSignUp<'_, '_>| {
            assert!(
                !p.email.as_str().starts_with("early-"),
                "the hook panics before its future"
            );
            Box::pin(async move {
                hook_calls().lock().unwrap().insert(
                    0,
                    (
                        p.surface,
                        p.tenant.map(str::to_owned),
                        p.provider.to_owned(),
                        p.user_id,
                        p.pending,
                    ),
                );
                let email = p.email.as_str().to_owned();
                if email.starts_with("veto-") {
                    return Err(VETO);
                }
                if email.starts_with("slow-") {
                    tokio::time::sleep(Duration::from_secs(20)).await;
                }
                if email.starts_with("panic-") {
                    panic!("hook panics on purpose");
                }
                if email.starts_with("poolw-") {
                    let pool = hook_pool().lock().unwrap().clone().unwrap();
                    let name = format!("PoolWrite-{}", p.user_id);
                    let _ = rustango::auth::permissions::get_or_create_role(&name, "", &pool).await;
                }
                if email.starts_with("txw-") {
                    User::objects()
                        .filter("id", p.user_id)
                        .update()
                        .set("data", SqlValue::Json(serde_json::json!({"hooked": true})))
                        .execute_on(&mut *p.tx)
                        .await
                        .map_err(|_| SignUpVeto::new("tx_write_failed"))?;
                }
                Ok(())
            })
        });
        hooks::set_pre_sign_up(hook, Duration::from_secs(1)).expect("first hook");
        assert_eq!(
            hooks::set_pre_sign_up(
                hooks::pre_sign_up_hook(|_| Box::pin(async { Ok(()) })),
                Duration::from_secs(1)
            ),
            Err(hooks::HookError::AlreadySet)
        );
    });
}

/// Fresh receivers for this scenario, reporting on the returned channel.
fn listen(slow: bool) -> mpsc::UnboundedReceiver<Seen> {
    sig::clear_all();
    sig::set_signal_claims(&["dept"]);
    let (tx, rx) = mpsc::unbounded_channel();
    let up = tx.clone();
    sig::connect_sso_signed_up(move |ctx: SsoSignedUpContext| {
        let tx = up.clone();
        async move {
            let found = exists(&ctx.pool, ctx.user_id).await;
            let SignupRoles::Granted(roles) = ctx.roles else {
                panic!("held roles")
            };
            let _ = tx.send(Seen {
                kind: "up",
                user_id: ctx.user_id,
                created: true,
                found,
                tenant: ctx.tenant,
                roles,
                claims: ctx.claims,
            });
        }
    });
    sig::connect_sso_signed_in(move |ctx: SsoSignedInContext| {
        let tx = tx.clone();
        async move {
            if slow {
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
            let found = exists(&ctx.pool, ctx.user_id).await;
            let _ = tx.send(Seen {
                kind: "in",
                user_id: ctx.user_id,
                created: ctx.created,
                found,
                tenant: ctx.tenant,
                roles: ctx.roles_added,
                claims: ctx.claims,
            });
        }
    });
    rx
}

async fn exists(pool: &Pool, id: i64) -> bool {
    User::objects()
        .filter("id", id)
        .fetch(pool)
        .await
        .is_ok_and(|v| !v.is_empty())
}

async fn next(rx: &mut mpsc::UnboundedReceiver<Seen>) -> Seen {
    tokio::time::timeout(Duration::from_secs(10), rx.recv())
        .await
        .expect("a signal")
        .expect("open channel")
}

async fn none_within(rx: &mut mpsc::UnboundedReceiver<Seen>, ms: u64) {
    if let Ok(Some(s)) = tokio::time::timeout(Duration::from_millis(ms), rx.recv()).await {
        panic!("unexpected signal: {s:?}");
    }
}

async fn setup(pool: &Pool) {
    use rustango::testkit::matrix::drop_table;
    std::env::set_var("RUSTANGO_SECRET_KEY", "sso-hooks-tri-key");
    drop_table(pool, "rustango_sso_links").await;
    rustango::testkit::matrix::fresh_table::<SsoProvider>(pool).await;
    rustango::auth::sso::link::ensure_table(pool)
        .await
        .expect("links table");
    rustango::testkit::migrate_framework(pool)
        .await
        .expect("framework tables");
    rustango::testkit::matrix::fresh_table::<SsoInvite>(pool).await;
    install_hook();
    *hook_pool().lock().unwrap() = Some(pool.clone());
}

/// A provider `slug` with sign-up `mode` and default role `role`.
async fn provider(pool: &Pool, slug: &str, mode: &str, role: Option<&str>) {
    let mut p = SsoProvider::new(slug, "oidc", "cid", "s3cret");
    p.issuer_url = Some("https://idp.example".into());
    p.insert(pool).await.expect("insert provider");
    let set = |col: &'static str, v: String| {
        SsoProvider::objects()
            .filter("slug", slug.to_owned())
            .update()
            .set(col, SqlValue::String(v))
            .execute(pool)
    };
    set("signup_mode", mode.into()).await.unwrap();
    if let Some(r) = role {
        set("default_roles", r.into()).await.unwrap();
    }
}

fn tok() -> String {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    format!("{nanos:x}{}", N.fetch_add(1, Ordering::Relaxed))
}

fn person(sub: &str, email: &str) -> Identity {
    Identity::from_profile({
        let mut v = NormalizedUser::new("oidc", sub);
        v.email = Some(email.into());
        v.email_verified = true;
        v.raw = serde_json::json!({"dept": "ops", "secret": "s"});
        v
    })
}

/// `admit` on tenant `acme`'s console against the real user table.
async fn sign_in(pool: &Pool, slug: &str, id: &Identity) -> Result<Admitted, Denied> {
    let p = resolve_by_slug(pool, slug, String::new())
        .await
        .unwrap()
        .unwrap();
    let key = p.key(LinkSource::Tenant);
    let policy = p.effective_policy();
    let tenant = TenantSlug::new(7, "acme");
    admit(
        AdmitRequest::new(pool, Surface::TenantAdmin, &key, &policy, id)
            .provider(slug)
            .tenant(&tenant),
        &TenantAccounts(pool),
    )
    .await
}

async fn users_with(pool: &Pool, email: &str) -> Vec<User> {
    User::objects()
        .filter("email", email.to_owned())
        .fetch(pool)
        .await
        .unwrap()
}

async fn links_of(pool: &Pool, sub: &str) -> usize {
    SsoLink::objects()
        .filter("subject", sub.to_owned())
        .fetch(pool)
        .await
        .unwrap()
        .len()
}

fn hook_refused(token: &'static str) -> Result<Admitted, Denied> {
    Err(Denied::Refused(Refusal::SignupHook { token }))
}

/// Inside a caller's `atomic` block both signals wait for its commit, and
/// then see the rows on a fresh connection. A second sign-in sends only
/// `sso_signed_in`; claims are the allowed ones only.
async fn signals_follow_the_real_commit(pool: &Pool) {
    let mut rx = listen(false);
    let t = tok();
    let viewer = format!("Viewer-{t}");
    rustango::auth::permissions::get_or_create_role(&viewer, "", pool)
        .await
        .unwrap();
    provider(pool, "sig", "open", Some(&viewer)).await;
    let (sub, email) = (format!("s-{t}"), format!("ann-{t}@client.org"));
    let q = pool.clone();
    let id = person(&sub, &email);
    let first = id.clone();
    let made = rustango::atomic!(pool, |_tx| {
        let a = sign_in(&q, "sig", &first).await.unwrap();
        // Long enough for an early receiver to run while the block is open.
        tokio::time::sleep(Duration::from_millis(400)).await;
        Ok::<_, rustango::sql::ExecError>(a)
    })
    .await
    .unwrap();
    assert!(made.created);
    let mut seen = [next(&mut rx).await, next(&mut rx).await];
    seen.sort_by_key(|s| s.kind);
    for s in &seen {
        assert_eq!(s.user_id, made.user_id);
        assert!(s.found, "{} ran before the commit", s.kind);
        assert!(s.created);
        assert_eq!(s.tenant.as_deref(), Some("acme"));
        assert_eq!(s.roles, [viewer.clone()]);
        assert_eq!(
            serde_json::Value::Object(s.claims.clone()),
            serde_json::json!({"dept": "ops"})
        );
    }
    assert_eq!([seen[0].kind, seen[1].kind], ["in", "up"]);
    let again = sign_in(pool, "sig", &id).await.unwrap();
    assert!(!again.created);
    let s = next(&mut rx).await;
    assert_eq!((s.kind, s.created, s.user_id), ("in", false, made.user_id));
    assert!(s.roles.is_empty());
    none_within(&mut rx, 300).await;
}

/// A block that rolls back sends nothing; nor does a refused sign-in.
async fn no_signal_without_a_commit(pool: &Pool) {
    let mut rx = listen(false);
    let t = tok();
    provider(pool, "rb", "open", None).await;
    let q = pool.clone();
    let id = person(&format!("rb-{t}"), &format!("rb-{t}@client.org"));
    let res = rustango::atomic!(pool, |_tx| {
        assert!(sign_in(&q, "rb", &id).await.unwrap().created);
        Err::<(), _>(rustango::sql::ExecError::Sql(
            rustango::sql::SqlError::EmptyInList,
        ))
    })
    .await;
    assert!(res.is_err());
    none_within(&mut rx, 600).await;
    provider(pool, "shut", "closed", None).await;
    let shut = person(&format!("sh-{t}"), &format!("sh-{t}@client.org"));
    assert_eq!(
        sign_in(pool, "shut", &shut).await,
        Err(Denied::Refused(Refusal::SignupClosed))
    );
    none_within(&mut rx, 300).await;
}

/// A slow receiver runs on its own task: the sign-in returns at once.
async fn a_slow_receiver_does_not_delay_the_sign_in(pool: &Pool) {
    let _rx = listen(true);
    let t = tok();
    provider(pool, "slowrx", "open", None).await;
    let id = person(&format!("sl-{t}"), &format!("sl-{t}@client.org"));
    let started = Instant::now();
    assert!(sign_in(pool, "slowrx", &id).await.unwrap().created);
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "the sign-in waited for a receiver"
    );
}

/// A receiver that panics before its first await stops neither the sign-in nor
/// the receivers after it.
async fn a_receiver_that_panics_at_once_stops_nothing(pool: &Pool) {
    let _rx = listen(false);
    sig::clear_all();
    let (tx, mut rx) = mpsc::unbounded_channel();
    sig::connect_sso_signed_up(|ctx: SsoSignedUpContext| -> std::future::Ready<()> {
        panic!("no welcome for {}", ctx.user_id)
    });
    sig::connect_sso_signed_up(move |ctx: SsoSignedUpContext| {
        let _ = tx.send(ctx.user_id);
        async {}
    });
    let t = tok();
    provider(pool, "early", "open", None).await;
    let id = person(&format!("er-{t}"), &format!("er-{t}@client.org"));
    let admitted = sign_in(pool, "early", &id).await.unwrap();
    let seen = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await;
    assert_eq!(seen.ok().flatten(), Some(admitted.user_id));
}

/// A veto rolls back the user, its link, its roles and the invite it used.
async fn a_veto_rolls_back_the_signup(pool: &Pool) {
    let mut rx = listen(false);
    let t = tok();
    provider(pool, "inv", "invite_only", None).await;
    let email = format!("veto-{t}@client.org");
    let mut invite = SsoInvite {
        id: Auto::default(),
        provider_slug: None,
        target: email.clone(),
        roles: None,
        expires_at: None,
        max_uses: Some(1),
        uses: 0,
        used_at: None,
        used_by: None,
        invited_by: None,
        link_user_id: None,
        link_key: None,
        created_at: Auto::default(),
    };
    invite.insert(pool).await.unwrap();
    let sub = format!("v-{t}");
    assert_eq!(
        sign_in(pool, "inv", &person(&sub, &email)).await,
        hook_refused("not_allowed")
    );
    let (surface, tenant, provider, user_id, pending) = hook_calls().lock().unwrap()[0].clone();
    assert_eq!(
        (surface, tenant.as_deref(), provider.as_str(), pending),
        (Surface::TenantAdmin, Some("acme"), "inv", false)
    );
    assert!(user_id > 0);
    assert!(
        users_with(pool, &email).await.is_empty(),
        "the user outlived the veto"
    );
    assert_eq!(links_of(pool, &sub).await, 0, "the link outlived the veto");
    let used = SsoInvite::objects()
        .filter("target", email)
        .fetch(pool)
        .await
        .unwrap()
        .remove(0);
    assert_eq!(used.uses, 0, "the invite was used up by a vetoed sign-up");
    none_within(&mut rx, 300).await;
}

/// A hook past its time, or one that panics, refuses and rolls back.
async fn a_slow_or_panicking_hook_refuses(pool: &Pool) {
    let t = tok();
    provider(pool, "hk", "open", None).await;
    for (who, token) in [
        ("slow", "hook_timed_out"),
        ("panic", "hook_panicked"),
        ("early", "hook_panicked"),
    ] {
        let email = format!("{who}-{t}@client.org");
        let started = Instant::now();
        assert_eq!(
            sign_in(pool, "hk", &person(&format!("{who}-{t}"), &email)).await,
            hook_refused(token)
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(
            users_with(pool, &email).await.is_empty(),
            "{who}: user kept"
        );
    }
    // The pool still serves after a hook was dropped mid-await.
    let ok = format!("ok-{t}@client.org");
    assert!(
        sign_in(pool, "hk", &person(&format!("ok-{t}"), &ok))
            .await
            .unwrap()
            .created
    );
}

/// The hook's writes through its transaction commit with the sign-up.
async fn the_hook_writes_through_its_transaction(pool: &Pool) {
    let t = tok();
    provider(pool, "tw", "open", None).await;
    let email = format!("txw-{t}@client.org");
    let a = sign_in(pool, "tw", &person(&format!("tw-{t}"), &email))
        .await
        .unwrap();
    let u = users_with(pool, &email).await.remove(0);
    assert_eq!(u.id.get().copied(), Some(a.user_id));
    assert_eq!(u.data["hooked"], true);
}

/// On SQLite a write through the pool waits on the sign-up's own lock: the
/// hook times out and the sign-up is refused, not hung.
async fn a_pool_write_in_the_hook_is_refused_on_sqlite(pool: &Pool) {
    if pool.dialect().kind() != rustango::sql::DialectKind::Sqlite {
        return;
    }
    let t = tok();
    provider(pool, "pw", "open", None).await;
    let email = format!("poolw-{t}@client.org");
    let res = tokio::time::timeout(
        Duration::from_secs(10),
        sign_in(pool, "pw", &person(&format!("pw-{t}"), &email)),
    )
    .await
    .expect("the sign-up hung");
    assert_eq!(res, hook_refused("hook_timed_out"));
    assert!(users_with(pool, &email).await.is_empty());
}

tri_dialect_test!(
    setup: setup,
    scenarios: [
        signals_follow_the_real_commit,
        no_signal_without_a_commit,
        a_slow_receiver_does_not_delay_the_sign_in,
        a_receiver_that_panics_at_once_stops_nothing,
        a_veto_rolls_back_the_signup,
        a_slow_or_panicking_hook_refuses,
        the_hook_writes_through_its_transaction,
        a_pool_write_in_the_hook_is_refused_on_sqlite,
    ],
);

/// Schema mode: a receiver writes through `ctx.pool` into the tenant's
/// schema, never the other tenant's or `public`.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn schema_mode_receivers_write_to_the_tenant_schema() {
    use rustango::auth::permissions::Role;
    use rustango::testkit::two_tenants::{Side, TwoTenants};
    let _g = rustango::testkit::matrix::live_lock().lock().await;
    let Some(tt) = TwoTenants::schema("sso_hooks_schema_receivers")
        .await
        .expect("fixture")
    else {
        return;
    };
    install_hook();
    sig::clear_all();
    let (tx, mut rx) = mpsc::unbounded_channel();
    sig::connect_sso_signed_up(move |ctx: SsoSignedUpContext| {
        let tx = tx.clone();
        async move {
            let name = format!("Welcomed-{}", ctx.user_id);
            rustango::auth::permissions::get_or_create_role(&name, "", &ctx.pool)
                .await
                .unwrap();
            let _ = tx.send(name);
        }
    });
    let pool = tt.pool(Side::A).await.unwrap();
    *hook_pool().lock().unwrap() = Some(pool.clone());
    provider(&pool, "sch", "open", None).await;
    let t = tok();
    let made = sign_in(
        &pool,
        "sch",
        &person(&format!("sc-{t}"), &format!("sc-{t}@client.org")),
    )
    .await
    .unwrap();
    assert!(made.created);
    let name = tokio::time::timeout(Duration::from_secs(10), rx.recv())
        .await
        .unwrap()
        .unwrap();
    let a: Vec<String> = tt.rows::<Role, String>(Side::A, "name").await.unwrap();
    assert!(a.contains(&name), "the receiver's row is not in its tenant");
    tt.assert_absent::<Role, String>(Side::B, "name", name)
        .await;
    sig::clear_all();
}
