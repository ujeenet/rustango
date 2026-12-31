//! Two-factor sign-in for tenant users, on every backend (and PG schema
//! mode): enrolment, the code step after the password, the JWT login's
//! `totp_code`, and HTTP Basic, which cannot carry a code.

#![cfg(all(feature = "tenancy", feature = "totp", feature = "testkit"))]

#[path = "support/refuse_updates.rs"]
mod refuse_updates;
#[allow(dead_code)]
#[path = "../src/testkit/secrets.rs"]
mod secrets;

use std::sync::Arc;
use std::time::SystemTime;
use tokio::sync::Mutex;

use axum::body::{to_bytes, Body};
use axum::http::{header, Request, StatusCode};
use axum::Router;
use rustango::auth::login_throttle::ClientIp;
use rustango::auth::totp::{generate_at, TotpConfig, TotpSecret};
use rustango::auth::user::User;
use rustango::sql::{sqlx, Pool};
use rustango::tenancy::auth_backends::{AuthBackend, ModelBackend};
use rustango::tenancy::auth_routes::{Config, JwtAuth};
use rustango::tenancy::extractors::TenantContext;
use rustango::tenancy::session::SessionSecret;
use rustango::tenancy::{
    admin::TenantAdminBuilder, authenticate_user, routes::RouteConfig, tenant_console,
    Authenticated, ChainResolver, SubdomainResolver, TenantDb,
};
use rustango::testkit::two_tenants::{Side, TwoTenants};
use rustango::tri_dialect_test;
use tower::ServiceExt;

const KEY: &str = "tenant-totp-tri-secret-key-0123456789";
const SECRET: &[u8] = b"tenant-totp-tri-session-secret-32";
const PENDING: &str = "rustango_tenant_totp";

/// The login throttle is process-global.
static SUITE: Mutex<()> = Mutex::const_new(());

async fn setup(_pool: &Pool) {
    std::env::set_var("RUSTANGO_SECRET_KEY", KEY);
}

fn unique(prefix: &str) -> String {
    let n = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("{prefix}{n}")
}

/// A tenant on its host, with its neighbour for cross-tenant checks.
struct Site {
    db: Pool,
    /// May change the tenant's tables.
    ddl: Pool,
    other_db: Pool,
    host: String,
    other_host: String,
    slug: rustango::core::tenant::TenantSlug,
    admin: Router,
    /// The whole server, with a router of the app's own in front.
    server: Router,
    jwt: Router,
    _tt: Arc<dyn std::any::Any + Send + Sync>,
}

async fn sites(pool: &Pool) -> Vec<Site> {
    match pool {
        #[cfg(feature = "postgres")]
        Pool::Postgres(_) => {
            let mut out = Vec::new();
            if let Some(tt) = TwoTenants::<sqlx::Postgres>::database("tenant_totp_tri")
                .await
                .expect("two tenants")
            {
                out.push(site(tt).await);
            }
            match TwoTenants::<sqlx::Postgres>::schema("tenant_totp_tri")
                .await
                .expect("schema tenants")
            {
                Some(tt) => out.push(site(tt).await),
                None => eprintln!("tenant_totp_tri: no hstore, schema mode skipped"),
            }
            out
        }
        #[cfg(feature = "mysql")]
        Pool::Mysql(_) => vec![
            site(
                TwoTenants::<sqlx::MySql>::database("tenant_totp_tri")
                    .await
                    .expect("two tenants")
                    .expect("configured"),
            )
            .await,
        ],
        #[cfg(feature = "sqlite")]
        Pool::Sqlite(_) => vec![
            site(
                TwoTenants::<sqlx::Sqlite>::database("tenant_totp_tri")
                    .await
                    .expect("two tenants")
                    .expect("configured"),
            )
            .await,
        ],
        #[allow(unreachable_patterns)]
        _ => unreachable!("unknown backend"),
    }
}

fn resolver() -> ChainResolver {
    ChainResolver::new().push(SubdomainResolver::new("localhost"))
}

