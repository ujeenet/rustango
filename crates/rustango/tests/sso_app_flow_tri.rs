//! An app with its own frontend signs a tenant's users in through the member
//! SSO routes and a stub OIDC identity provider, then redeems the one-time
//! code: on two tenants, in database mode on every backend and schema mode
//! on PostgreSQL.

#![cfg(all(feature = "tenancy", feature = "sso", feature = "testkit"))]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, Response, StatusCode};
use axum::response::IntoResponse as _;
use axum::routing::post;
use axum::Router;
use rustango::auth::sso::policy::{LoginPage, SsoSharedOverride};
use rustango::auth::sso::SsoProvider;
use rustango::auth::User;
use rustango::sql::{FetcherPool as _, Pool, UpdaterPool as _};
use rustango::tenancy::auth_routes::{Config, JwtAuth};
use rustango::tenancy::extractors::TenantContext;
use rustango::tenancy::member_auth::{member_sso_router, MemberAuthConfig, OnSignIn, SsoSignIn};
use rustango::tenancy::session::SessionSecret;
use rustango::tenancy::sso::SharedSsoProvider;
use rustango::tenancy::sso_handoff::{redeem_app_code, BROWSER_COOKIE};
use rustango::tenancy::{ChainResolver, SubdomainResolver, TenantDb};
use rustango::testkit::two_tenants::{Side, TwoTenants};
use tower::ServiceExt as _;

#[path = "support/oidc_idp.rs"]
mod oidc_idp;

use oidc_idp::Idp;

/// The app's member routes and its redeem endpoint, on the fixture's pools.
/// Page `staff`, shared providers on, failures to `/app/login`,
/// and a hook that hands the sign-in to the frontend.
fn app<DB: TenantDb>(tt: &TwoTenants<DB>) -> Router {
    let secret = SessionSecret::from_bytes(b"sso-app-flow-tri-session-secret!".to_vec());
    let ctx = Arc::new(TenantContext::<DB>::new(
        tt.pools().clone(),
        ChainResolver::new().push(SubdomainResolver::new("localhost")),
        secret.clone(),
        secret,
    ));
    let hook = OnSignIn::new(|s: SsoSignIn| async move {
        s.redirect_with_code("/app/sso-complete")
            .unwrap_or_else(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response())
    });
    let sso = member_sso_router(
        MemberAuthConfig::default()
            .with_login_base("/api/auth".into())
            .with_page(LoginPage::new("staff").unwrap())
            .with_shared_providers(true)
            .with_on_sign_in(Some(hook))
            .with_error_url(Some("/app/login".into())),
    );
    let redeem = Router::new().route("/app/redeem", post(redeem));
    let jwt = JwtAuth::new(
        Config::default()
            .with_session_secret(Some(b"sso-app-flow-tri-session-secret!".to_vec()))
            .with_sso_page(LoginPage::new("staff").unwrap()),
    )
    .router();
    sso.merge(redeem)
        .merge(jwt)
        .layer(axum::middleware::from_fn(
            move |mut req: Request<Body>, next: axum::middleware::Next| {
                let ctx = ctx.clone();
                async move {
                    req.extensions_mut().insert(ctx);
                    next.run(req).await
                }
            },
        ))
}

/// The two page names the tests redeem on.
fn page_named(name: &str) -> LoginPage {
    match name {
        "staff" => LoginPage::new("staff").unwrap(),
        _ => LoginPage::new("portal").unwrap(),
    }
}

