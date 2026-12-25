//! The tenant admin builds its routes once and carries each request's
//! user in that request: perms never carry over to the next request.
//! It also refuses a tenant user's own deactivation, judges role deletes
//! and renames by the grant rule, and audits each grant row a delete
//! cascades away once, on every backend.

#![cfg(all(feature = "admin", feature = "tenancy", feature = "testkit"))]

#[cfg(feature = "sso")]
#[path = "support/browser_form.rs"]
mod browser_form;
#[allow(dead_code)]
#[path = "../src/testkit/secrets.rs"]
mod secrets;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use rustango::auth::user::User;
use rustango::sql::{sqlx, FetcherPool as _, Pool};
use rustango::tenancy::session::SessionSecret;
use rustango::tenancy::TenantDb;
use rustango::tenancy::{
    admin::TenantAdminBuilder, routes::RouteConfig, tenant_console, ChainResolver,
    SubdomainResolver, TenantPools,
};
use rustango::testkit::two_tenants::{Side, TwoTenants};
use rustango::tri_dialect_test;
use tower::ServiceExt;

/// Router builds are counted process-wide; scenarios on other backends
/// must not build one mid-count.
static BUILDS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn setup(pool: &Pool) {
    // Shared with other suites: create what is missing, never drop.
    rustango::testkit::migrate_framework(pool)
        .await
        .expect("framework tables");
    #[cfg(feature = "totp")]
    rustango::admin::totp_store::ensure_table(pool)
        .await
        .expect("totp table");
}

/// Unique per run: the shared tables keep earlier runs' rows.
fn unique(prefix: &str) -> String {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("{prefix}{n}")
}

struct Tenant {
    admin: Router,
    /// Tenant A's pool, never the registry.
    db: Pool,
    host: String,
    /// Keeps the fixture's databases alive.
    _tt: Box<dyn std::any::Any + Send + Sync>,
}

fn wire<DB: TenantDb>(pools: Arc<TenantPools<DB>>, url: &str, session: bool) -> Router {
    let b = TenantAdminBuilder::new(
        pools,
        url,
        ChainResolver::new().push(SubdomainResolver::new("localhost")),
    )
    .routes(RouteConfig::legacy());
    if session {
        b.with_session(SessionSecret::from_bytes(
            b"tenant-admin-state-secret-32byte".to_vec(),
        ))
        .build()
    } else {
        b.without_auth("test: the tenant admin without a login")
            .build()
    }
}

/// Tenant A of a two-tenant fixture on `pool`'s backend, and its admin.
/// The registry is never the tenant's database.
async fn tenant(pool: &Pool, session: bool) -> Tenant {
    match pool {
        #[cfg(feature = "postgres")]
        Pool::Postgres(_) => tenant_on::<sqlx::Postgres>(session).await,
        #[cfg(feature = "mysql")]
        Pool::Mysql(_) => tenant_on::<sqlx::MySql>(session).await,
        #[cfg(feature = "sqlite")]
        Pool::Sqlite(_) => tenant_on::<sqlx::Sqlite>(session).await,
        #[allow(unreachable_patterns)]
        _ => unreachable!("unknown backend"),
    }
}

async fn tenant_on<DB: TenantDb>(session: bool) -> Tenant {
    let tt = TwoTenants::<DB>::database("tenant_admin_state_tri")
        .await
        .expect("two tenants")
        .expect("the arm's backend is configured");
    let db = tt.pool(Side::A).await.expect("tenant pool");
    #[cfg(feature = "totp")]
    rustango::admin::totp_store::ensure_table(&db)
        .await
        .expect("totp table");
    let admin = wire(tt.pools().clone(), tt.registry_url(), session);
    Tenant {
        admin,
        db,
        host: tt.host(Side::A).to_owned(),
        _tt: Box::new(tt),
    }
}

