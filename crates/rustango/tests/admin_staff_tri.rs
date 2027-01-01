//! Staff logins on the bare admin, on every backend: the access rule at
//! sign-in and per request, codename-scoped pages, admin-only tables, the
//! anti-escalation rule on the staff grant tables, and the CLI verbs.

#![cfg(all(
    any(feature = "postgres", feature = "mysql", feature = "sqlite"),
    feature = "admin-staff",
    feature = "testkit"
))]

#[allow(dead_code)]
#[path = "../src/testkit/secrets.rs"]
mod secrets;
use axum::response::IntoResponse;
use rustango::auth::signed_cookie::SessionSecret;
use rustango::orm::audit;
use std::path::Path;

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use rustango::admin::access::ConsoleAccess;
use rustango::admin::staff::{AdminRole, AdminRolePermission, AdminUserPermission, AdminUserRole};
use rustango::admin::{AdminHtml, AdminPage, AdminUser, AdminViewCtx, Builder};
use rustango::sql::{atomic, Auto, ExecError, FetcherPool as _, Pool};
use rustango::{testkit, tri_dialect_test, Model};
use tower::ServiceExt as _;

#[derive(Model, Debug, Clone)]
#[rustango(
    table = "ast_note",
    audit(track = "body"),
    admin(actions = "delete_selected")
)]
#[allow(dead_code)]
pub struct Note {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub body: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "ast_secret")]
#[allow(dead_code)]
pub struct Secret {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub body: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "ast_shelf", admin(actions = "delete_selected"))]
#[allow(dead_code)]
pub struct Shelf {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub name: String,
}

/// Every kind of bulk action.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "ast_draft",
    admin(actions = "delete_selected, restore_selected, publish, purge")
)]
#[allow(dead_code)]
pub struct Draft {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub title: String,
    #[rustango(soft_delete)]
    pub deleted_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Goes with its shelf.
#[derive(Model, Debug, Clone)]
#[rustango(table = "ast_book")]
#[allow(dead_code)]
pub struct Book {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "ast_shelf", on = "id", on_delete = "cascade")]
    pub shelf_id: i64,
    #[rustango(max_length = 32)]
    pub title: String,
}

rustango::register_admin_inline!(
    parent = "ast_shelf",
    child = "ast_book",
    fk = "shelf_id",
    extra = 1,
);

rustango::register_admin_view!(
    "ast_note",
    "report",
    Method::GET,
    "Report",
    |_pool, _req| async move {
        use axum::response::Html;
        Html("<p>ast report</p>").into_response()
    },
    perm = "report",
);

// Says which codenames the admin's own check grants the user.
rustango::register_admin_view!("ast_note", "holds", Method::GET, "Holds", |_pool,
                                                                           req: Request<
    Body,
>| async move {
    let Some(ctx) = AdminViewCtx::from_extensions(req.extensions()) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let held: Vec<String> = [
        ("ast_note", "view"),
        ("ast_note", "change"),
        ("ast_note", "publish"),
        ("ast_secret", "publish"),
        ("rustango_admin_users", "view"),
    ]
    .iter()
    .filter(|(t, c)| ctx.holds(t, c))
    .map(|(t, c)| format!("{t}.{c}"))
    .collect();
    let body = AdminHtml::text(&format!("holds=[{}]", held.join(" ")));
    ctx.render(AdminPage::new("Holds", body))
},);

/// Served by its own pages alone.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "ast_own",
    display = "label",
    access = "own_pages",
    audit(track = "label"),
    permissions,
    extra_permissions = "run:Can run",
    admin(actions = "delete_selected")
)]
#[allow(dead_code)]
pub struct Own {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub label: String,
}

/// Points at [`Own`], whose rows no generic page may name.
#[derive(Model, Debug, Clone)]
#[rustango(table = "ast_pointer")]
#[allow(dead_code)]
pub struct Pointer {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "ast_own", on = "id")]
    pub own_id: i64,
}

async fn own_page(_pool: Pool, req: Request<Body>) -> axum::response::Response {
    let Some(ctx) = AdminViewCtx::from_extensions(req.extensions()) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let held: Vec<&str> = ["view", "add", "change", "delete", "run"]
        .into_iter()
        .filter(|c| ctx.holds("ast_own", c))
        .collect();
    let text = format!("own {} [{}]", req.uri().path(), held.join(" "));
    ctx.render(AdminPage::new("Own", AdminHtml::text(&text)))
}

// Its pages take the generic paths, the detail's under another param name.
rustango::register_admin_view!("ast_own", "", Method::GET, "Own", own_page);
rustango::register_admin_view!("ast_own", "new", Method::GET, "Add", own_page, perm = "add");
rustango::register_admin_view!("ast_own", "{id}", Method::GET, "Detail", own_page);
rustango::register_admin_view!(
    "ast_own",
    "{id}/run",
    Method::POST,
    "Run",
    own_page,
    perm = "run"
);

async fn setup(pool: &Pool) {
    use rustango::testkit::matrix::{drop_table, fresh_table};
    // Shared with other suites: create what is missing, never drop.
    testkit::migrate_framework(pool)
        .await
        .expect("framework tables");
    testkit::add_missing_columns::<AdminUser>(pool)
        .await
        .expect("admin user columns");
    audit::ensure_table(pool).await.expect("audit table");
    #[cfg(feature = "totp")]
    rustango::admin::totp_store::ensure_table(pool)
        .await
        .expect("totp table");
    fresh_table::<Note>(pool).await;
    fresh_table::<Secret>(pool).await;
    drop_table(pool, "ast_book").await;
    drop_table(pool, "ast_pointer").await;
    fresh_table::<Own>(pool).await;
    fresh_table::<Pointer>(pool).await;
    fresh_table::<Shelf>(pool).await;
    fresh_table::<Draft>(pool).await;
    fresh_table::<Book>(pool).await;
}