/// `POST /app/redeem` with `code=…&page=…`: the user id, or the error's name.
async fn redeem(req: Request<Body>) -> axum::response::Response {
    let (parts, body) = req.into_parts();
    let body = axum::body::to_bytes(body, 4096).await.unwrap();
    let form: std::collections::HashMap<String, String> =
        serde_urlencoded::from_bytes(&body).unwrap();
    match redeem_app_code(&parts, &form["code"], page_named(&form["page"])).await {
        Ok(s) => {
            let mut r = format!(
                "{} {} {} {}",
                s.user.id.get().unwrap(),
                s.provider,
                s.page,
                s.next.as_deref().unwrap_or_default()
            )
            .into_response();
            for c in s.clear_browser_cookie() {
                r.headers_mut()
                    .append(header::SET_COOKIE, c.parse().unwrap());
            }
            r
        }
        Err(e) => (StatusCode::FORBIDDEN, format!("{e:?}")).into_response(),
    }
}

/// A shared provider at the stub identity provider, on the `staff` page.
async fn shared_provider<DB: TenantDb>(tt: &TwoTenants<DB>, idp: &Idp, signup: &str, link: bool) {
    let mut p = SharedSsoProvider::new("corp", "oidc", "cid", "s3cret");
    p.issuer_url = Some(idp.issuer.clone());
    p.signup_mode = Some(signup.into());
    p.allow_email_link = link;
    p.pages = Some("staff".into());
    p.insert(&tt.registry()).await.unwrap();
}

async fn send(app: &Router, req: Request<Body>) -> Response<Body> {
    app.clone().oneshot(req).await.unwrap()
}

