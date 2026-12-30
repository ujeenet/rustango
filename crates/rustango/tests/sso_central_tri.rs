//! Shared SSO through one central callback host: a tenant begins, the
//! central host runs the IdP round trip, and the tenant's handoff finishes
//! the sign-in. On two tenants, database mode on every backend and schema
//! mode on PostgreSQL, with a stub OIDC identity provider.

#![cfg(all(feature = "tenancy", feature = "sso", feature = "testkit"))]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, Response, StatusCode};
use axum::response::IntoResponse as _;
use axum::Router;
use rustango::auth::sso::policy::LoginPage;
use rustango::auth::sso::SsoProvider;
use rustango::sql::Pool;
use rustango::tenancy::auth_routes::{Config as JwtConfig, JwtAuth};
use rustango::tenancy::extractors::TenantContext;
use rustango::tenancy::member_auth::{member_sso_router, MemberAuthConfig, OnSignIn, SsoSignIn};
use rustango::tenancy::org_host::{add_host, HostError};
use rustango::tenancy::session::SessionSecret;
use rustango::tenancy::sso::SharedSsoProvider;
use rustango::tenancy::sso_handoff::BROWSER_COOKIE;
use rustango::tenancy::{ChainResolver, PathPrefixResolver, SubdomainResolver, TenantDb};
use rustango::testkit::two_tenants::{Side, TwoTenants};
use tower::ServiceExt as _;

#[path = "support/oidc_idp.rs"]
mod oidc_idp;

use oidc_idp::Idp;

const CENTRAL: &str = "sso.localhost";
const SECRET: &[u8] = b"sso-central-tri-session-secret-32";

/// The tenant routes and the central host's routes, on the fixture's pools.
struct App {
    tenant: Router,
    central: Router,
}

fn app<DB: TenantDb>(tt: &TwoTenants<DB>) -> App {
    // Every scenario sets the same value; the fixture's lock serialises them.
    std::env::set_var("RUSTANGO_SSO_CENTRAL_HOST", CENTRAL);
    let secret = SessionSecret::from_bytes(SECRET.to_vec());
    let ctx = Arc::new(TenantContext::<DB>::new(
        tt.pools().clone(),
        ChainResolver::new()
            .push(SubdomainResolver::new("localhost"))
            .push(PathPrefixResolver),
        secret.clone(),
        secret,
    ));
    let hook = OnSignIn::new(|s: SsoSignIn| async move {
        s.redirect_with_code("/app/sso-complete")
            .unwrap_or_else(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response())
    });
    let member = |base: &str, page: LoginPage| {
        member_sso_router(
            MemberAuthConfig::default()
                .with_login_base(base.into())
                .with_page(page)
                .with_shared_providers(true)
                .with_on_sign_in(Some(hook.clone()))
                .with_error_url(Some("/app/login".into())),
        )
    };
    let jwt = JwtAuth::new(
        JwtConfig::default()
            .with_prefix("/api/jwt".into())
            .with_session_secret(Some(SECRET.to_vec())),
    );
    let with_ctx = |r: Router| {
        let ctx = ctx.clone();
        r.layer(axum::middleware::from_fn(
            move |mut req: Request<Body>, next: axum::middleware::Next| {
                let ctx = ctx.clone();
                async move {
                    req.extensions_mut().insert(ctx);
                    next.run(req).await
                }
            },
        ))
    };
    App {
        tenant: with_ctx(
            member("/api/auth", LoginPage::MEMBER)
                .merge(member("/portal", LoginPage::new("portal").unwrap()))
                .merge(jwt.router()),
        ),
        central: with_ctx(rustango::tenancy::sso_central::router()),
    }
}

