//! The operator console's shared SSO provider forms, on every backend.

#![cfg(all(feature = "tenancy", feature = "admin-sso", feature = "testkit"))]

use rustango::tenancy::operator_console::{OperatorConsole, SessionSecret};
#[path = "support/browser_form.rs"]
mod browser;
#[allow(dead_code)]
#[path = "../src/testkit/secrets.rs"]
mod secrets;
use browser::browser_form;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::Router;
use rustango::sql::{sqlx, FetcherPool as _, Pool};
use rustango::tenancy::{Operator, TenantPools};
use rustango::testkit::sso_check::SharedSsoProvider;
use rustango::tri_dialect_test;
use tower::ServiceExt;

async fn setup(pool: &Pool) {
    std::env::set_var("RUSTANGO_SECRET_KEY", "sso-shared-console-tri-key");
    // Shared with other suites: create what is missing, never drop.
    rustango::testkit::migrate_framework(pool)
        .await
        .expect("framework tables");
    // The console lists every shared provider, and another suite's rows are
    // sealed with its own key, which this one cannot open.
    rustango::sql::raw_execute_pool(
        "DELETE FROM rustango_shared_sso_providers",
        Vec::new(),
        pool,
    )
    .await
    .expect("clear shared providers");
}

/// Unique per run: the shared tables keep earlier runs' rows.
fn unique(prefix: &str) -> String {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("{prefix}{n}")
}

struct Console {
    app: Router,
    pool: Pool,
    cookie: String,
}

/// A console on `pool`'s backend.
fn console_on(pool: &Pool, secret: SessionSecret) -> OperatorConsole {
    match pool {
        #[cfg(feature = "postgres")]
        Pool::Postgres(p) => OperatorConsole::new(
            Arc::new(TenantPools::<sqlx::Postgres>::new(p.clone())),
            secret,
        ),
        #[cfg(feature = "mysql")]
        Pool::Mysql(p) => {
            OperatorConsole::new(Arc::new(TenantPools::<sqlx::MySql>::new(p.clone())), secret)
        }
        #[cfg(feature = "sqlite")]
        Pool::Sqlite(p) => OperatorConsole::new(
            Arc::new(TenantPools::<sqlx::Sqlite>::new(p.clone())),
            secret,
        ),
        #[allow(unreachable_patterns)]
        _ => unreachable!("unknown backend"),
    }
}

async fn console(pool: &Pool) -> Console {
    let app = console_on(pool, SessionSecret::from_bytes(vec![5u8; 32])).router();
    let mut op = Operator::new(
        unique("op"),
        rustango::auth::passwords::hash(&secrets::password("operator-password-sso")).unwrap(),
    );
    op.insert(pool).await.expect("seed operator");
    // Operator ids restart when another suite recreates the operators table,
    // so a device left by the TOTP suite could claim this id; clear it.
    #[cfg(feature = "totp")]
    let _ = rustango::tenancy::operator_totp::OperatorTotp::objects()
        .filter("operator_id", op.id.get().copied().unwrap_or_default())
        .delete_on(pool)
        .await;
    let mut c = Console {
        app,
        pool: pool.clone(),
        cookie: String::new(),
    };
    let login = c
        .send(
            "POST",
            "/login",
            format!(
                "username={}&password={pw_operator_password_sso}",
                op.username,
                pw_operator_password_sso = secrets::password("operator-password-sso")
            ),
        )
        .await;
    assert!(
        login.status().is_redirection(),
        "operator login: {}",
        login.status()
    );
    c.cookie = login
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .filter_map(|v| v.split(';').next())
        .filter(|v| !v.starts_with("rustango_csrf="))
        .collect::<Vec<_>>()
        .join("; ");
    c
}

