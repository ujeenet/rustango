#![cfg(all(feature = "sqlite", feature = "tenancy", feature = "admin"))]
//! Tenant admin permission gaps (#1858, #1859, #1860, #1863). SQLite, no service.

#[allow(dead_code)]
#[path = "../src/testkit/secrets.rs"]
mod secrets;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use http_body_util::BodyExt;
use rustango::auth::permissions::{auto_create_permissions, set_user_perm, Permission};
use rustango::core::{Filter, Op, SqlValue};
use rustango::orm::audit::{
    AuditLog, AuditOp, AuditSource, PendingEntry, DELETE_CODENAME as CLEAN, VIEW_CODENAME as VIEW,
};
use rustango::sql::{sqlx, FetcherPool as _};
use rustango::tenancy::tenant_console::{
    encode, PasswordFingerprint, SessionSecret, TenantSessionPayload, COOKIE_NAME,
};
use rustango::tenancy::{
    admin::{ConsoleAccess, TenantAdminBuilder},
    routes::RouteConfig,
    ChainResolver, SubdomainResolver, TenantPools,
};
use rustango::Model;
use tower::ServiceExt;

#[derive(Model, Debug, Clone)]
#[rustango(table = "sec_note", display = "title", admin(list_display = "title"))]
#[allow(dead_code)]
pub struct SecNote {
    #[rustango(primary_key)]
    pub id: rustango::Auto<i64>,
    #[rustango(max_length = 200)]
    pub title: String,
    pub owner_id: i64,
}

/// A table scoped by `register_queryset_scope!` to the signed-in user's rows.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "sec_owned",
    display = "title",
    admin(
        list_display = "title",
        list_filter = "owner_id",
        search_fields = "title",
        actions = "delete_selected"
    )
)]
#[allow(dead_code)]
pub struct SecOwned {
    #[rustango(primary_key)]
    pub id: rustango::Auto<i64>,
    #[rustango(max_length = 200)]
    pub title: String,
    pub owner_id: i64,
}

fn own_rows(parts: &axum::http::request::Parts) -> Vec<Filter> {
    let uid = parts
        .extensions
        .get::<rustango::admin::AdminSession>()
        .and_then(|s| s.user_id)
        .unwrap_or(-1);
    vec![Filter::new("owner_id", Op::Eq, SqlValue::I64(uid))]
}
rustango::register_queryset_scope!("sec_owned", own_rows);

/// Two hidden fields (`editable = false`) and one left out of `fieldsets`.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "sec_form",
    display = "title",
    admin(list_display = "title", fieldsets = "Main: title")
)]
#[allow(dead_code)]
pub struct SecForm {
    #[rustango(primary_key)]
    pub id: rustango::Auto<i64>,
    #[rustango(max_length = 200)]
    pub title: String,
    #[rustango(editable = false, default = "0")]
    pub owner_id: i64,
    #[rustango(editable = false, default = "false")]
    pub is_verified: bool,
    #[rustango(max_length = 200)]
    pub note: Option<String>,
}

/// A parent whose inline children are scoped by the child's hook.
#[derive(Model, Debug, Clone)]
#[rustango(table = "sec_parent", display = "title")]
#[allow(dead_code)]
pub struct SecParent {
    #[rustango(primary_key)]
    pub id: rustango::Auto<i64>,
    #[rustango(max_length = 200)]
    pub title: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "sec_kid", display = "title")]
#[allow(dead_code)]
pub struct SecKid {
    #[rustango(primary_key)]
    pub id: rustango::Auto<i64>,
    #[rustango(fk = "sec_parent", on = "id")]
    pub parent_id: i64,
    #[rustango(max_length = 200)]
    pub title: String,
    pub owner_id: i64,
}

rustango::register_queryset_scope!("sec_kid", own_rows);
rustango::register_admin_inline!(
    parent = "sec_parent",
    child = "sec_kid",
    fk = "parent_id",
    kind = rustango::admin::inlines::InlineKind::Tabular,
    label = "Kids",
    fields = &["title"],
    extra = 0,
);

static UNIQ: AtomicU64 = AtomicU64::new(0);

fn unique(prefix: &str) -> String {
    format!(
        "{prefix}{}x{}",
        std::process::id(),
        UNIQ.fetch_add(1, Ordering::SeqCst)
    )
}

struct Env {
    admin: axum::Router,
    /// The same admin with `ConsoleAccess::AnyActiveUser`.
    admin_open: axum::Router,
    tenant: rustango::sql::Pool,
    secret: SessionSecret,
    slug: String,
    /// Slug and org id, as tenant cookies bind them.
    bound: rustango::core::tenant::TenantSlug,
    host: String,
    _pools: Arc<TenantPools<sqlx::Sqlite>>,
    _dir: tempfile::TempDir,
}