/// A shared provider at the stub IdP whose sign-ins go through the central host.
async fn central_provider<DB: TenantDb>(tt: &TwoTenants<DB>, idp: &Idp) {
    let mut p = SharedSsoProvider::new("corp", "oidc", "cid", "s3cret");
    p.issuer_url = Some(idp.issuer.clone());
    p.signup_mode = Some("open".into());
    p.pages = Some("member, portal".into());
    p.central_callback = true;
    p.insert(&tt.registry()).await.unwrap();
}

async fn send(app: &App, req: Request<Body>) -> Response<Body> {
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let router = if host == CENTRAL {
        &app.central
    } else {
        &app.tenant
    };
    router.clone().oneshot(req).await.unwrap()
}

async fn get(app: &App, host: &str, uri: &str, cookies: &str) -> Response<Body> {
    let mut req = Request::builder().uri(uri).header(header::HOST, host);
    if !cookies.is_empty() {
        req = req.header(header::COOKIE, cookies);
    }
    send(app, req.body(Body::empty()).unwrap()).await
}

fn location(r: &Response<Body>) -> String {
    r.headers()
        .get(header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned()
}

/// `name=value` of each cookie the response sets (not the clears).
fn cookies(r: &Response<Body>) -> Vec<String> {
    r.headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .map(|v| v.split(';').next().unwrap_or("").to_owned())
        .filter(|c| !c.ends_with('='))
        .collect()
}

/// `(host, path?query)` of an absolute URL.
fn split_url(url: &str) -> (String, String) {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let at = rest.find('/').unwrap_or(rest.len());
    (rest[..at].to_owned(), rest[at..].to_owned())
}

/// A central sign-in up to the IdP: the bind cookie, the flow cookie and `state`.
struct AtIdp {
    bind: String,
    flow: String,
    state: String,
}

async fn to_idp(app: &App, idp: &Idp, host: &str, begin: &str) -> AtIdp {
    let r = get(app, host, begin, "").await;
    assert_eq!(r.status(), StatusCode::SEE_OTHER, "{begin}");
    let (to_host, start) = split_url(&location(&r));
    assert_eq!(
        to_host, CENTRAL,
        "begin sends the browser to the central host"
    );
    let bind = cookies(&r)
        .into_iter()
        .find(|c| c.contains("rustango_sso_bind="))
        .expect("the bind cookie");
    let r = get(app, CENTRAL, &start, "").await;
    let to = location(&r);
    assert!(
        to.starts_with(&idp.issuer),
        "central start: {} {to}",
        r.status()
    );
    idp.note_authorize(&to);
    let state = to
        .split(['?', '&'])
        .find_map(|kv| kv.strip_prefix("state="))
        .unwrap()
        .to_owned();
    let flow = cookies(&r)
        .into_iter()
        .find(|c| c.starts_with("rustango_sso_c_") || c.starts_with("__Host-rustango_sso_c_"))
        .expect("the flow cookie");
    AtIdp { bind, flow, state }
}

/// The IdP's redirect to the one central callback: where it sends the browser.
async fn central_callback(app: &App, at: &AtIdp) -> String {
    let r = get(
        app,
        CENTRAL,
        &format!("/sso/corp/callback?code=c&state={}", at.state),
        &at.flow,
    )
    .await;
    location(&r)
}

/// The whole round trip up to the tenant handoff URL, `(host, path?query)`.
async fn to_handoff(app: &App, idp: &Idp, host: &str) -> (AtIdp, String) {
    let at = to_idp(app, idp, host, "/api/auth/sso/corp?next=/dash").await;
    let back = central_callback(app, &at).await;
    let (back_host, path) = split_url(&back);
    assert_eq!(back_host, host, "the hand-back goes to the tenant host");
    assert!(path.starts_with("/api/auth/sso/corp/handoff?t="), "{back}");
    (at, path)
}

fn signed_in(r: &Response<Body>) -> bool {
    location(r).starts_with("/app/sso-complete#code=")
}

fn code_of(r: &Response<Body>) -> String {
    location(r).split_once("#code=").unwrap().1.to_owned()
}

fn browser_of(r: &Response<Body>) -> String {
    cookies(r)
        .into_iter()
        .find(|c| c.starts_with(BROWSER_COOKIE) || c.starts_with("__Host-"))
        .unwrap_or_default()
}

/// The hand-back needs the browser that began: no bind cookie, or another
/// one, is refused without spending the token.
async fn a_hand_back_needs_its_browser<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let idp = Idp::start().await;
    let app = app(tt);
    central_provider(tt, &idp).await;
    let a = tt.host(Side::A);
    idp.sign_in_as("sub-ann", "ann@client.example", &serde_json::json!({}));
    let (at, handoff) = to_handoff(&app, &idp, a).await;

    assert!(
        !signed_in(&get(&app, a, &handoff, "").await),
        "no bind cookie"
    );
    // The real cookie's name: under `Secure` it has a `__Host-` prefix.
    let (name, _) = at.bind.split_once('=').expect("a bind cookie");
    let other = format!("{name}=another-browser");
    assert!(
        !signed_in(&get(&app, a, &handoff, &other).await),
        "another browser"
    );
    let r = get(&app, a, &handoff, &at.bind).await;
    assert!(signed_in(&r), "the right browser: {}", location(&r));
}