impl Tenant {
    async fn send(
        &self,
        method: &str,
        uri: &str,
        body: String,
        cookie: &str,
    ) -> (StatusCode, String, Option<String>) {
        let res = self
            .admin
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header(header::HOST, &self.host)
                    .header(header::COOKIE, format!("rustango_csrf=t; {cookie}"))
                    .header("x-csrf-token", "t")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = res.status();
        let session = res
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .find(|v| v.starts_with(&format!("{}=", tenant_console::COOKIE_NAME)))
            .map(|v| v.split(';').next().unwrap().to_owned());
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            String::from_utf8_lossy(&bytes).into_owned(),
            session,
        )
    }

    async fn user(&self, is_superuser: bool) -> User {
        let mut user = rustango::testkit::user();
        user.username = unique("u");
        user.is_superuser = is_superuser;
        user.password_hash =
            rustango::auth::passwords::hash(&secrets::password("tenant-admin-state-pw")).unwrap();
        user.insert(&self.db).await.expect("seed user");
        if !is_superuser {
            // The tenant admin lets a non-superuser in with this.
            rustango::auth::permissions::set_user_perm(
                rustango::auth::permissions::Grantor::System,
                user.user_id().unwrap(),
                rustango::auth::permissions::ACCESS_ADMIN_CODENAME,
                true,
                &self.db,
            )
            .await
            .expect("access_admin");
        }
        user
    }

    async fn login(&self, user: &User) -> String {
        let form = format!(
            "username={}&password={pw_tenant_admin_state_pw}&_csrf=t",
            user.username,
            pw_tenant_admin_state_pw = secrets::password("tenant-admin-state-pw")
        );
        let (status, body, cookie) = self.send("POST", "/__login", form, "").await;
        cookie.unwrap_or_else(|| panic!("no session cookie: {status} {body}"))
    }

    async fn active(&self, user: &User) -> bool {
        User::objects()
            .filter("id", user.id.get().copied().unwrap())
            .fetch(&self.db)
            .await
            .unwrap()
            .remove(0)
            .active
    }
}

impl Tenant {
    /// A non-superuser holding `perms` (and `auth.access_admin`).
    async fn holding(&self, perms: &[&str]) -> User {
        let u = self.user(false).await;
        for p in perms {
            grant(&self.db, &u, p).await;
        }
        u
    }

    /// An unmanaged role holding `codenames`, with `members`.
    async fn role(&self, codenames: &[&str], members: &[&User]) -> i64 {
        use rustango::auth::permissions::{assign_role, grant_role_perm, Grantor, Role};
        let mut row = Role {
            id: rustango::sql::Auto::default(),
            name: unique("r"),
            description: String::new(),
            data: serde_json::json!({}),
            managed: false,
        };
        row.insert(&self.db).await.unwrap();
        let role = row.role_id().unwrap();
        for c in codenames {
            grant_role_perm(Grantor::System, role, c, &self.db)
                .await
                .unwrap();
        }
        for m in members {
            assign_role(Grantor::System, m.user_id().unwrap(), role, &self.db)
                .await
                .unwrap();
        }
        role.get()
    }

    async fn role_name(&self, id: i64) -> Option<String> {
        use rustango::auth::permissions::Role;
        let rows = Role::objects()
            .filter("id", id)
            .fetch(&self.db)
            .await
            .unwrap();
        rows.into_iter().next().map(|r| r.name)
    }

    /// The audit operations on one grant row.
    async fn audit_ops(&self, table: &str, pk: i64) -> Vec<String> {
        rustango::orm::audit::fetch_for_entity(&self.db, table, &pk.to_string())
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.operation)
            .collect()
    }

    /// The ids of the grant rows that hang off role `role`.
    async fn role_rows(&self, role: i64) -> (Vec<i64>, Vec<i64>) {
        use rustango::auth::permissions::{RolePermission, UserRole};
        let perms = RolePermission::objects()
            .filter("role_id", role)
            .fetch(&self.db);
        let members = UserRole::objects().filter("role_id", role).fetch(&self.db);
        (
            perms
                .await
                .unwrap()
                .iter()
                .map(|r| *r.id.get().unwrap())
                .collect(),
            members
                .await
                .unwrap()
                .iter()
                .map(|r| *r.id.get().unwrap())
                .collect(),
        )
    }
}

