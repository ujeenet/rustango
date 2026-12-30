//! Admin inline rows are saved as on the child's own page, and both forms write
//! only what the user changed, on every backend.

#![cfg(all(
    any(feature = "postgres", feature = "mysql", feature = "sqlite"),
    feature = "admin",
    feature = "testkit"
))]

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use chrono::{DateTime, Utc};
use http_body_util::BodyExt;
use rustango::prelude::*;
use rustango::sql::{Auto, Pool};
use rustango::testkit::matrix::{drop_table, fresh_table};
use rustango::{tri_dialect_test, Model};
use tower::ServiceExt as _;

#[allow(dead_code)]
#[path = "../src/testkit/secrets.rs"]
mod secrets;

#[path = "support/browser_form.rs"]
mod browser;
use browser::{browser_form, Form};

#[derive(Model, Debug, Clone)]
#[rustango(table = "aiw_team")]
pub struct Team {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub name: String,
}

/// The project's own model of the admin user table, with a link to a team.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "rustango_admin_users",
    admin(
        formfield_overrides = "password_hash: password",
        actions = "delete_selected"
    )
)]
pub struct Member {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 150, unique)]
    pub username: String,
    #[rustango(max_length = 200)]
    pub password_hash: String,
    #[rustango(max_length = 254, unique)]
    pub email: Option<String>,
    #[rustango(default = "false")]
    pub is_superuser: bool,
    #[rustango(default = "true")]
    pub active: bool,
    #[rustango(auto_now_add)]
    pub created_at: Auto<DateTime<Utc>>,
    #[rustango(auto_now_add)]
    pub joined_at: Auto<DateTime<Utc>>,
    pub sessions_revoked_at: Option<DateTime<Utc>>,
    /// No FK: other suites share this table.
    pub team_id: Option<i64>,
}

rustango::register_admin_inline!(
    parent = "aiw_team",
    child = "rustango_admin_users",
    fk = "team_id",
    fields = &["username", "password_hash", "is_superuser", "active"],
    extra = 1,
);

#[derive(Model, Debug, Clone)]
#[rustango(table = "aiw_post")]
pub struct Post {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub name: String,
    pub notes: String,
    #[rustango(verbose_name = "Reading time", min = 1, max = 90)]
    pub minutes: Option<i32>,
    pub due: Option<chrono::NaiveDate>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "aiw_comment")]
pub struct Comment {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "aiw_post", on = "id")]
    pub post_id: i64,
    pub body: String,
    #[rustango(max = 5)]
    pub rating: Option<i64>,
    pub pinned: bool,
    #[rustango(auto_now)]
    pub updated_at: Auto<DateTime<Utc>>,
}

rustango::register_admin_inline!(
    parent = "aiw_post",
    child = "aiw_comment",
    fk = "post_id",
    fields = &["body", "rating", "pinned"],
    extra = 1,
);

/// A read-only NOT NULL stamp that only the admin fills.
#[derive(Model, Debug, Clone)]
#[rustango(table = "aiw_visit", admin(readonly_fields = "seen_at"))]
pub struct Visit {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "aiw_team", on = "id")]
    pub team_id: i64,
    #[rustango(max_length = 32)]
    pub who: String,
    pub seen_at: DateTime<Utc>,
}

rustango::register_admin_inline!(
    parent = "aiw_team",
    child = "aiw_visit",
    fk = "team_id",
    fields = &["who", "seen_at"],
    extra = 1,
);

/// A child tied to a team by a generic foreign key.
#[derive(Model, Debug, Clone)]
#[rustango(table = "aiw_tag")]
pub struct Tag {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub content_type_id: i64,
    pub object_pk: i64,
    #[rustango(max_length = 40)]
    pub name: String,
}

rustango::register_admin_inline_generic!(
    parent = "aiw_team",
    child = "aiw_tag",
    ct = "content_type_id",
    pk = "object_pk",
    fields = &["name"],
    extra = 1,
);

/// One field of each kind an edit form treats in its own way.
#[derive(Model, Debug, Clone, PartialEq)]
#[rustango(
    table = "aiw_sheet",
    audit(track = "title, stock, total, ready"),
    admin(
        readonly_fields = "code",
        formfield_overrides = "tint: color, pin: password"
    )
)]
pub struct Sheet {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 40)]
    pub title: String,
    pub stock: i64,
    pub price: i64,
    /// `stock * price`, from the hook below.
    #[rustango(editable = false)]
    pub total: i64,
    pub ready: bool,
    #[rustango(max_length = 16, choices = "draft:Draft, live:Live")]
    pub status: String,
    pub at: DateTime<Utc>,
    pub meta: Option<serde_json::Value>,
    #[rustango(max_length = 40)]
    pub memo: Option<String>,
    #[rustango(max_length = 16)]
    pub tint: String,
    #[rustango(max_length = 40)]
    pub pin: String,
    #[rustango(max_length = 40)]
    pub code: String,
    #[rustango(auto_now)]
    pub updated_at: Auto<DateTime<Utc>>,
}

static DERIVES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// `total` from the values written, else from the stored row.
fn derive_total(
    ctx: rustango::admin::derived_fields::DeriveContext<'_>,
) -> rustango::admin::derived_fields::DeriveFuture<'_> {
    use rustango::core::SqlValue;
    DERIVES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let number = |name: &str| match ctx.values.iter().find(|(c, _)| *c == name) {
        Some((_, SqlValue::I64(n))) => *n,
        _ => ctx.before.and_then(|b| b[name].as_i64()).unwrap_or(0),
    };
    let total = number("stock") * number("price");
    ctx.values.push(("total", SqlValue::I64(total)));
    Box::pin(async { Ok(()) })
}
rustango::core::inventory::submit! {
    rustango::admin::derived_fields::AdminDerivedField::new("aiw_sheet", derive_total)
}

