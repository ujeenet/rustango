//! `GrantSource::replace`: the app's own grant table is the only store, on
//! every backend and both tenant modes.

#![cfg(all(feature = "tenancy", feature = "testkit"))]

#[path = "support/permission_source.rs"]
mod support;

use axum::body::Body;
use axum::http::Request;
use rustango::auth::permissions::{
    adopt_role, assign_role, clear_builtin_grants, clear_user_perm, create_role,
    get_or_create_role, grant_role_perm, has_perm, remove_role, revoke_role_perm, set_user_perm,
    user_roles, user_roles_qs, GrantRefusal, GrantSource, Grantor, RoleId, UserPermission,
};
use rustango::sql::{FetcherPool as _, Pool};
use rustango::tenancy::TenancyError;
use rustango::tenancy::TenantDb;
use rustango::testkit::two_tenants::{Side, TwoTenants};
use support::*;
use tower::ServiceExt as _;

fn mode() -> GrantSource {
    GrantSource::replace(AppGrants)
}

/// Only the app table counts: a framework row grants nothing.
async fn only_the_app_table_counts<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let pool = prepare(tt).await;
    let uid = user(&pool, true, false).await;
    app_grant(&pool, uid, "psrc_doc.view").await;
    framework_row(&pool, uid, "psrc_doc.edit", true).await;
    assert!(has_perm(uid, "psrc_doc.view", &pool).await.unwrap());
    assert!(!has_perm(uid, "psrc_doc.edit", &pool).await.unwrap());
}

fn managed_elsewhere<T: std::fmt::Debug>(what: &str, r: Result<T, TenancyError>) {
    assert!(
        matches!(
            r,
            Err(TenancyError::GrantRefused(GrantRefusal::ManagedElsewhere))
        ),
        "{what}: {r:?}"
    );
}

/// Every framework grant writer is refused, the trusted system grantor too.
async fn grant_writers_are_refused<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let pool = prepare(tt).await;
    let uid = user(&pool, true, false).await;
    let (sys, role) = (Grantor::System, RoleId::new(1));
    managed_elsewhere("create_role", create_role("r", "", &pool).await);
    managed_elsewhere(
        "get_or_create_role",
        get_or_create_role("r", "", &pool).await,
    );
    managed_elsewhere("adopt_role", adopt_role("r", &pool).await);
    managed_elsewhere(
        "grant_role_perm",
        grant_role_perm(sys, role, "psrc_doc.view", &pool).await,
    );
    managed_elsewhere(
        "revoke_role_perm",
        revoke_role_perm(sys, role, "psrc_doc.view", &pool).await,
    );
    managed_elsewhere("assign_role", assign_role(sys, uid, role, &pool).await);
    managed_elsewhere("remove_role", remove_role(sys, uid, role, &pool).await);
    managed_elsewhere(
        "set_user_perm",
        set_user_perm(sys, uid, "psrc_doc.view", true, &pool).await,
    );
    managed_elsewhere(
        "clear_user_perm",
        clear_user_perm(sys, uid, "psrc_doc.view", &pool).await,
    );
}

async fn framework_rows(pool: &Pool) -> usize {
    UserPermission::objects()
        .fetch(pool)
        .await
        .expect("rows")
        .len()
}

/// The admin treats the grant tables as read-only: a create is refused.
async fn admin_grant_tables_are_read_only<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let pool = prepare(tt).await;
    let uid = user(&pool, true, false).await;
    let before = framework_rows(&pool).await;
    let app = rustango::admin::Builder::new(pool.clone())
        .admin_prefix("")
        .build();
    let req = Request::builder()
        .method("POST")
        .uri("/rustango_user_permissions")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(format!(
            "user_id={}&codename=psrc_doc.view&granted=on&data=%7B%7D",
            uid.get()
        )))
        .unwrap();
    let status = app.oneshot(req).await.unwrap().status();
    assert!(!status.is_redirection(), "{status}");
    assert_eq!(framework_rows(&pool).await, before, "no row written");
}

