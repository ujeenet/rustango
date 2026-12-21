//! The tenant console's access rule at the password sign-in, on every
//! backend, on host and path-prefix routing (and PG schema mode): a sign-in
//! that lands on the console gets no session without access; one that lands
//! on an app page keeps its session, and the console still answers 403.

#![cfg(all(feature = "tenancy", feature = "testkit"))]

#[allow(dead_code)]
#[path = "../src/testkit/secrets.rs"]
mod secrets;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::Router;
use rustango::auth::permissions::{
    assign_role, create_role, grant_role_perm, remove_role, Grantor, RoleId, ACCESS_ADMIN_CODENAME,
};
use rustango::auth::user::User;
use rustango::orm::signals::auth::{
    connect_user_login_failed, disconnect_user_login_failed, AuthFailureReason,
};
use rustango::sql::{sqlx, Pool};
use rustango::tenancy::session::SessionSecret;
use rustango::tenancy::{
    admin::{ConsoleAccess, TenantAdminBuilder},
    routes::RouteConfig,
    tenant_console, ChainResolver, PathPrefixResolver, SubdomainResolver, TenantDb,
};
use rustango::testkit::two_tenants::{Side, TwoTenants};
use rustango::tri_dialect_test;
use tower::ServiceExt;

async fn setup(_pool: &Pool) {}

/// Unique per run.
fn unique(prefix: &str) -> String {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("{prefix}{n}")
}

/// One tenant reached one way: its host, or the apex plus its path prefix.
struct Site {
    db: Pool,
    host: String,
    /// `""` on host routing, `/<slug>` on path-prefix routing.
    prefix: String,
    slug: String,
    admin_for: Box<dyn Fn(ConsoleAccess) -> Router + Send + Sync>,
    _tt: Arc<dyn std::any::Any + Send + Sync>,
}

/// Tenant A on each routing (host, prefix), in database mode and, on PG,
/// schema mode too.
async fn sites(pool: &Pool) -> Vec<Site> {
    match pool {
        #[cfg(feature = "postgres")]
        Pool::Postgres(_) => {
            let mut out = Vec::new();
            if let Some(tt) = TwoTenants::<sqlx::Postgres>::database("console_access_tri")
                .await
                .expect("two tenants")
            {
                out.extend(both_routings(tt).await);
            }
            match TwoTenants::<sqlx::Postgres>::schema("console_access_tri")
                .await
                .expect("schema tenants")
            {
                Some(tt) => out.extend(both_routings(tt).await),
                None => eprintln!("console_access_tri: no hstore, schema mode skipped"),
            }
            out
        }
        #[cfg(feature = "mysql")]
        Pool::Mysql(_) => {
            both_routings(
                TwoTenants::<sqlx::MySql>::database("console_access_tri")
                    .await
                    .expect("two tenants")
                    .expect("configured"),
            )
            .await
        }
        #[cfg(feature = "sqlite")]
        Pool::Sqlite(_) => {
            both_routings(
                TwoTenants::<sqlx::Sqlite>::database("console_access_tri")
                    .await
                    .expect("two tenants")
                    .expect("configured"),
            )
            .await
        }
        #[allow(unreachable_patterns)]
        _ => unreachable!("unknown backend"),
    }
}

async fn both_routings<DB: TenantDb>(tt: TwoTenants<DB>) -> Vec<Site> {
    let db = tt.pool(Side::A).await.expect("tenant pool");
    let slug = tt.slug(Side::A).to_owned();
    let host = tt.host(Side::A).to_owned();
    // Tenant B answers on its prefix; A keeps its host.
    let mut org_b = tt.org(Side::B).clone();
    org_b.path_prefix = Some(format!("/{}", tt.slug(Side::B)));
    org_b.save(&tt.registry()).await.expect("prefix B");
    rustango::tenancy::invalidate_org_cache();
    let db_b = tt.pool(Side::B).await.expect("tenant pool B");
    let slug_b = tt.slug(Side::B).to_owned();
    let tt = Arc::new(tt);
    let admin = |tt: Arc<TwoTenants<DB>>| -> Box<dyn Fn(ConsoleAccess) -> Router + Send + Sync> {
        Box::new(move |rule| {
            TenantAdminBuilder::new(
                tt.pools().clone(),
                tt.registry_url(),
                ChainResolver::new()
                    .push(SubdomainResolver::new("localhost"))
                    .push(PathPrefixResolver),
            )
            .routes(RouteConfig::legacy())
            .console_access(rule)
            .with_session(SessionSecret::from_bytes(
                b"console-access-tri-secret-32byte".to_vec(),
            ))
            .build()
        })
    };
    vec![
        Site {
            db,
            host,
            prefix: String::new(),
            slug,
            admin_for: admin(tt.clone()),
            _tt: tt.clone(),
        },
        Site {
            db: db_b,
            host: "localhost".to_owned(),
            prefix: format!("/{slug_b}"),
            slug: slug_b,
            admin_for: admin(tt.clone()),
            _tt: tt,
        },
    ]
}