async fn grant(db: &Pool, u: &User, codename: &str) {
    rustango::auth::permissions::set_user_perm(
        rustango::auth::permissions::Grantor::System,
        u.user_id().unwrap(),
        codename,
        true,
        db,
    )
    .await
    .expect("grant");
}

/// Every right a role delete needs, cascade included.
const ROLE_RIGHTS: [&str; 5] = [
    "rustango_roles.view",
    "rustango_roles.change",
    "rustango_roles.delete",
    "rustango_role_permissions.delete",
    "rustango_user_roles.delete",
];

/// A role whose codenames the user lacks cannot be deleted: the rule reads
/// them before the cascade takes them.
async fn role_delete_is_judged_before_the_cascade(pool: &Pool) {
    let _guard = BUILDS.lock().await;
    let env = tenant(pool, true).await;
    let mgr = env.holding(&ROLE_RIGHTS).await;
    let member = env.user(false).await;
    let high = env.role(&["tas_high.go"], &[&member]).await;
    let cookie = env.login(&mgr).await;
    let uri = format!("/__admin/rustango_roles/{high}/delete");
    let (status, body, _) = env.send("POST", &uri, "_csrf=t".into(), &cookie).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.contains("you do not hold"), "{body}");
    assert!(env.role_name(high).await.is_some(), "the role is gone");
}

/// The role form for `name`.
fn role_form(name: &str) -> String {
    format!("_csrf=t&name={name}&description=d&data=%7B%7D")
}

/// Renaming a role hands its codenames to whoever finds it by the new
/// name, so it is judged as a delete; a description edit is not.
async fn role_rename_is_judged(pool: &Pool) {
    let _guard = BUILDS.lock().await;
    let env = tenant(pool, true).await;
    let mut rights = ROLE_RIGHTS.to_vec();
    rights.push("tas_low.go");
    let mgr = env.holding(&rights).await;
    let other = env.user(false).await;
    let high = env.role(&["tas_high.go"], &[&other]).await;
    let mine = env.role(&["tas_low.go"], &[&mgr]).await;
    let low = env.role(&["tas_low.go"], &[&other]).await;
    let cookie = env.login(&mgr).await;
    let rename = |id: i64, name: &str| (format!("/__admin/rustango_roles/{id}"), role_form(name));

    let was = env.role_name(high).await.unwrap();
    let (uri, form) = rename(high, &unique("x"));
    let (status, body, _) = env.send("POST", &uri, form, &cookie).await;
    assert_eq!(status, StatusCode::OK, "the form again: {body}");
    assert!(body.contains("you do not hold"), "{body}");
    assert_eq!(env.role_name(high).await.unwrap(), was);

    let was = env.role_name(mine).await.unwrap();
    let (uri, form) = rename(mine, &unique("x"));
    let (_, body, _) = env.send("POST", &uri, form, &cookie).await;
    assert!(body.contains("your own"), "{body}");
    assert_eq!(env.role_name(mine).await.unwrap(), was);

    // Same name, any description: not a rename.
    let (uri, form) = rename(high, &env.role_name(high).await.unwrap());
    let (status, body, _) = env.send("POST", &uri, form, &cookie).await;
    assert!(status.is_redirection(), "{status}: {body}");

    let new = unique("x");
    let (uri, form) = rename(low, &new);
    let (status, body, _) = env.send("POST", &uri, form, &cookie).await;
    assert!(status.is_redirection(), "{status}: {body}");
    assert_eq!(env.role_name(low).await.unwrap(), new);
}

fn deletes(ops: &[String]) -> usize {
    ops.iter().filter(|op| *op == "delete").count()
}