async fn setup(pool: &Pool) {
    fresh_table::<Sheet>(pool).await;
    // Shared with other suites: create what is missing, never drop.
    rustango::testkit::migrate_framework(pool)
        .await
        .expect("framework tables");
    rustango::testkit::add_missing_columns::<Member>(pool)
        .await
        .expect("admin user columns");
    #[cfg(feature = "totp")]
    rustango::admin::totp_store::ensure_table(pool)
        .await
        .expect("totp table");
    drop_table(pool, "aiw_comment").await;
    drop_table(pool, "aiw_visit").await;
    fresh_table::<Team>(pool).await;
    fresh_table::<Visit>(pool).await;
    fresh_table::<Tag>(pool).await;
    rustango::orm::contenttypes::ensure_seeded(pool)
        .await
        .expect("content types");
    fresh_table::<Post>(pool).await;
    fresh_table::<Comment>(pool).await;
}

/// Encode a form as a browser does.
fn encode(form: &[(&str, &str)]) -> String {
    serde_urlencoded::to_string(form).unwrap()
}

/// One admin and the cookies of who uses it.
struct Site {
    app: axum::Router,
    cookie: String,
}

impl Site {
    /// The admin without a login: full access, but it hides the user table.
    fn open(pool: &Pool) -> Self {
        let app = rustango::admin::Builder::new(pool.clone())
            .admin_prefix("")
            .build();
        let cookie = String::new();
        Self { app, cookie }
    }

    /// The admin with its login, as a new superuser.
    async fn signed_in(pool: &Pool) -> Self {
        let (name, password) = (unique_name(), secrets::password("superuser"));
        let hash = rustango::auth::passwords::hash(&password).unwrap();
        let mut root = member_row(&name, hash, None);
        root.is_superuser = true;
        root.insert(pool).await.expect("superuser");
        let app = rustango::admin::Builder::new(pool.clone())
            .admin_prefix("")
            .with_session_auth(rustango::auth::signed_cookie::SessionSecret::from_bytes(
                secrets::key("sessions").to_vec(),
            ))
            .build();
        let mut site = Self {
            app,
            cookie: String::new(),
        };
        let login = [
            ("_csrf", "t"),
            ("username", name.as_str()),
            ("password", &password),
        ];
        let res = site.respond("POST", "/login", &encode(&login)).await;
        site.cookie = res
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .find(|v| v.starts_with("rustango_admin_session="))
            .map(|v| v.split(';').next().unwrap().to_owned())
            .expect("signed in");
        site
    }

    async fn respond(&self, method: &str, uri: &str, body: &str) -> axum::response::Response {
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::COOKIE, format!("rustango_csrf=t; {}", self.cookie))
            .header("x-csrf-token", "t")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(body.to_owned()))
            .unwrap();
        self.app.clone().oneshot(req).await.unwrap()
    }

    async fn request(&self, method: &str, uri: &str, body: &str) -> (StatusCode, String) {
        let res = self.respond(method, uri, body).await;
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }
}

async fn post(pool: &Pool, uri: &str, form: &[(&str, &str)]) -> (StatusCode, String) {
    Site::open(pool).request("POST", uri, &encode(form)).await
}

/// Unique per run: the shared user table keeps earlier rows.
fn unique_name() -> String {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("aiw{n}")
}

fn member_row(name: &str, password_hash: String, team_id: Option<i64>) -> Member {
    Member {
        id: Auto::default(),
        username: name.into(),
        password_hash,
        email: None,
        is_superuser: false,
        active: true,
        created_at: Auto::default(),
        joined_at: Auto::default(),
        sessions_revoked_at: None,
        team_id,
    }
}

async fn seed_team(pool: &Pool) -> i64 {
    let mut t = Team {
        id: Auto::default(),
        name: "t".into(),
    };
    t.insert(pool).await.expect("team");
    *t.id.get().expect("pk")
}

async fn member(pool: &Pool, team: i64) -> Option<Member> {
    Member::objects()
        .filter("team_id", team)
        .fetch(pool)
        .await
        .expect("members")
        .pop()
}