/// Unique per run: the shared tables keep earlier runs' rows.
fn unique(prefix: &str) -> String {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("{prefix}{n}")
}

fn secret() -> SessionSecret {
    SessionSecret::from_bytes(vec![9u8; 32])
}

fn builder(pool: &Pool) -> Builder {
    Builder::new(pool.clone())
        .admin_prefix("")
        .with_session_auth(secret())
}

fn staff_app(pool: &Pool) -> Router {
    builder(pool)
        .console_access(ConsoleAccess::AccessAdmin)
        .build()
}

async fn user(pool: &Pool, prefix: &str, superuser: bool) -> AdminUser {
    let mut u = AdminUser::new_with_password(
        unique(prefix),
        &secrets::password("admin-staff-tri-pw-1"),
        superuser,
    )
    .unwrap();
    u.insert(pool).await.expect("admin user");
    // The shared database may hold another suite's SSO link to this reused id.
    #[cfg(feature = "sso")]
    rustango::auth::sso::SsoLink::objects()
        .filter("user_id", id_of(&u))
        .delete_on(pool)
        .await
        .expect("stray sso links");
    u
}

fn id_of(u: &AdminUser) -> i64 {
    *u.id.get().expect("pk")
}

/// A role holding `codenames`, with `u` in it.
async fn role_for(pool: &Pool, u: &AdminUser, codenames: &[&str]) -> i64 {
    let mut role = AdminRole::new(unique("role"), "");
    role.insert(pool).await.expect("role");
    let rid = *role.id.get().expect("pk");
    for c in codenames {
        AdminRolePermission::new(rid, *c)
            .insert(pool)
            .await
            .expect("role perm");
    }
    AdminUserRole::new(id_of(u), rid)
        .insert(pool)
        .await
        .expect("membership");
    rid
}

/// `u` with `auth.access_admin` and `codenames`.
async fn staff(pool: &Pool, prefix: &str, codenames: &[&str]) -> AdminUser {
    let u = user(pool, prefix, false).await;
    let mut all = vec!["auth.access_admin"];
    all.extend_from_slice(codenames);
    role_for(pool, &u, &all).await;
    u
}

struct Reply {
    status: StatusCode,
    location: String,
    body: String,
    session: Option<String>,
}

async fn send(app: &Router, method: &str, uri: &str, form: &str, cookie: &str) -> Reply {
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header(header::COOKIE, format!("rustango_csrf=t; {cookie}"))
                .header("x-csrf-token", "t")
                .header(header::ACCEPT, "text/html")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(form.to_owned()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = res.status();
    let location = res
        .headers()
        .get(header::LOCATION)
        .map(|v| v.to_str().unwrap().to_owned())
        .unwrap_or_default();
    let session = res
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|v| v.starts_with("rustango_admin_session=") && !v.contains("Max-Age=0"))
        .map(|v| v.split(';').next().unwrap().to_owned());
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let body = String::from_utf8_lossy(&bytes)
        .replace("&#96;", "`")
        .replace("&#x60;", "`");
    Reply {
        status,
        location,
        body,
        session,
    }
}

async fn sign_in(app: &Router, u: &AdminUser) -> Reply {
    let form = format!(
        "_csrf=t&username={}&password={pw_admin_staff_tri_pw_1}",
        u.username,
        pw_admin_staff_tri_pw_1 = secrets::password("admin-staff-tri-pw-1")
    );
    send(app, "POST", "/login", &form, "").await
}

async fn login(app: &Router, u: &AdminUser) -> String {
    let r = sign_in(app, u).await;
    r.session
        .unwrap_or_else(|| panic!("no session cookie: {} {}", r.status, r.body))
}

async fn get(app: &Router, uri: &str, cookie: &str) -> Reply {
    send(app, "GET", uri, "", cookie).await
}

/// Where a saved `form` sends the user.
async fn redirect(app: &Router, uri: &str, form: &str, cookie: &str) -> String {
    let r = send(app, "POST", uri, form, cookie).await;
    assert!(r.status.is_redirection(), "{uri}: {} {}", r.status, r.body);
    r.location
}

async fn note(pool: &Pool, body: &str) -> i64 {
    let mut n = Note {
        id: Auto::default(),
        body: body.into(),
    };
    n.insert(pool).await.expect("note");
    *n.id.get().expect("pk")
}

async fn manage(pool: &Pool, args: &[&str]) -> Result<String, rustango::migrate::MigrateError> {
    let mut out = Vec::new();
    let args = args.iter().map(|s| (*s).to_owned());
    rustango::manage::migrate::run_with_writer(pool, Path::new("./migrations"), args, &mut out)
        .await?;
    Ok(String::from_utf8(out).unwrap())
}

/// Without `console_access`, a staff user holding `auth.access_admin`
/// gets no session: the bare admin stays superuser-only.
async fn strict_default_refuses_staff(pool: &Pool) {
    let alice = staff(pool, "strict", &["ast_note.view"]).await;
    let r = sign_in(&builder(pool).build(), &alice).await;
    assert!(r.session.is_none(), "{} {}", r.status, r.body);
    assert!(r.body.contains("only superusers"), "{}", r.body);
    // The same user under the rule signs in.
    login(&staff_app(pool), &alice).await;
}