async fn site<DB: TenantDb>(tt: TwoTenants<DB>) -> Site {
    let db = tt.pool(Side::A).await.expect("tenant pool");
    let ddl = tt
        .pools()
        .ddl_pool(tt.org(Side::A))
        .await
        .expect("ddl pool");
    let other_db = tt.pool(Side::B).await.expect("tenant pool");
    let admin = TenantAdminBuilder::new(tt.pools().clone(), tt.registry_url(), resolver())
        .routes(RouteConfig::legacy())
        .with_session(SessionSecret::from_bytes(SECRET.to_vec()))
        .build();
    let ctx = Arc::new(TenantContext::<DB>::new(
        tt.pools().clone(),
        resolver(),
        SessionSecret::from_bytes(SECRET.to_vec()),
        SessionSecret::from_bytes(SECRET.to_vec()),
    ));
    let jwt = JwtAuth::new(Config::default().with_session_secret(Some(SECRET.to_vec())))
        .router()
        .layer(axum::middleware::from_fn(
            move |mut req: Request<Body>, next: axum::middleware::Next| {
                let ctx = ctx.clone();
                async move {
                    req.extensions_mut().insert(ctx);
                    next.run(req).await
                }
            },
        ));
    let registry = DB::connect_registry(tt.registry_url())
        .await
        .expect("registry");
    let app = Router::new()
        .route("/about", axum::routing::get(|| async { "about" }))
        .fallback(|| async { (StatusCode::NOT_FOUND, "the app has no such page") });
    let server = rustango::server::Builder::from_pool(registry, tt.registry_url(), "localhost")
        .routes(RouteConfig::legacy())
        // The fixture's own key set the schema roles' passwords.
        .tenant_pools(
            rustango::tenancy::TenantPoolsConfig::default().with_schema_tenant_roles(false),
        )
        .api(app)
        .into_router()
        .await
        .expect("server");
    Site {
        db,
        ddl,
        other_db,
        host: tt.host(Side::A).to_owned(),
        other_host: tt.host(Side::B).to_owned(),
        slug: tt.tenant_slug(Side::A),
        admin,
        server,
        jwt,
        _tt: Arc::new(tt),
    }
}

struct Reply {
    status: StatusCode,
    location: String,
    session: Option<String>,
    pending: Option<String>,
    retry_after: bool,
    allow: String,
    body: String,
}

/// `name=value` of the `name` cookie the response sets, unless it clears it.
fn set_cookie(res: &axum::response::Response, name: &str) -> Option<String> {
    res.headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .filter(|v| v.starts_with(&format!("{name}=")))
        .map(|v| v.split(';').next().unwrap().to_owned())
        .find(|v| v.len() > name.len() + 1)
}

impl Site {
    async fn send(
        &self,
        host: &str,
        method: &str,
        path: &str,
        body: String,
        cookie: &str,
    ) -> Reply {
        let res = self
            .admin
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .header(header::HOST, host)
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
        let session = set_cookie(&res, tenant_console::COOKIE_NAME);
        let pending = set_cookie(&res, PENDING);
        let retry_after = res.headers().contains_key(header::RETRY_AFTER);
        let allow = res
            .headers()
            .get(header::ALLOW)
            .map(|v| v.to_str().unwrap().to_owned())
            .unwrap_or_default();
        let bytes = to_bytes(res.into_body(), 1 << 20).await.unwrap();
        Reply {
            status,
            allow,
            location,
            session,
            pending,
            retry_after,
            body: String::from_utf8_lossy(&bytes).into_owned(),
        }
    }

    async fn login(&self, user: &User) -> Reply {
        self.login_on(&self.host, user).await
    }

    async fn login_on(&self, host: &str, user: &User) -> Reply {
        let form = format!(
            "username={}&password={pw_tenant_totp_tri_pw}&_csrf=t&next=%2F__admin%2F",
            user.username,
            pw_tenant_totp_tri_pw = secrets::password("tenant-totp-tri-pw")
        );
        self.send(host, "POST", "/__login", form, "").await
    }

    async fn code(&self, host: &str, pending: &str, code: &str) -> Reply {
        self.send(
            host,
            "POST",
            "/__login/totp",
            format!("totp_code={code}&_csrf=t"),
            pending,
        )
        .await
    }