/// A password typed inline is checked and hashed, on add and on change, and
/// unticking `active` ends the account's sessions.
async fn inline_user_rows_run_the_derived_field_hooks(pool: &Pool) {
    let site = Site::signed_in(pool).await;
    let team = seed_team(pool).await;
    // Another suite's rows stay in this table; clear the ones on this key.
    Member::objects()
        .filter("team_id", team)
        .delete_on(pool)
        .await
        .expect("clear");
    let uri = format!("/aiw_team/{team}");
    let name = unique_name();
    let (first, second) = (secrets::password("first"), secrets::password("second"));
    let add = |password: &str| {
        vec![
            ("name", "t".to_owned()),
            ("rustango_admin_users-TOTAL_FORMS", "1".to_owned()),
            ("rustango_admin_users-INITIAL_FORMS", "0".to_owned()),
            ("rustango_admin_users-0-username", name.clone()),
            ("rustango_admin_users-0-password_hash", password.to_owned()),
            ("rustango_admin_users-0-active", "on".to_owned()),
        ]
    };

    let send = |f: Vec<(&'static str, String)>| {
        let (uri, site) = (uri.clone(), &site);
        async move {
            let f: Vec<(&str, &str)> = f.iter().map(|(k, v)| (*k, v.as_str())).collect();
            site.request("POST", &uri, &encode(&f)).await
        }
    };

    // The password policy holds here too, and nothing is saved.
    let (status, body) = send(add("abc")).await;
    assert_eq!(status, StatusCode::OK, "a weak password was saved: {body}");
    assert!(member(pool, team).await.is_none());

    let (status, body) = send(add(&first)).await;
    assert!(status.is_redirection(), "{status}: {body}");
    let m = member(pool, team).await.expect("added");
    assert!(
        rustango::auth::passwords::verify(&first, &m.password_hash).unwrap_or(false),
        "the added row does not hold a hash of the password"
    );

    let id = m.id.get().expect("pk").to_string();
    let edit = |password: &str, active: bool| {
        let mut f = vec![
            ("name", "t".to_owned()),
            ("rustango_admin_users-TOTAL_FORMS", "1".to_owned()),
            ("rustango_admin_users-INITIAL_FORMS", "1".to_owned()),
            ("rustango_admin_users-0-id", id.clone()),
            ("rustango_admin_users-0-username", name.clone()),
            ("rustango_admin_users-0-password_hash", password.to_owned()),
        ];
        if active {
            f.push(("rustango_admin_users-0-active", "on".to_owned()));
        }
        f
    };
    let (status, body) = send(edit(&second, true)).await;
    assert!(status.is_redirection(), "{status}: {body}");
    let m = member(pool, team).await.expect("edited");
    assert!(
        rustango::auth::passwords::verify(&second, &m.password_hash).unwrap_or(false),
        "the edited row does not hold a hash of the password"
    );
    assert!(m.sessions_revoked_at.is_none());

    let (status, body) = send(edit("", false)).await;
    assert!(status.is_redirection(), "{status}: {body}");
    let m = member(pool, team).await.expect("deactivated");
    assert!(!m.active);
    assert!(m.sessions_revoked_at.is_some(), "the sessions live on");
    assert!(
        rustango::auth::passwords::verify(&second, &m.password_hash).unwrap_or(false),
        "an empty password box changed the password"
    );
}

/// `delete_selected` takes the users' SSO links along, as the delete page does.
async fn bulk_delete_of_users_deletes_their_links(pool: &Pool) {
    #[cfg(feature = "sso")]
    {
        use rustango::auth::sso::{link::key_sha256, SsoLink};
        let site = Site::signed_in(pool).await;
        let mut m = member_row(&unique_name(), "x".into(), None);
        m.insert(pool).await.expect("member");
        let id = *m.id.get().expect("pk");
        let subject = unique_name();
        let mut link = SsoLink {
            id: Auto::default(),
            provider_source: "admin".into(),
            provider_id: 1,
            issuer: "oidc".into(),
            subject: subject.clone(),
            key_sha256: key_sha256("oidc", &subject),
            user_id: id,
            created_at: Auto::default(),
            provisioned: false,
            last_used_at: None,
        };
        link.insert(pool).await.expect("link");
        let form = encode(&[
            ("action", "delete_selected"),
            ("_selected", &id.to_string()),
        ]);
        let (status, body) = site
            .request("POST", "/rustango_admin_users/__action", &form)
            .await;
        assert!(status.is_redirection(), "{status}: {body}");
        let gone = Member::objects().filter("id", id).fetch(pool).await;
        assert!(gone.unwrap().is_empty(), "the user is still there");
        let links = SsoLink::objects().filter("subject", subject).fetch(pool);
        assert!(links.await.unwrap().is_empty(), "the link stayed");
    }
    let _ = pool;
}

/// A post with one comment per body; their keys.
async fn seed_post(pool: &Pool, notes: &str, bodies: &[&str]) -> (i64, Vec<String>) {
    let mut p = Post {
        id: Auto::default(),
        name: "p".into(),
        notes: notes.into(),
        minutes: None,
        due: None,
    };
    p.insert(pool).await.expect("post");
    let post_id = *p.id.get().expect("pk");
    let mut ids = Vec::new();
    for body in bodies {
        let mut c = Comment {
            id: Auto::default(),
            post_id,
            body: (*body).into(),
            rating: None,
            pinned: false,
            updated_at: Auto::default(),
        };
        c.insert(pool).await.expect("comment");
        ids.push(c.id.get().expect("pk").to_string());
    }
    // An old stamp, so a new one shows.
    Comment::objects()
        .filter("post_id", post_id)
        .update()
        .set("updated_at", old_stamp())
        .execute(pool)
        .await
        .expect("age the rows");
    (post_id, ids)
}

fn old_stamp() -> DateTime<Utc> {
    DateTime::from_timestamp(1_000_000_000, 0).unwrap()
}

async fn comments(pool: &Pool, post_id: i64) -> Vec<Comment> {
    Comment::objects()
        .filter("post_id", post_id)
        .order_by(&[("id", false)])
        .fetch(pool)
        .await
        .expect("comments")
}

/// The post's form with two comment rows.
fn two_rows<'a>(
    name: &'a str,
    notes: &'a str,
    ids: &'a [String],
    bodies: [&'a str; 2],
) -> Vec<(&'a str, &'a str)> {
    vec![
        ("name", name),
        ("notes", notes),
        ("aiw_comment-TOTAL_FORMS", "2"),
        ("aiw_comment-INITIAL_FORMS", "2"),
        ("aiw_comment-0-id", &ids[0]),
        ("aiw_comment-0-body", bodies[0]),
        ("aiw_comment-1-id", &ids[1]),
        ("aiw_comment-1-body", bodies[1]),
    ]
}