/// The admin says grant tables and missing permissions are managed in the app's source.
async fn admin_names_the_source<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let pool = prepare(tt).await;
    let [list, read_only, missing] = admin_pages(&pool).await;
    let wrong: Vec<&str> = [
        ("list", list.contains(SOURCE_WORDING)),
        ("read-only 403", read_only.contains(SOURCE_WORDING)),
        ("missing-permission 403", missing.contains(SOURCE_WORDING)),
        ("no role hint", !missing.contains(ROLE_HINT)),
    ]
    .into_iter()
    .filter_map(|(page, ok)| (!ok).then_some(page))
    .collect();
    assert!(
        wrong.is_empty(),
        "{wrong:?}\n{list}\n{read_only}\n{missing}"
    );
}

/// Leftover framework roles are not listed: they grant nothing, and role landing rules skip them.
async fn leftover_roles_are_not_listed<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let pool = prepare(tt).await;
    let uid = user(&pool, true, false).await;
    framework_role(&pool, uid).await;
    assert!(user_roles(uid, &pool).await.unwrap().is_empty());
    assert!(user_roles_qs(uid, &pool).await.unwrap().is_empty());
}

/// Leftover framework rows can be cleared; they granted nothing meanwhile.
async fn leftover_rows_are_cleared<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let pool = prepare(tt).await;
    let uid = user(&pool, true, false).await;
    framework_row(&pool, uid, "psrc_doc.view", true).await;
    assert!(!has_perm(uid, "psrc_doc.view", &pool).await.unwrap());
    assert!(clear_builtin_grants(&pool).await.unwrap() >= 1);
    assert_eq!(framework_rows(&pool).await, 0);
}

/// `check --deploy` names each tenant, inactive ones too, whose framework
/// grant tables hold rows, until `clear-builtin-grants` empties them; on a
/// single database it checks that database.
async fn check_reports_leftover_rows<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let pool = prepare(tt).await;
    let b = tt.pool(Side::B).await.expect("tenant B pool");
    for p in [&pool, &b] {
        let uid = user(p, true, false).await;
        framework_row(p, uid, "psrc_doc.view", true).await;
    }
    let mut off = tt.org(Side::B).clone();
    off.active = false;
    off.save(&tt.registry()).await.expect("deactivate B");
    let tmp = tempfile::tempdir().expect("tmp");
    let run = |args: &[&str]| {
        let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
        let dir = tmp.path().to_owned();
        async move {
            let mut out = Vec::new();
            let res = rustango::tenancy::manage::run_with_writer(
                tt.pools(),
                tt.registry_url(),
                &dir,
                args,
                &mut out,
            )
            .await;
            format!("{res:?} {}", String::from_utf8_lossy(&out))
        }
    };
    let fix = |side| format!("run `clear-builtin-grants {}`", tt.slug(side));
    let out = run(&["check", "--deploy"]).await;
    assert!(out.contains(&fix(Side::A)), "{out}");
    assert!(out.contains(&fix(Side::B)), "an inactive tenant too: {out}");
    let out = run(&["clear-builtin-grants", tt.slug(Side::A)]).await;
    assert!(out.starts_with("Ok(())"), "{out}");
    let out = run(&["check", "--deploy"]).await;
    assert!(!out.contains(&fix(Side::A)), "{out}");
    // One database, no registry: tenant B's pool stands in for it.
    let single = |args: &[&str]| {
        let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
        let (dir, b) = (tmp.path().to_owned(), b.clone());
        async move {
            let mut out = Vec::new();
            let res = rustango::manage::migrate::run_with_writer(&b, &dir, args, &mut out).await;
            format!("{res:?} {}", String::from_utf8_lossy(&out))
        }
    };
    let out = single(&["check", "--deploy"]).await;
    assert!(
        out.contains("the database: the framework grant tables hold rows"),
        "{out}"
    );
    let out = single(&["clear-builtin-grants"]).await;
    assert!(out.starts_with("Ok(())"), "{out}");
    let out = single(&["check", "--deploy"]).await;
    assert!(!out.contains("framework grant tables hold rows"), "{out}");
}