    async fn user(&self) -> User {
        let mut user = rustango::testkit::user();
        user.username = unique("u");
        user.is_superuser = true;
        user.password_hash =
            rustango::auth::passwords::hash(&secrets::password("tenant-totp-tri-pw")).unwrap();
        user.insert(&self.db).await.expect("seed user");
        user
    }

    /// Sign in, set up a device on the account page and confirm it: the
    /// secret and the re-issued session. The session from before is dead.
    async fn enrol(&self, user: &User) -> (TotpSecret, String) {
        self.enrol_on(&self.host, user).await
    }

    async fn enrol_on(&self, host: &str, user: &User) -> (TotpSecret, String) {
        let before = self
            .login_on(host, user)
            .await
            .session
            .expect("a session before enrolment");
        let page = self
            .send(host, "GET", "/__account/totp", String::new(), &before)
            .await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        let key = page
            .body
            .split("<p class=\"key\"><code>")
            .nth(1)
            .and_then(|r| r.split("</code>").next())
            .expect("a setup key on the page");
        let secret = TotpSecret::from_base32(key).expect("base32");
        let done = self
            .send(
                host,
                "POST",
                "/__account/totp",
                format!("totp_code={}&_csrf=t", code(&secret, 0)),
                &before,
            )
            .await;
        assert!(
            done.location.starts_with("/__account/totp"),
            "{}",
            done.location
        );
        let after = done.session.expect("the enrolling session is re-issued");
        assert_eq!(
            self.send(host, "GET", "/__admin/", String::new(), &before)
                .await
                .status,
            StatusCode::SEE_OTHER,
            "a session from before the factor outlived it"
        );
        assert_eq!(
            self.send(host, "GET", "/__admin/", String::new(), &after)
                .await
                .status,
            StatusCode::OK
        );
        (secret, after)
    }

    /// `totp_failed` audit rows on `user` in the tenant's database.
    async fn failed_code_rows(&self, user: &User) -> usize {
        use rustango::sql::FetcherPool as _;
        rustango::orm::audit::AuditLog::objects()
            .filter("entity_pk", user.id.get().unwrap().to_string())
            .fetch(&self.db)
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.changes["action"] == "totp_failed")
            .count()
    }

    async fn jwt_login(&self, user: &User, code: Option<&str>) -> (StatusCode, serde_json::Value) {
        let mut body = serde_json::json!({"username": user.username, "password": &secrets::password("tenant-totp-tri-pw")});
        if let Some(c) = code {
            body["totp_code"] = c.into();
        }
        let res = self
            .jwt
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/auth/login")
                    .header(header::HOST, &self.host)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = res.status();
        let bytes = to_bytes(res.into_body(), 1 << 20).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }
}

/// The code `steps` time steps from now; each sign-in needs a later step.
fn code(secret: &TotpSecret, steps: u64) -> String {
    let now = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    generate_at(secret, now + steps * 30, TotpConfig::default())
}

/// A password sign-in of an enrolled user gets only the pending cookie; the
/// code mints the session; the same code again is refused.
async fn the_password_sign_in_asks_for_the_code(pool: &Pool) {
    let _g = SUITE.lock().await;
    for site in sites(pool).await {
        let user = site.user().await;
        let (secret, _) = site.enrol(&user).await;
        let first = site.login(&user).await;
        assert_eq!(first.session, None, "a session without the code");
        assert_eq!(first.location, "/__login/totp");
        let pending = first.pending.expect("a pending cookie");
        // It opens no page.
        let page = site
            .send(&site.host, "GET", "/__admin/", String::new(), &pending)
            .await;
        assert_eq!(page.status, StatusCode::SEE_OTHER);
        let form = site
            .send(&site.host, "GET", "/__login/totp", String::new(), &pending)
            .await;
        assert_eq!(form.status, StatusCode::OK);
        assert!(form.body.contains("totp_code"), "{}", form.body);

        let wrong = site.code(&site.host, &pending, "000000").await;
        assert_eq!(wrong.session, None);
        assert_eq!(site.failed_code_rows(&user).await, 1, "the wrong code");
        site.code(&site.host, &pending, "").await;
        assert_eq!(site.failed_code_rows(&user).await, 1, "no code is no guess");
        let right = code(&secret, 1);
        let ok = site.code(&site.host, &pending, &right).await;
        assert_eq!(ok.location, "/__admin/");
        assert!(ok.session.is_some(), "no session after the right code");

        // The same code on a new sign-in: used once already.
        let again = site.login(&user).await.pending.expect("pending");
        assert_eq!(site.code(&site.host, &again, &right).await.session, None);
    }
}

