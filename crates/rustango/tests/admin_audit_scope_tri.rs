//! The admin audit feed's per-user table scope renders valid SQL on
//! every backend, and a model table named `audit` can't open it.
//! Huge `?page=` values are empty pages. Facets read a bounded
//! number of values.

#![cfg(all(
    any(feature = "postgres", feature = "mysql", feature = "sqlite"),
    feature = "admin"
))]

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use rustango::orm::audit::{self, AuditLog, AuditOp, AuditSource, PendingEntry};
use rustango::prelude::*;
use rustango::sql::Pool;
use rustango::{tri_dialect_test, Model};
use tower::ServiceExt as _;

/// Its `{table}.view` is `audit.view`, which was once the feed's codename.
#[derive(Model, Debug)]
#[rustango(table = "audit")]
#[allow(dead_code)]
pub struct Audit {
    #[rustango(primary_key)]
    pub id: rustango::sql::Auto<i64>,
}

const SEEN: &str = "audscope_seen";
const HIDDEN: &str = "audscope_hidden";
/// Tables whose rows a hook hides.
const QS_HOOKED: &str = "audscope_qshooked";
const VIEW_HOOKED: &str = "audscope_viewhooked";

fn hide_all_rows(_: &axum::http::request::Parts) -> Vec<rustango::core::Filter> {
    vec![rustango::core::Filter::new(
        "id",
        rustango::core::Op::Eq,
        rustango::core::SqlValue::I64(-1),
    )]
}
rustango::register_queryset_scope!(QS_HOOKED, hide_all_rows);

fn deny_view(_: &axum::http::request::Parts, _: Option<&serde_json::Value>) -> bool {
    false
}
rustango::register_object_permission!(VIEW_HOOKED, "view", deny_view);

async fn setup(pool: &Pool) {
    rustango::testkit::matrix::fresh_table::<Audit>(pool).await;
    audit::ensure_table(pool).await.expect("audit table");
    for t in [SEEN, HIDDEN, QS_HOOKED, VIEW_HOOKED] {
        AuditLog::delete_where("entity_table", t, pool)
            .await
            .expect("clear audit rows");
        audit::emit_one(
            pool,
            &PendingEntry::new(
                t,
                "1".into(),
                AuditOp::Update,
                AuditSource::System,
                serde_json::json!({ "marker": format!("mark-{t}") }),
            ),
        )
        .await
        .expect("emit");
    }
}

async fn get(pool: &Pool, perms: &[&str], uri: &str) -> (StatusCode, String) {
    let res = send(pool, "", perms, Request::builder().uri(uri), "").await;
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

async fn send(
    pool: &Pool,
    prefix: &str,
    perms: &[&str],
    req: axum::http::request::Builder,
    body: &'static str,
) -> axum::response::Response {
    let app = rustango::admin::Builder::new(pool.clone())
        .admin_prefix(prefix)
        .with_user_perms(perms.iter().map(|p| (*p).to_owned()))
        .build();
    app.oneshot(req.body(Body::from(body)).unwrap())
        .await
        .unwrap()
}

/// Rows, count and facets all honour the scope, with and without a filter.
async fn feed_shows_only_viewable_tables(pool: &Pool) {
    let perms = [audit::VIEW_CODENAME, "audscope_seen.view"];
    let (status, body) = get(pool, &perms, "/__audit").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("mark-audscope_seen"), "{body}");
    assert!(!body.contains("audscope_hidden"), "{body}");

    let (status, body) = get(pool, &perms, "/__audit?entity_table=audscope_hidden").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!body.contains("mark-audscope_hidden"), "{body}");
}

/// The feed and the row's own page say what changed, a line per field.
async fn changes_read_as_lines(pool: &Pool) {
    let mut row = Audit {
        id: rustango::sql::Auto::default(),
    };
    row.insert(pool).await.expect("row");
    let pk = row.id.get().expect("pk").to_string();
    AuditLog::delete_where("entity_table", "audit", pool)
        .await
        .expect("clear audit rows");
    let changes = serde_json::json!({
        "price": { "before": 10, "after": 12 },
        "token": { "before": "[set]", "after": "[changed]" },
    });
    let entry = PendingEntry::new(
        "audit",
        pk.clone(),
        AuditOp::Update,
        AuditSource::System,
        changes,
    );
    audit::emit_one(pool, &entry).await.expect("emit");
    let perms = [audit::VIEW_CODENAME, "audit.view"];
    for uri in ["/__audit".to_owned(), format!("/audit/{pk}")] {
        let (status, body) = get(pool, &perms, &uri).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        for line in [
            r#"price:</span> <span class="change-old">10</span> &rarr; <span class="change-new">12<"#,
            r#"token:</span> <span class="change-old">[set]</span> &rarr; <span class="change-new">[changed]<"#,
            "<summary>Full JSON</summary>",
        ] {
            assert!(body.contains(line), "{uri}: {line}: {body}");
        }
    }
}