/// The hand-back is for the origin the sign-in began on, and its tenant.
async fn a_hand_back_is_for_its_origin<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let idp = Idp::start().await;
    let app = app(tt);
    central_provider(tt, &idp).await;
    let (a, b) = (tt.host(Side::A), tt.host(Side::B));
    idp.sign_in_as("sub-ann", "ann@client.example", &serde_json::json!({}));
    let (at, handoff) = to_handoff(&app, &idp, a).await;

    let same_org = format!("{a}:8080");
    let r = get(&app, &same_org, &handoff, &at.bind).await;
    assert!(
        !signed_in(&r),
        "another origin of the same tenant: {}",
        location(&r)
    );
    assert!(
        !signed_in(&get(&app, b, &handoff, &at.bind).await),
        "another tenant"
    );
    assert!(signed_in(&get(&app, a, &handoff, &at.bind).await));
}

/// A sign-in begun under the prefix of a tenant that also has its own host
/// is handed back to the apex it began on, under the prefix.
async fn a_hand_back_keeps_the_path_prefix<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let idp = Idp::start().await;
    let mut org = tt.org(Side::A).clone();
    let prefix = format!("/{}", org.slug);
    org.path_prefix = Some(prefix.clone());
    org.save(&tt.registry()).await.unwrap();
    rustango::tenancy::invalidate_org_cache();
    let app = app(tt);
    central_provider(tt, &idp).await;
    idp.sign_in_as("sub-ann", "ann@client.example", &serde_json::json!({}));
    let at = to_idp(
        &app,
        &idp,
        "localhost",
        &format!("{prefix}/api/auth/sso/corp"),
    )
    .await;
    let back = central_callback(&app, &at).await;
    let (host, path) = split_url(&back);
    assert_eq!(host, "localhost", "{back}");
    assert!(
        path.starts_with(&format!("{prefix}/api/auth/sso/corp/handoff?t=")),
        "{back}"
    );
    let r = get(&app, "localhost", &path, &at.bind).await;
    assert!(
        location(&r).contains("/app/sso-complete#code="),
        "{}",
        location(&r)
    );
}

/// The hand-back finishes only on the page it began on.
async fn a_hand_back_is_for_its_page<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let idp = Idp::start().await;
    let app = app(tt);
    central_provider(tt, &idp).await;
    let a = tt.host(Side::A);
    idp.sign_in_as("sub-ann", "ann@client.example", &serde_json::json!({}));
    let (at, handoff) = to_handoff(&app, &idp, a).await;

    let portal = handoff.replacen("/api/auth/", "/portal/", 1);
    let r = get(&app, a, &portal, &at.bind).await;
    assert!(!signed_in(&r), "the portal page: {}", location(&r));
    assert!(signed_in(&get(&app, a, &handoff, &at.bind).await));
}

