//! What signing in to the bare admin, the tenant admin and the operator
//! console brings with it, on every backend and in both tenant modes.

#![cfg(all(feature = "admin", feature = "tenancy", feature = "testkit"))]

#[allow(dead_code)]
#[path = "../src/testkit/secrets.rs"]
mod secrets;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::response::Response;
use axum::Router;
use rustango::admin::AdminUser;
use rustango::auth::signed_cookie::SessionSecret;
use rustango::auth::User;
use rustango::server::DocsLink;
use rustango::sql::Pool;
use rustango::tenancy::operator_console::OperatorConsole;
use rustango::tenancy::{
    admin::TenantAdminBuilder, tenant_console, ChainResolver, Operator, RouteConfig,
    SubdomainResolver, TenantDb,
};
use rustango::testkit::two_tenants::{Side, TwoTenants};
use rustango::tri_dialect_test;
use tower::ServiceExt as _;

const ADMIN_COOKIE: &str = "rustango_admin_session";
const TENANT_COOKIE: &str = tenant_console::COOKIE_NAME;
const OP_COOKIE: &str = "rustango_op_session";

fn password() -> String {
    secrets::password("signed-in-suite-pw-1")
}

fn secret() -> SessionSecret {
    SessionSecret::from_bytes(b"signed-in-suite-secret-32-bytes!".to_vec())
}

/// Unique per run: the shared tables keep earlier runs' rows.
fn unique(prefix: &str) -> String {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("{prefix}{n}")
}

/// A site and the headers its requests carry.
struct Site {
    app: Router,
    host: String,
}

impl Site {
    /// A request with the double-submit CSRF pair, as a browser page load.
    async fn send(&self, method: &str, uri: &str, body: String, cookie: &str) -> Response {
        self.send_as("text/html", method, uri, body, cookie).await
    }

    async fn send_as(
        &self,
        accept: &str,
        method: &str,
        uri: &str,
        body: String,
        cookie: &str,
    ) -> Response {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, &self.host)
            .header(header::ACCEPT, accept)
            .header(header::COOKIE, format!("rustango_csrf=t; {cookie}"))
            .header("x-csrf-token", "t")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(body))
            .unwrap();
        self.app.clone().oneshot(req).await.unwrap()
    }

    async fn get(&self, uri: &str, cookie: &str) -> Response {
        self.send("GET", uri, String::new(), cookie).await
    }

    /// Sign in at `path`; the `name=value` of cookie `name`.
    async fn login(&self, path: &str, username: &str, name: &str) -> String {
        let form = format!("username={username}&password={}&_csrf=t", password());
        let res = self.send("POST", path, form, "").await;
        cookie_of(&res, name).unwrap_or_else(|| panic!("no {name} cookie: {:?}", res.headers()))
    }
}

/// The whole `Set-Cookie` for `name`.
fn set_cookie(res: &Response, name: &str) -> Option<String> {
    res.headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|v| v.starts_with(&format!("{name}=")))
        .map(str::to_owned)
}

/// Its `name=value` part.
fn cookie_of(res: &Response, name: &str) -> Option<String> {
    Some(set_cookie(res, name)?.split(';').next()?.to_owned())
}

/// The page's HTML, with the escaped `/` read back.
async fn html(res: Response) -> String {
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 22)
        .await
        .unwrap();
    String::from_utf8_lossy(&bytes).replace("&#x2F;", "/")
}

/// The `<a>` tag of the page's Docs link.
fn docs_link(html: &str) -> Option<&str> {
    let end = html.find("</svg>Docs<")?;
    let start = html[..end].rfind("<a ")?;
    Some(&html[start..start + html[start..].find('>')?])
}

fn version_docs() -> String {
    let version = env!("CARGO_PKG_VERSION");
    let minor = version.rsplit_once('.').unwrap().0;
    format!("https://rustango.com/{minor}/")
}