/// Deleting a role or a user leaves one `delete` audit row for each grant
/// row the FK cascade took.
async fn a_cascade_audits_its_grant_rows(pool: &Pool) {
    let _guard = BUILDS.lock().await;
    let env = tenant(pool, true).await;
    let boss = env.user(true).await;
    let member = env.user(false).await;
    grant(&env.db, &member, "tas_own.go").await;
    let role = env.role(&["tas_low.go"], &[&member]).await;
    let (perms, members) = env.role_rows(role).await;
    let cookie = env.login(&boss).await;

    let uri = format!("/__admin/rustango_roles/{role}/delete");
    let (status, body, _) = env.send("POST", &uri, "_csrf=t".into(), &cookie).await;
    assert!(status.is_redirection(), "{status}: {body}");
    for (table, ids) in [
        ("rustango_role_permissions", &perms),
        ("rustango_user_roles", &members),
    ] {
        assert_eq!(ids.len(), 1);
        let ops = env.audit_ops(table, ids[0]).await;
        assert_eq!(deletes(&ops), 1, "{table}: {ops:?}");
    }

    // A user's delete takes their memberships and own grants.
    let again = env.role(&["tas_low.go"], &[&member]).await;
    let (_, members) = env.role_rows(again).await;
    let own: Vec<i64> = rustango::auth::permissions::UserPermission::objects()
        .filter("user_id", member.id.get().copied().unwrap())
        .fetch(&env.db)
        .await
        .unwrap()
        .iter()
        .map(|r| *r.id.get().unwrap())
        .collect();
    assert!(!own.is_empty());
    let uri = format!(
        "/__admin/rustango_users/{}/delete",
        member.id.get().unwrap()
    );
    let (status, body, _) = env.send("POST", &uri, "_csrf=t".into(), &cookie).await;
    assert!(status.is_redirection(), "{status}: {body}");
    for (table, id) in own
        .iter()
        .map(|id| ("rustango_user_permissions", *id))
        .chain([("rustango_user_roles", members[0])])
    {
        let ops = env.audit_ops(table, id).await;
        assert_eq!(deletes(&ops), 1, "{table} {id}: {ops:?}");
    }
}

/// Only a superuser renames, deletes or flips `managed` on a managed role,
/// or makes a role managed: seeds and SSO role maps find those by name.
async fn managed_roles_are_superuser_only(pool: &Pool) {
    let _guard = BUILDS.lock().await;
    let env = tenant(pool, true).await;
    let mut rights = ROLE_RIGHTS.to_vec();
    rights.push("rustango_roles.add");
    let mgr = env.holding(&rights).await;
    let boss = env.user(true).await;
    let seeded = rustango::auth::permissions::create_role(&unique("m"), "", &env.db)
        .await
        .unwrap()
        .get();
    let plain = env.role(&[], &[]).await;
    let cookie = env.login(&mgr).await;
    let edit = |id: i64, name: &str, managed: bool| {
        let flag = if managed { "&managed=on" } else { "" };
        (
            format!("/__admin/rustango_roles/{id}"),
            format!("{}{flag}", role_form(name)),
        )
    };
    let was = env.role_name(seeded).await.unwrap();
    for (uri, form) in [
        edit(seeded, &unique("x"), true),
        edit(seeded, &was, false),
        edit(plain, &env.role_name(plain).await.unwrap(), true),
    ] {
        let (status, body, _) = env.send("POST", &uri, form, &cookie).await;
        assert_eq!(status, StatusCode::OK, "the form again: {body}");
        assert!(body.contains("managed role"), "{body}");
    }
    let uri = format!("/__admin/rustango_roles/{seeded}/delete");
    let (status, body, _) = env.send("POST", &uri, "_csrf=t".into(), &cookie).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.contains("managed role"), "{body}");
    let create = format!("{}&managed=on", role_form(&unique("n")));
    let (_, body, _) = env
        .send("POST", "/__admin/rustango_roles", create, &cookie)
        .await;
    assert!(body.contains("managed role"), "{body}");
    assert_eq!(env.role_name(seeded).await.unwrap(), was);
    // An unmanaged role of their own making is theirs to change.
    let made = role_form(&unique("n"));
    let (status, body, _) = env
        .send("POST", "/__admin/rustango_roles", made, &cookie)
        .await;
    assert!(status.is_redirection(), "{status}: {body}");
    // A superuser may.
    let root = env.login(&boss).await;
    let (uri, form) = edit(seeded, &unique("x"), true);
    let (status, body, _) = env.send("POST", &uri, form, &root).await;
    assert!(status.is_redirection(), "{status}: {body}");
}