/// A weak hash is upgraded once the code passes, never by the password alone:
/// the new hash ends the user's other sessions.
async fn a_code_sign_in_upgrades_a_weak_hash(pool: &Pool) {
    use rustango::auth::passwords::needs_rehash;
    use rustango::sql::FetcherPool as _;
    // argon2id m=8,t=1,p=1 of "pw-weak-hash".
    const WEAK: &str = "$argon2id$v=19$m=8,t=1,p=1$c2FsdHNhbHRzYWx0c2FsdA$Tk2Yd9kayx5c9Zj6ox/S6WGhYHdSHI6LCO1srlux3Ns";
    let _g = SUITE.lock().await;
    for site in sites(pool).await {
        let user = site.user().await;
        let (secret, _) = site.enrol(&user).await;
        let id = *user.id.get().unwrap();
        let mut weak = User::objects()
            .filter("id", id)
            .fetch(&site.db)
            .await
            .unwrap()
            .remove(0);
        weak.password_hash = WEAK.into();
        weak.save(&site.db).await.unwrap();
        let stored = || async {
            let rows = User::objects().filter("id", id).fetch(&site.db).await;
            rows.unwrap().remove(0).password_hash
        };
        let form = format!(
            "username={}&password=pw-weak-hash&_csrf=t&next=%2F__admin%2F",
            user.username
        );
        let first = site.send(&site.host, "POST", "/__login", form, "").await;
        let pending = first.pending.expect("a pending cookie");
        assert_eq!(stored().await, WEAK, "the password alone wrote the hash");
        let ok = site.code(&site.host, &pending, &code(&secret, 1)).await;
        let session = ok.session.expect("the code signs in");
        assert!(
            !needs_rehash(&stored().await),
            "the weak hash is still stored"
        );
        let page = site
            .send(&site.host, "GET", "/__admin/", String::new(), &session)
            .await;
        assert_eq!(page.status, StatusCode::OK, "the session fits the new hash");
    }
}

/// The same in a server whose app has its own router: turn it on and off,
/// then sign in with a code. The app still answers every other address.
async fn the_pages_answer_in_front_of_an_app_router(pool: &Pool) {
    let _g = SUITE.lock().await;
    for mut site in sites(pool).await {
        site.admin = site.server.clone();
        let user = site.user().await;
        let (secret, session) = site.enrol(&user).await;
        let anon = site
            .send(&site.host, "GET", "/__account/totp", String::new(), "")
            .await;
        assert!(anon.location.starts_with("/__login"), "{}", anon.location);
        let off = site
            .send(
                &site.host,
                "POST",
                "/__account/totp/disable",
                format!("totp_code={}&_csrf=t", code(&secret, 1)),
                &session,
            )
            .await;
        assert_eq!(off.status, StatusCode::SEE_OTHER, "{}", off.body);
        assert!(
            site.login(&user).await.session.is_some(),
            "still asked for a code"
        );

        let (secret, _) = site.enrol(&user).await;
        let first = site.login(&user).await;
        assert_eq!(first.location, "/__login/totp");
        let pending = first.pending.expect("a pending cookie");
        let form = site
            .send(&site.host, "GET", "/__login/totp", String::new(), &pending)
            .await;
        assert_eq!(form.status, StatusCode::OK, "{}", form.body);
        let done = site.code(&site.host, &pending, &code(&secret, 1)).await;
        assert!(done.session.is_some(), "no session after the code");

        for (path, body) in [
            ("/about", "about"),
            ("/__account", "the app has no such page"),
        ] {
            let page = site.send(&site.host, "GET", path, String::new(), "").await;
            assert_eq!(page.body, body, "{path}");
        }
    }
}