impl Site {
    fn admin_url(&self) -> String {
        format!("{}/__admin/", self.prefix)
    }

    async fn send(
        &self,
        admin: &Router,
        method: &str,
        path: &str,
        body: String,
        cookie: &str,
    ) -> (StatusCode, String, Option<String>) {
        let res = admin
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(format!("{}{path}", self.prefix))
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
        let location = res
            .headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        let session = res
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .find(|v| v.starts_with(&format!("{}=", tenant_console::COOKIE_NAME)))
            .map(|v| v.split(';').next().unwrap().to_owned());
        (status, location, session)
    }

    /// Sign in with the password, `next` as given: where it went and the session.
    async fn login(
        &self,
        admin: &Router,
        user: &User,
        next: Option<&str>,
    ) -> (String, Option<String>) {
        let mut form = format!(
            "username={}&password={pw_console_access_tri_pw}&_csrf=t",
            user.username,
            pw_console_access_tri_pw = secrets::password("console-access-tri-pw")
        );
        if let Some(n) = next {
            form.push_str(&format!("&next={}", urlencode(n)));
        }
        let (_, location, cookie) = self.send(admin, "POST", "/__login", form, "").await;
        (location, cookie)
    }

    async fn get(&self, admin: &Router, path: &str, cookie: &str) -> StatusCode {
        self.send(admin, "GET", path, String::new(), cookie).await.0
    }

    async fn user(&self, is_superuser: bool) -> User {
        let mut user = rustango::testkit::user();
        user.username = unique("u");
        user.is_superuser = is_superuser;
        user.password_hash =
            rustango::auth::passwords::hash(&secrets::password("console-access-tri-pw")).unwrap();
        user.insert(&self.db).await.expect("seed user");
        user
    }

    async fn role_with_access(&self, user: &User) -> RoleId {
        let role = create_role(&unique("r"), "", &self.db).await.unwrap();
        grant_role_perm(Grantor::System, role, ACCESS_ADMIN_CODENAME, &self.db)
            .await
            .unwrap();
        assign_role(Grantor::System, user.user_id().unwrap(), role, &self.db)
            .await
            .unwrap();
        role
    }
}

fn urlencode(s: &str) -> String {
    s.replace('%', "%25")
        .replace('/', "%2F")
        .replace('?', "%3F")
        .replace('=', "%3D")
        .replace('&', "%26")
}

/// Without access, a sign-in that lands on the console gets no session and
/// `NoAccess`; one that lands on an app page, or the tenant home, keeps it.
async fn the_login_refuses_only_where_the_console_opens(pool: &Pool) {
    let failed: Arc<Mutex<Vec<(Option<String>, AuthFailureReason)>>> = Arc::default();
    let sink = failed.clone();
    let rid = connect_user_login_failed(move |ctx| {
        let sink = sink.clone();
        async move {
            sink.lock().unwrap().push((ctx.tenant, ctx.reason));
        }
    });
    for site in sites(pool).await {
        let admin = (site.admin_for)(ConsoleAccess::default());
        let member = site.user(false).await;
        let (to, cookie) = site.login(&admin, &member, Some(&site.admin_url())).await;
        assert_eq!(cookie, None, "{}: a session for the console", site.slug);
        assert!(
            to.starts_with(&format!("{}/__login", site.prefix)),
            "{}: {to}",
            site.slug
        );
        assert!(
            failed
                .lock()
                .unwrap()
                .contains(&(Some(site.slug.clone()), AuthFailureReason::NoAccess)),
            "{}: no NoAccess signal",
            site.slug
        );
        // App pages and the tenant home keep the session the app reads.
        let app = format!("{}/app", site.prefix);
        let (to, cookie) = site.login(&admin, &member, Some(&app)).await;
        assert_eq!(to, app);
        let cookie = cookie.unwrap_or_else(|| panic!("{}: no session for /app", site.slug));
        let (_, home) = site.login(&admin, &member, None).await;
        assert!(
            home.is_some(),
            "{}: no session for the tenant home",
            site.slug
        );
        // The console itself still answers 403 on that session.
        assert_eq!(
            site.get(&admin, "/__admin/", &cookie).await,
            StatusCode::FORBIDDEN
        );
        // A superuser always enters.
        let root = site.user(true).await;
        assert!(site
            .login(&admin, &root, Some(&site.admin_url()))
            .await
            .1
            .is_some());
    }
    assert!(disconnect_user_login_failed(rid));
}