/// Requests reuse the routes `build` made; none builds its own.
async fn requests_do_not_rebuild_the_router(pool: &Pool) {
    let _guard = BUILDS.lock().await;
    let env = tenant(pool, false).await;
    let before = rustango::admin::__router_builds();
    for uri in ["/__admin/", "/__admin/rustango_users", "/__admin/__audit"] {
        let (status, body, _) = env.send("GET", uri, String::new(), "").await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
    }
    assert_eq!(rustango::admin::__router_builds(), before);
}

/// A superuser's access does not carry over to a user with no perms on
/// the same router, in either order.
async fn perms_stay_with_their_request(pool: &Pool) {
    let _guard = BUILDS.lock().await;
    let env = tenant(pool, true).await;
    let boss = env.user(true).await;
    let clerk = env.user(false).await;
    let boss_cookie = env.login(&boss).await;
    let clerk_cookie = env.login(&clerk).await;
    let list = "/__admin/rustango_users";
    // Without a session the index is not served, so a 200 below proves one.
    let (status, body, _) = env.send("GET", "/__admin/", String::new(), "").await;
    assert_ne!(status, StatusCode::OK, "anonymous index: {body}");
    // Searched, so a long shared users table cannot page the name away.
    let find = |u: &User| format!("{list}?q={}", u.username);
    for _ in 0..2 {
        let (status, body, _) = env
            .send("GET", &find(&clerk), String::new(), &boss_cookie)
            .await;
        assert_eq!(status, StatusCode::OK, "superuser: {body}");
        assert!(body.contains(&clerk.username), "{body}");
        let (status, body, _) = env
            .send("GET", &find(&boss), String::new(), &clerk_cookie)
            .await;
        // No `{table}.view`: a 403 naming it.
        assert_eq!(status, StatusCode::FORBIDDEN, "no-perm user: {body}");
        assert!(body.contains("rustango_users.view"), "{body}");
        assert!(!body.contains(&boss.username), "{body}");
        // Refused for lacking the perm, not for a dropped session.
        let (status, body, _) = env
            .send("GET", "/__admin/", String::new(), &clerk_cookie)
            .await;
        assert_eq!(status, StatusCode::OK, "clerk's session: {body}");
    }
}

/// The "Pending sign-ups" link shows only to someone signed in who may
/// decide sign-ups: never on a console without auth.
async fn the_pending_signups_link_needs_a_decider(pool: &Pool) {
    let _guard = BUILDS.lock().await;
    let link = "__pending-signups";
    let open = tenant(pool, false).await;
    let (status, body, _) = open.send("GET", "/__admin/", String::new(), "").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!body.contains(link), "a console without auth links it");

    let env = tenant(pool, true).await;
    let sees = |cookie: String| {
        let env = &env;
        async move {
            let (status, body, _) = env.send("GET", "/__admin/", String::new(), &cookie).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            body.contains(link)
        }
    };
    let boss = env.user(true).await;
    let clerk = env.user(false).await;
    let approver = env.holding(&["sso.approve_signup"]).await;
    let with_sso = cfg!(feature = "sso");
    assert_eq!(sees(env.login(&boss).await).await, with_sso, "superuser");
    assert_eq!(sees(env.login(&approver).await).await, with_sso, "approver");
    assert!(
        !sees(env.login(&clerk).await).await,
        "a user without the codename"
    );
}