/// SSO role settings and role landing rules are reported or refused.
#[cfg(feature = "sso")]
async fn sso_roles_are_refused<DB: TenantDb>(tt: &TwoTenants<DB>) {
    use rustango::testkit::sso_check::{tenant_risks, Risk};
    let pool = prepare(tt).await;
    let mut p = rustango::auth::sso::SsoProvider::new("psrc", "google", "cid", "secret");
    p.default_roles = Some("Editor".into());
    p.insert(&pool).await.expect("provider");
    let risks = tenant_risks(&pool).await.expect("risks");
    assert!(
        risks.iter().any(|r| r.why == Risk::RolesManagedElsewhere),
        "{risks:?}"
    );
    let mut o = rustango::auth::sso::policy::SsoSharedOverride::new("psrcshared");
    o.allowed_roles = Some("Editor".into());
    o.insert(&pool).await.expect("override");
    let risks = tenant_risks(&pool).await.expect("risks");
    assert!(
        risks
            .iter()
            .any(|r| r.slug == "psrcshared" && r.why == Risk::RolesManagedElsewhere),
        "allowed_roles is reported: {risks:?}"
    );
    let post = |form: &'static str| {
        let app = rustango::admin::Builder::new(pool.clone())
            .admin_prefix("")
            .build();
        let req = Request::builder()
            .method("POST")
            .uri("/rustango_sso_landing_rules")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(form))
            .unwrap();
        async move { app.oneshot(req).await.unwrap().status() }
    };
    let role = post("position=1&match_kind=role&match_value=Editor&landing_url=%2Fx").await;
    assert!(!role.is_redirection(), "a role rule is refused: {role}");
    let any = post("position=2&match_kind=any&landing_url=%2Fy").await;
    assert!(any.is_redirection(), "an `any` rule saves: {any}");
}

#[cfg(not(feature = "sso"))]
async fn sso_roles_are_refused<DB: TenantDb>(_: &TwoTenants<DB>) {}

/// Email linking counts the source's grants; a leftover framework role makes nobody privileged.
#[cfg(feature = "sso")]
async fn email_link_counts_source_grants<DB: TenantDb>(tt: &TwoTenants<DB>) {
    use rustango::testkit::sso_check::{tenant_providers, Refusal};
    let pool = prepare(tt).await;
    let mut p = rustango::auth::sso::SsoProvider::new("psrcmail", "oidc", "cid", "secret");
    p.issuer_url = Some("https://idp.example".into());
    p.allow_email_link = true;
    p.insert(&pool).await.expect("provider");
    let only_privileged = || async {
        let found = tenant_providers(&pool).await.expect("scan");
        found
            .iter()
            .any(|s| s.slug == "psrcmail" && s.why == Refusal::OnlyPrivileged)
    };
    let staff = user_with_email(&pool).await;
    app_grant(&pool, staff, "psrc_doc.view").await;
    assert!(
        only_privileged().await,
        "a source grant makes a user privileged"
    );
    let member = user_with_email(&pool).await;
    framework_role(&pool, member).await;
    assert!(!only_privileged().await, "a leftover role grants nothing");
}

#[cfg(not(feature = "sso"))]
async fn email_link_counts_source_grants<DB: TenantDb>(_: &TwoTenants<DB>) {}

rustango::two_tenants_test! {
    scenarios: [
        grant_writers_are_refused,
        admin_grant_tables_are_read_only,
        admin_names_the_source,
        leftover_rows_are_cleared,
        leftover_roles_are_not_listed,
        check_reports_leftover_rows,
        sso_roles_are_refused,
        email_link_counts_source_grants,
        only_the_app_table_counts,
        inactive_user_asks_no_source,
        superuser_comes_from_the_user_row,
        source_error_fails_closed,
        source_panic_never_allows,
        codenames_match_exactly,
        codenames_are_byte_sorted_once,
        a_request_asks_the_source_once,
        grants_stay_in_their_tenant,
    ]
}