/// The hand-back signs in once; its app code trades for a login pair once.
async fn a_hand_back_signs_in_once<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let idp = Idp::start().await;
    let app = app(tt);
    central_provider(tt, &idp).await;
    let a = tt.host(Side::A);
    idp.sign_in_as("sub-ann", "ann@client.example", &serde_json::json!({}));
    let (at, handoff) = to_handoff(&app, &idp, a).await;

    let r = get(&app, a, &handoff, &at.bind).await;
    assert!(signed_in(&r), "{}", location(&r));
    let again = get(&app, a, &handoff, &at.bind).await;
    assert!(!signed_in(&again), "a replayed hand-back");
    assert!(
        location(&again).starts_with("/app/login?"),
        "{}",
        location(&again)
    );

    let (code, browser) = (code_of(&r), browser_of(&r));
    let redeem = |code: String, browser: String| {
        Request::builder()
            .method("POST")
            .uri("/api/jwt/sso/redeem")
            .header(header::HOST, a)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::COOKIE, browser)
            .body(Body::from(serde_json::json!({ "code": code }).to_string()))
            .unwrap()
    };
    let r = send(&app, redeem(code.clone(), browser.clone())).await;
    assert_eq!(r.status(), StatusCode::OK);
    let body = axum::body::to_bytes(r.into_body(), 64 * 1024)
        .await
        .unwrap();
    let pair: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(
        pair["access"].as_str().is_some_and(|s| !s.is_empty()),
        "{pair}"
    );
    let failed = FailedLogins::watch(tt.slug(Side::A));
    let r = send(&app, redeem(code, browser)).await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "a spent code");
    assert_eq!(failed.take(), ["jwt_sso::InvalidCredentials"]);
}

/// The failed logins one tenant reports, as `source:username:reason`.
struct FailedLogins {
    id: Option<rustango::orm::signals::auth::ReceiverId>,
    seen: Arc<std::sync::Mutex<Vec<String>>>,
}

impl FailedLogins {
    fn watch(tenant: &str) -> Self {
        let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let (to, tenant) = (seen.clone(), tenant.to_owned());
        let id = rustango::orm::signals::auth::connect_user_login_failed(move |c| {
            if c.tenant.as_ref().is_some_and(|t| t.as_str() == tenant) {
                let name = c.attempted_username.unwrap_or_default();
                let line = format!("{}:{name}:{:?}", c.source, c.reason);
                to.lock().unwrap().push(line);
            }
            async {}
        });
        Self { id: Some(id), seen }
    }

    fn take(&self) -> Vec<String> {
        std::mem::take(&mut self.seen.lock().unwrap())
    }
}

impl Drop for FailedLogins {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            rustango::orm::signals::auth::disconnect_user_login_failed(id);
        }
    }
}