fn assert_docs_link(html: &str, url: &str) {
    let tag = docs_link(html).unwrap_or_else(|| panic!("no Docs link: {html}"));
    assert!(tag.contains(&format!(r#"href="{url}""#)), "{tag}");
    assert!(tag.contains(r#"target="_blank""#), "{tag}");
    assert!(tag.contains(r#"rel="noopener""#), "{tag}");
}

/// A sign-in page has no Docs link and never names the version.
fn assert_no_version(html: &str) {
    assert_eq!(docs_link(html), None);
    assert!(!html.contains(&version_docs()), "{html}");
}

// ---- bare admin -----------------------------------------------------------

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

fn bare(builder: rustango::admin::Builder) -> Site {
    Site {
        app: builder.admin_prefix("").with_session_auth(secret()).build(),
        host: "admin.test".into(),
    }
}

async fn admin_user(pool: &Pool) -> AdminUser {
    let mut admin = AdminUser::new_with_password(unique("adm"), &password(), true).unwrap();
    admin.insert(pool).await.expect("seed admin");
    admin
}

async fn the_bare_admin_links_the_docs_after_sign_in(pool: &Pool) {
    use rustango::admin::Builder;
    let admin = admin_user(pool).await;
    let own = "https://wiki.example.com/a?x=1&y=\"><script>";
    for (link, shown) in [
        (DocsLink::default(), Some(version_docs())),
        (DocsLink::to("/handbook").unwrap(), Some("/handbook".into())),
        (DocsLink::hidden(), None),
        (
            DocsLink::to(own).unwrap(),
            Some("https://wiki.example.com/a?x=1&amp;y=&quot;&gt;&lt;script&gt;".into()),
        ),
    ] {
        let site = bare(Builder::new(pool.clone()).docs_link(link));
        assert_no_version(&html(site.get("/login", "").await).await);
        let cookie = site.login("/login", &admin.username, ADMIN_COOKIE).await;
        for page in ["/", "/account/password"] {
            let page = html(site.get(page, &cookie).await).await;
            match &shown {
                Some(url) => assert_docs_link(&page, url),
                None => assert_no_version(&page),
            }
        }
    }
}

/// An admin with no sign-in shows its version to nobody.
async fn an_open_admin_has_no_docs_link(pool: &Pool) {
    let site = Site {
        app: rustango::admin::Builder::new(pool.clone())
            .admin_prefix("")
            .build(),
        host: "admin.test".into(),
    };
    let res = site.get("/", "").await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_no_version(&html(res).await);
}

// ---- tenant admin and operator console --------------------------------------

/// Superuser `alice` of both tenants; the tenant admin on `routes`.
async fn tenant_site<DB: TenantDb>(tt: &TwoTenants<DB>, routes: RouteConfig) -> Site {
    for side in [Side::A, Side::B] {
        let pool = tt.pool(side).await.unwrap();
        #[cfg(feature = "totp")]
        {
            // A schema tenant's own role cannot create tables.
            let ddl = tt.pools().ddl_pool(tt.org(side)).await.unwrap();
            rustango::admin::totp_store::ensure_table(&ddl)
                .await
                .expect("totp table");
        }
        let seeded = User::objects().filter("username", "alice");
        use rustango::sql::FetcherPool as _;
        if seeded.fetch(&pool).await.unwrap().is_empty() {
            let hash = rustango::auth::passwords::hash(&password()).unwrap();
            let mut user = User::new("alice", hash);
            user.is_superuser = true;
            user.insert(&pool).await.unwrap();
        }
    }
    let app = TenantAdminBuilder::new(
        Arc::clone(tt.pools()),
        tt.registry_url(),
        ChainResolver::new().push(SubdomainResolver::new("localhost")),
    )
    .routes(routes)
    .with_session(secret())
    .build();
    Site {
        app,
        host: tt.host(Side::A).to_owned(),
    }
}

/// The console and an operator who may sign in to it.
async fn console_site<DB: TenantDb>(tt: &TwoTenants<DB>, link: DocsLink) -> (Site, Operator) {
    let registry = tt.registry();
    #[cfg(feature = "totp")]
    rustango::admin::totp_store::ensure_table(&registry)
        .await
        .expect("totp table");
    let hash = rustango::auth::passwords::hash(&password()).unwrap();
    let mut op = Operator::new(unique("op"), hash);
    op.insert(&registry).await.expect("seed operator");
    let app = OperatorConsole::new(Arc::clone(tt.pools()), secret())
        .docs_link(link)
        .router();
    let host = "console.test".to_owned();
    (Site { app, host }, op)
}

async fn the_tenant_admin_links_the_docs_after_sign_in<DB: TenantDb>(tt: &TwoTenants<DB>) {
    for (link, shown) in [
        (DocsLink::default(), Some(version_docs())),
        (DocsLink::to("/handbook").unwrap(), Some("/handbook".into())),
        (DocsLink::hidden(), None),
    ] {
        let site = tenant_site(tt, RouteConfig::default().with_docs_link(link)).await;
        assert_no_version(&html(site.get("/login", "").await).await);
        let cookie = site.login("/login", "alice", TENANT_COOKIE).await;
        let page = html(site.get("/admin", &cookie).await).await;
        match &shown {
            Some(url) => assert_docs_link(&page, url),
            None => assert_no_version(&page),
        }
    }
}

async fn the_operator_console_links_the_docs_after_sign_in<DB: TenantDb>(tt: &TwoTenants<DB>) {
    for (link, shown) in [
        (DocsLink::default(), Some(version_docs())),
        (DocsLink::to("/handbook").unwrap(), Some("/handbook".into())),
        (DocsLink::hidden(), None),
    ] {
        let (site, op) = console_site(tt, link).await;
        assert_no_version(&html(site.get("/login", "").await).await);
        let cookie = site.login("/login", &op.username, OP_COOKIE).await;
        for page in ["/", "/audit"] {
            let page = html(site.get(page, &cookie).await).await;
            match &shown {
                Some(url) => assert_docs_link(&page, url),
                None => assert_no_version(&page),
            }
        }
    }
}

// ---- idle sign-out ----------------------------------------------------------

/// Long enough that no slow machine reaches it, or its tenth, by itself.
const LIMIT_SECS: i64 = 7200;
const LIMIT: std::time::Duration = std::time::Duration::from_secs(7200);
const REASON: &str = "You were signed out after 120 minutes without activity";

/// One admin with an idle limit, and how to sign in to it.
struct Door {
    site: Site,
    cookie: &'static str,
    tag: &'static [u8],
    username: String,
    login: &'static str,
    logout: &'static str,
    /// The change-password page: signed-in only, in both admins.
    page: &'static str,
    /// The autocomplete of the users table, which a script asks.
    xhr: &'static str,
    confirm: &'static str,
}

impl Door {
    fn bare(site: Site, username: String) -> Self {
        Self {
            site,
            cookie: ADMIN_COOKIE,
            tag: b"rustango-admin-session-v1",
            username,
            login: "/login",
            logout: "/logout",
            page: "/account/password",
            xhr: "/rustango_admin_users/__autocomplete?q=a",
            confirm: "new_password_confirm",
        }
    }

    fn tenant(site: Site) -> Self {
        Self {
            site,
            cookie: TENANT_COOKIE,
            tag: b"rustango-tenant-session-v1",
            username: "alice".into(),
            login: "/login",
            logout: "/logout",
            page: "/change-password",
            xhr: "/admin/rustango_users/__autocomplete?q=a",
            confirm: "confirm_password",
        }
    }

    async fn sign_in(&self) -> String {
        self.site
            .login(self.login, &self.username, self.cookie)
            .await
    }

    /// `cookie` signed again with its payload changed by `edit`: the stored
    /// format, as a cookie from another time holds it.
    fn edited(&self, cookie: &str, edit: impl FnOnce(&mut serde_json::Value)) -> String {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
        use base64::Engine as _;
        let mut payload = payload_of(cookie);
        edit(&mut payload);
        let body = B64.encode(serde_json::to_vec(&payload).unwrap());
        let mac = rustango::auth::signed_cookie::sign_tagged(&secret(), self.tag, body.as_bytes());
        format!("{}={body}.{}", self.cookie, B64.encode(mac))
    }

    /// `cookie` as it is after `secs` without a request.
    fn quiet_for(&self, cookie: &str, secs: i64) -> String {
        self.edited(cookie, |p| p["seen"] = (now() - secs).into())
    }

    /// The renewed session cookie of `res`, if it carries one.
    fn renewed(&self, res: &Response) -> Option<String> {
        cookie_of(res, self.cookie)
    }

    fn assert_signed_out(&self, res: &Response) -> String {
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        let to = res.headers()[header::LOCATION].to_str().unwrap();
        assert!(to.starts_with(self.login), "{to}");
        to.to_owned()
    }

    /// `res` deletes the session cookie, and only that.
    fn assert_cleared(&self, res: &Response) {
        let cookie = set_cookie(res, self.cookie).expect("the dead cookie is deleted");
        assert!(
            cookie.starts_with(&format!("{}=;", self.cookie)),
            "{cookie}"
        );
        assert!(cookie.contains("Max-Age=0"), "{cookie}");
        assert_eq!(self.session_cookies(res), 1);
    }

    fn session_cookies(&self, res: &Response) -> usize {
        let name = format!("{}=", self.cookie);
        res.headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .filter(|v| v.as_bytes().starts_with(name.as_bytes()))
            .count()
    }
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// What a session cookie says.
fn payload_of(cookie: &str) -> serde_json::Value {
    use base64::Engine as _;
    let body = cookie.split_once('=').unwrap().1.split_once('.').unwrap().0;
    let json = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(body)
        .unwrap();
    serde_json::from_slice(&json).unwrap()
}

/// `cookie`'s payload without its last activity.
fn identity_of(cookie: &str) -> serde_json::Value {
    let mut payload = payload_of(cookie);
    payload.as_object_mut().unwrap().remove("seen");
    payload
}

async fn bare_door(pool: &Pool) -> Door {
    let builder = rustango::admin::Builder::new(pool.clone()).idle_timeout(LIMIT);
    let admin = admin_user(pool).await;
    Door::bare(bare(builder), admin.username)
}

async fn tenant_door<DB: TenantDb>(tt: &TwoTenants<DB>) -> Door {
    let routes = RouteConfig::default().with_tenant_idle_timeout(Some(LIMIT));
    Door::tenant(tenant_site(tt, routes).await)
}

/// A quiet session ends: the sign-in page says why and leads back.
async fn check_idle_ends(door: &Door) {
    let cookie = door.sign_in().await;
    let quiet = door.quiet_for(&cookie, LIMIT_SECS);
    let res = door.site.get(door.page, &quiet).await;
    let to = door.assert_signed_out(&res);
    let next = door.page.replace('/', "%2F");
    assert!(to.contains(&format!("next={next}")), "{to}");
    door.assert_cleared(&res);
    let page = html(door.site.get(&to, "").await).await;
    assert!(page.contains(REASON), "{page}");

    // The form carries the page along; the new session starts fresh.
    let field = format!(r#"name="next" value="{}""#, door.page);
    assert!(page.contains(&field), "{page}");
    let again = door.sign_in().await;
    let res = door.site.get(door.page, &again).await;
    assert_eq!(res.status(), StatusCode::OK);

    // No reason without an idle session, nor from a made-up link.
    let plain = door.site.get(door.login, "").await;
    assert!(!html(plain).await.contains("without activity"));
    let anonymous = door.site.get(door.page, "").await;
    let to = door.assert_signed_out(&anonymous);
    assert!(!to.contains("ended") && !to.contains("error"), "{to}");
    let forged = format!("{}?ended=%3Cb%3E&error=%3Cb%3Ex", door.login);
    let forged = html(door.site.get(&forged, "").await).await;
    assert!(!forged.contains("without activity") && !forged.contains("role=\"alert\""));
}

/// The cookie is renewed after a tenth of the limit, not on each request, and
/// keeps who, since when and until when.
async fn check_activity_renews(door: &Door) {
    let cookie = door.sign_in().await;
    let stamped = payload_of(&cookie)["seen"].as_i64().expect("stamped");
    assert!((now() - stamped).abs() <= 60, "{stamped}");
    let res = door.site.get(door.page, &cookie).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(door.renewed(&res), None, "a fresh cookie is left alone");

    for quiet in [LIMIT_SECS / 10 + 1, LIMIT_SECS - 60] {
        let stale = door.quiet_for(&cookie, quiet);
        let res = door.site.get(door.page, &stale).await;
        assert_eq!(res.status(), StatusCode::OK, "{quiet} s");
        let renewed = door.renewed(&res).expect("renewed");
        assert_eq!(identity_of(&renewed), identity_of(&cookie));
        let seen = payload_of(&renewed)["seen"].as_i64().unwrap();
        assert!((now() - seen).abs() <= 60, "{seen}");
        let whole = set_cookie(&res, door.cookie).unwrap();
        for part in ["Path=/", "HttpOnly", "SameSite=Lax"] {
            assert!(whole.contains(part), "{whole}");
        }
        let res = door.site.get(door.page, &renewed).await;
        assert_eq!(res.status(), StatusCode::OK);
    }
}

/// Activity never moves the end of the session.
async fn check_lifetime_wins(door: &Door) {
    let cookie = door.sign_in().await;
    let soon = now() + 300;
    let ending = door.edited(&cookie, |p| {
        p["exp"] = soon.into();
        p["seen"] = (now() - LIMIT_SECS / 2).into();
    });
    let res = door.site.get(door.page, &ending).await;
    let renewed = door.renewed(&res).expect("renewed");
    assert_eq!(payload_of(&renewed)["exp"], soon);
    let whole = set_cookie(&res, door.cookie).unwrap();
    if let Some((_, age)) = whole.split_once("Max-Age=") {
        let age: i64 = age.split(';').next().unwrap().parse().unwrap();
        assert!((1..=300).contains(&age), "{whole}");
    }

    let over = door.edited(&cookie, |p| {
        p["exp"] = (now() - 1).into();
        p["seen"] = now().into();
    });
    let res = door.site.get(door.page, &over).await;
    let to = door.assert_signed_out(&res);
    assert!(!to.contains("ended") && !to.contains("error"), "{to}");
}

/// A cookie from before the limit works, and gets a stamp.
async fn check_old_cookies_work(door: &Door) {
    let cookie = door.sign_in().await;
    let old = door.edited(&cookie, |p| {
        p.as_object_mut().unwrap().remove("seen");
    });
    let res = door.site.get(door.page, &old).await;
    assert_eq!(res.status(), StatusCode::OK);
    let renewed = door.renewed(&res).expect("stamped");
    assert_eq!(identity_of(&renewed), identity_of(&cookie));
    assert!(payload_of(&renewed)["seen"].is_i64());
}

/// Requests in flight together all pass and any of their cookies works.
async fn check_parallel_requests(door: &Door) {
    let stale = door.quiet_for(&door.sign_in().await, LIMIT_SECS / 2);
    let (a, b, c, d) = tokio::join!(
        door.site.get(door.page, &stale),
        door.site.get(door.page, &stale),
        door.site.get(door.page, &stale),
        door.site.get(door.page, &stale),
    );
    for res in [a, b, c, d] {
        assert_eq!(res.status(), StatusCode::OK);
        let renewed = door.renewed(&res).expect("renewed");
        let res = door.site.get(door.page, &renewed).await;
        assert_eq!(res.status(), StatusCode::OK);
    }
}

/// A script's request counts as activity. After the limit it is refused, but
/// the next page load still says why.
async fn check_scripts(door: &Door) {
    let json = "application/json";
    let cookie = door.sign_in().await;
    let stale = door.quiet_for(&cookie, LIMIT_SECS / 2);
    let res = door
        .site
        .send_as(json, "GET", door.xhr, String::new(), &stale)
        .await;
    assert_eq!(res.status(), StatusCode::OK);
    assert!(door.renewed(&res).is_some(), "typing keeps the session");

    let quiet = door.quiet_for(&cookie, LIMIT_SECS + 1);
    let res = door
        .site
        .send_as(json, "GET", door.xhr, String::new(), &quiet)
        .await;
    door.assert_signed_out(&res);
    assert_eq!(door.session_cookies(&res), 0, "the reason is still to come");
    let res = door.site.get(door.page, &quiet).await;
    let to = door.assert_signed_out(&res);
    assert!(html(door.site.get(&to, "").await).await.contains(REASON));
}

fn change_form(door: &Door, new: &str) -> String {
    format!(
        "current_password={}&new_password={new}&{}={new}&_csrf=t",
        password(),
        door.confirm
    )
}

/// A form on a page left open changes nothing.
async fn check_a_page_left_open(door: &Door) {
    let quiet = door.quiet_for(&door.sign_in().await, LIMIT_SECS);
    let form = change_form(door, "N3w-passw0rd-strong");
    let res = door.site.send("POST", door.page, form, &quiet).await;
    door.assert_signed_out(&res);
    door.assert_cleared(&res);
    // The old password still signs in.
    door.sign_in().await;
}

/// A password change sets one cookie: its own, stamped, with the same end.
async fn check_a_password_change_keeps_its_cookie(door: &Door) {
    let cookie = door.sign_in().await;
    let exp = payload_of(&cookie)["exp"].clone();
    let stale = door.quiet_for(&cookie, LIMIT_SECS / 2);
    let form = change_form(door, "N3w-passw0rd-strong");
    let res = door.site.send("POST", door.page, form, &stale).await;
    assert_eq!(door.session_cookies(&res), 1);
    let rebound = door.renewed(&res).unwrap();
    assert_ne!(identity_of(&rebound), identity_of(&cookie), "a new hash");
    let left = payload_of(&rebound)["exp"].as_i64().unwrap() - exp.as_i64().unwrap();
    assert!(left.abs() <= 2, "{left}");
    assert!(payload_of(&rebound)["seen"].is_i64());
    let res = door.site.get(door.page, &rebound).await;
    assert_eq!(res.status(), StatusCode::OK);
}

/// A renewal that lands after a logout does not bring the session back, and
/// signing out of a quiet page still ends the other sessions.
async fn check_logout_wins(door: &Door) {
    let stale = door.quiet_for(&door.sign_in().await, LIMIT_SECS / 2);
    let res = door.site.get(door.page, &stale).await;
    let late = door.renewed(&res).expect("renewed");
    let form = || "_csrf=t".to_owned();
    let res = door.site.send("POST", door.logout, form(), &stale).await;
    door.assert_cleared(&res);
    let res = door.site.get(door.page, &late).await;
    door.assert_signed_out(&res);

    let phone = door.sign_in().await;
    let quiet = door.quiet_for(&door.sign_in().await, LIMIT_SECS * 2);
    let res = door.site.send("POST", door.logout, form(), &quiet).await;
    door.assert_cleared(&res);
    let res = door.site.get(door.page, &phone).await;
    door.assert_signed_out(&res);
}

/// Nobody writes their own last activity.
async fn check_a_forged_stamp(door: &Door) {
    let cookie = door.sign_in().await;
    let quiet = door.quiet_for(&cookie, LIMIT_SECS);
    let (_, signature) = quiet.split_once('.').unwrap();
    let (fresh, _) = cookie.split_once('.').unwrap();
    let forged = format!("{fresh}.{signature}");
    let res = door.site.get(door.page, &forged).await;
    door.assert_signed_out(&res);
}

macro_rules! idle_checks {
    ($($bare:ident, $tenant:ident => $check:ident;)*) => {$(
        async fn $bare(pool: &Pool) {
            $check(&bare_door(pool).await).await;
        }
        async fn $tenant<DB: TenantDb>(tt: &TwoTenants<DB>) {
            $check(&tenant_door(tt).await).await;
        }
    )*};
}

idle_checks! {
    bare_idle_ends, tenant_idle_ends => check_idle_ends;
    bare_activity_renews, tenant_activity_renews => check_activity_renews;
    bare_lifetime_wins, tenant_lifetime_wins => check_lifetime_wins;
    bare_old_cookies_work, tenant_old_cookies_work => check_old_cookies_work;
    bare_parallel_requests, tenant_parallel_requests => check_parallel_requests;
    bare_scripts, tenant_scripts => check_scripts;
    bare_page_left_open, tenant_page_left_open => check_a_page_left_open;
    bare_password_change, tenant_password_change => check_a_password_change_keeps_its_cookie;
    bare_logout_wins, tenant_logout_wins => check_logout_wins;
    bare_forged_stamp, tenant_forged_stamp => check_a_forged_stamp;
}

/// Off by default and at zero: the cookie holds no stamp and an old one is
/// not read.
async fn check_off(door: &Door) {
    let cookie = door.sign_in().await;
    assert_eq!(payload_of(&cookie).get("seen"), None);
    let quiet = door.quiet_for(&cookie, LIMIT_SECS * 2);
    for cookie in [&cookie, &quiet] {
        let res = door.site.get(door.page, cookie).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(door.renewed(&res), None);
    }
    let link = format!("{}?ended=idle", door.login);
    let page = html(door.site.get(&link, "").await).await;
    assert!(!page.contains("without activity"), "{page}");
}

async fn bare_idle_is_off_by_default(pool: &Pool) {
    let builder = || rustango::admin::Builder::new(pool.clone());
    let zero = std::time::Duration::ZERO;
    for builder in [builder(), builder().idle_timeout(zero)] {
        let admin = admin_user(pool).await;
        check_off(&Door::bare(bare(builder), admin.username)).await;
    }
}

async fn tenant_idle_is_off_by_default<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let zero = RouteConfig::default().with_tenant_idle_timeout(Some(std::time::Duration::ZERO));
    for routes in [RouteConfig::default(), zero] {
        check_off(&Door::tenant(tenant_site(tt, routes).await)).await;
    }
}

/// `next` keeps the query of the page that was asked for.
async fn a_bare_idle_sign_out_keeps_the_query(pool: &Pool) {
    let door = bare_door(pool).await;
    let quiet = door.quiet_for(&door.sign_in().await, LIMIT_SECS);
    let res = door
        .site
        .get("/rustango_admin_users?q=a%26b&page=2", &quiet)
        .await;
    let to = door.assert_signed_out(&res);
    assert!(
        to.ends_with("next=%2Frustango_admin_users%3Fq%3Da%2526b%26page%3D2&ended=idle"),
        "{to}"
    );
}

/// The app's own pages behind `Builder::protect` have the limit too, and a
/// visit there is activity.
async fn protected_pages_have_the_limit(pool: &Pool) {
    let builder = || {
        rustango::admin::Builder::new(pool.clone())
            .idle_timeout(LIMIT)
            .admin_prefix("")
            .with_session_auth(secret())
    };
    let mine = Router::new().route("/", axum::routing::get(|| async { "mine" }));
    let admin = admin_user(pool).await;
    let site = Site {
        app: builder().build().nest("/shop", builder().protect(mine)),
        host: "admin.test".into(),
    };
    let door = Door::bare(site, admin.username);
    let cookie = door.sign_in().await;

    let res = door.site.get("/shop", &cookie).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(door.renewed(&res), None);

    let stale = door.quiet_for(&cookie, LIMIT_SECS / 2);
    let res = door.site.get("/shop", &stale).await;
    assert_eq!(res.status(), StatusCode::OK);
    let renewed = door.renewed(&res).expect("renewed");
    assert_eq!(identity_of(&renewed), identity_of(&cookie));

    let quiet = door.quiet_for(&cookie, LIMIT_SECS);
    let res = door.site.get("/shop?q=1", &quiet).await;
    let to = door.assert_signed_out(&res);
    assert_eq!(to, "/login?next=%2Fshop%3Fq%3D1&ended=idle");
    door.assert_cleared(&res);
}

/// An impersonation has the limit too, and a renewal keeps whose it is.
async fn an_impersonation_goes_idle<DB: TenantDb>(tt: &TwoTenants<DB>) {
    use rustango::tenancy::tenant_console::{encode, PasswordFingerprint, TenantSessionPayload};
    let door = tenant_door(tt).await;
    let (_, op) = console_site(tt, DocsLink::default()).await;
    let session = TenantSessionPayload::impersonation(
        op.id.get().copied().unwrap(),
        &tt.tenant_slug(Side::A),
        3600,
        PasswordFingerprint::of(&secret(), &op.password_hash),
        "an-impersonation",
    );
    let cookie = format!("{TENANT_COOKIE}={}", encode(&secret(), &session));
    let stale = door.quiet_for(&cookie, LIMIT_SECS / 2);
    let res = door.site.get("/admin", &stale).await;
    assert_eq!(res.status(), StatusCode::OK);
    let renewed = door.renewed(&res).expect("renewed");
    assert_eq!(identity_of(&renewed), identity_of(&cookie));

    let quiet = door.quiet_for(&cookie, LIMIT_SECS);
    let res = door.site.get("/admin", &quiet).await;
    door.assert_signed_out(&res);
}

/// A tenant's renewed cookie is that tenant's alone.
async fn a_renewed_cookie_stays_in_its_tenant<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let mut door = tenant_door(tt).await;
    let stale = door.quiet_for(&door.sign_in().await, LIMIT_SECS / 2);
    let res = door.site.get(door.page, &stale).await;
    let renewed = door.renewed(&res).expect("renewed");
    door.site.host = tt.host(Side::B).to_owned();
    let res = door.site.get(door.page, &renewed).await;
    door.assert_signed_out(&res);
    assert_eq!(door.session_cookies(&res), 0);
}

/// A tenant on a path prefix gets its cookie renewed, and deleted, on that path.
async fn a_prefixed_tenant_keeps_its_cookie_path<DB: TenantDb>(tt: &TwoTenants<DB>) {
    use rustango::tenancy::PathPrefixResolver;
    let prefix = format!("/{}", tt.slug(Side::B));
    let mut org = tt.org(Side::B).clone();
    org.path_prefix = Some(prefix.clone());
    org.save(&tt.registry()).await.expect("prefix B");
    rustango::tenancy::invalidate_org_cache();

    let routes = RouteConfig::default().with_tenant_idle_timeout(Some(LIMIT));
    let mut door = tenant_door(tt).await;
    door.site = Site {
        app: TenantAdminBuilder::new(
            Arc::clone(tt.pools()),
            tt.registry_url(),
            ChainResolver::new().push(PathPrefixResolver),
        )
        .routes(routes)
        .with_session(secret())
        .build(),
        host: "localhost".to_owned(),
    };
    let page = format!("{prefix}/admin");
    let login = format!("{prefix}/login");
    let cookie = door.site.login(&login, "alice", TENANT_COOKIE).await;
    let path = format!("Path={prefix};");

    let stale = door.quiet_for(&cookie, LIMIT_SECS / 2);
    let res = door.site.get(&page, &stale).await;
    assert_eq!(res.status(), StatusCode::OK);
    let whole = set_cookie(&res, TENANT_COOKIE).expect("renewed");
    assert!(whole.contains(&path), "{whole}");

    let quiet = door.quiet_for(&cookie, LIMIT_SECS);
    let res = door.site.get(&page, &quiet).await;
    door.assert_cleared(&res);
    let whole = set_cookie(&res, TENANT_COOKIE).unwrap();
    assert!(whole.contains(&path), "{whole}");
    let to = res.headers()[header::LOCATION].to_str().unwrap().to_owned();
    assert!(to.starts_with(&format!("{login}?next=")), "{to}");
    assert!(html(door.site.get(&to, "").await).await.contains(REASON));
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        the_bare_admin_links_the_docs_after_sign_in,
        an_open_admin_has_no_docs_link,
        bare_idle_ends,
        bare_activity_renews,
        bare_lifetime_wins,
        bare_old_cookies_work,
        bare_parallel_requests,
        bare_scripts,
        bare_page_left_open,
        bare_password_change,
        bare_logout_wins,
        bare_forged_stamp,
        bare_idle_is_off_by_default,
        a_bare_idle_sign_out_keeps_the_query,
        protected_pages_have_the_limit,
    ],
}

rustango::two_tenants_test! {
    scenarios: [
        the_tenant_admin_links_the_docs_after_sign_in,
        the_operator_console_links_the_docs_after_sign_in,
        tenant_idle_ends,
        tenant_activity_renews,
        tenant_lifetime_wins,
        tenant_old_cookies_work,
        tenant_parallel_requests,
        tenant_scripts,
        tenant_page_left_open,
        tenant_password_change,
        tenant_logout_wins,
        tenant_forged_stamp,
        tenant_idle_is_off_by_default,
        an_impersonation_goes_idle,
        a_renewed_cookie_stays_in_its_tenant,
        a_prefixed_tenant_keeps_its_cookie_path,
    ],
}