/// The home page never tells a user without the right that audit is off.
async fn home_names_audit_to_readers_only(pool: &Pool) {
    let (_, reader) = get(pool, &[audit::VIEW_CODENAME], "/").await;
    assert!(reader.contains("<dt>Audit</dt>"), "{reader}");
    let (_, other) = get(pool, &["audscope_seen.view"], "/").await;
    assert!(other.contains("This instance"), "{other}");
    assert!(!other.contains("<dt>Audit</dt>"), "{other}");
}

/// A table whose rows a hook hides keeps its snapshots out of a
/// non-superuser's feed and home page; a superuser still sees them.
async fn feed_hides_hook_scoped_tables(pool: &Pool) {
    let perms = [
        audit::VIEW_CODENAME,
        "audscope_seen.view",
        "audscope_qshooked.view",
        "audscope_viewhooked.view",
    ];
    for uri in ["/__audit", "/__audit?entity_table=audscope_qshooked", "/"] {
        let (status, body) = get(pool, &perms, uri).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        assert!(!body.contains("mark-audscope_qshooked"), "{uri}: {body}");
        assert!(!body.contains("mark-audscope_viewhooked"), "{uri}: {body}");
        assert!(!body.contains("audscope_qshooked/1"), "{uri}: {body}");
        assert!(!body.contains("audscope_viewhooked/1"), "{uri}: {body}");
    }
    let (_, body) = get(pool, &perms, "/").await;
    assert!(
        body.contains("audscope_seen/1"),
        "home feed control: {body}"
    );
    let (_, body) = get(pool, &perms, "/__audit").await;
    assert!(body.contains("mark-audscope_seen"), "{body}");

    let app = rustango::admin::Builder::new(pool.clone())
        .admin_prefix("")
        .build();
    let res = app
        .oneshot(
            Request::builder()
                .uri("/__audit")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let body = String::from_utf8_lossy(&bytes);
    assert!(body.contains("mark-audscope_qshooked"), "{body}");
    assert!(body.contains("mark-audscope_viewhooked"), "{body}");
}

/// A user holding the feed codename but no table perms sees an empty feed.
async fn feed_with_no_viewable_table_is_empty(pool: &Pool) {
    let (status, body) = get(pool, &[audit::VIEW_CODENAME], "/__audit").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!body.contains("mark-audscope"), "{body}");
}

/// Facet links and the cleanup redirect carry the admin prefix.
async fn feed_urls_carry_the_admin_prefix(pool: &Pool) {
    let perms = [
        audit::VIEW_CODENAME,
        audit::DELETE_CODENAME,
        "audscope_seen.view",
    ];
    let res = send(pool, "/adm", &perms, Request::builder().uri("/__audit"), "").await;
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let body = String::from_utf8_lossy(&bytes).into_owned();
    assert!(
        body.contains(r#"href="/adm/__audit?entity_table=audscope_seen""#),
        "{body}"
    );
    let res = send(
        pool,
        "/adm",
        &perms,
        Request::builder()
            .method("POST")
            .uri("/__audit/cleanup")
            .header("content-type", "application/x-www-form-urlencoded"),
        // A century: trims nothing a shared test database still needs.
        "days=36500",
    )
    .await;
    let location = res
        .headers()
        .get("location")
        .map(|v| v.to_str().unwrap().to_owned());
    assert_eq!(
        location.as_deref(),
        Some("/adm/__audit"),
        "{:?}",
        res.status()
    );
}

/// View and delete on the `audit` model grant neither the feed nor cleanup.
async fn audit_model_perms_do_not_open_the_feed(pool: &Pool) {
    let perms = ["audit.view", "audit.delete", "audscope_seen.view"];
    let (status, body) = get(pool, &perms, "/__audit").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(!body.contains("mark-audscope_seen"), "{body}");

    let status = post(pool, &perms, "/__audit/cleanup", "mode=keep_last&keep=0").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "cleanup refused");
    assert_eq!(seen_rows(pool).await.len(), 1, "the trail must survive");
}

/// The feed codenames open the feed only, not the `AuditLog` model admin.
async fn feed_perms_do_not_open_the_audit_model(pool: &Pool) {
    let perms = [
        audit::VIEW_CODENAME,
        audit::DELETE_CODENAME,
        "audscope_seen.view",
    ];
    let (status, body) = get(pool, &perms, "/__audit").await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, body) = get(pool, &perms, "/rustango_audit_log").await;
    assert!(status.is_client_error(), "{status}: {body}");
    assert!(!body.contains("audscope_seen"), "{body}");

    let row = seen_rows(pool).await.remove(0);
    let uri = format!("/rustango_audit_log/{}/delete", row.id.get().unwrap());
    let status = post(pool, &perms, &uri, "").await;
    assert!(status.is_client_error(), "{status}");
    assert_eq!(seen_rows(pool).await.len(), 1, "the row must survive");
}