/// An enrolled user's app code trades for a login pair only with the
/// authenticator code; a missing or wrong one does not spend the app code.
#[cfg(feature = "totp")]
async fn a_redeem_needs_the_totp_code<DB: TenantDb>(tt: &TwoTenants<DB>) {
    use rustango::auth::totp::{generate_at, TotpConfig};
    use rustango::sql::FetcherPool as _;
    let idp = Idp::start().await;
    let app = app(tt);
    central_provider(tt, &idp).await;
    let a = tt.host(Side::A);
    idp.sign_in_as("sub-ann", "ann@client.example", &serde_json::json!({}));
    let (at, handoff) = to_handoff(&app, &idp, a).await;
    let r = get(&app, a, &handoff, &at.bind).await;
    assert!(signed_in(&r), "{}", location(&r));
    let (code, browser) = (code_of(&r), browser_of(&r));

    let pool = tt.pool(Side::A).await.unwrap();
    let ann = rustango::auth::User::objects()
        .filter("email", "ann@client.example".to_owned())
        .fetch(&pool)
        .await
        .unwrap()
        .remove(0);
    let secret =
        rustango::testkit::enrol_user_totp(&pool, &tt.tenant_slug(Side::A), *ann.id.get().unwrap())
            .await;

    let redeem = |totp: Option<String>| {
        let mut body = serde_json::json!({ "code": code });
        if let Some(t) = totp {
            body["totp_code"] = t.into();
        }
        Request::builder()
            .method("POST")
            .uri("/api/jwt/sso/redeem")
            .header(header::HOST, a)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::COOKIE, browser.clone())
            .body(Body::from(body.to_string()))
            .unwrap()
    };
    let answer = |r: Response<Body>| async move {
        let status = r.status();
        let body = axum::body::to_bytes(r.into_body(), 64 * 1024)
            .await
            .unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    };
    let failed = FailedLogins::watch(tt.slug(Side::A));
    let (status, body) = answer(send(&app, redeem(None)).await).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert!(body.contains("totp_required"), "{body}");
    assert!(
        failed.take().is_empty(),
        "the question for a code is no failure"
    );
    let (status, body) = answer(send(&app, redeem(Some("000000".into()))).await).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert!(body.contains("totp_invalid"), "{body}");
    assert_eq!(
        failed.take(),
        [format!("jwt_sso:{}:InvalidCredentials", ann.username)]
    );
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let right = generate_at(&secret, now + 30, TotpConfig::default());
    let (status, body) = answer(send(&app, redeem(Some(right.clone()))).await).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("\"access\""), "{body}");
    let (status, _) = answer(send(&app, redeem(Some(right))).await).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "a spent app code");
}

#[cfg(not(feature = "totp"))]
async fn a_redeem_needs_the_totp_code<DB: TenantDb>(_: &TwoTenants<DB>) {}

/// A new central start clears the flow cookies of older ones, so repeated
/// starts cannot grow the browser's Cookie header.
async fn a_new_start_clears_older_flow_cookies<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let idp = Idp::start().await;
    let app = app(tt);
    central_provider(tt, &idp).await;
    let a = tt.host(Side::A);
    let first = to_idp(&app, &idp, a, "/api/auth/sso/corp").await;
    let old = first.flow.split('=').next().unwrap().to_owned();
    // A second start from the same browser, carrying the first flow cookie.
    let r = get(&app, a, "/api/auth/sso/corp", "").await;
    let (_, start) = split_url(&location(&r));
    let r = get(&app, CENTRAL, &start, &first.flow).await;
    let set: Vec<String> = r
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok().map(str::to_owned))
        .collect();
    assert!(
        set.iter()
            .any(|c| c.starts_with(&format!("{old}=;")) && c.contains("Max-Age=0")),
        "the older flow cookie is not cleared: {set:?}"
    );
    assert!(
        set.iter().any(|c| c
            .trim_start_matches("__Host-")
            .starts_with("rustango_sso_c_")
            && !c.starts_with(&format!("{old}="))),
        "no new flow cookie: {set:?}"
    );
}

/// The IdP's answer is taken once on every replica: a second callback for
/// the same `state` bounces back with an error.
async fn a_state_is_claimed_once<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let idp = Idp::start().await;
    let app = app(tt);
    central_provider(tt, &idp).await;
    let a = tt.host(Side::A);
    idp.sign_in_as("sub-ann", "ann@client.example", &serde_json::json!({}));
    let at = to_idp(&app, &idp, a, "/api/auth/sso/corp").await;
    let first = central_callback(&app, &at).await;
    assert!(first.contains("/handoff?t="), "{first}");
    let second = central_callback(&app, &at).await;
    assert!(second.contains("/handoff?sso_error="), "{second}");
}