/// A migrated registry, one database-mode tenant with every framework
/// table plus `sec_note`, and the tenant admin on legacy routes.
async fn boot() -> Env {
    let dir = tempfile::tempdir().expect("tempdir");
    let reg_url = format!("sqlite://{}?mode=rwc", dir.path().join("reg.db").display());
    let tenant_url = format!("sqlite://{}?mode=rwc", dir.path().join("t.db").display());
    let pools = Arc::new(TenantPools::<sqlx::Sqlite>::new(
        rustango::sql::SqlitePool::connect(&reg_url)
            .await
            .expect("registry"),
    ));
    let migrations = dir.path().join("migrations");
    std::fs::create_dir_all(&migrations).unwrap();
    let mut out = Vec::new();
    rustango::tenancy::manage::run_with_writer(
        pools.as_ref(),
        &reg_url,
        &migrations,
        vec!["migrate-registry".to_owned()],
        &mut out,
    )
    .await
    .expect("migrate-registry");
    let registry = pools.registry_pool();

    let slug = unique("t");
    let host = format!("{slug}.app.test");
    let mut org = rustango::testkit::org_with(|o| {
        o.slug = slug.clone();
        o.storage_mode = rustango::core::tenant::StorageMode::Database;
        o.backend_kind = rustango::core::tenant::BackendKind::Sqlite;
        o.database_url = Some(tenant_url.clone());
        o.host_pattern = Some(host.clone());
    });
    org.insert(&registry).await.expect("seed org");
    let bound = rustango::core::tenant::TenantSlug::of(&org).expect("org id");

    let tenant = rustango::sql::Pool::connect(&tenant_url)
        .await
        .expect("tenant");
    rustango::testkit::migrate_framework(&tenant)
        .await
        .expect("framework tables");
    rustango::testkit::create_tables_for::<SecNote>(&tenant)
        .await
        .expect("sec_note table");
    rustango::testkit::create_tables_for::<SecOwned>(&tenant)
        .await
        .expect("sec_owned table");
    rustango::testkit::create_tables_for::<SecForm>(&tenant)
        .await
        .expect("sec_form table");
    rustango::testkit::create_tables_for::<SecParent>(&tenant)
        .await
        .expect("sec_parent table");
    rustango::testkit::create_tables_for::<SecKid>(&tenant)
        .await
        .expect("sec_kid table");
    rustango::i18n::db::ensure_table(&tenant)
        .await
        .expect("translations table");

    let secret = SessionSecret::from_bytes(b"tenant-admin-security-secret-32b".to_vec());
    let builder = |required: bool| {
        TenantAdminBuilder::new(
            pools.clone(),
            reg_url.clone(),
            ChainResolver::new().push(SubdomainResolver::new("app.test")),
        )
        .routes(RouteConfig::legacy())
        .console_access(if required {
            ConsoleAccess::AccessAdmin
        } else {
            ConsoleAccess::AnyActiveUser
        })
        .with_session(secret.clone())
        .build()
    };
    let (admin, admin_open) = (builder(true), builder(false));
    Env {
        admin,
        admin_open,
        tenant,
        secret,
        slug,
        bound,
        host,
        _pools: pools,
        _dir: dir,
    }
}

impl Env {
    /// A signed-in tenant user holding exactly `perms`. Returns the cookie.
    async fn login(&self, is_superuser: bool, perms: &[&str]) -> String {
        self.login_as(is_superuser, perms).await.0
    }

    /// As [`Self::login`], plus the user's id. A non-superuser also gets
    /// `auth.access_admin`, which the admin needs.
    async fn login_as(&self, is_superuser: bool, perms: &[&str]) -> (String, i64) {
        let mut perms = perms.to_vec();
        perms.push(rustango::auth::permissions::ACCESS_ADMIN_CODENAME);
        self.login_exactly(is_superuser, &perms).await
    }

    /// A signed-in tenant user holding exactly `perms`, and its id.
    async fn login_exactly(&self, is_superuser: bool, perms: &[&str]) -> (String, i64) {
        let mut user = rustango::testkit::user();
        user.username = unique("u");
        user.is_superuser = is_superuser;
        user.password_hash =
            rustango::auth::passwords::hash(&secrets::password("pw-123456789")).unwrap();
        user.insert(&self.tenant).await.expect("seed user");
        let uid = user.id.get().copied().unwrap();
        for p in perms {
            set_user_perm(
                rustango::auth::permissions::Grantor::System,
                rustango::auth::permissions::UserId::new(uid),
                p,
                true,
                &self.tenant,
            )
            .await
            .expect("grant");
        }
        let login = TenantSessionPayload::new(
            rustango::auth::UserId::new(uid),
            &self.bound,
            3600,
            PasswordFingerprint::of(&self.secret, &user.password_hash),
        );
        let cookie = format!(
            "{COOKIE_NAME}={}; rustango_csrf=t",
            encode(&self.secret, &login)
        );
        (cookie, uid)
    }