async fn get(app: &Router, host: &str, uri: &str, cookies: &str) -> Response<Body> {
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

fn header_of(r: &Response<Body>, name: header::HeaderName) -> String {
    r.headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned()
}

/// `name=value` of each cookie the response sets.
fn cookies(r: &Response<Body>) -> Vec<String> {
    r.headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .map(|v| v.split(';').next().unwrap_or("").to_owned())
        .filter(|c| !c.ends_with('='))
        .collect()
}

/// A finished sign-in: where the browser went and the cookie it now holds.
struct Done {
    to: String,
    browser: String,
}

/// Start a sign-in on `host` and follow the identity provider back.
async fn sign_in(app: &Router, idp: &Idp, host: &str, start: &str) -> Done {
    let begin = get(app, host, start, "").await;
    let to = location(&begin);
    assert!(to.starts_with(&idp.issuer), "{start}: {to}");
    idp.note_authorize(&to);
    let state = to
        .split(['?', '&'])
        .find_map(|kv| kv.strip_prefix("state="))
        .unwrap()
        .to_owned();
    let jar = cookies(&begin).join("; ");
    let cb = get(
        app,
        host,
        &format!("/api/auth/sso/corp/callback?code=c&state={state}"),
        &jar,
    )
    .await;
    assert_eq!(cb.status(), StatusCode::SEE_OTHER, "{}", location(&cb));
    let to = location(&cb);
    if to.contains("#code=") {
        // M1: the code never reaches a server log, a referrer or a cache.
        assert_eq!(header_of(&cb, header::REFERRER_POLICY), "no-referrer");
        assert_eq!(header_of(&cb, header::CACHE_CONTROL), "no-store");
    }
    let browser = cookies(&cb)
        .into_iter()
        .find(|c| c.starts_with(BROWSER_COOKIE) || c.starts_with("__Host-"))
        .unwrap_or_default();
    Done { to, browser }
}

fn code_of(to: &str) -> String {
    assert!(
        to.starts_with("/app/sso-complete#code=") && !to.contains('?'),
        "the code rides in the fragment only: {to}"
    );
    to.split_once("#code=").unwrap().1.to_owned()
}

/// Redeem on `host` with `cookie`: the body (user id …) or the error name.
async fn redeem_on(app: &Router, host: &str, code: &str, page: &str, cookie: &str) -> String {
    let mut req = Request::builder()
        .method("POST")
        .uri("/app/redeem")
        .header(header::HOST, host)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
    if !cookie.is_empty() {
        req = req.header(header::COOKIE, cookie);
    }
    let body = format!("code={code}&page={page}");
    let r = send(app, req.body(Body::from(body)).unwrap()).await;
    let bytes = axum::body::to_bytes(r.into_body(), 4096).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

async fn user_id_by_email(pool: &Pool, email: &str) -> Option<i64> {
    User::objects()
        .filter("email", email.to_owned())
        .fetch(pool)
        .await
        .unwrap()
        .first()
        .and_then(|u| u.id.get().copied())
}

/// The code opens one sign-in, once, for its tenant, page and browser; the
/// spent id lands in the registry.
async fn an_app_code_signs_in_once<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let idp = Idp::start().await;
    let app = app(tt);
    shared_provider(tt, &idp, "open", false).await;
    let (a, b) = (tt.host(Side::A), tt.host(Side::B));
    idp.sign_in_as("sub-ann", "ann@client.example", &serde_json::json!({}));
    let done = sign_in(&app, &idp, a, "/api/auth/sso/corp?next=/dash").await;
    let code = code_of(&done.to);
    assert!(
        !done.browser.is_empty(),
        "the redirect sets the browser cookie"
    );

    // Wrong tries do not spend the code.
    assert_eq!(redeem_on(&app, a, &code, "staff", "").await, "WrongBrowser");
    // The real cookie's name: under `Secure` it has a `__Host-` prefix.
    let (name, _) = done.browser.split_once('=').expect("a browser cookie");
    let other = format!("{name}=another-browser");
    assert_eq!(
        redeem_on(&app, a, &code, "staff", &other).await,
        "WrongBrowser"
    );
    assert_eq!(
        redeem_on(&app, a, &code, "portal", &done.browser).await,
        "WrongPage"
    );
    assert_eq!(
        redeem_on(&app, b, &code, "staff", &done.browser).await,
        "WrongTenant"
    );

    let pool_a = tt.pool(Side::A).await.unwrap();
    let ann = user_id_by_email(&pool_a, "ann@client.example")
        .await
        .expect("signed up in tenant A");
    assert_eq!(
        redeem_on(&app, a, &code, "staff", &done.browser).await,
        format!("{ann} corp staff /dash")
    );
    let pool_b = tt.pool(Side::B).await.unwrap();
    assert_eq!(user_id_by_email(&pool_b, "ann@client.example").await, None);

    // Single use on every replica: a second router on the same registry.
    let replica = self::app(tt);
    assert_eq!(
        redeem_on(&replica, a, &code, "staff", &done.browser).await,
        "AlreadyUsed"
    );
    let spent: Vec<String> = rustango::tenancy::used_jti::UsedJti::objects()
        .values_list_flat("jti")
        .fetch::<String>(&tt.registry())
        .await
        .unwrap();
    assert!(spent.iter().any(|j| j.starts_with("sso-app:")), "{spent:?}");
}

/// Two redeems in a row prune the spent ids once: a range delete per
/// sign-in would lock out concurrent ones on MySQL.
async fn two_redeems_prune_once<DB: TenantDb>(tt: &TwoTenants<DB>) {
    use rustango::tenancy::used_jti::UsedJti;
    let idp = Idp::start().await;
    let app = app(tt);
    shared_provider(tt, &idp, "open", false).await;
    let a = tt.host(Side::A);
    idp.sign_in_as("sub-ann", "ann@client.example", &serde_json::json!({}));
    let mut left = Vec::new();
    for old in ["long-gone-1", "long-gone-2"] {
        UsedJti::new(old, 1).insert(&tt.registry()).await.unwrap();
        let done = sign_in(&app, &idp, a, "/api/auth/sso/corp").await;
        let who = redeem_on(&app, a, &code_of(&done.to), "staff", &done.browser).await;
        assert!(who.contains(" corp staff "), "{who}");
        left = UsedJti::objects()
            .filter("jti__startswith", "long-gone-")
            .values_list_flat("jti")
            .fetch::<String>(&tt.registry())
            .await
            .unwrap();
        assert!(!left.contains(&"long-gone-1".to_owned()), "{left:?}");
    }
    assert_eq!(left, ["long-gone-2"], "the second redeem pruned again");
}

/// A redeem reloads the user and rechecks the provider.
async fn a_redeem_rechecks_the_user_and_the_provider<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let idp = Idp::start().await;
    let app = app(tt);
    shared_provider(tt, &idp, "open", false).await;
    let a = tt.host(Side::A);
    let pool = tt.pool(Side::A).await.unwrap();
    idp.sign_in_as("sub-bob", "bob@client.example", &serde_json::json!({}));

    let done = sign_in(&app, &idp, a, "/api/auth/sso/corp").await;
    let bob = user_id_by_email(&pool, "bob@client.example").await.unwrap();
    User::objects()
        .filter("id", bob)
        .update()
        .set("active", false)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        redeem_on(&app, a, &code_of(&done.to), "staff", &done.browser).await,
        "UserGone"
    );
    User::objects()
        .filter("id", bob)
        .update()
        .set("active", true)
        .execute(&pool)
        .await
        .unwrap();

    // A tenant row with the slug now hides the shared provider.
    let done = sign_in(&app, &idp, a, "/api/auth/sso/corp").await;
    let mut own = SsoProvider::new("corp", "oidc", "cid", "s3cret");
    own.enabled = false;
    own.insert(&pool).await.unwrap();
    assert_eq!(
        redeem_on(&app, a, &code_of(&done.to), "staff", &done.browser).await,
        "ProviderGone"
    );
}