/// A client address of its own for each call: the per-IP limit is shared by
/// every test in the process.
fn fresh_ip() -> std::net::SocketAddr {
    static NEXT: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(1);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    ([10, 77, 0, n], 4000).into()
}

/// The central callback of `at` with `query`, from `ip`.
async fn callback_from(
    app: &App,
    at: &AtIdp,
    query: &str,
    ip: std::net::SocketAddr,
) -> Response<Body> {
    let mut req = Request::builder()
        .uri(format!("/sso/corp/callback?{query}&state={}", at.state))
        .header(header::HOST, CENTRAL)
        .header(header::COOKIE, &at.flow)
        .body(Body::empty())
        .unwrap();
    req.extensions_mut().insert(axum::extract::ConnectInfo(ip));
    send(app, req).await
}

/// A throttled callback answers the 429 and keeps its flow, so it works later.
async fn a_throttled_callback_can_be_retried<DB: TenantDb>(tt: &TwoTenants<DB>) {
    use rustango::auth::login_throttle::{shared, ClientIp, LoginScope};
    let idp = Idp::start().await;
    let app = app(tt);
    central_provider(tt, &idp).await;
    idp.sign_in_as("sub-ann", "ann@client.example", &serde_json::json!({}));
    let at = to_idp(&app, &idp, tt.host(Side::A), "/api/auth/sso/corp").await;
    let ip = fresh_ip();
    let mut ext = axum::http::Extensions::new();
    ext.insert(axum::extract::ConnectInfo(ip));
    let client = ClientIp::from_parts(&ext, &axum::http::HeaderMap::new());
    for _ in 0..shared().limits().ip_limit {
        // Another scope: every SSO sign-in from one address shares its limit.
        let scope = LoginScope::Sso("spent-elsewhere".into());
        let attempt = shared().begin(&scope, &client, "").await.unwrap();
        attempt.failed().await;
    }
    let r = callback_from(&app, &at, "code=c", ip).await;
    assert_eq!(
        r.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "{}",
        location(&r)
    );
    assert!(r.headers().contains_key(header::RETRY_AFTER));
    assert!(
        !r.headers().contains_key(header::SET_COOKIE),
        "the flow stays"
    );
    let r = callback_from(&app, &at, "code=c", fresh_ip()).await;
    assert!(location(&r).contains("/handoff?t="), "{}", location(&r));
}

/// Callbacks that failed because the provider was away spend no sign-in tries.
async fn a_provider_outage_counts_no_failure<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let idp = Idp::start().await;
    let app = app(tt);
    central_provider(tt, &idp).await;
    idp.sign_in_as("sub-ann", "ann@client.example", &serde_json::json!({}));
    let (a, ip) = (tt.host(Side::A), fresh_ip());
    idp.away(true);
    for _ in 0..=rustango::auth::login_throttle::shared().limits().ip_limit {
        let at = to_idp(&app, &idp, a, "/api/auth/sso/corp").await;
        let r = callback_from(&app, &at, "code=c", ip).await;
        assert!(
            location(&r).contains("/handoff?sso_error="),
            "{} {}",
            r.status(),
            location(&r)
        );
    }
    idp.away(false);
    let at = to_idp(&app, &idp, a, "/api/auth/sso/corp").await;
    let r = callback_from(&app, &at, "code=c", ip).await;
    assert!(
        location(&r).contains("/handoff?t="),
        "{} {}",
        r.status(),
        location(&r)
    );
}

/// The provider's own error goes to the log, line breaks escaped.
async fn a_provider_error_is_logged<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let idp = Idp::start().await;
    let app = app(tt);
    central_provider(tt, &idp).await;
    let at = to_idp(&app, &idp, tt.host(Side::A), "/api/auth/sso/corp").await;
    let buf = rustango::testkit::CaptureWriter::default();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(buf.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let query = "error=invalid_scope&error_description=no%0Asuch";
    let r = callback_from(&app, &at, query, fresh_ip()).await;
    assert!(
        location(&r).contains("sso_error=denied"),
        "{}",
        location(&r)
    );
    let out = buf.contents();
    assert!(out.contains("invalid_scope"), "{out}");
    assert!(out.contains(r"no\nsuch"), "{out}");
}

