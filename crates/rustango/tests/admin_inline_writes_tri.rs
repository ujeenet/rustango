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
    drop_table(pool, "aiw_comment").await;
    fresh_table::<Team>(pool).await;
    fresh_table::<Post>(pool).await;
    fresh_table::<Comment>(pool).await;
}

/// Encode a form as a browser does.
fn encode(form: &[(&str, &str)]) -> String {
    serde_urlencoded::to_string(form).unwrap()
}

async fn post(pool: &Pool, uri: &str, form: &[(&str, &str)]) -> (StatusCode, String) {
    let app = rustango::admin::Builder::new(pool.clone())
        .admin_prefix("")
        .build();
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(encode(form)))
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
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
    let team = seed_team(pool).await;
    // Another suite's rows stay in this table; clear the ones on this key.
    Member::objects()
        .filter("team_id", team)
        .delete_on(pool)
        .await
        .expect("clear");
    let uri = format!("/aiw_team/{team}");
    let name = format!(
        "aiw{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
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
        let uri = uri.clone();
        async move {
            let f: Vec<(&str, &str)> = f.iter().map(|(k, v)| (*k, v.as_str())).collect();
            post(pool, &uri, &f).await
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

tri_dialect_test! {
    setup: setup,
    scenarios: [
        inline_user_rows_run_the_derived_field_hooks,
        inline_edit_restamps_auto_now,
    ],
}