/// A role that grants `auth.access_admin` lets the user in; removing it
/// ends the next request with a 403.
async fn a_role_grant_enters_until_it_is_removed(pool: &Pool) {
    for site in sites(pool).await {
        let admin = (site.admin_for)(ConsoleAccess::default());
        let user = site.user(false).await;
        let role = site.role_with_access(&user).await;
        let (to, cookie) = site.login(&admin, &user, Some(&site.admin_url())).await;
        assert_eq!(to, site.admin_url());
        let cookie = cookie.unwrap_or_else(|| panic!("{}: a role holder refused", site.slug));
        assert_eq!(site.get(&admin, "/__admin/", &cookie).await, StatusCode::OK);
        remove_role(Grantor::System, user.user_id().unwrap(), role, &site.db)
            .await
            .unwrap();
        assert_eq!(
            site.get(&admin, "/__admin/", &cookie).await,
            StatusCode::FORBIDDEN
        );
    }
}

/// `SuperusersOnly` refuses a role holder at sign-in and on each request,
/// and lets a superuser in; `AnyActiveUser` lets a plain user in.
async fn superusers_only_refuses_a_role_holder(pool: &Pool) {
    for site in sites(pool).await {
        let strict = (site.admin_for)(ConsoleAccess::SuperusersOnly);
        let user = site.user(false).await;
        site.role_with_access(&user).await;
        assert_eq!(
            site.login(&strict, &user, Some(&site.admin_url())).await.1,
            None
        );
        let app = format!("{}/app", site.prefix);
        let cookie = site
            .login(&strict, &user, Some(&app))
            .await
            .1
            .expect("app session");
        assert_eq!(
            site.get(&strict, "/__admin/", &cookie).await,
            StatusCode::FORBIDDEN
        );
        let root = site.user(true).await;
        assert!(site
            .login(&strict, &root, Some(&site.admin_url()))
            .await
            .1
            .is_some());

        let open = (site.admin_for)(ConsoleAccess::AnyActiveUser);
        let plain = site.user(false).await;
        let cookie = site
            .login(&open, &plain, Some(&site.admin_url()))
            .await
            .1
            .expect("open");
        assert_eq!(site.get(&open, "/__admin/", &cookie).await, StatusCode::OK);
    }
}

/// A served model the permission rows never name.
#[derive(rustango::Model, Debug, Clone)]
#[rustango(table = "console_access_unpermitted", permissions = false)]
#[allow(dead_code)]
pub struct Unpermitted {
    #[rustango(primary_key)]
    pub id: rustango::Auto<i64>,
}

impl Site {
    /// A role granting `codenames`, given to `user`.
    async fn grant(&self, user: &User, codenames: &[&str]) {
        let role = create_role(&unique("g"), "", &self.db).await.unwrap();
        for c in codenames {
            grant_role_perm(Grantor::System, role, c, &self.db)
                .await
                .unwrap();
        }
        assert_role(self, user, role).await;
    }

    async fn get_body(&self, admin: &Router, path: &str, cookie: &str) -> (StatusCode, String) {
        let res = admin
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("{}{path}", self.prefix))
                    .header(header::HOST, &self.host)
                    .header(header::COOKIE, cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = res.status();
        let body = axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }
}

async fn assert_role(site: &Site, user: &User, role: RoleId) {
    assign_role(Grantor::System, user.user_id().unwrap(), role, &site.db)
        .await
        .unwrap();
}