    async fn owned(&self, title: &str, owner_id: i64) -> i64 {
        let mut row = SecOwned {
            id: rustango::Auto::default(),
            title: title.to_owned(),
            owner_id,
        };
        row.insert(&self.tenant).await.expect("seed sec_owned");
        row.id.get().copied().unwrap()
    }

    async fn owned_titles(&self) -> Vec<String> {
        let mut t: Vec<String> = SecOwned::objects()
            .fetch(&self.tenant)
            .await
            .expect("fetch sec_owned")
            .into_iter()
            .map(|r| r.title)
            .collect();
        t.sort();
        t
    }

    async fn send(&self, req: Request<Body>) -> (StatusCode, String) {
        Self::send_to(&self.admin, req).await
    }

    async fn send_to(admin: &axum::Router, req: Request<Body>) -> (StatusCode, String) {
        let res = admin.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    async fn get(&self, uri: &str, cookie: &str) -> (StatusCode, String) {
        self.send(
            Request::builder()
                .uri(uri)
                .header(header::HOST, &self.host)
                .header(header::COOKIE, cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
    }

    async fn post(&self, uri: &str, cookie: &str, body: &str) -> (StatusCode, String) {
        self.send(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header(header::HOST, &self.host)
                .header(header::COOKIE, cookie)
                .header("x-csrf-token", "t")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(body.to_owned()))
                .unwrap(),
        )
        .await
    }

    async fn audit(&self, table: &'static str, pk: &str) {
        rustango::orm::audit::emit_one(
            &self.tenant,
            &PendingEntry::new(
                table,
                pk.to_owned(),
                AuditOp::Update,
                AuditSource::System,
                serde_json::json!({ "marker": format!("{table}-{pk}") }),
            ),
        )
        .await
        .expect("emit audit");
    }

    async fn audit_rows(&self) -> i64 {
        rustango::orm::audit::count(&self.tenant, &rustango::orm::audit::AuditFilter::default())
            .await
            .expect("count audit")
    }
}

/// #1858: a user without the feed codename gets 403 on the feed.
#[tokio::test]
async fn the_audit_feed_needs_audit_view() {
    let env = boot().await;
    env.audit("rustango_users", "1").await;
    let cookie = env.login(false, &["sec_note.view"]).await;
    let (status, body) = env.get("/__admin/__audit", &cookie).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(!body.contains("rustango_users-1"), "{body}");
    let (status, body) = env.get("/__admin/", &cookie).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!body.contains("rustango_users/1"), "recent actions: {body}");
}

/// #1858: the feed codename shows only rows of tables the user may view.
#[tokio::test]
async fn the_audit_feed_shows_only_viewable_tables() {
    let env = boot().await;
    env.audit("rustango_users", "1").await;
    env.audit("sec_note", "7").await;
    let cookie = env.login(false, &[VIEW, "sec_note.view"]).await;
    let (status, body) = env.get("/__admin/__audit", &cookie).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("sec_note-7"), "{body}");
    assert!(!body.contains("rustango_users-1"), "{body}");
    assert!(!body.contains(">rustango_users<"), "facet rail: {body}");
}