/// Without `auth.access_admin` no cookie, and the form names it; with it,
/// the index lists exactly the models the user may view.
async fn access_admin_needs_the_codename(pool: &Pool) {
    let bob = user(pool, "noaccess", false).await;
    role_for(pool, &bob, &["ast_note.view"]).await;
    let app = staff_app(pool);
    let r = sign_in(&app, &bob).await;
    assert!(r.session.is_none(), "{} {}", r.status, r.body);
    assert!(
        r.body.contains("the auth.access_admin permission"),
        "{}",
        r.body
    );

    let carol = staff(pool, "access", &["ast_note.view"]).await;
    let cookie = login(&app, &carol).await;
    let index = get(&app, "/", &cookie).await;
    assert_eq!(index.status, StatusCode::OK, "{}", index.body);
    assert!(index.body.contains("/ast_note"), "{}", index.body);
    for hidden in ["/ast_secret", "/ast_shelf", "/rustango_admin_users"] {
        assert!(
            !index.body.contains(hidden),
            "{hidden} shown: {}",
            index.body
        );
    }
}

/// A staff user with nothing shared sees the empty state, not "no models".
async fn nothing_shared_shows_the_empty_state(pool: &Pool) {
    let dave = staff(pool, "empty", &[]).await;
    let app = staff_app(pool);
    let cookie = login(&app, &dave).await;
    let index = get(&app, "/", &cookie).await;
    assert_eq!(index.status, StatusCode::OK);
    assert!(
        index.body.contains("No models are shared with you yet"),
        "{}",
        index.body
    );
}

/// Every direct hit without the codename is a 403 naming it.
async fn direct_hits_name_the_missing_codename(pool: &Pool) {
    let n = note(pool, "n").await;
    let erin = staff(pool, "direct", &["ast_note.view"]).await;
    let app = staff_app(pool);
    let c = login(&app, &erin).await;
    let cases = [
        (
            "GET",
            "/ast_secret".to_owned(),
            String::new(),
            "ast_secret.view",
        ),
        (
            "GET",
            "/ast_secret/1".to_owned(),
            String::new(),
            "ast_secret.view",
        ),
        (
            "GET",
            "/ast_note/new".to_owned(),
            String::new(),
            "ast_note.add",
        ),
        (
            "POST",
            "/ast_note".to_owned(),
            "body=x".to_owned(),
            "ast_note.add",
        ),
        (
            "POST",
            format!("/ast_note/{n}"),
            "body=x".to_owned(),
            "ast_note.change",
        ),
        (
            "POST",
            format!("/ast_note/{n}/delete"),
            String::new(),
            "ast_note.delete",
        ),
        (
            "POST",
            "/ast_note/__action".to_owned(),
            format!("action=delete_selected&_selected={n}"),
            "ast_note.delete",
        ),
        (
            "GET",
            "/ast_note/report".to_owned(),
            String::new(),
            "report",
        ),
    ];
    for (method, uri, form, codename) in cases {
        let r = send(&app, method, &uri, &form, &c).await;
        assert_eq!(
            r.status,
            StatusCode::FORBIDDEN,
            "{method} {uri}: {}",
            r.body
        );
        if codename != "report" {
            assert!(r.body.contains(codename), "{method} {uri}: {}", r.body);
        }
    }
    let notes = Note::objects().fetch(pool).await.expect("notes");
    assert_eq!(notes.len(), 1, "a refused write wrote");
    assert_eq!(notes[0].body, "n");
}

/// Admin-only tables are not staff tables: the admin users stay hidden
/// whatever a role grants, until `staff_tables` lists them.
async fn admin_only_tables_stay_hidden(pool: &Pool) {
    let frank = staff(
        pool,
        "adminonly",
        &["rustango_admin_users.view", "rustango_admin_users.change"],
    )
    .await;
    let app = staff_app(pool);
    let c = login(&app, &frank).await;
    let r = get(&app, "/rustango_admin_users", &c).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.body);
    // Escalation by editing their own superuser flag: hidden, so not written.
    let me = id_of(&frank);
    let form = format!("username={}&is_superuser=on&active=on", frank.username);
    let r = send(
        &app,
        "POST",
        &format!("/rustango_admin_users/{me}"),
        &form,
        &c,
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.body);
    let after = reload(pool, &frank.username).await;
    assert!(!after.is_superuser, "staff made themselves superuser");

    let opened = builder(pool)
        .console_access(ConsoleAccess::AccessAdmin)
        .staff_tables(["rustango_admin_users"])
        .build();
    let c = login(&opened, &frank).await;
    let r = get(&opened, "/rustango_admin_users", &c).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);

    // Reachable without the codename: 403 naming it; unreachable: 404.
    let gil = staff(pool, "reach", &["ast_note.view"]).await;
    let c = login(&opened, &gil).await;
    let r = get(&opened, "/rustango_admin_users", &c).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert!(r.body.contains("rustango_admin_users.view"), "{}", r.body);
    let c = login(&app, &gil).await;
    let r = get(&app, "/rustango_admin_users", &c).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{}", r.body);
}

/// Audit cleanup trims every table's rows: superuser-only for staff,
/// whatever codename they hold.
async fn staff_never_clean_the_audit_log(pool: &Pool) {
    let lee = staff(
        pool,
        "cleaner",
        &[audit::VIEW_CODENAME, audit::DELETE_CODENAME],
    )
    .await;
    let app = staff_app(pool);
    let c = login(&app, &lee).await;
    assert_eq!(get(&app, "/__audit", &c).await.status, StatusCode::OK);
    let r = send(
        &app,
        "POST",
        "/__audit/cleanup",
        "mode=keep_last&keep=0",
        &c,
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
}

/// An SSO refusal lands on the login page with a message, not a bare form.
async fn sso_errors_show_on_the_login_page(pool: &Pool) {
    let app = staff_app(pool);
    let r = get(&app, "/login?sso_error=noaccess", "").await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.body.contains("no access to the admin"), "{}", r.body);
    let r = get(&app, "/login?sso_error=bogus", "").await;
    assert!(!r.body.contains("role=\"alert\""), "{}", r.body);
}