/// A shared provider links an existing account by email only when the
/// tenant has an override row for it.
async fn a_shared_provider_links_by_email_only_with_an_override<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let idp = Idp::start().await;
    let app = app(tt);
    // Linking on, sign-up closed: only a link can sign this user in.
    shared_provider(tt, &idp, "closed", true).await;
    let a = tt.host(Side::A);
    let pool = tt.pool(Side::A).await.unwrap();
    let mut cid = rustango::testkit::user();
    cid.username = "cid".into();
    cid.email = Some("cid@client.example".into());
    cid.insert(&pool).await.unwrap();
    let cid = *cid.id.get().unwrap();
    idp.sign_in_as("sub-cid", "cid@client.example", &serde_json::json!({}));

    let done = sign_in(&app, &idp, a, "/api/auth/sso/corp").await;
    assert_eq!(done.to, "/app/login?sso_error=refused");

    SsoSharedOverride::new("corp").insert(&pool).await.unwrap();
    let done = sign_in(&app, &idp, a, "/api/auth/sso/corp").await;
    assert_eq!(
        redeem_on(&app, a, &code_of(&done.to), "staff", &done.browser).await,
        format!("{cid} corp staff ")
    );
}

/// A tenant override that requires approval holds an open shared sign-up.
async fn an_override_requiring_approval_holds_the_sign_up<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let idp = Idp::start().await;
    let app = app(tt);
    shared_provider(tt, &idp, "open", false).await;
    let a = tt.host(Side::A);
    let pool = tt.pool(Side::A).await.unwrap();
    let mut held = SsoSharedOverride::new("corp");
    held.signup_approval = Some("required".into());
    held.insert(&pool).await.unwrap();
    idp.sign_in_as("sub-fay", "fay@client.example", &serde_json::json!({}));
    let done = sign_in(&app, &idp, a, "/api/auth/sso/corp").await;
    assert_eq!(done.to, "/app/login?sso_error=pending");
}