/// An inline edit moves the child's `auto_now` column; a row nobody edited keeps it.
async fn inline_edit_restamps_auto_now(pool: &Pool) {
    let (post_id, ids) = seed_post(pool, "n", &["a", "b"]).await;
    let form = two_rows("p", "n", &ids, ["a2", "b"]);
    let (status, body) = post(pool, &format!("/aiw_post/{post_id}"), &form).await;
    assert!(status.is_redirection(), "{status}: {body}");
    let rows = comments(pool, post_id).await;
    assert_eq!(rows[0].body, "a2");
    assert!(
        rows[0].updated_at.get().is_some_and(|t| *t > old_stamp()),
        "the edited row kept its old stamp"
    );
    assert_eq!(rows[1].updated_at.get(), Some(&old_stamp()));
}

/// Refuses `change` on a comment that holds `keep out`, and counts its calls.
static HOOK_CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
fn not_kept_out(_parts: &axum::http::request::Parts, row: Option<&serde_json::Value>) -> bool {
    HOOK_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    row.is_none_or(|r| !r["body"].as_str().unwrap_or("").contains("keep out"))
}
rustango::register_object_permission!("aiw_comment", "change", not_kept_out);

/// Signal receivers and the hook counter are process-global.
fn global_lock() -> &'static tokio::sync::Mutex<()> {
    static M: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    M.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// Rows sent back as a browser sends them, with CRLF, are untouched: no
/// write, audit entry, signal or hook call, whatever line breaks are stored.
async fn untouched_line_breaks_change_no_row(pool: &Pool) {
    use rustango::orm::audit;
    use rustango::orm::signals::admin as sig;
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, Mutex};
    audit::ensure_table(pool).await.expect("audit table");
    let stored = ["\nkeep out\nb", "x\r\ny"];
    let (post_id, ids) = seed_post(pool, "n1\nn2", &stored).await;
    // Keys restart with the fresh tables, so older entries may share one.
    for (table, pk) in [
        ("aiw_post", post_id.to_string()),
        ("aiw_comment", ids[0].clone()),
        ("aiw_comment", ids[1].clone()),
    ] {
        audit::AuditLog::objects()
            .filter("entity_table", table)
            .filter("entity_pk", pk)
            .delete_on(pool)
            .await
            .expect("clear audit rows");
    }
    let _guard = global_lock().lock().await;
    sig::clear_all();
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let log = seen.clone();
    sig::connect_admin_pre_save(move |x| {
        log.lock().unwrap().push(x.table.to_owned());
        async {}
    });
    HOOK_CALLS.store(0, Ordering::SeqCst);
    // A textarea shows no first line break, so the browser does not send it.
    let form = two_rows("p2", "n1\r\nn2", &ids, ["keep out\r\nb", "x\r\ny"]);
    let (status, body) = post(pool, &format!("/aiw_post/{post_id}"), &form).await;
    let calls = HOOK_CALLS.load(Ordering::SeqCst);
    sig::clear_all();
    assert!(status.is_redirection(), "{status}: {body}");
    assert_eq!(calls, 0, "the change hook ran for an untouched row");
    assert_eq!(*seen.lock().unwrap(), ["aiw_post"]);
    for (row, stored) in comments(pool, post_id).await.iter().zip(stored) {
        assert_eq!(row.body, stored);
        assert_eq!(row.updated_at.get(), Some(&old_stamp()));
    }
    for id in &ids {
        let log = audit::fetch_for_entity(pool, "aiw_comment", id).await;
        assert!(log.expect("audit").is_empty(), "an untouched row is logged");
    }
    let p = the_post(pool, post_id).await;
    assert_eq!((p.name.as_str(), p.notes.as_str()), ("p2", "n1\nn2"));
    let log = audit::fetch_for_entity(pool, "aiw_post", &post_id.to_string())
        .await
        .expect("audit");
    assert_eq!(log.len(), 1);
    assert!(
        log[0].changes.get("notes").is_none(),
        "{:?}",
        log[0].changes
    );
}

async fn the_post(pool: &Pool, id: i64) -> Post {
    Post::objects()
        .filter("id", id)
        .fetch(pool)
        .await
        .expect("post")
        .remove(0)
}

/// An edited text is saved with LF only, whatever was stored, on the main
/// form and on inline rows; so is a new one.
async fn edited_text_is_saved_with_lf(pool: &Pool) {
    let _guard = global_lock().lock().await;
    let (post_id, ids) = seed_post(pool, "n1\r\nn2", &["a\nb", "x\r\ny"]).await;
    let mut form = two_rows("p", "n1\r\nn2\r\nn3", &ids, ["a\r\nb\r\nc", "x\r\ny\r\nz"]);
    form[2] = ("aiw_comment-TOTAL_FORMS", "3");
    form.push(("aiw_comment-2-body", "new\r\nrow"));
    let (status, body) = post(pool, &format!("/aiw_post/{post_id}"), &form).await;
    assert!(status.is_redirection(), "{status}: {body}");
    assert_eq!(the_post(pool, post_id).await.notes, "n1\nn2\nn3");
    let bodies: Vec<String> = comments(pool, post_id)
        .await
        .into_iter()
        .map(|c| c.body)
        .collect();
    assert_eq!(bodies, ["a\nb\nc", "x\ny\nz", "new\nrow"]);

    let form = [("name", "made"), ("notes", "m1\r\nm2")];
    let (status, body) = post(pool, "/aiw_post", &form).await;
    assert!(status.is_redirection(), "{status}: {body}");
    let made = Post::objects()
        .filter("name", "made")
        .fetch(pool)
        .await
        .expect("post")
        .remove(0);
    assert_eq!(made.notes, "m1\nm2");
}

/// Submit the form to the open admin.
trait Submit {
    async fn post(&self, pool: &Pool, uri: &str) -> (StatusCode, String);
}