async fn reload(pool: &Pool, username: &str) -> AdminUser {
    AdminUser::objects()
        .filter("username", username)
        .fetch(pool)
        .await
        .expect("admins")
        .into_iter()
        .next()
        .expect("admin row")
}

/// The staff grant tables follow the anti-escalation rule: no codename the
/// grantor lacks, never their own grants, never a managed role.
async fn staff_cannot_escalate(pool: &Pool) {
    let grant_tables = [
        "rustango_admin_roles",
        "rustango_admin_role_permissions",
        "rustango_admin_user_roles",
        "rustango_admin_user_permissions",
    ];
    let mut codenames = vec!["ast_note.view".to_owned()];
    for t in grant_tables {
        for a in ["view", "add", "change", "delete"] {
            codenames.push(format!("{t}.{a}"));
        }
    }
    let refs: Vec<&str> = codenames.iter().map(String::as_str).collect();
    let gina = staff(pool, "escalate", &refs).await;
    let other = user(pool, "victim", false).await;
    let app = staff_app(pool);
    let c = login(&app, &gina).await;
    let mut target = AdminRole::new(unique("target"), "");
    target.insert(pool).await.expect("role");
    let target = *target.id.get().unwrap();

    // (i) a codename gina lacks, to another user and to a role.
    let r = send(
        &app,
        "POST",
        "/rustango_admin_user_permissions",
        &format!(
            "user_id={}&codename=ast_secret.view&granted=on",
            id_of(&other)
        ),
        &c,
    )
    .await;
    refused(&r, "you do not hold");
    let r = send(
        &app,
        "POST",
        "/rustango_admin_role_permissions",
        &format!("role_id={target}&codename=ast_secret.view"),
        &c,
    )
    .await;
    refused(&r, "you do not hold");

    // (ii) her own grants: a codename she holds is still her own change.
    let r = send(
        &app,
        "POST",
        "/rustango_admin_user_permissions",
        &format!("user_id={}&codename=ast_note.view&granted=on", id_of(&gina)),
        &c,
    )
    .await;
    refused(&r, "your own");
    let r = send(
        &app,
        "POST",
        "/rustango_admin_user_roles",
        &format!("user_id={}&role_id={target}", id_of(&gina)),
        &c,
    )
    .await;
    refused(&r, "your own");

    // (iii) a managed role: no rename, no delete.
    let mut managed = AdminRole::new(unique("managed"), "");
    managed.managed = true;
    managed.insert(pool).await.expect("managed role");
    let mid = *managed.id.get().unwrap();
    let r = send(
        &app,
        "POST",
        &format!("/rustango_admin_roles/{mid}"),
        &format!("name={}x&description=&managed=on", managed.name),
        &c,
    )
    .await;
    refused(&r, "managed role");
    let r = send(
        &app,
        "POST",
        &format!("/rustango_admin_roles/{mid}/delete"),
        "",
        &c,
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert!(r.body.contains("managed role"), "{}", r.body);

    let rows = AdminUserPermission::objects()
        .filter("user_id", id_of(&other))
        .fetch(pool)
        .await
        .unwrap();
    assert!(rows.is_empty(), "a refused grant was written");
    let roles = AdminRole::objects()
        .filter("id", mid)
        .fetch(pool)
        .await
        .unwrap();
    assert_eq!(roles.len(), 1, "a managed role was deleted");
    assert_eq!(roles[0].name, managed.name);

    // The control: a codename she holds, to someone else, passes.
    let r = send(
        &app,
        "POST",
        "/rustango_admin_user_permissions",
        &format!(
            "user_id={}&codename=ast_note.view&granted=on",
            id_of(&other)
        ),
        &c,
    )
    .await;
    assert!(r.status.is_redirection(), "{} {}", r.status, r.body);
}

/// A refused grant write: the form again with why, never a redirect.
fn refused(r: &Reply, why: &str) {
    assert!(!r.status.is_redirection(), "{} {}", r.status, r.body);
    assert!(r.body.contains(why), "{why}: {}", r.body);
}

/// A codename no served model has is refused on a grant write, even by a superuser.
async fn unknown_codename_is_refused(pool: &Pool) {
    let root = user(pool, "root", true).await;
    let other = user(pool, "typo", false).await;
    let app = staff_app(pool);
    let c = login(&app, &root).await;
    let form = format!(
        "user_id={}&codename=ast_nope.view&granted=on",
        id_of(&other)
    );
    let r = send(&app, "POST", "/rustango_admin_user_permissions", &form, &c).await;
    refused(&r, "not a permission this admin knows");
    // The picker lists what is known, never free text.
    let r = get(&app, "/rustango_admin_user_permissions/new", &c).await;
    assert!(r.body.contains(r#"<select name="codename""#), "{}", r.body);
    assert!(r.body.contains(r#"value="ast_note.view""#), "{}", r.body);
}

/// A per-user denial wins over a role that grants the codename.
async fn a_denial_wins(pool: &Pool) {
    let hank = staff(pool, "deny", &["ast_note.view"]).await;
    let app = staff_app(pool);
    let c = login(&app, &hank).await;
    assert_eq!(get(&app, "/ast_note", &c).await.status, StatusCode::OK);
    AdminUserPermission::new(id_of(&hank), "ast_note.view", false)
        .insert(pool)
        .await
        .unwrap();
    let r = get(&app, "/ast_note", &c).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
}

/// A revoke, a deactivation and a demotion apply on the next request.
async fn changes_apply_on_the_next_request(pool: &Pool) {
    let ivy = staff(pool, "revoke", &["ast_note.view"]).await;
    let app = staff_app(pool);
    let c = login(&app, &ivy).await;
    assert_eq!(get(&app, "/ast_note", &c).await.status, StatusCode::OK);
    let perms = AdminRolePermission::objects()
        .filter("codename", "ast_note.view")
        .fetch(pool)
        .await
        .unwrap();
    let mine: Vec<i64> = AdminUserRole::objects()
        .filter("user_id", id_of(&ivy))
        .fetch(pool)
        .await
        .unwrap()
        .into_iter()
        .map(|m| m.role_id)
        .collect();
    for p in perms.iter().filter(|p| mine.contains(&p.role_id)) {
        p.delete(pool).await.unwrap();
    }
    assert_eq!(
        get(&app, "/ast_note", &c).await.status,
        StatusCode::FORBIDDEN
    );

    manage(pool, &["set-admin-active", &ivy.username, "--off"])
        .await
        .unwrap();
    assert!(get(&app, "/", &c).await.status.is_redirection());

    // A demoted superuser holds only their grants from the next request.
    let jay = user(pool, "demoted", true).await;
    let c = login(&app, &jay).await;
    assert_eq!(get(&app, "/ast_secret", &c).await.status, StatusCode::OK);
    let mut demoted = reload(pool, &jay.username).await;
    demoted.is_superuser = false;
    demoted.save(pool).await.unwrap();
    let r = get(&app, "/", &c).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert!(r.body.contains("auth.access_admin"), "{}", r.body);
}

/// Deleting an admin user deletes their grant rows (FK cascade).
async fn deleting_a_user_drops_their_grants(pool: &Pool) {
    let kim = staff(pool, "cascade", &["ast_note.view"]).await;
    AdminUserPermission::new(id_of(&kim), "ast_note.view", true)
        .insert(pool)
        .await
        .unwrap();
    kim.delete(pool).await.unwrap();
    let roles = AdminUserRole::objects()
        .filter("user_id", id_of(&kim))
        .fetch(pool)
        .await
        .unwrap();
    let perms = AdminUserPermission::objects()
        .filter("user_id", id_of(&kim))
        .fetch(pool)
        .await
        .unwrap();
    assert!(
        roles.is_empty() && perms.is_empty(),
        "grants outlived their user"
    );
}

/// Codenames compare exactly: `AST_NOTE.view` is not `ast_note.view`,
/// whatever the column's collation.
async fn codenames_compare_case_exactly(pool: &Pool) {
    let lee = staff(pool, "case", &["AST_NOTE.view"]).await;
    let app = staff_app(pool);
    let c = login(&app, &lee).await;
    let r = get(&app, "/ast_note", &c).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
}

/// The later of `with_user_perms` and `console_access` decides.
async fn the_later_access_call_wins(pool: &Pool) {
    let mo = staff(pool, "lastwins", &["ast_note.view"]).await;
    let fixed_last = builder(pool)
        .console_access(ConsoleAccess::AccessAdmin)
        .with_user_perms(["ast_note.view".to_owned()])
        .build();
    let r = sign_in(&fixed_last, &mo).await;
    assert!(r.session.is_none(), "fixed perms admit superusers only");
    let rule_last = builder(pool)
        .with_user_perms(["ast_note.view".to_owned()])
        .console_access(ConsoleAccess::AccessAdmin)
        .build();
    let c = login(&rule_last, &mo).await;
    assert_eq!(
        get(&rule_last, "/ast_note", &c).await.status,
        StatusCode::OK
    );
}

/// Under a staff login, a hidden child shows in no inline, a delete that
/// would cascade into it is refused, and the audit feed lists none of its rows.
async fn hidden_tables_do_not_leak(pool: &Pool) {
    let mut shelf = Shelf {
        id: Auto::default(),
        name: "s".into(),
    };
    shelf.insert(pool).await.unwrap();
    let sid = *shelf.id.get().unwrap();
    let mut book = Book {
        id: Auto::default(),
        shelf_id: sid,
        title: "leaky-title-4242".into(),
    };
    book.insert(pool).await.unwrap();
    for (table, marker) in [
        ("ast_shelf", "leak-probe-visible"),
        ("ast_secret", "leak-probe-secret"),
        ("rustango_admin_users", "leak-probe-admin"),
    ] {
        let probe = rustango::orm::audit::PendingEntry::new(
            table,
            "77".to_owned(),
            rustango::orm::audit::AuditOp::Create,
            rustango::orm::audit::AuditSource::Custom(marker.into()),
            serde_json::json!({}),
        );
        audit::emit_one(pool, &probe).await.unwrap();
    }
    let nora = staff(
        pool,
        "leak",
        &[
            "ast_shelf.view",
            "ast_shelf.change",
            "ast_shelf.delete",
            "rustango_audit_log.view_feed",
            "rustango_admin_users.view",
        ],
    )
    .await;
    let app = staff_app(pool);
    let c = login(&app, &nora).await;
    for uri in [
        format!("/ast_shelf/{sid}"),
        format!("/ast_shelf/{sid}/edit"),
    ] {
        let r = get(&app, &uri, &c).await;
        assert_eq!(r.status, StatusCode::OK, "{uri}");
        assert!(
            !r.body.contains("leaky-title-4242"),
            "{uri} shows a hidden child"
        );
    }
    let r = send(&app, "POST", &format!("/ast_shelf/{sid}/delete"), "", &c).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert!(!r.body.contains("leaky-title-4242"));
    let r = send(
        &app,
        "POST",
        "/ast_shelf/__action",
        &format!("action=delete_selected&_selected={sid}"),
        &c,
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert_eq!(Book::objects().fetch(pool).await.unwrap().len(), 1);
    let feed = get(&app, "/__audit", &c).await;
    assert_eq!(feed.status, StatusCode::OK, "{}", feed.body);
    assert!(feed.body.contains("leak-probe-visible"), "{}", feed.body);
    for marker in ["leak-probe-secret", "leak-probe-admin"] {
        assert!(!feed.body.contains(marker), "{marker}: {}", feed.body);
    }
}

/// The CLI verbs: a role with checked codenames, membership and the list,
/// each safe to re-run.
async fn cli_verbs_manage_staff_roles(pool: &Pool) {
    let name = unique("cli");
    let err = manage(
        pool,
        &["create-admin-role", &name, "--perm", "ast_nope.view"],
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("ast_nope.view"), "{err}");
    let out = manage(
        pool,
        &["create-admin-role", &name, "--perm", "ast_note.view"],
    )
    .await
    .unwrap();
    assert!(out.contains("created admin role"), "{out}");
    let again = manage(
        pool,
        &["create-admin-role", &name, "--perm", "ast_note.view"],
    )
    .await
    .unwrap();
    assert!(again.contains("already has"), "{again}");

    let u = user(pool, "cliuser", false).await;
    manage(pool, &["grant-admin-role", &u.username, &name])
        .await
        .unwrap();
    let again = manage(pool, &["grant-admin-role", &u.username, &name])
        .await
        .unwrap();
    assert!(again.contains("already in role"), "{again}");
    let listed = manage(pool, &["list-admin-roles", "--user", &u.username])
        .await
        .unwrap();
    assert!(
        listed.contains(&format!("{name} (managed): ast_note.view")),
        "{listed}"
    );
    manage(pool, &["revoke-admin-role", &u.username, &name])
        .await
        .unwrap();
    let again = manage(pool, &["revoke-admin-role", &u.username, &name])
        .await
        .unwrap();
    assert!(again.contains("was not in role"), "{again}");

    // A hand-made role is never granted by name, but its members can be taken out.
    let rid = role_for(pool, &u, &["ast_note.view"]).await;
    let made = AdminRole::objects()
        .filter("id", rid)
        .fetch(pool)
        .await
        .unwrap();
    let made = &made[0].name;
    let err = manage(pool, &["grant-admin-role", &u.username, made])
        .await
        .unwrap_err();
    assert!(err.to_string().contains("managed"), "{err}");
    let out = manage(pool, &["revoke-admin-role", &u.username, made])
        .await
        .unwrap();
    assert!(out.contains("removed"), "{out}");

    // create-admin --role: an unknown role creates no account.
    let ghost = unique("ghost");
    let err = manage(
        pool,
        &[
            "create-admin",
            &ghost,
            "--generate",
            "--role",
            "no-such-role",
        ],
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("no-such-role"), "{err}");
    assert!(AdminUser::objects()
        .filter("username", ghost.as_str())
        .fetch(pool)
        .await
        .unwrap()
        .is_empty());
    let staffer = unique("staffer");
    manage(
        pool,
        &["create-admin", &staffer, "--generate", "--role", &name],
    )
    .await
    .unwrap();
    let id = id_of(&reload(pool, &staffer).await);
    let roles = rustango::admin::staff::roles_of(id, pool).await.unwrap();
    assert_eq!(roles.len(), 1);
    assert_eq!(roles[0].name, name);
}

/// A view asks what its user holds through the admin's own check: a role's
/// grant, a personal deny over it, an admin-only table, a superuser.
async fn a_view_asks_what_its_user_holds(pool: &Pool) {
    let app = staff_app(pool);
    let holds = |cookie: String| {
        let app = app.clone();
        async move { get(&app, "/ast_note/holds", &cookie).await }
    };
    let viewer = staff(pool, "hview", &["ast_note.view"]).await;
    let r = holds(login(&app, &viewer).await).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(r.body.contains("holds=[ast_note.view]"), "{}", r.body);
    assert!(r.body.contains(&viewer.username), "no frame: {}", r.body);

    let codenames = [
        "ast_note.view",
        "ast_note.publish",
        "rustango_admin_users.view",
    ];
    let publisher = staff(pool, "hpub", &codenames).await;
    let c = login(&app, &publisher).await;
    let r = holds(c.clone()).await;
    assert!(
        r.body.contains("holds=[ast_note.view ast_note.publish]"),
        "{}",
        r.body
    );
    AdminUserPermission::new(id_of(&publisher), "ast_note.publish", false)
        .insert(pool)
        .await
        .unwrap();
    let r = holds(c).await;
    assert!(r.body.contains("holds=[ast_note.view]"), "{}", r.body);

    let root = user(pool, "hroot", true).await;
    let r = holds(login(&app, &root).await).await;
    assert!(
        r.body.contains(
            "holds=[ast_note.view ast_note.change ast_note.publish \
             ast_secret.publish rustango_admin_users.view]"
        ),
        "{}",
        r.body
    );

    // The frame does not open the route: no view codename, no page.
    let out = staff(pool, "hout", &["ast_note.publish"]).await;
    let r = holds(login(&app, &out).await).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert!(!r.body.contains("holds=["), "{}", r.body);
    let r = holds(String::new()).await;
    assert!(!r.body.contains("holds=["), "{} {}", r.status, r.body);
}

/// An `own_pages` table: its own pages by codename, no generic one for a
/// superuser either, and no generic page elsewhere names its rows.
async fn own_pages_close_the_generic_ones(pool: &Pool) {
    let mut own = Own {
        id: Auto::default(),
        label: "marker_own".into(),
    };
    own.insert(pool).await.expect("own");
    let id = *own.id.get().expect("pk");
    let mut pointer = Pointer {
        id: Auto::default(),
        own_id: id,
    };
    pointer.insert(pool).await.expect("pointer");
    let app = staff_app(pool);

    let root = login(&app, &user(pool, "oroot", true).await).await;
    let page = |uri: String, cookie: String| {
        let app = app.clone();
        async move { get(&app, &uri, &cookie).await }
    };
    for uri in [
        "/ast_own".to_owned(),
        "/ast_own/new".to_owned(),
        format!("/ast_own/{id}"),
    ] {
        let r = page(uri.clone(), root.clone()).await;
        assert_eq!(r.status, StatusCode::OK, "{uri}: {}", r.body);
        let all = format!("own {uri} [view add change delete run]");
        assert!(r.body.contains(&all), "{uri}: {}", r.body);
        assert!(!r.body.contains("marker_own"), "{uri}: {}", r.body);
    }
    let home = page("/".to_owned(), root.clone()).await.body;
    assert!(home.contains(r#"href="/ast_own""#), "{home}");
    assert!(home.contains(r#"href="/ast_own/new""#), "{home}");

    // No page of its own there, so nothing answers; 405 on its GET paths.
    let form = format!("label=taken&action=delete_selected&_selected={id}");
    for (method, uri, want) in [
        ("GET", format!("/ast_own/{id}/edit"), StatusCode::NOT_FOUND),
        (
            "POST",
            format!("/ast_own/{id}/delete"),
            StatusCode::NOT_FOUND,
        ),
        (
            "POST",
            "/ast_own".to_owned(),
            StatusCode::METHOD_NOT_ALLOWED,
        ),
        (
            "POST",
            format!("/ast_own/{id}"),
            StatusCode::METHOD_NOT_ALLOWED,
        ),
        (
            "POST",
            "/ast_own/__action".to_owned(),
            StatusCode::METHOD_NOT_ALLOWED,
        ),
    ] {
        let r = send(&app, method, &uri, &form, &root).await;
        assert_eq!(r.status, want, "{method} {uri}: {}", r.body);
    }
    let rows = Own::objects().fetch(pool).await.expect("rows");
    assert_eq!(rows.len(), 1, "a generic write went through");
    assert_eq!(rows[0].label, "marker_own");
    for uri in ["/ast_pointer".to_owned(), "/ast_pointer/new".to_owned()] {
        let r = page(uri.clone(), root.clone()).await;
        assert_eq!(r.status, StatusCode::OK, "{uri}: {}", r.body);
        assert!(!r.body.contains("marker_own"), "{uri}: {}", r.body);
    }

    // Staff reach it without `staff_tables`, each page by its codename.
    let viewer = login(&app, &staff(pool, "oview", &["ast_own.view"]).await).await;
    let r = page("/ast_own".to_owned(), viewer.clone()).await;
    assert!(r.body.contains("own /ast_own [view]"), "{}", r.body);
    let home = page("/".to_owned(), viewer.clone()).await.body;
    assert!(home.contains(r#"href="/ast_own""#), "{home}");
    assert!(!home.contains("/ast_own/new"), "{home}");
    for (method, uri) in [
        ("GET", "/ast_own/new".to_owned()),
        ("POST", format!("/ast_own/{id}/run")),
    ] {
        let r = send(&app, method, &uri, "", &viewer).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{uri}: {}", r.body);
    }
    let runner = staff(pool, "orun", &["ast_own.view", "ast_own.run"]).await;
    let runner = login(&app, &runner).await;
    let r = send(&app, "POST", &format!("/ast_own/{id}/run"), "", &runner).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(r.body.contains("[view run]"), "{}", r.body);
    // Without `view` there is no page, and no link to one.
    let out = login(&app, &staff(pool, "oout", &["ast_own.run"]).await).await;
    let r = page("/ast_own".to_owned(), out.clone()).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    let home = page("/".to_owned(), out).await.body;
    assert!(!home.contains("ast_own"), "{home}");

    let viewset = std::panic::catch_unwind(|| {
        let own = <Own as rustango::core::Model>::SCHEMA;
        let _ = rustango::api::viewset::ViewSet::for_model(own, &["id"]);
    });
    assert!(viewset.is_err(), "a ViewSet served it");
}

/// The bulk menu has what the server takes from this user, and nothing else.
async fn the_bulk_menu_offers_only_what_its_user_may_do(pool: &Pool) {
    use rustango::admin::ActionPerm;
    let app = builder(pool)
        .console_access(ConsoleAccess::AccessAdmin)
        .register_action("ast_draft", "publish", ActionPerm::Change, |_| {
            Box::pin(async { Ok(()) })
        })
        .register_action("ast_draft", "purge", ActionPerm::Delete, |_| {
            Box::pin(async { Ok(()) })
        })
        .build();
    let all = ["restore_selected", "publish", "purge", "delete_selected"];
    // `purge` also needs `change`, as the server has it.
    let cases: [(&[&str], &[&str]); 4] = [
        (&["ast_draft.view"], &[]),
        (&["ast_draft.view", "ast_draft.change"], &all[..2]),
        (&["ast_draft.view", "ast_draft.delete"], &all[3..]),
        (
            &["ast_draft.view", "ast_draft.change", "ast_draft.delete"],
            &all,
        ),
    ];
    for (rights, offered) in cases {
        // The last case's delete took the row of its turn.
        let mut draft = Draft {
            id: Auto::default(),
            title: "d".into(),
            deleted_at: None,
        };
        draft.insert(pool).await.expect("draft");
        let id = *draft.id.get().expect("pk");
        let cookie = login(&app, &staff(pool, "bulk", rights).await).await;
        let list = get(&app, "/ast_draft", &cookie).await.body;
        for action in all {
            let shown = list.contains(&format!(r#"value="{action}""#));
            assert_eq!(shown, offered.contains(&action), "{rights:?}: {action}");
            let form = format!("_csrf=t&action={action}&_selected={id}");
            let sent = send(&app, "POST", "/ast_draft/__action", &form, &cookie).await;
            assert_eq!(
                sent.status != StatusCode::FORBIDDEN,
                shown,
                "{rights:?}: {action}"
            );
        }
        let picker = list.contains(r#"aria-label="Bulk actions""#);
        assert_eq!(picker, !offered.is_empty(), "{rights:?}: {list}");
    }
}

/// The edit form shows only what the save takes: no blank inline row without
/// `add`, no Delete box without `delete`, no way to a page that is refused.
async fn a_form_offers_only_what_its_user_may_do(pool: &Pool) {
    let mut shelf = Shelf {
        id: Auto::default(),
        name: "s".into(),
    };
    shelf.insert(pool).await.expect("shelf");
    let id = *shelf.id.get().expect("pk");
    let mut book = Book {
        id: Auto::default(),
        shelf_id: id,
        title: "t".into(),
    };
    book.insert(pool).await.expect("book");
    let app = staff_app(pool);
    let edit = [
        "ast_shelf.view",
        "ast_shelf.change",
        "ast_book.view",
        "ast_book.change",
    ];
    let low = login(&app, &staff(pool, "low", &edit).await).await;
    let all: Vec<&str> = edit
        .into_iter()
        .chain(["ast_shelf.add", "ast_book.add", "ast_book.delete"])
        .collect();
    let high = login(&app, &staff(pool, "high", &all).await).await;
    for (who, offered) in [(&low, false), (&high, true)] {
        let r = get(&app, &format!("/ast_shelf/{id}/edit"), who).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        // The stored row stays editable.
        for name in ["ast_book-0-id", "ast_book-0-title"] {
            assert!(r.body.contains(&format!(r#"name="{name}""#)), "{name}");
        }
        for name in ["ast_book-1-title", "ast_book-0-DELETE", "_addanother"] {
            let there = r.body.contains(&format!(r#"name="{name}""#));
            assert_eq!(there, offered, "{name}: {}", r.body);
        }
    }
    // Posted all the same, "add another" ends on a page this user may open.
    let uri = format!("/ast_shelf/{id}");
    let to = redirect(&app, &uri, "_csrf=t&name=s2&_addanother=1", &low).await;
    assert_eq!(to, "/ast_shelf?_notice=saved");
    let to = redirect(&app, &uri, "_csrf=t&name=s3&_addanother=1", &high).await;
    assert_eq!(to, "/ast_shelf/new?_notice=saved");
    // A creator who may not change goes to the detail page, not the form.
    let add = login(
        &app,
        &staff(pool, "add", &["ast_shelf.view", "ast_shelf.add"]).await,
    )
    .await;
    let to = redirect(&app, "/ast_shelf", "_csrf=t&name=n&_continue=1", &add).await;
    assert!(!to.contains("/edit"), "{to}");
    let to = redirect(&app, "/ast_shelf", "_csrf=t&name=n&_continue=1", &high).await;
    assert!(to.ends_with("/edit?_notice=created"), "{to}");
}

/// A grant that is there already is no error, and the block around it goes on.
async fn the_same_grant_twice_is_fine(pool: &Pool) {
    let mut role = AdminRole::new("twice", "");
    role.insert(pool).await.unwrap();
    let role = *role.id.get().unwrap();
    let on = pool.clone();
    let saved = atomic(pool, move |_tx| {
        Box::pin(async move {
            let grant = |name: &str| AdminRolePermission::new(role, name);
            let first = grant("ast_note.view").insert_new(&on).await?;
            let again = grant("ast_note.view").insert_new(&on).await?;
            let other = grant("ast_note.add").insert_new(&on).await?;
            Ok::<_, ExecError>((first, again, other))
        })
    });
    assert_eq!(saved.await.unwrap(), (true, false, true));
    let rows = AdminRolePermission::objects().filter("role_id", role);
    assert_eq!(rows.fetch(pool).await.unwrap().len(), 2);
}

tri_dialect_test!(
    setup: setup,
    scenarios: [
        a_form_offers_only_what_its_user_may_do,
        the_bulk_menu_offers_only_what_its_user_may_do,
        strict_default_refuses_staff,
        access_admin_needs_the_codename,
        nothing_shared_shows_the_empty_state,
        direct_hits_name_the_missing_codename,
        admin_only_tables_stay_hidden,
        staff_cannot_escalate,
        unknown_codename_is_refused,
        a_denial_wins,
        changes_apply_on_the_next_request,
        deleting_a_user_drops_their_grants,
        codenames_compare_case_exactly,
        the_later_access_call_wins,
        hidden_tables_do_not_leak,
        cli_verbs_manage_staff_roles,
        staff_never_clean_the_audit_log,
        sso_errors_show_on_the_login_page,
        a_view_asks_what_its_user_holds,
        own_pages_close_the_generic_ones,
        the_same_grant_twice_is_fine,
    ],
);