/// The edit form for `u` with `active` unticked.
fn deactivate_form(u: &User) -> String {
    format!(
        "_csrf=t&username={}&password_hash=&is_superuser=on&created_at=2026-01-01T00:00:00&data=%7B%7D",
        u.username
    )
}

/// A tenant user cannot deactivate their own account; another one's saves.
async fn tenant_user_cannot_deactivate_themselves(pool: &Pool) {
    let _guard = BUILDS.lock().await;
    let env = tenant(pool, true).await;
    let me = env.user(true).await;
    let other = env.user(true).await;
    let cookie = env.login(&me).await;

    let uri = format!("/__admin/rustango_users/{}", me.id.get().unwrap());
    let (status, body, _) = env.send("POST", &uri, deactivate_form(&me), &cookie).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("cannot deactivate yourself"), "{body}");
    assert!(env.active(&me).await, "own account deactivated");

    let uri = format!("/__admin/rustango_users/{}", other.id.get().unwrap());
    let (status, body, _) = env
        .send("POST", &uri, deactivate_form(&other), &cookie)
        .await;
    assert!(status.is_redirection(), "{status}: {body}");
    assert!(!env.active(&other).await);
}

/// The edit form posts only what changed, so the hook reads the domain from
/// the stored invite.
async fn a_domain_invite_keeps_a_limit_through_the_edit_form(pool: &Pool) {
    #[cfg(not(feature = "sso"))]
    let _ = pool;
    #[cfg(feature = "sso")]
    {
        use rustango::auth::sso::policy::SsoInvite;
        let _guard = BUILDS.lock().await;
        let env = tenant(pool, true).await;
        let boss = env.user(true).await;
        let cookie = env.login(&boss).await;
        let add = "_csrf=t&target=%40client.org&max_uses=5&uses=0";
        let path = "/__admin/rustango_sso_invites";
        let (status, body, _) = env.send("POST", path, add.into(), &cookie).await;
        assert!(status.is_redirection(), "{status}: {body}");
        let stored = || async {
            let mut rows = SsoInvite::objects().fetch(&env.db).await.unwrap();
            assert_eq!(rows.len(), 1);
            rows.remove(0)
        };
        let uri = format!("{path}/{}", stored().await.id.get().unwrap());
        let (status, page, _) = env
            .send("GET", &format!("{uri}/edit"), String::new(), &cookie)
            .await;
        assert_eq!(status, StatusCode::OK, "{page}");
        let form = browser_form::browser_form(&page).set("_csrf", "t");

        let emptied = form.clone().set("max_uses", "").body();
        let (status, body, _) = env.send("POST", &uri, emptied, &cookie).await;
        assert_eq!(stored().await.max_uses, Some(5), "{status}");
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("needs max uses or an expiry"), "{body}");

        let raised = form.clone().set("max_uses", "9").body();
        let (status, body, _) = env.send("POST", &uri, raised, &cookie).await;
        assert!(status.is_redirection(), "{status}: {body}");
        assert_eq!(stored().await.max_uses, Some(9));

        // For one person an invite needs no limit.
        let one = form.set("target", "ann@client.org").set("max_uses", "");
        let (status, body, _) = env.send("POST", &uri, one.body(), &cookie).await;
        assert!(status.is_redirection(), "{status}: {body}");
        assert_eq!(stored().await.max_uses, None);
    }
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        requests_do_not_rebuild_the_router,
        perms_stay_with_their_request,
        tenant_user_cannot_deactivate_themselves,
        role_delete_is_judged_before_the_cascade,
        role_rename_is_judged,
        a_cascade_audits_its_grant_rows,
        managed_roles_are_superuser_only,
        the_pending_signups_link_needs_a_decider,
        a_domain_invite_keeps_a_limit_through_the_edit_form,
    ],
}