/// #1858: cleanup without the cleanup codename is refused and deletes nothing.
#[tokio::test]
async fn audit_cleanup_needs_audit_delete() {
    let env = boot().await;
    env.audit("sec_note", "1").await;
    let cookie = env.login(false, &[VIEW, "sec_note.view"]).await;
    // The grants above are audited too.
    let trail = env.audit_rows().await;
    let (status, _) = env
        .post(
            "/__admin/__audit/cleanup",
            &cookie,
            "mode=older_than&days=0",
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(env.audit_rows().await, trail, "the trail must survive");
}

/// #1979: the feed codenames are seeded under the audit table.
#[tokio::test]
async fn feed_codenames_are_seeded_under_the_audit_table() {
    let env = boot().await;
    auto_create_permissions(&env.tenant).await.expect("seed");
    for codename in [VIEW, CLEAN] {
        let rows: Vec<Permission> = Permission::objects()
            .filter("codename", codename)
            .fetch(&env.tenant)
            .await
            .expect("permissions");
        let tables: Vec<&str> = rows.iter().map(|r| r.perm_table.as_str()).collect();
        assert_eq!(tables, ["rustango_audit_log"], "{codename}");
    }
}

/// #1979: the feed codenames don't open or delete through the `AuditLog` model.
#[tokio::test]
async fn feed_codenames_do_not_open_the_audit_model() {
    let env = boot().await;
    env.audit("sec_note", "3").await;
    let cookie = env.login(false, &[VIEW, CLEAN, "sec_note.view"]).await;
    let trail = env.audit_rows().await;
    let (status, body) = env.get("/__admin/__audit", &cookie).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = env.get("/__admin/rustango_audit_log", &cookie).await;
    assert!(status.is_client_error(), "{status}: {body}");
    assert!(!body.contains("sec_note-3"), "{body}");

    let rows: Vec<AuditLog> = AuditLog::objects()
        .fetch(&env.tenant)
        .await
        .expect("audit rows");
    let uri = format!(
        "/__admin/rustango_audit_log/{}/delete",
        rows[0].id.get().unwrap()
    );
    let (status, _) = env.post(&uri, &cookie, "").await;
    assert!(status.is_client_error(), "{status}");
    assert_eq!(env.audit_rows().await, trail, "the trail must survive");
}

/// #1858: a string PK cannot break out of the feed's `href`.
#[tokio::test]
async fn an_audit_pk_cannot_inject_markup() {
    let env = boot().await;
    env.audit("sec_note", r#"x" onmouseover="alert(1)"#).await;
    let cookie = env.login(true, &[]).await;
    let (status, body) = env.get("/__admin/__audit", &cookie).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!body.contains(r#"" onmouseover=""#), "{body}");
}

/// #1863, #2360: translations are registry-wide, so the tenant admin
/// serves no editor, not even to its superuser.
#[tokio::test]
async fn the_tenant_admin_serves_no_translations_editor() {
    let env = boot().await;
    let editor = "/__admin/rustango_translations/editor";
    for superuser in [false, true] {
        let cookie = env.login(superuser, &["rustango_translations.view"]).await;
        let (status, body) = env.post(editor, &cookie, "tr:en:greeting=pwned").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{superuser}: {body}");
        let (status, _) = env.get(editor, &cookie).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{superuser}: GET");
    }
    let rows = rustango::i18n::db::all(&env.tenant).await.unwrap();
    assert!(rows.is_empty(), "nothing written: {rows:?}");
}

/// A user holding `sec_owned` perms: `(env, cookie, own pk, other pk, other owner)`.
async fn owned_env() -> (Env, String, i64, i64, i64) {
    let env = boot().await;
    let perms = ["sec_owned.view", "sec_owned.change", "sec_owned.delete"];
    let (cookie, uid) = env.login_as(false, &perms).await;
    let mine = env.owned("mine-note", uid).await;
    let theirs = env.owned("their-secret", uid + 1000).await;
    (env, cookie, mine, theirs, uid + 1000)
}

/// #1859: a row the queryset hook hides is a 404 on every by-pk route.
#[tokio::test]
async fn the_queryset_hook_scopes_by_pk_routes() {
    let (env, cookie, mine, theirs, _) = owned_env().await;
    let base = "/__admin/sec_owned";
    assert_eq!(
        env.get(&format!("{base}/{mine}"), &cookie).await.0,
        StatusCode::OK
    );
    for uri in [format!("{base}/{theirs}"), format!("{base}/{theirs}/edit")] {
        let (status, body) = env.get(&uri, &cookie).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {body}");
        assert!(!body.contains("their-secret"), "{uri}: {body}");
    }
    let (status, _) = env
        .post(
            &format!("{base}/{theirs}"),
            &cookie,
            "title=hacked&owner_id=1",
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "update");
    let (status, _) = env
        .post(&format!("{base}/{theirs}/delete"), &cookie, "")
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "delete");
    assert_eq!(env.owned_titles().await, ["mine-note", "their-secret"]);
}

/// #1859: bulk actions skip rows outside the hook's scope.
#[tokio::test]
async fn the_queryset_hook_scopes_actions() {
    let (env, cookie, mine, theirs, _) = owned_env().await;
    let form = format!("action=delete_selected&_selected={mine}&_selected={theirs}");
    env.post("/__admin/sec_owned/__action", &cookie, &form)
        .await;
    assert_eq!(env.owned_titles().await, ["their-secret"]);
}

/// #1859: autocomplete sees only scoped rows.
#[tokio::test]
async fn the_queryset_hook_scopes_autocomplete() {
    let (env, cookie, _, _, _) = owned_env().await;
    let (_, body) = env
        .get("/__admin/sec_owned/__autocomplete?q=", &cookie)
        .await;
    assert!(body.contains("mine-note"), "{body}");
    assert!(!body.contains("their-secret"), "autocomplete: {body}");
}

/// #1859: facet counts see only scoped rows.
#[tokio::test]
async fn the_queryset_hook_scopes_facets() {
    let (env, cookie, _, _, their_owner) = owned_env().await;
    let (status, body) = env.get("/__admin/sec_owned", &cookie).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        !body.contains(&format!("owner_id={their_owner}")),
        "facet: {body}"
    );
}

async fn sec_forms(env: &Env) -> Vec<SecForm> {
    SecForm::objects()
        .order_by(&[("id", false)])
        .fetch(&env.tenant)
        .await
        .expect("fetch sec_form")
}

/// #1860: an edit POST cannot write, or clear, fields the form hides.
#[tokio::test]
async fn an_edit_writes_only_rendered_fields() {
    let env = boot().await;
    let cookie = env.login(true, &[]).await;
    let mut row = SecForm {
        id: rustango::Auto::default(),
        title: "old".into(),
        owner_id: 5,
        is_verified: true,
        note: Some("keep".into()),
    };
    row.insert(&env.tenant).await.expect("seed sec_form");
    let pk = row.id.get().copied().unwrap();
    let (status, body) = env
        .post(
            &format!("/__admin/sec_form/{pk}"),
            &cookie,
            "title=new&owner_id=99&note=pwned",
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
    let got = &sec_forms(&env).await[0];
    assert_eq!(got.title, "new");
    assert_eq!(got.owner_id, 5, "editable = false must not be written");
    assert!(got.is_verified, "a hidden bool must not reset to false");
    assert_eq!(got.note.as_deref(), Some("keep"), "outside fieldsets");
}

/// Serializes the tests that connect global admin signal receivers.
static SIGNALS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Every admin pre/post save and delete signal while `run` runs, as
/// `"{kind}:{table}:{tenant:?}"`. Another tenant's signals are skipped.
async fn admin_signals<F: std::future::Future<Output = ()>>(
    slug: &str,
    run: impl FnOnce() -> F,
) -> Vec<String> {
    use rustango::orm::signals::admin as sig;
    let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
    let push = |kind: &'static str| {
        let (seen, slug) = (seen.clone(), slug.to_owned());
        move |table: &str, tenant: Option<String>| {
            if tenant.as_deref().is_none_or(|t| t == slug) {
                let line = format!("{kind}:{table}:{tenant:?}");
                seen.lock().unwrap().push(line);
            }
        }
    };
    let (p1, p2, p3, p4) = (
        push("pre_save"),
        push("post_save"),
        push("pre_delete"),
        push("post_delete"),
    );
    let ids = (
        sig::connect_admin_pre_save(move |c: sig::AdminSaveContext| {
            p1(c.table, c.tenant);
            async {}
        }),
        sig::connect_admin_post_save(move |c: sig::AdminSaveContext| {
            p2(c.table, c.tenant);
            async {}
        }),
        sig::connect_admin_pre_delete(move |c: sig::AdminDeleteContext| {
            p3(c.table, c.tenant);
            async {}
        }),
        sig::connect_admin_post_delete(move |c: sig::AdminDeleteContext| {
            p4(c.table, c.tenant);
            async {}
        }),
    );
    run().await;
    sig::disconnect_admin_pre_save(ids.0);
    sig::disconnect_admin_post_save(ids.1);
    sig::disconnect_admin_pre_delete(ids.2);
    sig::disconnect_admin_post_delete(ids.3);
    let seen = seen.lock().unwrap().clone();
    seen
}

/// A tenant admin's create, edit and delete signals name the tenant.
#[tokio::test]
async fn admin_signals_name_the_tenant() {
    let _g = SIGNALS.lock().await;
    let env = boot().await;
    let cookie = env.login(true, &[]).await;
    let seen = admin_signals(&env.slug, || async {
        let (status, body) = env.post("/__admin/sec_form", &cookie, "title=c").await;
        assert_eq!(status, StatusCode::SEE_OTHER, "create: {body}");
        let pk = sec_forms(&env).await[0].id.get().copied().unwrap();
        let (status, body) = env
            .post(&format!("/__admin/sec_form/{pk}"), &cookie, "title=new")
            .await;
        assert_eq!(status, StatusCode::SEE_OTHER, "edit: {body}");
        let (status, body) = env
            .post(&format!("/__admin/sec_form/{pk}/delete"), &cookie, "")
            .await;
        assert_eq!(status, StatusCode::SEE_OTHER, "delete: {body}");
    })
    .await;
    let t = Some(env.slug.clone());
    let want: Vec<String> = [
        "pre_save",
        "post_save",
        "pre_save",
        "post_save",
        "pre_delete",
        "post_delete",
    ]
    .iter()
    .map(|k| format!("{k}:sec_form:{t:?}"))
    .collect();
    assert_eq!(seen, want);
}

/// A tenant admin's bulk action and inline child signals name the tenant.
#[tokio::test]
async fn admin_row_signals_name_the_tenant() {
    let _g = SIGNALS.lock().await;
    let env = boot().await;
    let (cookie, uid) = env.login_as(true, &[]).await;
    let owned = env.owned("o", uid).await;
    let mut parent = SecParent {
        id: rustango::Auto::default(),
        title: "p".into(),
    };
    parent.insert(&env.tenant).await.expect("seed parent");
    let pid = parent.id.get().copied().unwrap();
    let mut kid = SecKid {
        id: rustango::Auto::default(),
        parent_id: pid,
        title: "k".into(),
        owner_id: uid,
    };
    kid.insert(&env.tenant).await.expect("seed kid");
    let kid = kid.id.get().copied().unwrap();
    let seen = admin_signals(&env.slug, || async {
        let form = format!("action=delete_selected&_selected={owned}");
        let (status, body) = env
            .post("/__admin/sec_owned/__action", &cookie, &form)
            .await;
        assert!(status.is_redirection(), "action: {status}: {body}");
        let form = format!(
            "title=p&sec_kid-TOTAL_FORMS=1&sec_kid-INITIAL_FORMS=1\
             &sec_kid-0-id={kid}&sec_kid-0-title=new"
        );
        let (status, body) = env
            .post(&format!("/__admin/sec_parent/{pid}"), &cookie, &form)
            .await;
        assert_eq!(status, StatusCode::SEE_OTHER, "inline: {body}");
    })
    .await;
    let t = Some(env.slug.clone());
    let want: Vec<String> = [
        "pre_delete:sec_owned",
        "post_delete:sec_owned",
        "pre_save:sec_parent",
        "pre_save:sec_kid",
        "post_save:sec_parent",
        "post_save:sec_kid",
    ]
    .iter()
    .map(|k| format!("{k}:{t:?}"))
    .collect();
    assert_eq!(seen, want);
}

/// #1860: a create POST cannot set fields the form hides.
#[tokio::test]
async fn a_create_writes_only_rendered_fields() {
    let env = boot().await;
    let cookie = env.login(true, &[]).await;
    let (status, body) = env
        .post(
            "/__admin/sec_form",
            &cookie,
            "title=c&owner_id=99&is_verified=on&note=pwned",
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
    let got = &sec_forms(&env).await[0];
    assert_eq!(got.title, "c");
    assert_eq!(got.owner_id, 0);
    assert!(!got.is_verified);
    assert_eq!(got.note, None);
}

/// Inline children outside the child hook's scope are neither shown nor editable.
#[tokio::test]
async fn the_queryset_hook_scopes_inline_children() {
    let env = boot().await;
    let perms = [
        "sec_parent.view",
        "sec_parent.change",
        "sec_kid.view",
        "sec_kid.change",
    ];
    let (cookie, uid) = env.login_as(false, &perms).await;
    let mut parent = SecParent {
        id: rustango::Auto::default(),
        title: "p".into(),
    };
    parent.insert(&env.tenant).await.expect("seed parent");
    let pid = parent.id.get().copied().unwrap();
    let mut theirs = 0;
    for (title, owner) in [("mine-kid", uid), ("their-kid", uid + 1000)] {
        let mut kid = SecKid {
            id: rustango::Auto::default(),
            parent_id: pid,
            title: title.into(),
            owner_id: owner,
        };
        kid.insert(&env.tenant).await.expect("seed kid");
        theirs = kid.id.get().copied().unwrap();
    }
    for uri in [
        format!("/__admin/sec_parent/{pid}"),
        format!("/__admin/sec_parent/{pid}/edit"),
    ] {
        let (status, body) = env.get(&uri, &cookie).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        assert!(body.contains("mine-kid"), "{uri}: {body}");
        assert!(!body.contains("their-kid"), "{uri}: {body}");
    }
    let form = format!(
        "title=p&sec_kid-TOTAL_FORMS=1&sec_kid-INITIAL_FORMS=1\
         &sec_kid-0-id={theirs}&sec_kid-0-title=hacked"
    );
    env.post(&format!("/__admin/sec_parent/{pid}"), &cookie, &form)
        .await;
    let titles: Vec<String> = SecKid::objects()
        .fetch(&env.tenant)
        .await
        .unwrap()
        .into_iter()
        .map(|k| k.title)
        .collect();
    assert!(titles.contains(&"their-kid".to_owned()), "{titles:?}");
}

/// The detail page's audit panel needs the feed codename too.
#[tokio::test]
async fn the_detail_audit_panel_needs_audit_view() {
    let env = boot().await;
    let mut note = SecNote {
        id: rustango::Auto::default(),
        title: "n".into(),
        owner_id: 1,
    };
    note.insert(&env.tenant).await.expect("seed note");
    let pk = note.id.get().copied().unwrap();
    env.audit("sec_note", &pk.to_string()).await;
    let marker = format!("sec_note-{pk}");
    let uri = format!("/__admin/sec_note/{pk}");

    let cookie = env.login(false, &["sec_note.view"]).await;
    let (status, body) = env.get(&uri, &cookie).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!body.contains(&marker), "{body}");

    let cookie = env.login(false, &["sec_note.view", VIEW]).await;
    assert!(env.get(&uri, &cookie).await.1.contains(&marker));
}

/// The cleanup form renders only for users who may run it.
#[tokio::test]
async fn the_cleanup_form_needs_audit_delete() {
    let env = boot().await;
    let reader = env.login(false, &[VIEW]).await;
    let (_, body) = env.get("/__admin/__audit", &reader).await;
    assert!(!body.contains("__audit/cleanup"), "{body}");
    let cleaner = env.login(false, &[VIEW, CLEAN]).await;
    let (_, body) = env.get("/__admin/__audit", &cleaner).await;
    assert!(body.contains("__audit/cleanup"), "{body}");
}

impl Env {
    /// POST `body` to `uri` and GET where it redirects; that page's body.
    async fn follow(&self, uri: &str, cookie: &str, body: &str) -> String {
        let res = self
            .admin
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header(header::HOST, &self.host)
                    .header(header::COOKIE, cookie)
                    .header("x-csrf-token", "t")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(body.to_owned()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let to = res.headers()[header::LOCATION].to_str().unwrap().to_owned();
        assert!(to.contains("flash_sig="), "unsigned message: {to}");
        let set = res.headers().get_all(header::SET_COOKIE).iter();
        let set = set.filter_map(|c| c.to_str().ok()?.split(';').next());
        let cookies: Vec<&str> = std::iter::once(cookie).chain(set).collect();
        self.get(&to, &cookies.join("; ")).await.1
    }
}

/// Only messages the admin itself signed show on the login page.
#[tokio::test]
async fn the_login_page_shows_no_crafted_message() {
    let env = boot().await;
    let (_, page) = env
        .get("/__login?error=Account+locked.+Call+555-0100", "")
        .await;
    assert!(!page.contains("Call 555"), "crafted text shown: {page}");
    let page = env
        .follow(
            "/__login",
            "rustango_csrf=t",
            &format!(
                "_csrf=t&username=nobody&password={pw_wrong}&next=/",
                pw_wrong = secrets::password("wrong")
            ),
        )
        .await;
    assert!(page.contains("Invalid credentials"), "{page}");
    assert!(page.contains(r#"value="nobody""#), "{page}");
}

/// Only messages the admin itself signed show on the password page.
#[tokio::test]
async fn the_password_page_shows_no_crafted_message() {
    let env = boot().await;
    let cookie = env.login(false, &[]).await;
    for q in ["error=Call+555-0100", "ok=Call+555-0100"] {
        let (_, page) = env.get(&format!("/__change-password?{q}"), &cookie).await;
        assert!(!page.contains("Call 555"), "{q}: crafted text shown");
    }
    let page = env
        .follow(
            "/__change-password",
            &cookie,
            &format!(
                "_csrf=t&current_password={pw_pw_123456789}&new_password=a&confirm_password=b",
                pw_pw_123456789 = secrets::password("pw-123456789")
            ),
        )
        .await;
    assert!(page.contains("did not match"), "{page}");
}

/// A second org on the env's registry, with every framework table; its
/// host and pool.
async fn second_org(env: &Env) -> (String, rustango::sql::Pool) {
    let url = format!(
        "sqlite://{}?mode=rwc",
        env._dir.path().join("t2.db").display()
    );
    let slug = unique("t");
    let host = format!("{slug}.app.test");
    let mut org = rustango::testkit::org_with(|o| {
        o.slug = slug.clone();
        o.storage_mode = rustango::core::tenant::StorageMode::Database;
        o.backend_kind = rustango::core::tenant::BackendKind::Sqlite;
        o.database_url = Some(url.clone());
        o.host_pattern = Some(host.clone());
    });
    org.insert(&env._pools.registry_pool())
        .await
        .expect("seed org");
    let pool = rustango::sql::Pool::connect(&url).await.expect("tenant");
    rustango::testkit::migrate_framework(&pool)
        .await
        .expect("framework tables");
    (host, pool)
}

/// A superuser `name` with password `pw-123456789`; its id.
async fn seed_user(pool: &rustango::sql::Pool, name: &str) -> i64 {
    let mut user = rustango::testkit::user();
    user.username = name.to_owned();
    user.is_superuser = true;
    user.password_hash =
        rustango::auth::passwords::hash(&secrets::password("pw-123456789")).unwrap();
    user.insert(pool).await.expect("seed user");
    user.id.get().copied().unwrap()
}

impl Env {
    /// `POST /__login` on `host`; the status and whether a session was set.
    async fn login_at(&self, host: &str, name: &str, pw: &str) -> (StatusCode, bool) {
        let req = Request::builder()
            .method("POST")
            .uri("/__login")
            .header(header::HOST, host)
            .header(header::COOKIE, "rustango_csrf=t")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!("_csrf=t&username={name}&password={pw}")))
            .unwrap();
        let res = self.admin.clone().oneshot(req).await.unwrap();
        let session = res.headers().get_all(header::SET_COOKIE).iter().any(|c| {
            c.to_str()
                .unwrap_or("")
                .starts_with(&format!("{COOKIE_NAME}="))
        });
        (res.status(), session)
    }
}

/// The same username and user id in two orgs on one registry: a lockout
/// in one leaves the other open.
#[tokio::test]
async fn a_lockout_in_one_org_leaves_the_other() {
    let env = boot().await;
    let (other, other_pool) = second_org(&env).await;
    let name = unique("lk");
    let id = seed_user(&env.tenant, &name).await;
    assert_eq!(id, seed_user(&other_pool, &name).await, "same id in both");

    for _ in 0..rustango::auth::account_lockout::DEFAULT_MAX_ATTEMPTS {
        let (status, session) = env
            .login_at(&env.host, &name, &secrets::password("wrong"))
            .await;
        assert_eq!((status, session), (StatusCode::SEE_OTHER, false));
    }
    let (status, _) = env
        .login_at(&env.host, &name, &secrets::password("pw-123456789"))
        .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "locked");
    let (status, session) = env
        .login_at(&other, &name, &secrets::password("pw-123456789"))
        .await;
    assert!(session, "the other org shares the lock: {status}");
}

fn get_req(env: &Env, uri: &str, cookie: &str) -> Request<Body> {
    Request::builder()
        .uri(uri)
        .header(header::HOST, &env.host)
        .header(header::COOKIE, cookie)
        .body(Body::empty())
        .unwrap()
}

/// A signed-in non-superuser without `auth.access_admin` gets a 403;
/// with `ConsoleAccess::AnyActiveUser` they get in.
#[tokio::test]
async fn the_admin_needs_access_admin() {
    let env = boot().await;
    let (cookie, _) = env.login_exactly(false, &["sec_note.view"]).await;
    let (status, body) = env.get("/__admin/", &cookie).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.contains("auth.access_admin"), "{body}");
    let (status, body) = Env::send_to(&env.admin_open, get_req(&env, "/__admin/", &cookie)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // A superuser needs no grant.
    let (root, _) = env.login_exactly(true, &[]).await;
    assert_eq!(env.get("/__admin/", &root).await.0, StatusCode::OK);
}

/// Codenames in a user permission row, by user.
async fn user_perm_rows(env: &Env, user: i64) -> Vec<String> {
    use rustango::auth::permissions::UserPermission;
    UserPermission::objects()
        .filter("user_id", user)
        .fetch(&env.tenant)
        .await
        .expect("user perms")
        .into_iter()
        .map(|p| p.codename)
        .collect()
}

/// Through the admin, a non-superuser with change rights on the grant
/// tables grants only codenames they hold, and never to themselves.
#[tokio::test]
async fn the_admin_refuses_grant_escalation() {
    let env = boot().await;
    let grant_tables = [
        "rustango_user_permissions.add",
        "rustango_user_permissions.change",
        "rustango_user_permissions.delete",
        "rustango_user_permissions.view",
        "rustango_user_roles.add",
        "rustango_user_roles.view",
        "sec_note.view",
    ];
    let (cookie, me) = env.login_as(false, &grant_tables).await;
    let (_, other) = env.login_as(false, &[]).await;
    let post = |user: i64, codename: &str| format!("user_id={user}&codename={codename}&granted=on");
    let (status, body) = env
        .post(
            "/__admin/rustango_user_permissions",
            &cookie,
            &post(other, "sec_note.delete"),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "the form again: {body}");
    assert!(body.contains("you do not hold"), "{body}");
    assert!(!user_perm_rows(&env, other)
        .await
        .contains(&"sec_note.delete".to_owned()));
    // Not to themselves either, held or not.
    let (_, body) = env
        .post(
            "/__admin/rustango_user_permissions",
            &cookie,
            &post(me, "sec_note.delete"),
        )
        .await;
    assert!(body.contains("your own"), "{body}");
    assert!(!user_perm_rows(&env, me)
        .await
        .contains(&"sec_note.delete".to_owned()));
    // Nor change their own roles.
    let role = rustango::auth::permissions::create_role(&unique("r"), "", &env.tenant)
        .await
        .unwrap();
    let (_, body) = env
        .post(
            "/__admin/rustango_user_roles",
            &cookie,
            &format!("user_id={me}&role_id={role}"),
        )
        .await;
    assert!(body.contains("your own"), "{body}");
    // A held codename goes through, and is audited.
    let (status, body) = env
        .post(
            "/__admin/rustango_user_permissions",
            &cookie,
            &post(other, "sec_note.view"),
        )
        .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
    assert!(user_perm_rows(&env, other)
        .await
        .contains(&"sec_note.view".to_owned()));
    let filter = rustango::orm::audit::AuditFilter::default()
        .with_entity_table(Some("rustango_user_permissions".to_owned()))
        .with_source(Some(format!("user:{me}")));
    let n = rustango::orm::audit::count(&env.tenant, &filter)
        .await
        .unwrap();
    assert_eq!(n, 1, "one audit row for the grant");
}