impl Submit for Form {
    async fn post(&self, pool: &Pool, uri: &str) -> (StatusCode, String) {
        Site::open(pool).request("POST", uri, &self.body()).await
    }
}

/// What a browser submits for the edit page at `uri` as it was shown.
async fn shown_form(pool: &Pool, uri: &str) -> Form {
    Site::open(pool).shown_form(uri).await
}

impl Site {
    async fn shown_form(&self, uri: &str) -> Form {
        let (status, html) = self.request("GET", &format!("{uri}/edit"), "").await;
        assert_eq!(status, StatusCode::OK, "{html}");
        browser_form(&html)
    }
}

/// Another user changes one comment on its own page.
async fn other_edit(pool: &Pool, id: &str, body: &str) {
    let n = Comment::objects()
        .filter("id", id.parse::<i64>().unwrap())
        .update()
        .set("body", body)
        .execute(pool)
        .await
        .expect("other edit");
    assert_eq!(n, 1);
}

/// A row this form did not touch keeps what another user saved meanwhile: no
/// write, audit entry, signal or hook call, and a row they locked is no 403.
async fn untouched_inline_row_keeps_another_users_edit(pool: &Pool) {
    use rustango::orm::audit;
    use rustango::orm::signals::admin as sig;
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, Mutex};
    audit::ensure_table(pool).await.expect("audit table");
    let (post_id, ids) = seed_post(pool, "n", &["\na\r\nb", "c"]).await;
    let uri = format!("/aiw_post/{post_id}");
    let form = shown_form(pool, &uri).await.set("name", "p2");
    other_edit(pool, &ids[0], "keep out").await;
    let audited = |id: String| async move {
        audit::fetch_for_entity(pool, "aiw_comment", &id)
            .await
            .expect("audit")
            .len()
    };
    let before = audited(ids[0].clone()).await;
    let _guard = global_lock().lock().await;
    sig::clear_all();
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let log = seen.clone();
    sig::connect_admin_pre_save(move |x| {
        log.lock().unwrap().push(x.table.to_owned());
        async {}
    });
    HOOK_CALLS.store(0, Ordering::SeqCst);
    let (status, body) = form.post(pool, &uri).await;
    let calls = HOOK_CALLS.load(Ordering::SeqCst);
    sig::clear_all();
    assert!(status.is_redirection(), "{status}: {body}");
    let rows = comments(pool, post_id).await;
    assert_eq!(rows[0].body, "keep out", "the other edit was undone");
    assert_eq!(rows[0].updated_at.get(), Some(&old_stamp()));
    assert_eq!(calls, 0, "the change hook ran");
    assert_eq!(*seen.lock().unwrap(), ["aiw_post"]);
    assert_eq!(audited(ids[0].clone()).await, before);
    assert_eq!(the_post(pool, post_id).await.name, "p2");
}

/// Only the fields this form changed are written; on the same field it wins.
async fn inline_row_writes_only_the_changed_fields(pool: &Pool) {
    let _guard = global_lock().lock().await;
    let (post_id, ids) = seed_post(pool, "n", &["a", "b"]).await;
    let uri = format!("/aiw_post/{post_id}");
    let form = shown_form(pool, &uri)
        .await
        .set("aiw_comment-0-rating", "5")
        .set("aiw_comment-0-pinned", "true")
        .set("aiw_comment-1-body", "mine");
    other_edit(pool, &ids[0], "theirs").await;
    other_edit(pool, &ids[1], "theirs").await;
    let (status, body) = form.post(pool, &uri).await;
    assert!(status.is_redirection(), "{status}: {body}");
    let rows = comments(pool, post_id).await;
    assert_eq!(rows[0].body, "theirs", "an unchanged field was written");
    assert_eq!((rows[0].rating, rows[0].pinned), (Some(5), true));
    assert_eq!(rows[1].body, "mine");

    // Emptying a field and unticking a box are changes too.
    let form = shown_form(pool, &uri)
        .await
        .set("aiw_comment-0-rating", "")
        .without("aiw_comment-0-pinned");
    let (status, body) = form.post(pool, &uri).await;
    assert!(status.is_redirection(), "{status}: {body}");
    let rows = comments(pool, post_id).await;
    assert_eq!((rows[0].rating, rows[0].pinned), (None, false));
}

/// After a refused save the form still compares with what was shown first.
async fn reshown_form_keeps_its_first_baseline(pool: &Pool) {
    let _guard = global_lock().lock().await;
    let (post_id, ids) = seed_post(pool, "n", &["a", "b"]).await;
    let uri = format!("/aiw_post/{post_id}");
    let form = shown_form(pool, &uri)
        .await
        .set("aiw_comment-1-body", "mine")
        .set("aiw_comment-1-rating", "many");
    other_edit(pool, &ids[0], "theirs").await;
    let (status, html) = form.post(pool, &uri).await;
    assert_eq!(status, StatusCode::OK, "{html}");
    let form = browser_form(&html).set("aiw_comment-1-rating", "3");
    let (status, body) = form.post(pool, &uri).await;
    assert!(status.is_redirection(), "{status}: {body}");
    let rows = comments(pool, post_id).await;
    assert_eq!(rows[0].body, "theirs", "the other edit was undone");
    assert_eq!((rows[1].body.as_str(), rows[1].rating), ("mine", Some(3)));
}