impl Console {
    async fn send(&self, method: &str, uri: &str, body: String) -> axum::response::Response {
        self.app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header(header::HOST, "console.test")
                    .header(header::ACCEPT, "text/html")
                    .header(header::COOKIE, format!("rustango_csrf=t; {}", self.cookie))
                    .header("x-csrf-token", "t")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    async fn html(&self, method: &str, uri: &str, body: String) -> (StatusCode, String) {
        let resp = self.send(method, uri, body).await;
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    async fn row(&self, slug: &str) -> SharedSsoProvider {
        SharedSsoProvider::objects()
            .filter("slug", slug.to_owned())
            .fetch(&self.pool)
            .await
            .unwrap()
            .remove(0)
    }

    /// Create a `google` provider with secret `first-secret`; its id.
    async fn create(&self, slug: &str) -> i64 {
        let form = format!(
            "slug={slug}&label=Corp&kind=google&client_id=cid&client_secret=first-secret&enabled=on"
        );
        let resp = self.send("POST", "/sso-shared", form).await;
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        self.row(slug).await.id.get().copied().unwrap()
    }
}

/// The edit form updates the row in place; a blank secret keeps the saved one.
async fn an_edit_keeps_the_id_and_a_blank_secret(pool: &Pool) {
    let c = console(pool).await;
    let slug = unique("corp");
    let id = c.create(&slug).await;
    let (status, html) = c
        .html("GET", &format!("/sso-shared/{id}/edit"), String::new())
        .await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(
        html.contains("value=\"Corp\"") && !html.contains("first-secret"),
        "{html}"
    );

    let edit = |label: &str, secret: &str| {
        format!(
            "label={label}&kind=oidc&issuer_url=https%3A%2F%2Fidp.example&client_id=cid2\
             &client_secret={secret}&scopes=openid&sort_order=7&allow_email_link=on"
        )
    };
    let path = format!("/sso-shared/{id}/edit");
    let resp = c.send("POST", &path, edit("Renamed", "")).await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let row = c.row(&slug).await;
    assert_eq!(row.id.get().copied(), Some(id));
    assert_eq!(row.label, "Renamed");
    assert_eq!(row.kind, "oidc");
    assert_eq!(row.issuer_url.as_deref(), Some("https://idp.example"));
    assert_eq!(row.client_id, "cid2");
    assert_eq!(row.scopes.as_deref(), Some("openid"));
    assert_eq!(row.sort_order, 7);
    assert!(!row.enabled && row.allow_email_link);
    assert_eq!(row.client_secret.as_str(), "first-secret");

    let resp = c
        .send("POST", &path, edit("Renamed", "second-secret"))
        .await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let row = c.row(&slug).await;
    assert_eq!(row.id.get().copied(), Some(id));
    assert_eq!(row.client_secret.as_str(), "second-secret");

    let audit = rustango::orm::audit::fetch_for_entity(
        pool,
        "rustango_shared_sso_providers",
        &id.to_string(),
    )
    .await
    .unwrap();
    let updates: Vec<_> = audit
        .iter()
        .filter(|e| e.source.ends_with(":sso_shared_update"))
        .map(|e| e.changes.to_string())
        .filter(|c| c.contains(&slug))
        .collect();
    assert_eq!(updates.len(), 2, "{audit:?}");
    assert!(
        updates
            .iter()
            .all(|c| !c.contains("secret\"") && !c.contains("-secret")),
        "{updates:?}"
    );
}

/// Only the fields this operator changed are written and logged, also after a
/// refused save; a save without a change writes nothing.
async fn another_operators_edit_stays(pool: &Pool) {
    let c = console(pool).await;
    let slug = unique("corp");
    let id = c.create(&slug).await;
    let path = format!("/sso-shared/{id}/edit");
    let (_, html) = c.html("GET", &path, String::new()).await;
    let form = browser_form(&html);
    assert!(form.has("shown-label") && !form.has("shown-client_secret"));
    let mut theirs = c.row(&slug).await;
    theirs.sort_order = 9;
    theirs.enabled = false;
    theirs.required_claims = serde_json::json!({"roles": ["App.User"]});
    theirs.save(pool).await.unwrap();

    let refused = form
        .clone()
        .set("client_id", "mine")
        .set("label", "")
        .body();
    let (status, html) = c.html("POST", &path, refused).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let again = browser_form(&html).set("label", "Mine").body();
    let resp = c.send("POST", &path, again).await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let row = c.row(&slug).await;
    assert_eq!((row.label.as_str(), row.sort_order), ("Mine", 9));
    assert_eq!(row.client_id, "mine", "typed before the refused save");
    assert!(!row.enabled, "the other edit was undone");
    assert_eq!(row.required_claims, theirs.required_claims);

    let (_, html) = c.html("GET", &path, String::new()).await;
    let resp = c.send("POST", &path, browser_form(&html).body()).await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let log = rustango::orm::audit::fetch_for_entity(
        pool,
        "rustango_shared_sso_providers",
        &id.to_string(),
    )
    .await
    .unwrap();
    let saves: Vec<_> = log
        .iter()
        .filter(|e| e.changes["slug"] == slug.as_str())
        .filter(|e| e.source.ends_with(":sso_shared_update"))
        .collect();
    assert_eq!(saves.len(), 1, "{log:?}");
    assert_eq!(
        saves[0].changes["fields"],
        serde_json::json!(["label", "client_id"])
    );
    assert!(saves[0].changes.get("enabled").is_none(), "{saves:?}");
    let after = c.row(&slug).await;
    assert_eq!(after.updated_at.get(), row.updated_at.get());
}

/// The tenant page's form keeps another operator's edit too.
async fn another_operators_tenant_edit_stays(pool: &Pool) {
    use rustango::core::tenant::Org;
    let c = console(pool).await;
    let slug = unique("t");
    let mut org = rustango::testkit::org_with(|o| {
        o.slug = slug.clone();
        o.display_name = "Old".into();
        o.host_pattern = Some(format!("{slug}.example.com"));
    });
    org.insert(pool).await.unwrap();
    let stored = || async {
        let found = Org::objects().filter("slug", slug.clone()).fetch(pool);
        found.await.unwrap().remove(0)
    };
    let path = format!("/orgs/{slug}/edit");
    let (_, html) = c.html("GET", &path, String::new()).await;
    let form = browser_form(&html);
    assert!(form.has("shown-display_name") && !form.has("shown-database_url"));
    let host = format!("{slug}.example.org");
    let mut theirs = stored().await;
    theirs.host_pattern = Some(host.clone());
    theirs.save(pool).await.unwrap();

    let mine = form.clone().set("display_name", "Mine").body();
    let resp = c.send("POST", &path, mine).await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let row = stored().await;
    assert_eq!(row.display_name, "Mine");
    assert_eq!(row.host_pattern, Some(host), "the other edit was undone");

    let resp = c.send("POST", &path, form.untick("active").body()).await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let row = stored().await;
    assert!(!row.active);
    let (_, html) = c.html("GET", &path, String::new()).await;
    c.send("POST", &path, browser_form(&html).body()).await;
    let log = rustango::orm::audit::fetch_for_entity(pool, "rustango_orgs", &slug)
        .await
        .unwrap();
    let mut fields: Vec<_> = log
        .iter()
        .map(|e| e.changes["fields"].to_string())
        .collect();
    fields.sort();
    assert_eq!(fields, [r#"["active"]"#, r#"["display_name"]"#]);
    org.delete(pool).await.unwrap();
}

/// A refused edit re-renders the form with what was typed, never the secret.
async fn a_bad_edit_rerenders_with_the_typed_values(pool: &Pool) {
    let c = console(pool).await;
    let slug = unique("corp");
    let id = c.create(&slug).await;
    let form =
        "label=Typed+Label&kind=oidc&issuer_url=&client_id=typed-cid&client_secret=typed-secret";
    let (status, html) = c
        .html("POST", &format!("/sso-shared/{id}/edit"), form.into())
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(html.contains("alert-error"), "{html}");
    assert!(
        html.contains("value=\"Typed Label\"") && html.contains("value=\"typed-cid\""),
        "{html}"
    );
    assert!(!html.contains("typed-secret"), "{html}");
    let row = c.row(&slug).await;
    assert_eq!((row.label.as_str(), row.kind.as_str()), ("Corp", "google"));
    assert_eq!(row.client_secret.as_str(), "first-secret");
}

/// A refused create re-renders the add form with what was typed, never the secret.
async fn a_bad_create_rerenders_with_the_typed_values(pool: &Pool) {
    let c = console(pool).await;
    let slug = unique("corp");
    c.create(&slug).await;
    for (form, message) in [
        (
            "slug=a%2Fb&label=Typed+Label&kind=google&client_id=c&client_secret=typed-secret"
                .to_owned(),
            "slug must be",
        ),
        (
            format!(
                "slug={slug}&label=Typed+Label&kind=google&client_id=c&client_secret=typed-secret"
            ),
            "already exists",
        ),
        (
            "slug=ok-slug&label=Typed+Label&kind=oidc&client_id=c&client_secret=typed-secret"
                .to_owned(),
            "issuer",
        ),
    ] {
        let (status, html) = c.html("POST", "/sso-shared", form.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{form}");
        assert!(
            html.contains("alert-error") && html.contains(message),
            "{form}: {html}"
        );
        assert!(html.contains("value=\"Typed Label\""), "{form}: {html}");
        assert!(!html.contains("typed-secret"), "{form}: {html}");
    }
}

/// The error-pages layer, outermost as `server::Builder` mounts it, keeps
/// the console's own form page for a refused create.
async fn the_error_pages_layer_keeps_the_console_form(pool: &Pool) {
    #[cfg(feature = "template_views")]
    {
        use rustango::http::error_pages::{ErrorPagesLayer, ErrorPagesRouterExt as _};
        let mut c = console(pool).await;
        c.app = c.app.clone().error_pages(ErrorPagesLayer::new());
        let form = "slug=ok-slug&label=Typed+Label&kind=oidc&client_id=c&client_secret=s";
        let (status, html) = c.html("POST", "/sso-shared", form.to_owned()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(
            html.contains("alert-error") && html.contains("issuer"),
            "{html}"
        );
        assert!(html.contains("value=\"Typed Label\""), "{html}");
    }
    #[cfg(not(feature = "template_views"))]
    let _ = pool;
}

/// The console form shows the provider model's own help text, not a copy.
async fn the_form_shows_the_model_help_text(pool: &Pool) {
    use rustango::core::Model as _;
    let c = console(pool).await;
    let (status, html) = c.html("GET", "/sso-shared", String::new()).await;
    assert_eq!(status, StatusCode::OK);
    for name in [
        "slug",
        "label",
        "kind",
        "issuer_url",
        "client_id",
        "client_secret",
        "scopes",
        "sort_order",
        "enabled",
        "allowed_email_domains",
        "blocked_email_domains",
        "allowed_idp_tenants",
        "allowed_hosted_domains",
        "required_claims",
        "sso_only",
        "auto_deactivate_after_days",
        "session_ttl_secs",
        "superuser_session_ttl_secs",
    ] {
        let help = rustango::auth::sso::SsoProvider::SCHEMA
            .field(name)
            .and_then(|f| f.help_text)
            .unwrap_or_default();
        assert!(
            !help.is_empty() && html.contains(&rustango::templates::extensions::help_html(help)),
            "`{name}` help text missing"
        );
    }
    // The console's own email-linking text: no staff option, every tenant.
    assert!(html.contains("Security: in every tenant, link"), "{html}");
    assert!(html.contains("<code>google</code>"), "no code span");
}

/// A row sealed under another key is listed as unreadable with a next step;
/// the others are listed as usual, and the bad one can be deleted.
async fn an_unreadable_row_does_not_break_the_list(pool: &Pool) {
    use rustango::sql::UpdaterPool as _;
    let c = console(pool).await;
    let good = unique("good");
    let bad = unique("bad");
    c.create(&good).await;
    let bad_id = c.create(&bad).await;
    SharedSsoProvider::objects()
        .filter("id", bad_id)
        .update()
        .set("client_secret", "sealed-under-another-key")
        .execute(pool)
        .await
        .expect("break the secret");
    let (status, html) = c.html("GET", "/sso-shared", String::new()).await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains(&good) && html.contains(&bad), "{html}");
    assert_eq!(html.matches("secret unreadable").count(), 1, "{html}");
    assert!(html.contains("reseal-tenant-secrets"), "{html}");
    let resp = c
        .send(
            "POST",
            &format!("/sso-shared/{bad_id}/delete"),
            String::new(),
        )
        .await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let left = SharedSsoProvider::objects()
        .filter("id", bad_id)
        .values_list(&["id"])
        .fetch(pool)
        .await
        .unwrap();
    assert!(left.is_empty(), "the unreadable row survived its delete");
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        an_unreadable_row_does_not_break_the_list,
        the_form_shows_the_model_help_text,
        an_edit_keeps_the_id_and_a_blank_secret,
        another_operators_edit_stays,
        another_operators_tenant_edit_stays,
        a_bad_edit_rerenders_with_the_typed_values,
        a_bad_create_rerenders_with_the_typed_values,
        the_error_pages_layer_keeps_the_console_form,
    ],
}
