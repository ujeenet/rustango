//! Admin inline rows are saved as on the child's own page, on every backend.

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
    admin(formfield_overrides = "password_hash: password")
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
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "aiw_comment")]
pub struct Comment {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "aiw_post", on = "id")]
    pub post_id: i64,
    pub body: String,
    #[rustango(auto_now)]
    pub updated_at: Auto<DateTime<Utc>>,
}

rustango::register_admin_inline!(
    parent = "aiw_post",
    child = "aiw_comment",
    fk = "post_id",
    fields = &["body"],
    extra = 1,
);

async fn setup(pool: &Pool) {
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
    fresh_table::<Team>(pool).await;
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

/// A post with one comment per body; their keys.
async fn seed_post(pool: &Pool, notes: &str, bodies: &[&str]) -> (i64, Vec<String>) {
    let mut p = Post {
        id: Auto::default(),
        name: "p".into(),
        notes: notes.into(),
    };
    p.insert(pool).await.expect("post");
    let post_id = *p.id.get().expect("pk");
    let mut ids = Vec::new();
    for body in bodies {
        let mut c = Comment {
            id: Auto::default(),
            post_id,
            body: (*body).into(),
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

tri_dialect_test! {
    setup: setup,
    scenarios: [
        inline_user_rows_run_the_derived_field_hooks,
        inline_edit_restamps_auto_now,
        untouched_line_breaks_change_no_row,
        edited_text_is_saved_with_lf,
    ],
}