/// Tenant A's pending cookie opens nothing at tenant B, even for B's user
/// with the same id and password, and B's right code.
async fn a_pending_cookie_stays_on_its_tenant(pool: &Pool) {
    let _g = SUITE.lock().await;
    for site in sites(pool).await {
        let user = site.user().await;
        site.enrol(&user).await;
        let mut twin = user.clone();
        twin.insert(&site.other_db).await.expect("seed B's user");
        assert_eq!(twin.id.get(), user.id.get(), "B's user takes A's id");
        let (b_secret, _) = site.enrol_on(&site.other_host, &twin).await;
        let pending = site.login(&user).await.pending.expect("pending");
        let at_b = site
            .code(&site.other_host, &pending, &code(&b_secret, 1))
            .await;
        assert_eq!(at_b.session, None, "A's pending step signed in at B");
        assert!(at_b.location.starts_with("/__login"), "{}", at_b.location);
    }
}

/// A device reset, or a logout everywhere, while the code is pending ends
/// the step: the right code then mints nothing.
async fn the_code_step_rechecks_what_a_mint_checks(pool: &Pool) {
    let _g = SUITE.lock().await;
    for site in sites(pool).await {
        let user = site.user().await;
        let (secret, _) = site.enrol(&user).await;
        let pending = site.login(&user).await.pending.expect("pending");
        assert_eq!(
            rustango::tenancy::reset_user_totp(&site.db, &user)
                .await
                .unwrap(),
            1
        );
        let after_reset = site.code(&site.host, &pending, &code(&secret, 1)).await;
        assert_eq!(after_reset.session, None, "a reset device still signed in");

        // Device kept, sessions ended: the pending step dates from before.
        let user = site.user().await;
        let (secret, session) = site.enrol(&user).await;
        let pending = site.login(&user).await.pending.expect("pending");
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        let out = site
            .send(&site.host, "POST", "/__logout", "_csrf=t".into(), &session)
            .await;
        assert_eq!(out.status, StatusCode::SEE_OTHER);
        let after_logout = site.code(&site.host, &pending, &code(&secret, 1)).await;
        assert_eq!(
            after_logout.session, None,
            "a logout did not end the pending step"
        );
    }
}

/// A form page reads at most 64 KiB, before any sign-in.
async fn a_huge_form_is_refused(pool: &Pool) {
    let _g = SUITE.lock().await;
    for site in sites(pool).await {
        let huge = format!("username=a&_csrf=t&password={}", "x".repeat(70 * 1024));
        for path in ["/__login", "/__login/totp"] {
            let reply = site.send(&site.host, "POST", path, huge.clone(), "").await;
            assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE, "{path}");
        }
    }
}