/// An override table without the later `pages` column still applies
/// its rules: the tenant is not yet migrated, not open.
async fn an_unmigrated_override_table_keeps_its_rules<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let idp = Idp::start().await;
    let app = app(tt);
    shared_provider(tt, &idp, "open", false).await;
    let a = tt.host(Side::A);
    let pool = tt.pool(Side::A).await.unwrap();
    let mut narrow = SsoSharedOverride::new("corp");
    narrow.allowed_email_domains = Some("client.example".into());
    narrow.insert(&pool).await.unwrap();
    let ddl = tt.pools().ddl_pool(tt.org(Side::A)).await.unwrap();
    rustango::sql::raw_execute_pool(
        "ALTER TABLE rustango_sso_shared_overrides DROP COLUMN pages",
        Vec::new(),
        &ddl,
    )
    .await
    .expect("drop the column");

    idp.sign_in_as("sub-dee", "dee@client.example", &serde_json::json!({}));
    let done = sign_in(&app, &idp, a, "/api/auth/sso/corp").await;
    let dee = user_id_by_email(&pool, "dee@client.example").await.unwrap();
    assert_eq!(
        redeem_on(&app, a, &code_of(&done.to), "staff", &done.browser).await,
        format!("{dee} corp staff ")
    );
    idp.sign_in_as("sub-eve", "eve@elsewhere.example", &serde_json::json!({}));
    let done = sign_in(&app, &idp, a, "/api/auth/sso/corp").await;
    assert_eq!(done.to, "/app/login?sso_error=refused");
}

/// `POST` JSON to the framework's own JWT routes.
async fn post_json(
    app: &Router,
    host: &str,
    uri: &str,
    cookie: &str,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::HOST, host)
        .header(header::COOKIE, cookie)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let r = send(app, req).await;
    let status = r.status();
    let bytes = axum::body::to_bytes(r.into_body(), 65_536).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or_default())
}

/// A claim of `reply[name]`, a JWT, without a signature check.
fn claim(reply: &serde_json::Value, name: &str, key: &str) -> i64 {
    use base64::Engine as _;
    let token = reply[name].as_str().unwrap_or_else(|| panic!("{reply}"));
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(token.split('.').nth(1).unwrap())
        .unwrap();
    let claims: serde_json::Value = serde_json::from_slice(&payload).unwrap();
    claims[key].as_i64().unwrap_or_else(|| panic!("{claims}"))
}

/// Sign in at the provider and redeem for the framework's login pair.
async fn jwt_pair(app: &Router, host: &str, done: &Done) -> serde_json::Value {
    let body = serde_json::json!({ "code": code_of(&done.to) });
    let (status, pair) = post_json(app, host, "/api/auth/sso/redeem", &done.browser, body).await;
    assert_eq!(status, StatusCode::OK, "{pair}");
    pair
}

/// The provider's session limit ends a login pair and every refresh of it;
/// a superuser gets the shorter one, and no limit keeps the usual lifetimes.
async fn a_login_pair_ends_with_the_providers_session<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let idp = Idp::start().await;
    let app = app(tt);
    shared_provider(tt, &idp, "open", false).await;
    let a = tt.host(Side::A);
    let pool = tt.pool(Side::A).await.unwrap();
    idp.sign_in_as("sub-gil", "gil@client.example", &serde_json::json!({}));

    let done = sign_in(&app, &idp, a, "/api/auth/sso/corp").await;
    let free = jwt_pair(&app, a, &done).await;
    let week = 7 * 24 * 3600;
    let life = claim(&free, "refresh", "exp") - claim(&free, "refresh", "sat");
    assert!(life >= week - 5, "no limit: {life}");

    let mut p = SharedSsoProvider::objects()
        .fetch(&tt.registry())
        .await
        .unwrap()
        .remove(0);
    p.session_ttl_secs = Some(600);
    p.superuser_session_ttl_secs = Some(300);
    p.save(&tt.registry()).await.unwrap();

    let done = sign_in(&app, &idp, a, "/api/auth/sso/corp").await;
    let mut pair = jwt_pair(&app, a, &done).await;
    let end = claim(&pair, "refresh", "sat") + 600;
    for step in ["redeem", "first refresh", "second refresh"] {
        assert_eq!(claim(&pair, "refresh", "exp"), end, "{step}: refresh");
        // The access token's own 15 minutes would outlive the session.
        assert_eq!(claim(&pair, "access", "exp"), end, "{step}: access");
        let body = serde_json::json!({ "refresh": pair["refresh"] });
        let (status, next) = post_json(&app, a, "/api/auth/refresh", "", body).await;
        assert_eq!(status, StatusCode::OK, "{step}: {next}");
        pair = next;
    }

    let gil = user_id_by_email(&pool, "gil@client.example").await.unwrap();
    User::objects()
        .filter("id", gil)
        .update()
        .set("is_superuser", true)
        .execute(&pool)
        .await
        .unwrap();
    let done = sign_in(&app, &idp, a, "/api/auth/sso/corp").await;
    let pair = jwt_pair(&app, a, &done).await;
    let life = claim(&pair, "refresh", "exp") - claim(&pair, "refresh", "sat");
    assert_eq!(life, 300, "superuser");
}