/// A missing or forged baseline means a plain write, with every check.
async fn forged_baseline_is_a_plain_checked_write(pool: &Pool) {
    let _guard = global_lock().lock().await;
    let (post_id, ids) = seed_post(pool, "n", &["a", "b"]).await;
    let uri = format!("/aiw_post/{post_id}");
    let shown = shown_form(pool, &uri).await;
    let marks = shown.0.iter().filter(|(k, _)| k.contains("-shown-"));
    assert_eq!(marks.count(), 6, "one mark per editable field");
    let forged = shown.clone().set("aiw_comment-0-shown-body", "\"><script>");
    for form in [shown.without("-shown-"), forged.clone()] {
        other_edit(pool, &ids[0], "theirs").await;
        let (status, body) = form.post(pool, &uri).await;
        assert!(status.is_redirection(), "{status}: {body}");
        assert_eq!(comments(pool, post_id).await[0].body, "a");
        // The change hook still refuses.
        other_edit(pool, &ids[0], "keep out").await;
        let (status, _) = form.post(pool, &uri).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(comments(pool, post_id).await[0].body, "keep out");
    }
    // A forged mark comes back escaped.
    other_edit(pool, &ids[0], "theirs").await;
    let (status, html) = forged
        .set("aiw_comment-1-rating", "many")
        .post(pool, &uri)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(!html.contains("\"><script>"), "{html}");
}

/// A secret has no baseline in the page: a digest would let it be guessed.
async fn secret_inline_field_has_no_baseline(pool: &Pool) {
    let team = seed_team(pool).await;
    Member::objects()
        .filter("team_id", team)
        .delete_on(pool)
        .await
        .expect("clear");
    let mut m = member_row(&unique_name(), "stored".into(), Some(team));
    m.insert(pool).await.expect("member");
    let site = Site::signed_in(pool).await;
    let form = site.shown_form(&format!("/aiw_team/{team}")).await;
    let has = |k: &str| form.0.iter().any(|(n, _)| n == k);
    assert!(has("rustango_admin_users-0-shown-username"));
    assert!(!has("rustango_admin_users-0-shown-password_hash"));
}

/// Inlines of a generic foreign key keep the other edit too.
async fn untouched_generic_inline_row_keeps_another_users_edit(pool: &Pool) {
    let team = seed_team(pool).await;
    let uri = format!("/aiw_team/{team}");
    let form = shown_form(pool, &uri).await.set("aiw_tag-0-name", "a");
    let (status, body) = form.post(pool, &uri).await;
    assert!(status.is_redirection(), "{status}: {body}");
    let form = shown_form(pool, &uri).await.set("name", "t2");
    let n = Tag::objects()
        .filter("object_pk", team)
        .update()
        .set("name", "theirs")
        .execute(pool)
        .await
        .expect("other edit");
    assert_eq!(n, 1);
    let (status, body) = form.post(pool, &uri).await;
    assert!(status.is_redirection(), "{status}: {body}");
    let tags = Tag::objects()
        .filter("object_pk", team)
        .fetch(pool)
        .await
        .expect("tags");
    assert_eq!(tags.len(), 1);
    assert_eq!(tags[0].name, "theirs", "the other edit was undone");
}

/// Values an input shows with less than is stored: micros, `{}`, `""`, `#AABBCC`.
async fn seed_sheet(pool: &Pool) -> (Sheet, String) {
    rustango::orm::audit::ensure_table(pool)
        .await
        .expect("audit table");
    let mut s = Sheet {
        id: Auto::default(),
        title: "old".into(),
        stock: 10,
        price: 2,
        total: 20,
        ready: true,
        status: "draft".into(),
        at: DateTime::from_timestamp_micros(1_700_000_000_123_456).unwrap(),
        meta: Some(serde_json::json!({})),
        memo: Some(String::new()),
        tint: "#AABBCC".into(),
        pin: "1234".into(),
        code: "c-1".into(),
        updated_at: Auto::default(),
    };
    s.insert(pool).await.expect("sheet");
    let id = *s.id.get().expect("pk");
    // An old stamp, so a new one shows.
    Sheet::objects()
        .filter("id", id)
        .update()
        .set("updated_at", old_stamp())
        .execute(pool)
        .await
        .expect("age the row");
    clear_log(pool).await;
    (sheet(pool, id).await, format!("/aiw_sheet/{id}"))
}

/// Keys restart with the fresh table, so an older entry may share one.
async fn clear_log(pool: &Pool) {
    rustango::orm::audit::AuditLog::objects()
        .filter("entity_table", "aiw_sheet")
        .delete_on(pool)
        .await
        .expect("clear audit rows");
}

async fn sheet(pool: &Pool, id: i64) -> Sheet {
    let mut found = Sheet::objects().filter("id", id).fetch(pool).await;
    found.as_mut().expect("sheet").remove(0)
}

/// What another user stores in every field while the form is open.
async fn change_all(pool: &Pool, was: &Sheet) -> Sheet {
    let mut now = was.clone();
    now.title = "theirs".into();
    now.stock = 7;
    now.price = 3;
    now.ready = false;
    now.status = "live".into();
    now.at = DateTime::from_timestamp_micros(1_600_000_000_654_321).unwrap();
    now.meta = Some(serde_json::json!({"by": "them"}));
    now.memo = Some("theirs".into());
    now.tint = "#112233".into();
    now.pin = "9999".into();
    now.code = "c-2".into();
    now.save(pool).await.expect("other edit");
    clear_log(pool).await;
    sheet(pool, *was.id.get().unwrap()).await
}

async fn sheet_log(pool: &Pool, id: i64) -> Vec<serde_json::Value> {
    rustango::orm::audit::fetch_for_entity(pool, "aiw_sheet", &id.to_string())
        .await
        .expect("audit")
        .into_iter()
        .map(|e| e.changes)
        .collect()
}

