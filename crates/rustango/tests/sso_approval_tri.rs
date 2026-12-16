//! SSO sign-up approval on every backend: a sign-up under `required` waits
//! inactive with its roles held, only one decision applies, and the pending
//! row keeps the user out whatever `active` says.

#![cfg(all(feature = "sso", feature = "tenancy"))]

use std::time::Duration;

use rustango::auth::oauth2::NormalizedUser;
use rustango::auth::permissions::{Grantor, UserId};
use rustango::auth::sso::approval::{
    decide_signup, pending_signups, DecideError, Decider, SignupDecision, APPROVE_SIGNUP_CODENAME,
};
use rustango::auth::sso::policy::{
    admit, AdmitRequest, Admitted, Denied, Identity, Refusal, SsoPendingSignup, Surface,
    TenantSettings,
};
use rustango::auth::sso::signals::{self as sig, SignupRoles, SsoSignedUpContext};
use rustango::auth::sso::{resolve_by_slug, LinkSource, SsoLink, SsoProvider};
use rustango::auth::User;
use rustango::sql::{FetcherPool as _, Pool, UpdaterPool as _};
use rustango::tenancy::member_auth::TenantAccounts;
use rustango::tri_dialect_test;
use tokio::sync::mpsc;

async fn setup(pool: &Pool) {
    use rustango::testkit::matrix::drop_table;
    std::env::set_var("RUSTANGO_SECRET_KEY", "sso-approval-tri-key");
    drop_table(pool, "rustango_sso_links").await;
    rustango::testkit::matrix::fresh_table::<SsoProvider>(pool).await;
    rustango::auth::sso::link::ensure_table(pool)
        .await
        .expect("links table");
    rustango::testkit::migrate_framework(pool)
        .await
        .expect("framework tables");
    rustango::testkit::matrix::fresh_table::<SsoPendingSignup>(pool).await;
    rustango::orm::audit::ensure_table(pool).await.unwrap();
    rustango::auth::permissions::seed_reserved_codename(
        pool,
        "rustango_sso_pending_signups",
        APPROVE_SIGNUP_CODENAME,
        "Can approve SSO sign-ups",
    )
    .await
    .unwrap();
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

/// A provider `slug`: open sign-up, default role `role`, approval `approval`.
async fn provider(pool: &Pool, slug: &str, role: &str, approval: Option<&str>, link: bool) {
    let mut p = SsoProvider::new(slug, "oidc", "cid", "s3cret");
    p.issuer_url = Some("https://idp.example".into());
    p.allow_email_link = link;
    p.signup_mode = Some("open".into());
    p.default_roles = Some(role.into());
    p.signup_approval = approval.map(str::to_owned);
    p.insert(pool).await.expect("insert provider");
}

fn person(sub: &str, email: &str) -> Identity {
    Identity::from_profile({
        let mut v = NormalizedUser::new("oidc", sub);
        v.email = Some(email.into());
        v.email_verified = true;
        v
    })
}

async fn sign_in(
    pool: &Pool,
    slug: &str,
    id: &Identity,
    surface: Surface,
) -> Result<Admitted, Denied> {
    let p = resolve_by_slug(pool, slug, String::new())
        .await
        .unwrap()
        .unwrap();
    let key = p.key(LinkSource::Tenant);
    let policy = p.effective_policy();
    admit(
        AdmitRequest::new(pool, surface, &key, &policy, id).provider(slug),
        &TenantAccounts(pool),
    )
    .await
}

fn waits() -> Result<Admitted, Denied> {
    Err(Denied::Refused(Refusal::PendingApproval))
}

async fn user_with(pool: &Pool, email: &str) -> Option<User> {
    User::objects()
        .filter("email", email.to_owned())
        .fetch(pool)
        .await
        .unwrap()
        .into_iter()
        .next()
}

async fn roles_of(pool: &Pool, id: i64) -> Vec<String> {
    let mut names: Vec<String> = rustango::auth::permissions::user_roles(UserId::new(id), pool)
        .await
        .unwrap()
        .into_iter()
        .map(|(_, n)| n)
        .collect();
    names.sort();
    names
}

/// A user who decides: a superuser, or one holding `perm` when given.
async fn decider(pool: &Pool, name: &str, superuser: bool, perm: bool) -> User {
    let mut u = rustango::testkit::user();
    u.username = name.into();
    u.is_superuser = superuser;
    u.insert(pool).await.unwrap();
    if perm {
        let id = UserId::new(*u.id.get().unwrap());
        rustango::auth::permissions::set_user_perm(
            Grantor::System,
            id,
            APPROVE_SIGNUP_CODENAME,
            true,
            pool,
        )
        .await
        .unwrap();
    }
    u
}

/// A role named `Viewer-<t>`.
async fn viewer(pool: &Pool, t: &str) -> String {
    let name = format!("Viewer-{t}");
    rustango::auth::permissions::get_or_create_role(&name, "", pool)
        .await
        .unwrap();
    name
}

/// The sign-up waits inactive with its roles held, `sso_signed_up` says so,
/// later sign-ins wait too, and activating the row by hand lets no one in.
async fn a_signup_waits_and_stays_out(pool: &Pool) {
    sig::clear_all();
    let (tx, mut rx) = mpsc::unbounded_channel();
    sig::connect_sso_signed_up(move |ctx: SsoSignedUpContext| {
        let tx = tx.clone();
        async move {
            let _ = tx.send(ctx.roles);
        }
    });
    let t = tok();
    let role = viewer(pool, &t).await;
    provider(pool, "ap", &role, Some("required"), false).await;
    let email = format!("ann-{t}@client.org");
    let id = person(&format!("s-{t}"), &email);
    assert_eq!(
        sign_in(pool, "ap", &id, Surface::TenantAdmin).await,
        waits()
    );
    let u = user_with(pool, &email).await.expect("the user is made");
    let uid = *u.id.get().unwrap();
    assert!(!u.active, "a waiting user is active");
    assert!(
        roles_of(pool, uid).await.is_empty(),
        "roles granted before approval"
    );
    let held = tokio::time::timeout(Duration::from_secs(10), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(held, SignupRoles::Held(vec![role.clone()]));
    assert_eq!(sign_in(pool, "ap", &id, Surface::Member).await, waits());
    // An operator's bulk update cannot let the user in past the pending row.
    User::objects()
        .filter("id", uid)
        .update()
        .set("active", true)
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(
        sign_in(pool, "ap", &id, Surface::TenantAdmin).await,
        waits()
    );
    let u = user_with(pool, &email).await.unwrap();
    assert!(
        !rustango::auth::sso::lifecycle::password_login_allowed(pool, None, &u).await,
        "a waiting user may use a password"
    );
    sig::clear_all();
}

/// Another identity with the waiting user's email gets the generic refusal.
async fn another_identity_gets_the_generic_refusal(pool: &Pool) {
    let t = tok();
    let role = viewer(pool, &t).await;
    provider(pool, "lnk", &role, Some("required"), true).await;
    let email = format!("bo-{t}@client.org");
    assert_eq!(
        sign_in(
            pool,
            "lnk",
            &person(&format!("a-{t}"), &email),
            Surface::TenantAdmin
        )
        .await,
        waits()
    );
    let uid = *user_with(pool, &email).await.unwrap().id.get().unwrap();
    User::objects()
        .filter("id", uid)
        .update()
        .set("active", true)
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(
        sign_in(
            pool,
            "lnk",
            &person(&format!("b-{t}"), &email),
            Surface::TenantAdmin
        )
        .await,
        Err(Denied::Refused(Refusal::Inactive))
    );
}

/// Approval activates the user with exactly the held roles; the sign-in
/// then goes through. Only holders of the permission may decide.
async fn approval_grants_exactly_the_held_roles(pool: &Pool) {
    let t = tok();
    let role = viewer(pool, &t).await;
    provider(pool, "ok", &role, Some("required"), false).await;
    let email = format!("cy-{t}@client.org");
    let id = person(&format!("c-{t}"), &email);
    assert_eq!(
        sign_in(pool, "ok", &id, Surface::TenantAdmin).await,
        waits()
    );
    let uid = *user_with(pool, &email).await.unwrap().id.get().unwrap();
    let nobody = decider(pool, &format!("no-{t}"), false, false).await;
    assert!(matches!(
        decide_signup(
            pool,
            None,
            Decider::User(&nobody),
            uid,
            SignupDecision::Approve
        )
        .await,
        Err(DecideError::Forbidden)
    ));
    assert_eq!(pending_signups(pool).await.unwrap().len(), 1);
    let holder = decider(pool, &format!("ho-{t}"), false, true).await;
    decide_signup(
        pool,
        None,
        Decider::User(&holder),
        uid,
        SignupDecision::Approve,
    )
    .await
    .unwrap();
    let u = user_with(pool, &email).await.unwrap();
    assert!(u.active);
    assert_eq!(roles_of(pool, uid).await, [role]);
    assert!(pending_signups(pool).await.unwrap().is_empty());
    let back = sign_in(pool, "ok", &id, Surface::TenantAdmin)
        .await
        .unwrap();
    assert_eq!((back.user_id, back.created), (uid, false));
    assert!(matches!(
        decide_signup(
            pool,
            None,
            Decider::Operator(1),
            uid,
            SignupDecision::Reject
        )
        .await,
        Err(DecideError::NotPending)
    ));
}

/// Rejection deletes the user and its link, keeps the audit row, and still
/// counts toward the hourly sign-up limit.
async fn rejection_deletes_the_user_and_keeps_the_count(pool: &Pool) {
    let t = tok();
    let role = viewer(pool, &t).await;
    provider(pool, "rj", &role, Some("required"), false).await;
    let email = format!("dee-{t}@client.org");
    let sub = format!("d-{t}");
    assert_eq!(
        sign_in(pool, "rj", &person(&sub, &email), Surface::TenantAdmin).await,
        waits()
    );
    let uid = *user_with(pool, &email).await.unwrap().id.get().unwrap();
    decide_signup(
        pool,
        None,
        Decider::Operator(9),
        uid,
        SignupDecision::Reject,
    )
    .await
    .unwrap();
    assert!(
        user_with(pool, &email).await.is_none(),
        "the user outlived the rejection"
    );
    let links = SsoLink::objects()
        .filter("subject", sub)
        .fetch(pool)
        .await
        .unwrap();
    assert!(links.is_empty(), "the link outlived the rejection");
    let audit = rustango::orm::audit::fetch_for_entity(
        pool,
        "rustango_sso_pending_signups",
        &uid.to_string(),
    )
    .await
    .unwrap();
    assert_eq!(audit.len(), 1);
    assert_eq!(audit[0].changes["event"], "sso_signup_rejected");
    assert_eq!(audit[0].source, "operator:9");
    // The rejected sign-up used the hour's only slot.
    let next = format!("eve-{t}@client.org");
    let p = resolve_by_slug(pool, "rj", String::new())
        .await
        .unwrap()
        .unwrap();
    let key = p.key(LinkSource::Tenant);
    let mut capped = TenantSettings::default();
    capped.signups_per_hour = Some(1);
    let policy = p.effective_policy().tenant(&capped);
    let late = person(&format!("e-{t}"), &next);
    assert_eq!(
        admit(
            AdmitRequest::new(pool, Surface::TenantAdmin, &key, &policy, &late).provider("rj"),
            &TenantAccounts(pool),
        )
        .await,
        Err(Denied::Refused(Refusal::SignupRate))
    );
}

/// Racing decisions: exactly one applies, approve against reject included.
async fn only_one_racing_decision_applies(pool: &Pool) {
    let t = tok();
    let role = viewer(pool, &t).await;
    provider(pool, "race", &role, Some("required"), false).await;
    for (i, other) in [SignupDecision::Approve, SignupDecision::Reject]
        .into_iter()
        .cycle()
        .take(6)
        .enumerate()
    {
        let email = format!("r{i}-{t}@client.org");
        assert_eq!(
            sign_in(
                pool,
                "race",
                &person(&format!("r{i}-{t}"), &email),
                Surface::TenantAdmin
            )
            .await,
            waits()
        );
        let uid = *user_with(pool, &email).await.unwrap().id.get().unwrap();
        let (a, b) = tokio::join!(
            decide_signup(
                pool,
                None,
                Decider::Operator(1),
                uid,
                SignupDecision::Approve
            ),
            decide_signup(pool, None, Decider::Operator(2), uid, other),
        );
        let won = [a.is_ok(), b.is_ok()];
        assert_eq!(
            won.iter().filter(|w| **w).count(),
            1,
            "round {i}: {a:?} {b:?}"
        );
        for r in [a, b] {
            assert!(matches!(r, Ok(()) | Err(DecideError::NotPending)), "{r:?}");
        }
        let left = user_with(pool, &email).await;
        if won[0] || other == SignupDecision::Approve {
            assert!(left.is_some_and(|u| u.active), "round {i}");
        } else {
            assert!(left.is_none(), "round {i}: a rejected user survived");
        }
    }
}

/// A provider table without the new column signs up as before: no approval.
async fn a_missing_column_reads_as_none(pool: &Pool) {
    let t = tok();
    let role = viewer(pool, &t).await;
    provider(pool, "old", &role, None, false).await;
    rustango::sql::raw_execute_pool(
        "ALTER TABLE rustango_sso_providers DROP COLUMN signup_approval",
        vec![],
        pool,
    )
    .await
    .unwrap();
    let email = format!("fi-{t}@client.org");
    let made = sign_in(
        pool,
        "old",
        &person(&format!("f-{t}"), &email),
        Surface::TenantAdmin,
    )
    .await
    .unwrap();
    assert!(made.created);
    assert!(user_with(pool, &email).await.unwrap().active);
}

tri_dialect_test!(
    setup: setup,
    scenarios: [
        a_signup_waits_and_stays_out,
        another_identity_gets_the_generic_refusal,
        approval_grants_exactly_the_held_roles,
        rejection_deletes_the_user_and_keeps_the_count,
        only_one_racing_decision_applies,
        a_missing_column_reads_as_none,
    ],
);

/// Schema mode: the pending row and the approval stay in the tenant's schema.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn schema_mode_approval_stays_in_its_tenant() {
    use rustango::testkit::two_tenants::{Side, TwoTenants};
    let _g = rustango::testkit::matrix::live_lock().lock().await;
    let Some(tt) = TwoTenants::schema("sso_approval_schema")
        .await
        .expect("fixture")
    else {
        return;
    };
    let pool = tt.pool(Side::A).await.unwrap();
    let t = tok();
    let role = viewer(&pool, &t).await;
    provider(&pool, "sch", &role, Some("required"), false).await;
    let email = format!("sc-{t}@client.org");
    assert_eq!(
        sign_in(
            &pool,
            "sch",
            &person(&format!("sc-{t}"), &email),
            Surface::TenantAdmin
        )
        .await,
        waits()
    );
    let uid = *user_with(&pool, &email).await.unwrap().id.get().unwrap();
    let rows: Vec<i64> = tt
        .rows::<SsoPendingSignup, i64>(Side::A, "user_id")
        .await
        .unwrap();
    assert_eq!(rows, [uid]);
    tt.assert_absent::<SsoPendingSignup, i64>(Side::B, "user_id", uid)
        .await;
    decide_signup(
        &pool,
        None,
        Decider::Operator(1),
        uid,
        SignupDecision::Approve,
    )
    .await
    .unwrap();
    assert!(user_with(&pool, &email).await.unwrap().active);
    assert_eq!(roles_of(&pool, uid).await, [role]);
}