/// A database that fails during the sign-in is not "you may not sign in".
async fn a_database_error_is_no_refusal<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let idp = Idp::start().await;
    let app = app(tt);
    central_provider(tt, &idp).await;
    idp.sign_in_as("sub-ann", "ann@client.example", &serde_json::json!({}));
    let at = to_idp(&app, &idp, tt.host(Side::A), "/api/auth/sso/corp").await;
    let ddl = tt.pools().ddl_pool(tt.org(Side::A)).await.unwrap();
    rustango::sql::raw_execute_pool(
        "ALTER TABLE rustango_users RENAME TO users_away",
        Vec::new(),
        &ddl,
    )
    .await
    .unwrap();
    let back = central_callback(&app, &at).await;
    assert!(back.contains("sso_error=unavailable"), "{back}");
}

/// A tenant row with the provider's slug, added mid-flow, hides the shared
/// row: the central callback refuses.
async fn a_tenant_row_added_mid_flow_refuses<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let idp = Idp::start().await;
    let app = app(tt);
    central_provider(tt, &idp).await;
    let a = tt.host(Side::A);
    idp.sign_in_as("sub-ann", "ann@client.example", &serde_json::json!({}));
    let at = to_idp(&app, &idp, a, "/api/auth/sso/corp").await;
    // Enabled and at the same IdP, so only the row check can refuse it.
    let mut own = SsoProvider::new("corp", "oidc", "cid", "s3cret");
    own.issuer_url = Some(idp.issuer.clone());
    own.signup_mode = Some("open".into());
    own.insert(&tt.pool(Side::A).await.unwrap()).await.unwrap();
    let back = central_callback(&app, &at).await;
    assert!(back.contains("/handoff?sso_error="), "{back}");
}

/// A tenant deactivated mid-flow gets no hand-back.
async fn a_deactivated_tenant_is_refused<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let idp = Idp::start().await;
    let app = app(tt);
    central_provider(tt, &idp).await;
    let a = tt.host(Side::A);
    idp.sign_in_as("sub-ann", "ann@client.example", &serde_json::json!({}));
    let at = to_idp(&app, &idp, a, "/api/auth/sso/corp").await;
    set_active(&tt.registry(), tt.slug(Side::A), false).await;
    let r = get(
        &app,
        CENTRAL,
        &format!("/sso/corp/callback?code=c&state={}", at.state),
        &at.flow,
    )
    .await;
    assert_eq!(r.status(), StatusCode::FORBIDDEN, "{}", location(&r));
    set_active(&tt.registry(), tt.slug(Side::A), true).await;
}

async fn set_active(registry: &Pool, slug: &str, active: bool) {
    use rustango::sql::UpdaterPool as _;
    rustango::core::tenant::Org::objects()
        .filter("slug", slug.to_owned())
        .update()
        .set("active", active)
        .execute(registry)
        .await
        .unwrap();
    // As the console's own toggle does: every replica re-reads the org.
    rustango::tenancy::invalidate_org_cache();
}

/// No tenant may claim the central host.
async fn the_central_host_is_reserved<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let _ = app(tt);
    let err = add_host(&tt.registry(), tt.slug(Side::A), CENTRAL, "example.com")
        .await
        .unwrap_err();
    assert!(matches!(err, HostError::IsCentralSso(_)), "{err:?}");
}