/// The main form too keeps every field nobody changed here, whatever the
/// other user did to it; on the same field the last save wins.
async fn main_form_writes_only_the_changed_fields(pool: &Pool) {
    let _guard = global_lock().lock().await;
    let (was, uri) = seed_sheet(pool).await;
    let id = *was.id.get().unwrap();
    let form = shown_form(pool, &uri).await.set("title", "mine");
    let theirs = change_all(pool, &was).await;
    let (status, body) = form.post(pool, &uri).await;
    assert!(status.is_redirection(), "{status}: {body}");
    let now = sheet(pool, id).await;
    assert!(now.updated_at.get() >= theirs.updated_at.get());
    let want = Sheet {
        title: "mine".into(),
        // The hook sees the stored stock and price.
        total: 21,
        updated_at: now.updated_at,
        ..theirs
    };
    assert_eq!(now, want, "another user's edit was undone");
    let log = sheet_log(pool, id).await;
    assert_eq!(log.len(), 1, "{log:?}");
    let mut keys: Vec<_> = log[0].as_object().unwrap().keys().collect();
    keys.sort();
    assert_eq!(keys, ["title", "total"], "only what changed");

    // Ticking and unticking a box and emptying a field are changes too.
    let form = shown_form(pool, &uri).await.set("ready", "true");
    let (status, body) = form.post(pool, &uri).await;
    assert!(status.is_redirection(), "{status}: {body}");
    assert!(sheet(pool, id).await.ready);
    let form = shown_form(pool, &uri).await.untick("ready").set("memo", "");
    let (status, body) = form.set("pin", "new").post(pool, &uri).await;
    assert!(status.is_redirection(), "{status}: {body}");
    let now = sheet(pool, id).await;
    assert_eq!(
        (now.ready, now.memo, now.pin.as_str()),
        (false, None, "new")
    );
    assert_eq!((now.stock, now.tint.as_str()), (7, "#112233"));
}

/// A save with nothing changed writes nothing: no stamp, audit entry, signal
/// or hook call. Its inline rows are saved all the same.
async fn main_form_without_a_change_writes_nothing(pool: &Pool) {
    use rustango::orm::signals::admin as sig;
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, Mutex};
    let _guard = global_lock().lock().await;
    let (was, uri) = seed_sheet(pool).await;
    let id = *was.id.get().unwrap();
    let (post_id, _) = seed_post(pool, "n", &["a"]).await;
    let post_uri = format!("/aiw_post/{post_id}");
    let form = shown_form(pool, &uri).await;
    let parent = shown_form(pool, &post_uri)
        .await
        .set("aiw_comment-0-body", "b");
    sig::clear_all();
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let (before, after) = (seen.clone(), seen.clone());
    sig::connect_admin_pre_save(move |x| {
        before.lock().unwrap().push(format!("pre {}", x.table));
        async {}
    });
    sig::connect_admin_post_save(move |x| {
        after.lock().unwrap().push(format!("post {}", x.table));
        async {}
    });
    DERIVES.store(0, Ordering::SeqCst);
    let (status, body) = form.post(pool, &uri).await;
    let derives = DERIVES.load(Ordering::SeqCst);
    let (parent_status, parent_body) = parent.post(pool, &post_uri).await;
    sig::clear_all();
    assert!(status.is_redirection(), "{status}: {body}");
    assert_eq!(sheet(pool, id).await, was, "an untouched form wrote");
    assert_eq!(derives, 0, "the hook ran");
    assert!(sheet_log(pool, id).await.is_empty());
    assert!(parent_status.is_redirection(), "{parent_body}");
    assert_eq!(comments(pool, post_id).await[0].body, "b");
    assert_eq!(
        *seen.lock().unwrap(),
        ["pre aiw_comment", "post aiw_comment"]
    );
}

/// After a refused save the main form still compares with what it showed first.
async fn reshown_main_form_keeps_its_first_baseline(pool: &Pool) {
    let _guard = global_lock().lock().await;
    let (was, uri) = seed_sheet(pool).await;
    let id = *was.id.get().unwrap();
    let form = shown_form(pool, &uri).await.set("title", "mine");
    let form = form.set("price", "many");
    let theirs = change_all(pool, &was).await;
    let (status, html) = form.post(pool, &uri).await;
    assert_eq!(status, StatusCode::OK, "{html}");
    let form = browser_form(&html).set("price", "5");
    let (status, body) = form.post(pool, &uri).await;
    assert!(status.is_redirection(), "{status}: {body}");
    let now = sheet(pool, id).await;
    let want = Sheet {
        title: "mine".into(),
        price: 5,
        total: 35,
        updated_at: now.updated_at,
        ..theirs
    };
    assert_eq!(now, want, "the other edit was undone, or the title lost");
}

/// Without marks, or with forged ones, every field sent is written; a mark
/// never opens a field the form does not take.
async fn unmarked_main_form_writes_what_it_sends(pool: &Pool) {
    let _guard = global_lock().lock().await;
    let (was, uri) = seed_sheet(pool).await;
    let id = *was.id.get().unwrap();
    let shown = shown_form(pool, &uri).await;
    for f in ["title", "stock", "ready", "status", "at", "meta", "tint"] {
        assert!(shown.has(&format!("shown-{f}")), "{f}");
    }
    for f in ["id", "pin", "code", "total", "updated_at"] {
        assert!(!shown.has(&format!("shown-{f}")), "{f}");
    }
    let bare = shown.clone().without("shown-").set("code", "mine");
    let mut forged = bare.clone();
    for f in ["title", "stock", "code", "pin", "total"] {
        forged = forged.set(&format!("shown-{f}"), "\"><script>");
    }
    for form in [bare, forged.clone().set("total", "99")] {
        change_all(pool, &was).await;
        let (status, body) = form.post(pool, &uri).await;
        assert!(status.is_redirection(), "{status}: {body}");
        let now = sheet(pool, id).await;
        assert_eq!((now.title.as_str(), now.stock, now.total), ("old", 10, 20));
        assert_eq!((now.code.as_str(), now.pin.as_str()), ("c-2", "9999"));
    }
    // A forged mark comes back escaped.
    let (status, html) = forged.set("price", "many").post(pool, &uri).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!html.contains("\"><script>"), "{html}");
}