/// A page answers HEAD as GET, and a wrong method learns the right ones.
async fn a_page_names_its_methods(pool: &Pool) {
    let _g = SUITE.lock().await;
    for site in sites(pool).await {
        let send = |method: &'static str, path: &'static str| {
            site.send(&site.host, method, path, String::new(), "")
        };
        let head = send("HEAD", "/__login").await;
        assert_eq!(head.status, StatusCode::OK);
        let put = send("PUT", "/__login").await;
        assert_eq!(put.status, StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(put.allow, "GET,HEAD,POST");
        let put = send("PUT", "/__login/totp").await;
        assert_eq!(put.status, StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(put.allow, "GET,HEAD,POST");
    }
}

/// The JWT login of an enrolled user needs `totp_code`.
async fn the_jwt_login_needs_the_code(pool: &Pool) {
    let _g = SUITE.lock().await;
    for site in sites(pool).await {
        let user = site.user().await;
        let (status, _) = site.jwt_login(&user, None).await;
        assert_eq!(status, StatusCode::OK, "no device: the password is enough");
        let (secret, _) = site.enrol(&user).await;
        let (status, body) = site.jwt_login(&user, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"], "totp_required");
        let (status, body) = site.jwt_login(&user, Some("000000")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"], "totp_invalid");
        assert_eq!(site.failed_code_rows(&user).await, 1);
        let (status, body) = site.jwt_login(&user, Some(&code(&secret, 1))).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body["access"].is_string());
    }
}

/// Basic carries no code: an enrolled user's password alone is refused there.
async fn basic_auth_refuses_an_enrolled_user(pool: &Pool) {
    use base64::Engine as _;
    let _g = SUITE.lock().await;
    for site in sites(pool).await {
        let user = site.user().await;
        let basic = |site: &Site| {
            let creds = base64::engine::general_purpose::STANDARD.encode(format!(
                "{}:{pw_tenant_totp_tri_pw}",
                user.username,
                pw_tenant_totp_tri_pw = secrets::password("tenant-totp-tri-pw")
            ));
            Request::builder()
                .header(header::AUTHORIZATION, format!("Basic {creds}"))
                .extension(site.slug.clone())
                .body(())
                .unwrap()
                .into_parts()
                .0
        };
        let before = ModelBackend.authenticate(&basic(&site), &site.db).await;
        assert!(matches!(before, Ok(Some(_))), "{before:?}");
        site.enrol(&user).await;
        let after = ModelBackend.authenticate(&basic(&site), &site.db).await;
        assert!(
            matches!(after, Ok(None)),
            "Basic passed an enrolled user: {after:?}"
        );
    }
}

/// Wrong codes on the form, the JWT login and `CodeOwed::verify` count
/// against one lock.
async fn the_form_and_jwt_share_the_code_lock(pool: &Pool) {
    let _g = SUITE.lock().await;
    for site in sites(pool).await {
        let user = site.user().await;
        let (secret, _) = site.enrol(&user).await;
        let pending = site.login(&user).await.pending.expect("pending");
        for _ in 0..2 {
            assert_eq!(
                site.code(&site.host, &pending, "000000").await.session,
                None
            );
        }
        let Some(Authenticated::NeedsCode(owed)) = authenticate_user(
            &site.db,
            &site.slug,
            &user.username,
            &secrets::password("tenant-totp-tri-pw"),
        )
        .await
        .unwrap() else {
            panic!("an enrolled user owes a code");
        };
        let wrong = owed
            .verify(&site.db, &ClientIp::default(), "000000")
            .await
            .unwrap();
        assert!(wrong.is_none());
        assert_eq!(
            site.failed_code_rows(&user).await,
            3,
            "a code `verify` refused is not on the trail"
        );
        for _ in 0..2 {
            assert_eq!(
                site.jwt_login(&user, Some("000000")).await.0,
                StatusCode::UNAUTHORIZED
            );
        }
        let (status, _) = site.jwt_login(&user, Some(&code(&secret, 1))).await;
        assert_eq!(
            status,
            StatusCode::TOO_MANY_REQUESTS,
            "five wrong codes did not lock"
        );
    }
}

/// `authenticate_user` hands back an enrolled user only for a right code.
async fn authenticate_user_owes_the_code(pool: &Pool) {
    let _g = SUITE.lock().await;
    for site in sites(pool).await {
        let user = site.user().await;
        let plain = authenticate_user(
            &site.db,
            &site.slug,
            &user.username,
            &secrets::password("tenant-totp-tri-pw"),
        )
        .await
        .expect("authenticate");
        assert!(matches!(plain, Some(Authenticated::Done(_))), "{plain:?}");

        let (secret, _) = site.enrol(&user).await;
        let owed = || async {
            match authenticate_user(
                &site.db,
                &site.slug,
                &user.username,
                &secrets::password("tenant-totp-tri-pw"),
            )
            .await
            .expect("authenticate")
            {
                Some(Authenticated::NeedsCode(owed)) => owed,
                other => panic!("an enrolled user passed on the password: {other:?}"),
            }
        };
        let wrong = owed()
            .await
            .verify(&site.db, &ClientIp::default(), "000000")
            .await
            .unwrap();
        assert!(wrong.is_none(), "a wrong code passed");
        let right = code(&secret, 1);
        let ok = owed()
            .await
            .verify(&site.db, &ClientIp::default(), &right)
            .await
            .unwrap();
        assert_eq!(
            ok.map(|v| v.id.get().copied()),
            Some(user.id.get().copied())
        );
        let again = owed()
            .await
            .verify(&site.db, &ClientIp::default(), &right)
            .await
            .unwrap();
        assert!(again.is_none(), "a code passed twice");
    }
}

/// A database that cannot check the code says "try again" on every page and
/// the JWT login: no lock, and the code still works afterwards.
async fn a_failing_database_does_not_judge_the_code(pool: &Pool) {
    const TABLE: &str = "rustango_user_totp";
    let _g = SUITE.lock().await;
    for site in sites(pool).await {
        let user = site.user().await;
        let (secret, session) = site.enrol(&user).await;
        let pending = site.login(&user).await.pending.expect("pending");
        let right = code(&secret, 1);
        refuse_updates::refuse_updates(&site.ddl, TABLE, true).await;
        // More tries than the five that lock an account.
        for _ in 0..4 {
            let form = site.code(&site.host, &pending, &right).await;
            assert_eq!(form.status, StatusCode::SERVICE_UNAVAILABLE);
            assert!(form.retry_after && form.session.is_none());
            let (status, _) = site.jwt_login(&user, Some(&right)).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        }
        let off = site
            .send(
                &site.host,
                "POST",
                "/__account/totp/disable",
                format!("totp_code={right}&_csrf=t"),
                &session,
            )
            .await;
        assert_eq!(off.status, StatusCode::SERVICE_UNAVAILABLE, "{}", off.body);
        refuse_updates::refuse_updates(&site.ddl, TABLE, false).await;
        let ok = site.code(&site.host, &pending, &right).await;
        assert!(ok.session.is_some(), "{} {}", ok.status, ok.body);
    }
}

impl Site {
    /// `path` with no CSRF token, as a form left open too long sends it.
    async fn stale_form(&self, path: &str, form: String, cookie: &str) -> Reply {
        let req = Request::builder()
            .method("POST")
            .uri(path)
            .header(header::HOST, &self.host)
            .header(header::COOKIE, cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(form))
            .unwrap();
        let res = self.admin.clone().oneshot(req).await.unwrap();
        let to = res.headers().get(header::LOCATION);
        Reply {
            status: res.status(),
            location: to.map_or("", |v| v.to_str().unwrap()).to_owned(),
            session: set_cookie(&res, tenant_console::COOKIE_NAME),
            pending: set_cookie(&res, PENDING),
            retry_after: false,
            allow: String::new(),
            body: String::new(),
        }
    }
}

const STALE: &str = "Your session expired or the form was invalid. Please try again.";

/// A form whose CSRF token is gone comes back with a message and its `next`,
/// not as a bare 403, on the password and the code step.
async fn an_expired_form_is_shown_again(pool: &Pool) {
    let _g = SUITE.lock().await;
    for site in sites(pool).await {
        let user = site.user().await;
        let password = secrets::password("tenant-totp-tri-pw");
        let form = format!(
            "username={}&password={password}&next=%2F__admin%2Fposts",
            user.username
        );
        let sent = site.stale_form("/__login", form, "").await;
        assert_eq!((sent.status, sent.session), (StatusCode::SEE_OTHER, None));
        let page = site
            .send(&site.host, "GET", &sent.location, String::new(), "")
            .await;
        assert_eq!(page.status, StatusCode::OK);
        assert!(page.body.contains(STALE), "{}", page.body);
        assert!(page.body.contains("<form"), "{}", page.body);
        let next = "name=\"next\" value=\"/__admin/posts\"";
        assert!(page.body.contains(next), "lost its next: {}", page.body);

        site.enrol(&user).await;
        let pending = site.login(&user).await.pending.expect("pending");
        let sent = site
            .stale_form("/__login/totp", "totp_code=123456".into(), &pending)
            .await;
        assert_eq!((sent.status, sent.session), (StatusCode::SEE_OTHER, None));
        assert!(sent.pending.is_none(), "the password step was thrown away");
        let page = site
            .send(&site.host, "GET", &sent.location, String::new(), &pending)
            .await;
        assert!(page.body.contains(STALE), "{}", page.body);
        assert!(page.body.contains("name=\"totp_code\""), "{}", page.body);
        assert_eq!(site.failed_code_rows(&user).await, 0);
    }
}

/// All tenants share one signing key: a message is bound to its tenant.
async fn a_message_shows_only_on_the_tenant_that_signed_it(pool: &Pool) {
    let _g = SUITE.lock().await;
    for site in sites(pool).await {
        let form = format!("username={}&password=wrong&_csrf=t", unique("nobody"));
        let sent = site.send(&site.host, "POST", "/__login", form, "").await;
        for (host, shown) in [(&site.host, true), (&site.other_host, false)] {
            let page = site
                .send(host, "GET", &sent.location, String::new(), "")
                .await;
            assert_eq!(page.status, StatusCode::OK);
            let has = page.body.contains("Invalid credentials");
            assert_eq!(has, shown, "{host}: {}", page.body);
        }
    }
}

/// The page's query survives the sign-in; a POST has no page to come back to.
async fn a_sign_in_comes_back_to_the_page_asked_for(pool: &Pool) {
    let _g = SUITE.lock().await;
    for site in sites(pool).await {
        let page = "/__admin/posts?page=2";
        let asked = site.send(&site.host, "GET", page, String::new(), "").await;
        let want = "/__login?next=%2F__admin%2Fposts%3Fpage%3D2";
        assert_eq!(asked.location, want);
        let path = "/__admin/posts/1/delete";
        let sent = site.send(&site.host, "POST", path, String::new(), "").await;
        assert_eq!(sent.location, "/__login");
    }
}

/// A login signal names the route the client called, not a typed-in one.
async fn a_jwt_login_signals_its_own_path(pool: &Pool) {
    static PATHS: Mutex<Vec<(String, Option<String>)>> = Mutex::const_new(Vec::new());
    let _g = SUITE.lock().await;
    rustango::orm::signals::auth::connect_user_logged_in(|ctx| async move {
        PATHS.lock().await.push((ctx.username, ctx.request.path));
    });
    for site in sites(pool).await {
        let user = site.user().await;
        let (status, _) = site.jwt_login(&user, None).await;
        assert_eq!(status, StatusCode::OK);
        let seen = PATHS.lock().await;
        let path = seen.iter().find(|(name, _)| *name == user.username);
        let path = path.and_then(|(_, p)| p.as_deref());
        assert_eq!(path, Some("/api/auth/login"));
    }
}

/// Every 401 of the JWT routes carries a challenge.
async fn a_refused_token_names_its_scheme(pool: &Pool) {
    let _g = SUITE.lock().await;
    for site in sites(pool).await {
        let login = r#"{"username":"nobody","password":"wrong"}"#;
        for (path, body) in [("login", login), ("refresh", r#"{"refresh":"x"}"#)] {
            let req = Request::builder()
                .method("POST")
                .uri(format!("/api/auth/{path}"))
                .header(header::HOST, &site.host)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .unwrap();
            let res = site.jwt.clone().oneshot(req).await.unwrap();
            assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "{path}");
            let scheme = res.headers().get(header::WWW_AUTHENTICATE);
            assert_eq!(
                scheme.map(|v| v.to_str().unwrap()),
                Some("Bearer"),
                "{path}"
            );
        }
    }
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        authenticate_user_owes_the_code,
        the_password_sign_in_asks_for_the_code,
        a_code_sign_in_upgrades_a_weak_hash,
        the_pages_answer_in_front_of_an_app_router,
        a_pending_cookie_stays_on_its_tenant,
        the_code_step_rechecks_what_a_mint_checks,
        the_jwt_login_needs_the_code,
        a_huge_form_is_refused,
        a_page_names_its_methods,
        basic_auth_refuses_an_enrolled_user,
        the_form_and_jwt_share_the_code_lock,
        a_failing_database_does_not_judge_the_code,
        an_expired_form_is_shown_again,
        a_message_shows_only_on_the_tenant_that_signed_it,
        a_sign_in_comes_back_to_the_page_asked_for,
        a_refused_token_names_its_scheme,
        a_jwt_login_signals_its_own_path,
    ],
}