/// `{login}/providers` lists the page's providers, uncached, per host.
async fn the_providers_route_lists_its_page<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let idp = Idp::start().await;
    let app = app(tt);
    central_provider(tt, &idp).await;
    let mut admin_only = SharedSsoProvider::new("staff", "oidc", "cid", "s3cret");
    admin_only.issuer_url = Some(idp.issuer.clone());
    admin_only.pages = Some("tenant_admin".into());
    admin_only.insert(&tt.registry()).await.unwrap();

    let r = get(&app, tt.host(Side::A), "/api/auth/providers", "").await;
    assert_eq!(r.status(), StatusCode::OK);
    let h = |n: header::HeaderName| {
        r.headers()
            .get(n)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned()
    };
    assert_eq!(h(header::CACHE_CONTROL), "private, no-store");
    assert!(h(header::VARY).contains("Host"), "{}", h(header::VARY));
    let body = axum::body::to_bytes(r.into_body(), 64 * 1024)
        .await
        .unwrap();
    let list: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let slugs: Vec<&str> = list
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|b| b["slug"].as_str())
        .collect();
    assert_eq!(slugs, ["corp"], "{list}");
    assert_eq!(list[0]["login_url"], "/api/auth/sso/corp");
}

/// The sealed `t` of the start and hand-back URLs is in neither the access
/// log nor the request span, even with a custom redact list.
async fn the_hand_off_value_stays_out_of_the_logs<DB: TenantDb>(tt: &TwoTenants<DB>) {
    use rustango::middleware::access_log::{AccessLogLayer, AccessLogRouterExt as _};
    use rustango::middleware::tracing_layer::TracingLayer;

    let idp = Idp::start().await;
    let App { tenant, central } = app(tt);
    central_provider(tt, &idp).await;
    let only = || vec!["only_this".to_owned()];
    let logged = |r: Router| {
        r.access_log(AccessLogLayer::new().redact(only()))
            .layer(TracingLayer::new().redact(only()))
    };
    let app = App {
        tenant: logged(tenant),
        central: logged(central),
    };

    let buf = rustango::testkit::CaptureWriter::default();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(buf.clone())
        .with_max_level(tracing::Level::INFO)
        .with_span_events(tracing_subscriber::fmt::format::FmtSpan::CLOSE)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let host = tt.host(Side::A);
    idp.sign_in_as("sub-ann", "ann@client.example", &serde_json::json!({}));
    let begun = get(&app, host, "/api/auth/sso/corp?next=/dash", "").await;
    let (_, start) = split_url(&location(&begun));
    get(&app, CENTRAL, &start, "").await;
    let (at, handoff) = to_handoff(&app, &idp, host).await;
    assert!(signed_in(&get(&app, host, &handoff, &at.bind).await));

    let out = buf.contents();
    for (page, url) in [("/sso/corp/start", &start), ("/handoff", &handoff)] {
        let value = url.split_once("?t=").expect("a hand-off value").1;
        assert!(!out.contains(value), "{page} leaks its value: {out}");
        // The access log line, and the span's own closing line.
        for kind in ["rustango::access_log", "close"] {
            assert!(
                out.lines()
                    .any(|l| l.contains(page) && l.contains(kind) && l.contains("t=[redacted]")),
                "no {kind} line for {page}: {out}"
            );
        }
    }
}

rustango::two_tenants_test! {
    scenarios: [
        the_hand_off_value_stays_out_of_the_logs,
        a_hand_back_needs_its_browser,
        a_hand_back_is_for_its_origin,
        a_hand_back_keeps_the_path_prefix,
        a_hand_back_is_for_its_page,
        a_hand_back_signs_in_once,
        a_state_is_claimed_once,
        a_throttled_callback_can_be_retried,
        a_provider_outage_counts_no_failure,
        a_provider_error_is_logged,
        a_database_error_is_no_refusal,
        a_tenant_row_added_mid_flow_refuses,
        a_deactivated_tenant_is_refused,
        the_central_host_is_reserved,
        the_providers_route_lists_its_page,
        a_redeem_needs_the_totp_code,
        a_new_start_clears_older_flow_cookies,
    ],
}