/// A served table the user may not view answers 403 naming `{table}.view`;
/// a table the admin does not serve, or one without permissions, stays 404.
async fn a_hidden_table_names_the_missing_permission(pool: &Pool) {
    for site in sites(pool).await {
        let admin = (site.admin_for)(ConsoleAccess::default());
        let user = site.user(false).await;
        site.role_with_access(&user).await;
        let (_, cookie) = site.login(&admin, &user, Some(&site.admin_url())).await;
        let cookie = cookie.expect("access holder signs in");
        let (status, body) = site
            .get_body(&admin, "/__admin/rustango_users", &cookie)
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{}: {body}", site.slug);
        assert!(
            body.contains("rustango_users.view"),
            "{}: {body}",
            site.slug
        );
        // A grant table follows codenames too.
        let (status, body) = site
            .get_body(&admin, "/__admin/rustango_roles", &cookie)
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{}: {body}", site.slug);
        assert!(
            body.contains("rustango_roles.view"),
            "{}: {body}",
            site.slug
        );
        for unserved in [
            "/__admin/no_such_table",
            "/__admin/rustango_orgs",
            "/__admin/console_access_unpermitted",
            // Admin-only, and not a grant table: not named either.
            "/__admin/rustango_permissions",
        ] {
            let (status, body) = site.get_body(&admin, unserved, &cookie).await;
            assert_eq!(
                status,
                StatusCode::NOT_FOUND,
                "{}{unserved}: {body}",
                site.slug
            );
            assert!(!body.contains(".view"), "{unserved}: {body}");
        }
        // A superuser sees the table.
        let root = site.user(true).await;
        let root_cookie = site
            .login(&admin, &root, Some(&site.admin_url()))
            .await
            .1
            .unwrap();
        assert_eq!(
            site.get(&admin, "/__admin/rustango_users", &root_cookie)
                .await,
            StatusCode::OK
        );
        // With the permission, the same user does too.
        site.grant(&user, &["rustango_users.view"]).await;
        assert_eq!(
            site.get(&admin, "/__admin/rustango_users", &cookie).await,
            StatusCode::OK
        );
    }
}

/// The grant is read once per request: a staff user's pages cost a fixed
/// number of statements, however many models they may view.
async fn the_grant_is_read_once_per_request(pool: &Pool) {
    use rustango::sql::query_counter::QueryCounter;
    // The host poll is its own registry read once 5 s pass; a slow run
    // would count it in a page. Pin the grant's cost, not the poll's.
    std::env::set_var("RUSTANGO_HOST_GEN_CHECK_SECS", "0");
    for site in sites(pool).await {
        let admin = (site.admin_for)(ConsoleAccess::default());
        let count = |cookie: String| {
            let (site, admin) = (&site, &admin);
            async move {
                QueryCounter::scope(async {
                    assert_eq!(site.get(admin, "/__admin/", &cookie).await, StatusCode::OK);
                    QueryCounter::current()
                })
                .await
            }
        };
        let root = site.user(true).await;
        let root_cookie = site.login(&admin, &root, None).await.1.unwrap();
        let superuser = count(root_cookie).await;
        let staff = site.user(false).await;
        site.role_with_access(&staff).await;
        let cookie = site.login(&admin, &staff, None).await.1.unwrap();
        let one = count(cookie.clone()).await;
        site.grant(&staff, &["rustango_users.view", "rustango_roles.view"])
            .await;
        let many = count(cookie.clone()).await;
        let pages = |path: String| {
            let (site, admin, cookie) = (&site, &admin, cookie.clone());
            async move {
                QueryCounter::scope(async {
                    assert_eq!(
                        site.get(admin, &path, &cookie).await,
                        StatusCode::OK,
                        "{path}"
                    );
                    QueryCounter::current()
                })
                .await
            }
        };
        let list = pages("/__admin/rustango_users".to_owned()).await;
        let detail = pages(format!(
            "/__admin/rustango_users/{}",
            staff.id.get().unwrap()
        ))
        .await;
        // Pinned: the index, a list and a detail page cost what they did.
        assert_eq!(
            (one, list, detail),
            (2, 4, 5),
            "{}: index, list, detail",
            site.slug
        );
        assert_eq!(superuser, 2, "{}: superuser index", site.slug);
        assert_eq!(many, one, "{}: more viewable models, more reads", site.slug);
    }
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        the_login_refuses_only_where_the_console_opens,
        a_role_grant_enters_until_it_is_removed,
        superusers_only_refuses_a_role_holder,
        a_hidden_table_names_the_missing_permission,
        the_grant_is_read_once_per_request,
    ],
}
