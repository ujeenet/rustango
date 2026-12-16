//! A tenant's sign-in providers on every backend: its own rows merged with
//! the shared ones, narrowed by its override and by sign-in page, and
//! sign-up under each mode. One pool stands in for the tenant and the registry.

#![cfg(all(feature = "tenancy", feature = "sso", feature = "testkit"))]

use rustango::auth::oauth2::NormalizedUser;
use rustango::auth::sso::policy::{
    admit, AdmitRequest, Admitted, Denied, Identity, SignupMode, SsoInvite, SsoSharedOverride,
    SsoTenantPolicy, Surface,
};
use rustango::auth::sso::{LinkSource, SsoLink, SsoProvider};
use rustango::sql::{Auto, Pool};
use rustango::tenancy::member_auth::TenantAccounts;
use rustango::tenancy::sso::{list_providers, resolve_provider, SharedSsoProvider};
use rustango::tri_dialect_test;

async fn setup(pool: &Pool) {
    use rustango::testkit::matrix::{drop_table, fresh_table};
    // Under the suite-wide live lock the macro holds.
    std::env::set_var("RUSTANGO_SECRET_KEY", "sso-shared-signin-tri-key");
    drop_table(pool, "rustango_sso_links").await;
    // Users and roles are shared with other suites: create what is missing.
    rustango::testkit::migrate_framework(pool)
        .await
        .expect("framework tables");
    fresh_table::<SsoProvider>(pool).await;
    fresh_table::<SharedSsoProvider>(pool).await;
    fresh_table::<SsoSharedOverride>(pool).await;
    fresh_table::<SsoInvite>(pool).await;
    fresh_table::<SsoTenantPolicy>(pool).await;
    fresh_table::<SsoLink>(pool).await;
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

/// What a test sets on a provider row; the rest is the default.
#[derive(Default, Clone)]
struct Row {
    label: Option<&'static str>,
    sort: i32,
    disabled: bool,
    pages: Option<&'static str>,
    signup: Option<&'static str>,
    default_roles: Option<String>,
}

async fn tenant_row(pool: &Pool, slug: &str, r: Row) {
    let mut p = SsoProvider::new(slug, "oidc", "cid", "s3cret");
    p.label = r.label.unwrap_or(slug).into();
    p.issuer_url = Some("https://idp.example".into());
    p.enabled = !r.disabled;
    p.sort_order = r.sort;
    p.signup_mode = r.signup.map(str::to_owned);
    p.default_roles = r.default_roles;
    p.pages = r.pages.map(str::to_owned);
    p.insert(pool).await.expect("insert tenant provider");
}

async fn shared_row(pool: &Pool, slug: &str, r: Row) {
    let mut p = SharedSsoProvider::new(slug, "oidc", "cid", "s3cret");
    p.label = r.label.unwrap_or(slug).into();
    p.issuer_url = Some("https://shared-idp.example".into());
    p.enabled = !r.disabled;
    p.sort_order = r.sort;
    p.signup_mode = r.signup.map(str::to_owned);
    p.default_roles = r.default_roles;
    p.pages = r.pages.map(str::to_owned);
    p.insert(pool).await.expect("insert shared provider");
}

/// The override a test sets; the rest keeps the shared values.
#[derive(Default)]
struct Narrow {
    domains: Option<&'static str>,
    signup: Option<&'static str>,
    roles: Option<String>,
    pages: Option<&'static str>,
}

async fn override_row(pool: &Pool, slug: &str, n: Narrow) {
    let mut o = SsoSharedOverride::new(slug);
    o.allowed_email_domains = n.domains.map(str::to_owned);
    o.signup_mode = n.signup.map(str::to_owned);
    o.allowed_roles = n.roles;
    o.pages = n.pages.map(str::to_owned);
    o.insert(pool).await.expect("insert override");
}

async fn role(pool: &Pool, name: &str) {
    rustango::auth::permissions::get_or_create_role(name, "", pool)
        .await
        .unwrap();
}

async fn roles_of(pool: &Pool, user_id: i64) -> Vec<String> {
    let mut names: Vec<String> = rustango::auth::permissions::user_roles(
        rustango::auth::permissions::UserId::new(user_id),
        pool,
    )
    .await
    .unwrap()
    .into_iter()
    .map(|(_, n)| n)
    .collect();
    names.sort();
    names
}

async fn invite(pool: &Pool, target: &str, provider: Option<&str>) {
    SsoInvite {
        id: Auto::default(),
        provider_slug: provider.map(str::to_owned),
        target: target.into(),
        roles: None,
        expires_at: None,
        max_uses: Some(5),
        uses: 0,
        used_at: None,
        used_by: None,
        invited_by: None,
        link_user_id: None,
        link_key: None,
        created_at: Auto::default(),
    }
    .insert(pool)
    .await
    .unwrap();
}

fn person(sub: &str, email: &str) -> Identity {
    Identity::from_profile({
        let mut v = NormalizedUser::new("oidc", sub);
        v.email = Some(email.into());
        v.email_verified = true;
        v
    })
}

/// A sign-in page by name.
fn page(name: &'static str) -> rustango::auth::sso::policy::LoginPage {
    rustango::auth::sso::policy::LoginPage::new(name).unwrap()
}

/// A member sign-in through `slug` on `surface`, as the member routes run it
/// (one pool stands in for the tenant and the registry).
async fn sign_in(
    pool: &Pool,
    slug: &str,
    surface: &'static str,
    who: &Identity,
) -> Result<Admitted, Denied> {
    let p = resolve_provider(pool, Some(pool), slug, Some(page(surface)), String::new())
        .await
        .unwrap()
        .unwrap_or_else(|| panic!("{slug} on {surface}"));
    let policy = p.policy.default_signup(SignupMode::Closed);
    admit(
        AdmitRequest::new(pool, Surface::Member, &p.key, &policy, who).provider(slug),
        &TenantAccounts(pool),
    )
    .await
}

fn refusal(r: Result<Admitted, Denied>) -> String {
    match r {
        Err(Denied::Refused(r)) => r.rule().to_owned(),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// Tenant rows win on a slug clash, a disabled one hides the shared row,
/// the list is sorted, and a browser sees no secret.
async fn tenant_rows_win_and_the_list_is_sorted(pool: &Pool) {
    let row = |label, sort| Row {
        label: Some(label),
        sort,
        ..Row::default()
    };
    tenant_row(pool, "corp", row("Tenant Corp", 2)).await;
    tenant_row(pool, "mine", row("Mine", 0)).await;
    tenant_row(
        pool,
        "off",
        Row {
            disabled: true,
            ..row("Off", 0)
        },
    )
    .await;
    shared_row(pool, "corp", row("Shared Corp", 0)).await;
    shared_row(pool, "off", row("Shared Off", 0)).await;
    shared_row(pool, "global", row("Global", 1)).await;
    shared_row(
        pool,
        "gone",
        Row {
            disabled: true,
            ..row("Gone", 0)
        },
    )
    .await;

    let list = list_providers(pool, Some(pool), None, "/auth/")
        .await
        .unwrap();
    let view: Vec<_> = list
        .iter()
        .map(|p| (p.slug.as_str(), p.label.as_str(), p.login_url.as_str()))
        .collect();
    assert_eq!(
        view,
        [
            ("mine", "Mine", "/auth/sso/mine"),
            ("global", "Global", "/auth/sso/global"),
            ("corp", "Tenant Corp", "/auth/sso/corp"),
        ]
    );
    let own: Vec<_> = list_providers(pool, None, None, "/auth")
        .await
        .unwrap()
        .into_iter()
        .map(|p| p.slug)
        .collect();
    assert_eq!(own, ["mine", "corp"], "no registry: the tenant's own rows");

    // Only the button reaches a browser: no client id, secret or issuer.
    let json = serde_json::to_value(&list[0]).unwrap();
    let keys: Vec<&str> = json
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(keys, ["label", "login_url", "slug"]);

    let resolve = |slug: &'static str| async move {
        resolve_provider(pool, Some(pool), slug, None, "https://x/cb".into())
            .await
            .unwrap()
    };
    assert!(
        resolve("off").await.is_none(),
        "a disabled tenant row hides the shared one"
    );
    assert!(resolve("gone").await.is_none());
    let corp = resolve("corp").await.unwrap();
    assert_eq!(corp.key.source(), LinkSource::Tenant);
    assert_eq!(corp.resolved.label, "Tenant Corp");
    let global = resolve("global").await.unwrap();
    assert_eq!(global.key.source(), LinkSource::Shared);
    assert_eq!(global.resolved.sso.client_secret, "s3cret");
    assert_eq!(global.resolved.sso.redirect_uri, "https://x/cb");
}

/// A row is offered only on the pages it names; a tenant override narrows a
/// shared row's pages; an unreadable list hides the row.
async fn pages_filter_the_list_and_resolve(pool: &Pool) {
    let on = |s| Row {
        pages: Some(s),
        ..Row::default()
    };
    tenant_row(pool, "staffonly", on("staff")).await;
    tenant_row(pool, "both", on("Staff, member")).await;
    tenant_row(pool, "broken", on("not a name!")).await;
    shared_row(pool, "everywhere", Row::default()).await;
    shared_row(pool, "narrowed", Row::default()).await;
    shared_row(pool, "portal", on("member")).await;
    override_row(
        pool,
        "narrowed",
        Narrow {
            pages: Some("member"),
            ..Narrow::default()
        },
    )
    .await;

    let on_page = |surface: &'static str| async move {
        let mut v: Vec<String> = list_providers(pool, Some(pool), Some(page(surface)), "/auth")
            .await
            .unwrap()
            .into_iter()
            .map(|p| p.slug)
            .collect();
        v.sort();
        v
    };
    assert_eq!(on_page("staff").await, ["both", "everywhere", "staffonly"]);
    assert_eq!(
        on_page("member").await,
        ["both", "everywhere", "narrowed", "portal"]
    );
    assert_eq!(on_page("tenant_admin").await, ["everywhere"]);

    let found = |slug: &'static str, surface: &'static str| async move {
        resolve_provider(pool, Some(pool), slug, Some(page(surface)), String::new())
            .await
            .unwrap()
            .is_some()
    };
    assert!(found("staffonly", "staff").await);
    assert!(!found("staffonly", "member").await);
    assert!(found("narrowed", "member").await);
    assert!(!found("narrowed", "staff").await, "the override narrows it");
    assert!(!found("broken", "staff").await);
    assert!(!found("broken", "member").await);

    // The bare admin login lists only rows offered on `admin`.
    let bare: Vec<String> = rustango::auth::sso::list_enabled(pool, "/admin/login")
        .await
        .into_iter()
        .map(|b| b.slug)
        .collect();
    assert!(!bare.contains(&"staffonly".to_owned()), "{bare:?}");
}

/// A tenant's override narrows a shared provider: its email domains, a
/// stricter sign-up mode, and the roles the shared row may grant.
async fn an_override_narrows_a_shared_provider(pool: &Pool) {
    let t = tok();
    let (viewer, editor) = (format!("Viewer-{t}"), format!("Editor-{t}"));
    role(pool, &viewer).await;
    role(pool, &editor).await;
    shared_row(
        pool,
        "sh",
        Row {
            signup: Some("open"),
            default_roles: Some(format!("{viewer}, {editor}")),
            ..Row::default()
        },
    )
    .await;
    // Without an override a shared provider grants no role.
    let a = sign_in(
        pool,
        "sh",
        "member",
        &person(&format!("a-{t}"), &format!("a-{t}@x.org")),
    )
    .await
    .unwrap();
    assert!(a.created);
    assert!(roles_of(pool, a.user_id).await.is_empty());

    override_row(
        pool,
        "sh",
        Narrow {
            domains: Some("client.org"),
            signup: Some("invite_only"),
            roles: Some(viewer.clone()),
            pages: None,
        },
    )
    .await;
    let outside = sign_in(
        pool,
        "sh",
        "member",
        &person(&format!("b-{t}"), &format!("b-{t}@x.org")),
    )
    .await;
    assert_eq!(refusal(outside), "domain_not_allowed");
    let uninvited = sign_in(
        pool,
        "sh",
        "member",
        &person(&format!("c-{t}"), &format!("c-{t}@client.org")),
    )
    .await;
    assert_eq!(
        refusal(uninvited),
        "not_invited",
        "invite_only beats the shared open"
    );
    let email = format!("d-{t}@client.org");
    invite(pool, &email, Some("sh")).await;
    let d = sign_in(pool, "sh", "member", &person(&format!("d-{t}"), &email))
        .await
        .unwrap();
    assert!(d.created);
    assert_eq!(
        roles_of(pool, d.user_id).await,
        [viewer.clone()],
        "only the allowed role"
    );

    // A tenant row with the slug wins: its own rules, not the shared ones.
    tenant_row(
        pool,
        "sh",
        Row {
            signup: Some("open"),
            ..Row::default()
        },
    )
    .await;
    let p = resolve_provider(pool, Some(pool), "sh", Some(page("member")), String::new())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(p.key.source(), LinkSource::Tenant);
    let e = sign_in(
        pool,
        "sh",
        "member",
        &person(&format!("e-{t}"), &format!("e-{t}@x.org")),
    )
    .await
    .unwrap();
    assert!(e.created);
}

/// Sign-up under each mode, with the provider's default roles.
async fn signup_modes_grant_the_default_roles(pool: &Pool) {
    use rustango::sql::UpdaterPool as _;
    let t = tok();
    let viewer = format!("Viewer-{t}");
    role(pool, &viewer).await;
    tenant_row(
        pool,
        "corp",
        Row {
            default_roles: Some(viewer.clone()),
            ..Row::default()
        },
    )
    .await;
    let mode = |m: &'static str| async move {
        SsoProvider::objects()
            .filter("slug", "corp")
            .update()
            .set("signup_mode", m.to_owned())
            .execute(pool)
            .await
            .unwrap();
    };
    let who = |n: &str, domain: &str| person(&format!("{n}-{t}"), &format!("{n}-{t}@{domain}"));

    mode("open").await;
    let open = sign_in(pool, "corp", "member", &who("open", "any.org"))
        .await
        .unwrap();
    assert!(open.created);
    assert_eq!(roles_of(pool, open.user_id).await, [viewer.clone()]);

    mode("allowlist").await;
    let domain = format!("allow-{t}.org");
    invite(pool, &format!("@{domain}"), None).await;
    let listed = sign_in(pool, "corp", "member", &who("listed", &domain))
        .await
        .unwrap();
    assert_eq!(roles_of(pool, listed.user_id).await, [viewer.clone()]);
    assert_eq!(
        refusal(sign_in(pool, "corp", "member", &who("unlisted", "other.org")).await),
        "not_invited"
    );

    mode("invite_only").await;
    assert_eq!(
        refusal(sign_in(pool, "corp", "member", &who("domain-only", &domain)).await),
        "not_invited",
        "invite_only needs an invite for the email"
    );
    let email = format!("inv-{t}@x.org");
    invite(pool, &email, Some("corp")).await;
    let invited = sign_in(pool, "corp", "member", &person(&format!("inv-{t}"), &email))
        .await
        .unwrap();
    assert_eq!(roles_of(pool, invited.user_id).await, [viewer.clone()]);

    mode("closed").await;
    assert_eq!(
        refusal(sign_in(pool, "corp", "member", &who("closed", "any.org")).await),
        "signup_closed"
    );
    // An existing link still signs in under `closed`.
    let again = sign_in(pool, "corp", "member", &who("open", "any.org"))
        .await
        .unwrap();
    assert_eq!((again.user_id, again.created), (open.user_id, false));
}

tri_dialect_test!(
    setup: setup,
    scenarios: [
        tenant_rows_win_and_the_list_is_sorted,
        pages_filter_the_list_and_resolve,
        an_override_narrows_a_shared_provider,
        signup_modes_grant_the_default_roles,
    ],
);