async fn post(pool: &Pool, perms: &[&str], uri: &str, body: &str) -> StatusCode {
    let app = rustango::admin::Builder::new(pool.clone())
        .admin_prefix("")
        .with_user_perms(perms.iter().map(|p| (*p).to_owned()))
        .build();
    app.oneshot(
        Request::builder()
            .method("POST")
            .uri(uri)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(body.to_owned()))
            .unwrap(),
    )
    .await
    .unwrap()
    .status()
}

async fn seen_rows(pool: &Pool) -> Vec<AuditLog> {
    AuditLog::objects()
        .filter("entity_table", SEEN)
        .fetch(pool)
        .await
        .expect("seen rows")
}

/// `?page=i64::MAX` is refused by the offset cap in the feed and a model list,
/// not an overflow or a deep scan.
async fn huge_page_is_refused(pool: &Pool) {
    let perms = [audit::VIEW_CODENAME, "audscope_seen.view", "audit.view"];
    let page = format!("page={}", i64::MAX);
    let (status, body) = get(pool, &perms, &format!("/__audit?{page}")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(!body.contains("mark-audscope_seen"), "{body}");
    let (status, body) = get(pool, &perms, &format!("/audit?{page}")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

/// One row per new `audfacet_*` table, `n` rows for `audfacet_hot_*`.
async fn seed_facet_tables(pool: &Pool, many: usize, hot: usize) {
    AuditLog::objects()
        .filter("entity_table__startswith", "audfacet_")
        .delete_on(pool)
        .await
        .expect("clear facet rows");
    let mut entries = Vec::new();
    let mut push = |table: String, rows: usize| {
        let table: &'static str = Box::leak(table.into_boxed_str());
        for i in 0..rows {
            entries.push(PendingEntry::new(
                table,
                i.to_string(),
                AuditOp::Create,
                AuditSource::System,
                serde_json::json!({}),
            ));
        }
    };
    for i in 0..many {
        push(format!("audfacet_many_{i:03}"), 1);
    }
    for i in 0..hot {
        push(format!("audfacet_hot_{i:02}"), 50);
    }
    audit::emit_many(pool, &entries).await.expect("emit");
}

async fn superuser_get(pool: &Pool, uri: &str) -> (StatusCode, String) {
    let app = rustango::admin::Builder::new(pool.clone())
        .admin_prefix("")
        .build();
    let res = app
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

/// The `entity_table` facet section of a rendered feed.
fn table_facet(body: &str) -> &str {
    let start = body.find("<h4>Model</h4>").expect("entity_table facet");
    let rest = &body[start..];
    &rest[..rest.find("</section>").unwrap_or(rest.len())]
}

/// `facet_show_all` still caps how many values a facet reads and renders.
async fn show_all_facet_is_bounded(pool: &Pool) {
    seed_facet_tables(pool, 260, 0).await;
    let (status, body) = superuser_get(pool, "/__audit?facet_show_all=entity_table").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let facet = table_facet(&body);
    let shown = facet.matches("class=\"count\"").count();
    assert!(shown <= 200, "{shown} values rendered");
    assert!(facet.contains("more&hellip;"), "{facet}");
}

/// The active value stays in a capped facet, with its own count.
async fn active_facet_value_past_the_cut_is_shown(pool: &Pool) {
    seed_facet_tables(pool, 1, 20).await;
    let (status, body) = superuser_get(pool, "/__audit?entity_table=audfacet_many_000").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let facet = table_facet(&body);
    assert!(facet.contains("audfacet_many_000"), "{facet}");
    assert!(facet.contains("more&hellip;"), "{facet}");
    assert!(facet.matches("class=\"count\"").count() <= 15, "{facet}");
}

/// A page past the end shows the last one, as the model list does.
async fn a_page_past_the_end_is_the_last_one(pool: &Pool) {
    seed_facet_tables(pool, 1, 0).await;
    let uri = "/__audit?entity_table=audfacet_many_000&page=9";
    let (status, body) = superuser_get(pool, uri).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("/audfacet_many_000/0"), "{body}");
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        a_page_past_the_end_is_the_last_one,
        show_all_facet_is_bounded,
        active_facet_value_past_the_cut_is_shown,
        feed_shows_only_viewable_tables,
        feed_hides_hook_scoped_tables,
        changes_read_as_lines,
        home_names_audit_to_readers_only,
        feed_with_no_viewable_table_is_empty,
        feed_urls_carry_the_admin_prefix,
        audit_model_perms_do_not_open_the_feed,
        feed_perms_do_not_open_the_audit_model,
        huge_page_is_refused,
    ],
}