/// The words shown under the input `name`, which is the only one marked.
fn marked(html: &str, name: &str) -> String {
    assert_eq!(html.matches("aria-invalid").count(), 1, "{name}: {html}");
    assert_eq!(html.matches("class=\"field-error\"").count(), 1, "{html}");
    let input = format!(r#"name="{name}" aria-invalid="true" aria-describedby="{name}-error""#);
    assert!(html.contains(&input), "{name} is not marked: {html}");
    let words = format!(r#"<p class="field-error" id="{name}-error">"#);
    let at = html.find(&words).expect("the words") + words.len();
    let text = &html[at..][..html[at..].find("</p>").expect("closed")];
    assert!(!text.is_empty());
    text.to_owned()
}

/// A refused value is told in plain words with the field's label, at its input.
async fn refused_value_marks_its_input(pool: &Pool) {
    let _guard = global_lock().lock().await;
    let (post_id, _) = seed_post(pool, "n", &["a", "b"]).await;
    let uri = format!("/aiw_post/{post_id}");
    let shown = shown_form(pool, &uri).await;
    for (name, value, says) in [
        ("minutes", "many", "Reading time must be a whole number."),
        ("minutes", "99999999999", "Reading time is too large."),
        ("minutes", "91", "Reading time must be between 1 and 90."),
        ("due", "soon", "Due must be a date."),
        ("name", "", "Name is required."),
        (
            "aiw_comment-1-rating",
            "many",
            "Rating must be a whole number.",
        ),
        ("aiw_comment-1-rating", "6", "Rating must be 5 or less."),
        (
            "aiw_comment-2-rating",
            "<b>",
            "Rating must be a whole number.",
        ),
    ] {
        // The new row needs a body, or it is refused for that instead.
        let form = shown.clone().set("aiw_comment-2-body", "new");
        let (status, html) = form.set(name, value).post(pool, &uri).await;
        assert_eq!(status, StatusCode::OK, "{name}={value}: {html}");
        assert_eq!(marked(&html, name), says, "{name}={value}");
        let row = name
            .split('-')
            .nth(1)
            .map(|n| n.parse::<usize>().unwrap() + 1);
        let summary = html.split("error-summary").nth(1).expect("a summary");
        assert!(summary.contains(says), "{summary}");
        assert!(
            row.is_none_or(|_| summary.contains("Comment row ")),
            "{summary}"
        );
        assert!(
            !html.contains("i64") && !html.contains("invalid digit"),
            "{html}"
        );
    }
    let form = [("name", "made"), ("notes", "n"), ("minutes", "many")];
    let (status, html) = post(pool, "/aiw_post", &form).await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert_eq!(
        marked(&html, "minutes"),
        "Reading time must be a whole number."
    );
    assert_eq!(comments(pool, post_id).await.len(), 2, "a row was saved");
}

/// The re-shown form may number a row anew: the mark follows the row.
async fn mark_follows_a_renumbered_row(pool: &Pool) {
    let _guard = global_lock().lock().await;
    let (post_id, ids) = seed_post(pool, "n", &["a", "b"]).await;
    let uri = format!("/aiw_post/{post_id}");
    let form = shown_form(pool, &uri)
        .await
        .set("aiw_comment-1-rating", "many");
    Comment::objects()
        .filter("id", ids[0].parse::<i64>().unwrap())
        .delete_on(pool)
        .await
        .expect("delete the first row");
    // Row 0 is gone and untouched here, so row 1 is the one refused.
    let form = form.set("aiw_comment-0-DELETE", "on");
    let (status, html) = form.post(pool, &uri).await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert_eq!(
        marked(&html, "aiw_comment-0-rating"),
        "Rating must be a whole number."
    );
}

/// A new inline row gets its read-only stamp, as on the child's own page.
async fn a_new_inline_row_gets_its_readonly_stamp(pool: &Pool) {
    let team = seed_team(pool).await;
    let uri = format!("/aiw_team/{team}");
    let form = shown_form(pool, &uri).await.set("aiw_visit-0-who", "ann");
    let (status, body) = form.post(pool, &uri).await;
    assert!(status.is_redirection(), "{status}: {body}");
    let seen = Visit::objects().fetch(pool).await.expect("visits");
    assert_eq!(seen.len(), 1);
    assert!((Utc::now() - seen[0].seen_at).num_minutes().abs() < 5);
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        a_new_inline_row_gets_its_readonly_stamp,
        inline_user_rows_run_the_derived_field_hooks,
        bulk_delete_of_users_deletes_their_links,
        inline_edit_restamps_auto_now,
        untouched_line_breaks_change_no_row,
        edited_text_is_saved_with_lf,
        untouched_inline_row_keeps_another_users_edit,
        inline_row_writes_only_the_changed_fields,
        reshown_form_keeps_its_first_baseline,
        forged_baseline_is_a_plain_checked_write,
        secret_inline_field_has_no_baseline,
        untouched_generic_inline_row_keeps_another_users_edit,
        main_form_writes_only_the_changed_fields,
        main_form_without_a_change_writes_nothing,
        reshown_main_form_keeps_its_first_baseline,
        unmarked_main_form_writes_what_it_sends,
        refused_value_marks_its_input,
        mark_follows_a_renumbered_row,
    ],
}