/// Log out with `body` under `content_type`; then `(logout, /me, /refresh)`.
async fn logout_with(
    app: &Router,
    host: &str,
    pair: &serde_json::Value,
    content_type: &str,
    body: &'static str,
) -> [u16; 3] {
    let bearer = format!("Bearer {}", pair["access"].as_str().unwrap());
    let req = |method: &str, uri: &str| {
        Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, host)
            .header(header::AUTHORIZATION, bearer.as_str())
    };
    let out = req("POST", "/api/auth/logout")
        .header(header::CONTENT_TYPE, content_type)
        .body(Body::from(body))
        .unwrap();
    let out = send(app, out).await.status();
    let me = req("GET", "/api/auth/me").body(Body::empty()).unwrap();
    let me = send(app, me).await.status();
    let again = serde_json::json!({ "refresh": pair["refresh"] });
    let (again, _) = post_json(app, host, "/api/auth/refresh", "", again).await;
    [out.as_u16(), me.as_u16(), again.as_u16()]
}

/// A logout ends the session whatever its body is; one that cannot be read
/// is refused afterwards. Another tenant's host ends nothing.
async fn a_logout_ends_the_session_whatever_its_body<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let idp = Idp::start().await;
    let app = app(tt);
    shared_provider(tt, &idp, "open", false).await;
    let (a, b) = (tt.host(Side::A), tt.host(Side::B));
    idp.sign_in_as("sub-hal", "hal@client.example", &serde_json::json!({}));
    let json = "application/json";
    for (content_type, body, status) in [
        (json, "", 204),
        ("text/plain", "", 204),
        (json, "{}", 204),
        (json, "{\"refresh\":", 400),
        ("text/plain", "bye", 415),
    ] {
        let done = sign_in(&app, &idp, a, "/api/auth/sso/corp").await;
        let pair = jwt_pair(&app, a, &done).await;
        assert_eq!(
            logout_with(&app, a, &pair, content_type, body).await,
            [status, 401, 401],
            "{content_type} {body:?}"
        );
    }
    let done = sign_in(&app, &idp, a, "/api/auth/sso/corp").await;
    let pair = jwt_pair(&app, a, &done).await;
    let [out, ..] = logout_with(&app, b, &pair, json, "").await;
    assert_eq!(out, 401, "another tenant's host");
    let again = serde_json::json!({ "refresh": pair["refresh"] });
    let (status, _) = post_json(&app, a, "/api/auth/refresh", "", again).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the session lives on its own tenant"
    );
}

rustango::two_tenants_test! {
    scenarios: [
        a_logout_ends_the_session_whatever_its_body,
        a_login_pair_ends_with_the_providers_session,
        an_app_code_signs_in_once,
        two_redeems_prune_once,
        a_redeem_rechecks_the_user_and_the_provider,
        a_shared_provider_links_by_email_only_with_an_override,
        an_unmigrated_override_table_keeps_its_rules,
        an_override_requiring_approval_holds_the_sign_up,
    ],
}
