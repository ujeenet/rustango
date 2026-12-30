//! Foreign keys on the admin form are a `<select>` of the rows this user may
//! link, on every backend: hooks, soft deletes, permissions and secrets hold,
//! a big target falls back to the search input, and each target is read once.

#![cfg(all(
    any(feature = "postgres", feature = "mysql", feature = "sqlite"),
    feature = "admin"
))]

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use http_body_util::BodyExt;
use rustango::core::{Filter, Op, SqlValue};
use rustango::prelude::*;
use rustango::sql::{Auto, Pool};
use rustango::testkit::assertions::QueryCounter;
use rustango::{tri_dialect_test, Model};
use tower::ServiceExt as _;

/// The queryset hook shows owner 1's live teams only.
#[derive(Model, Debug, Clone)]
#[rustango(table = "fks_team", display = "name")]
#[allow(dead_code)]
pub struct Team {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub name: String,
    pub owner_id: i64,
    #[rustango(soft_delete)]
    pub deleted_at: Option<chrono::DateTime<chrono::Utc>>,
}

fn owner_one(_: &axum::http::request::Parts) -> Vec<Filter> {
    vec![Filter::new("owner_id", Op::Eq, SqlValue::I64(1))]
}
rustango::register_queryset_scope!("fks_team", owner_one);

/// The "view" hook hides `hush*` labels.
#[derive(Model, Debug, Clone)]
#[rustango(table = "fks_label", display = "name")]
#[allow(dead_code)]
pub struct Label {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub name: String,
}

fn not_hush(_: &axum::http::request::Parts, row: Option<&serde_json::Value>) -> bool {
    row.and_then(|r| r["name"].as_str())
        .is_none_or(|n| !n.starts_with("hush"))
}
rustango::register_object_permission!("fks_label", "view", not_hush);

/// Named by a secret: the label must not show it.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "fks_key",
    display = "token",
    admin(formfield_overrides = "token:password")
)]
#[allow(dead_code)]
pub struct Key {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub token: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "fks_place", display = "name")]
#[allow(dead_code)]
pub struct Place {
    #[rustango(primary_key)]
    pub id: uuid::Uuid,
    #[rustango(unique, max_length = 16)]
    pub code: String,
    #[rustango(max_length = 32)]
    pub name: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "fks_task", admin(list_display = "id, title, key_id"))]
#[allow(dead_code)]
pub struct Task {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 32)]
    pub title: String,
    #[rustango(fk = "fks_team", on = "id")]
    pub team_id: i64,
    #[rustango(fk = "fks_team", on = "id")]
    pub backup_id: Option<i64>,
    #[rustango(fk = "fks_label", on = "id")]
    pub label_id: Option<i64>,
    #[rustango(fk = "fks_key", on = "id")]
    pub key_id: Option<i64>,
    #[rustango(fk = "fks_place", on = "id")]
    pub place_id: Option<uuid::Uuid>,
    #[rustango(max_length = 16, fk = "fks_place", on = "code")]
    pub place_code: Option<String>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "fks_step")]
#[allow(dead_code)]
pub struct Step {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "fks_task", on = "id")]
    pub task_id: i64,
    #[rustango(fk = "fks_team", on = "id")]
    pub team_id: i64,
    #[rustango(max_length = 32)]
    pub title: String,
}

rustango::register_admin_inline!(
    parent = "fks_task",
    child = "fks_step",
    fk = "task_id",
    fields = &["team_id", "title"],
    extra = 1,
);

/// Each FK already says how it is edited.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "fks_own",
    admin(
        raw_id_fields = "raw_id",
        autocomplete_fields = "typed_id",
        formfield_overrides = "quiet_id:hidden",
        readonly_fields = "fixed_id"
    )
)]
#[allow(dead_code)]
pub struct Own {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "fks_label", on = "id")]
    pub raw_id: Option<i64>,
    #[rustango(fk = "fks_label", on = "id")]
    pub typed_id: Option<i64>,
    #[rustango(fk = "fks_label", on = "id")]
    pub quiet_id: Option<i64>,
    #[rustango(fk = "fks_label", on = "id")]
    pub fixed_id: Option<i64>,
}

/// Its key and its name are both secrets.
#[derive(Model, Debug, Clone)]
#[rustango(table = "fks_vault", display = "api_key")]
#[allow(dead_code)]
pub struct Vault {
    #[rustango(primary_key, max_length = 16)]
    pub token: String,
    #[rustango(max_length = 32)]
    pub api_key: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(
    table = "fks_loan",
    admin(list_display = "id, vault_id", list_filter = "vault_id")
)]
#[allow(dead_code)]
pub struct Loan {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 16, fk = "fks_vault", on = "token")]
    pub vault_id: String,
    #[rustango(fk = "fks_label", on = "id")]
    pub label_id: i64,
}

rustango::register_admin_inline!(
    parent = "fks_label",
    child = "fks_loan",
    fk = "label_id",
    fields = &["vault_id"],
    extra = 0,
);

/// Named by a number, not text.
#[derive(Model, Debug, Clone)]
#[rustango(table = "fks_gate", display = "number")]
#[allow(dead_code)]
pub struct Gate {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub number: i32,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "fks_flight", admin(list_display = "id, gate_id"))]
#[allow(dead_code)]
pub struct Flight {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "fks_gate", on = "id")]
    pub gate_id: i64,
}

async fn setup(pool: &Pool) {
    use rustango::testkit::matrix::{drop_table, fresh_table};
    for t in ["fks_flight", "fks_own", "fks_step", "fks_task", "fks_loan"] {
        drop_table(pool, t).await;
    }
    fresh_table::<Team>(pool).await;
    fresh_table::<Label>(pool).await;
    fresh_table::<Gate>(pool).await;
    fresh_table::<Flight>(pool).await;
    fresh_table::<Key>(pool).await;
    fresh_table::<Place>(pool).await;
    fresh_table::<Task>(pool).await;
    fresh_table::<Step>(pool).await;
    fresh_table::<Own>(pool).await;
    fresh_table::<Vault>(pool).await;
    fresh_table::<Loan>(pool).await;
}

fn admin(pool: &Pool) -> rustango::admin::Builder {
    rustango::admin::Builder::new(pool.clone()).admin_prefix("")
}

async fn send(admin: rustango::admin::Builder, req: Request<Body>) -> (StatusCode, String) {
    let res = admin.build().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

async fn page_as(admin: rustango::admin::Builder, uri: &str) -> String {
    let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
    let (status, body) = send(admin, req).await;
    assert_eq!(status, StatusCode::OK, "{uri}: {body}");
    body
}

async fn page(pool: &Pool, uri: &str) -> String {
    page_as(admin(pool), uri).await
}

async fn post(pool: &Pool, uri: &str, form: &str) -> (StatusCode, String) {
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(form.to_owned()))
        .unwrap();
    send(admin(pool), req).await
}

/// One `<option>`: its value, its text, and whether it is selected.
type Choice = (String, String, bool);

/// The `<select>` named `name`: its opening tag and options.
fn select(body: &str, name: &str) -> Option<(String, Vec<Choice>)> {
    let html = body
        .split_once(&format!(r#"<select name="{name}""#))?
        .1
        .split_once("</select>")?
        .0;
    let (tag, options) = html.split_once('>')?;
    let options = options
        .split(r#"<option value=""#)
        .skip(1)
        .map(|o| {
            let (value, rest) = o.split_once('"').expect("value");
            let (attrs, text) = rest.split_once('>').expect("tag end");
            (
                value.to_owned(),
                text.trim_end_matches("</option>").to_owned(),
                attrs.contains("selected"),
            )
        })
        .collect();
    Some((tag.to_owned(), options))
}

fn options(body: &str, name: &str) -> Vec<Choice> {
    select(body, name)
        .unwrap_or_else(|| panic!("no select `{name}`: {body}"))
        .1
}

fn labels(body: &str, name: &str) -> Vec<String> {
    options(body, name).into_iter().map(|(_, l, _)| l).collect()
}

/// The value the browser would post: the selected option.
fn chosen(body: &str, name: &str) -> String {
    let picked: Vec<String> = options(body, name)
        .into_iter()
        .filter_map(|(v, _, on)| on.then_some(v))
        .collect();
    assert_eq!(picked.len(), 1, "{name}: {picked:?}");
    picked.into_iter().next().unwrap()
}

async fn team(pool: &Pool, name: &str, owner_id: i64, deleted: bool) -> i64 {
    let mut t = Team {
        id: Auto::default(),
        name: name.into(),
        owner_id,
        deleted_at: deleted.then(chrono::Utc::now),
    };
    t.insert(pool).await.expect("insert team");
    *t.id.get().expect("pk")
}

async fn label(pool: &Pool, name: &str) -> i64 {
    let mut l = Label {
        id: Auto::default(),
        name: name.into(),
    };
    l.insert(pool).await.expect("insert label");
    *l.id.get().expect("pk")
}

fn a_task(team_id: i64) -> Task {
    Task {
        id: Auto::default(),
        title: "t".into(),
        team_id,
        backup_id: None,
        label_id: None,
        key_id: None,
        place_id: None,
        place_code: None,
    }
}

async fn insert_task(pool: &Pool, mut t: Task) -> i64 {
    t.insert(pool).await.expect("insert task");
    *t.id.get().expect("pk")
}

async fn step(pool: &Pool, task_id: i64, team_id: i64) {
    let mut s = Step {
        id: Auto::default(),
        task_id,
        team_id,
        title: "s".into(),
    };
    s.insert(pool).await.expect("insert step");
}

/// Rows outside the queryset hook, soft-deleted ones and those the "view"
/// hook denies are not offered; the rest come by name, without case.
async fn the_select_lists_only_rows_in_reach(pool: &Pool) {
    let b = team(pool, "beta", 1, false).await;
    let c = team(pool, "Cedar", 1, false).await;
    let a = team(pool, "alpha", 1, false).await;
    team(pool, "foreign", 2, false).await;
    team(pool, "removed", 1, true).await;
    label(pool, "open").await;
    label(pool, "hush one").await;
    let body = page(pool, "/fks_task/new").await;
    assert_eq!(
        options(&body, "team_id"),
        [
            (String::new(), String::new(), false),
            (a.to_string(), "alpha".to_owned(), false),
            (b.to_string(), "beta".to_owned(), false),
            (c.to_string(), "Cedar".to_owned(), false),
        ]
    );
    assert_eq!(labels(&body, "label_id"), ["", "open"]);
    for hidden in ["foreign", "removed", "hush"] {
        assert!(!body.contains(hidden), "{hidden}: {body}");
    }
}

/// A nullable FK can always be emptied. A required one is blank only while
/// nothing is picked, so no browser posts the first row unasked.
async fn blank_choices_follow_the_column(pool: &Pool) {
    let a = team(pool, "alpha", 1, false).await;
    let new = page(pool, "/fks_task/new").await;
    let (tag, _) = select(&new, "team_id").expect("select");
    assert!(tag.contains("required"), "{tag}");
    let (tag, _) = select(&new, "backup_id").expect("select");
    assert!(!tag.contains("required"), "{tag}");

    let mut t = a_task(a);
    t.backup_id = Some(a);
    let id = insert_task(pool, t).await;
    let edit = page(pool, &format!("/fks_task/{id}/edit")).await;
    assert_eq!(labels(&edit, "team_id"), ["alpha"]);
    assert_eq!(labels(&edit, "backup_id"), ["", "alpha"]);
    assert_eq!(chosen(&edit, "backup_id"), a.to_string());

    let form = format!("title=t&team_id={a}&backup_id=");
    let (status, body) = post(pool, &format!("/fks_task/{id}"), &form).await;
    assert!(status.is_redirection(), "{status}: {body}");
    let saved = Task::objects().fetch(pool).await.expect("tasks");
    assert_eq!(saved[0].backup_id, None);
}

/// A stored link to a row that is no longer offered stays selected, without
/// its name, and a save keeps it. A new link to such a row is refused.
async fn a_value_outside_the_list_stays_selected(pool: &Pool) {
    let mine = team(pool, "alpha", 1, false).await;
    let foreign = team(pool, "foreign", 2, false).await;
    let hush = label(pool, "hush").await;
    let mut t = a_task(foreign);
    t.label_id = Some(hush);
    let id = insert_task(pool, t).await;
    let uri = format!("/fks_task/{id}");
    let edit = page(pool, &format!("{uri}/edit")).await;
    assert_eq!(chosen(&edit, "team_id"), foreign.to_string());
    assert_eq!(chosen(&edit, "label_id"), hush.to_string());
    assert!(
        !edit.contains(">foreign<") && !edit.contains(">hush<"),
        "{edit}"
    );

    let form = format!("title=kept&team_id={foreign}&label_id={hush}");
    let (status, body) = post(pool, &uri, &form).await;
    assert!(status.is_redirection(), "{status}: {body}");
    let saved = Task::objects().fetch(pool).await.expect("tasks");
    assert_eq!((saved[0].team_id, saved[0].label_id), (foreign, Some(hush)));

    // The refused form shows the select again, with what was sent.
    let form = format!("title=t&team_id={mine}&backup_id={foreign}");
    let (status, body) = post(pool, &uri, &form).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("no such object"), "{body}");
    assert_eq!(chosen(&body, "backup_id"), foreign.to_string());
}

/// The server judges the posted value, whatever the page offered.
async fn a_forged_value_is_not_saved(pool: &Pool) {
    let a = team(pool, "alpha", 1, false).await;
    for value in [(a + 1000).to_string(), "abc".to_owned(), String::new()] {
        let form = format!("title=t&team_id={value}");
        let (status, body) = post(pool, "/fks_task", &form).await;
        assert_eq!(status, StatusCode::OK, "{value}: {body}");
        assert!(select(&body, "team_id").is_some(), "{value}: {body}");
        assert!(Task::objects().fetch(pool).await.unwrap().is_empty());
    }
}

/// The select and the search input read the target once each, one row past
/// the cap; past it no row reaches the page.
async fn a_big_target_gets_the_search_input(pool: &Pool) {
    for i in 0..100 {
        label(pool, &format!("row-{i:03}")).await;
    }
    let counted = || async {
        QueryCounter::scope(async {
            let body = page(pool, "/fks_task/new").await;
            (QueryCounter::current(), body)
        })
        .await
    };
    let (at_cap, body) = counted().await;
    assert_eq!(
        options(&body, "label_id").len(),
        101,
        "100 rows and a blank"
    );

    let last = label(pool, "row-100").await;
    let (past_cap, body) = counted().await;
    assert_eq!(past_cap, at_cap, "no extra query past the cap");
    assert!(select(&body, "label_id").is_none(), "{body}");
    assert!(!body.contains("row-0"), "{body}");
    for want in [
        r#"name="label_id" list="label_id_options""#,
        r#"id="label_id_options""#,
        "/fks_label/__autocomplete?from=fks_task.label_id",
    ] {
        assert!(body.contains(want), "{want}: {body}");
    }

    let a = team(pool, "alpha", 1, false).await;
    let mut t = a_task(a);
    t.label_id = Some(last);
    let id = insert_task(pool, t).await;
    let edit = page(pool, &format!("/fks_task/{id}/edit")).await;
    let input = edit.split(r#"name="label_id""#).nth(1).expect("input");
    let input = input.split('>').next().unwrap();
    assert!(input.contains(&format!(r#"value="{last}""#)), "{input}");
}

/// Names are typed into the search input, so it takes letters although the
/// key is a number, also in an inline row and for `autocomplete_fields`.
async fn the_search_input_takes_text(pool: &Pool) {
    let a = team(pool, "alpha", 1, false).await;
    for i in 0..100 {
        team(pool, &format!("team-{i:03}"), 1, false).await;
    }
    let t = insert_task(pool, a_task(a)).await;
    let edit = page(pool, &format!("/fks_task/{t}/edit")).await;
    let own = page(pool, "/fks_own/new").await;
    for (body, name) in [
        (&edit, "team_id"),
        (&edit, "backup_id"),
        (&edit, "fks_step-0-team_id"),
        (&own, "typed_id"),
    ] {
        let input = format!(r#"<input type="text" name="{name}" list="{name}_options""#);
        assert!(body.contains(&input), "{input}: {body}");
    }
    // The server still reads a number: a name that was not picked is refused.
    let (status, body) = post(pool, "/fks_task", "title=t&team_id=team-001").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains(r#"value="team-001""#), "{body}");
    assert_eq!(Task::objects().fetch(pool).await.unwrap().len(), 1);
}

/// A target marked too big to count is never read for a list.
async fn an_uncounted_target_is_not_listed(pool: &Pool) {
    label(pool, "open").await;
    let queries = |skip: bool| async move {
        QueryCounter::scope(async {
            let tables = skip.then_some("fks_label");
            let body = page_as(admin(pool).skip_count_for(tables), "/fks_task/new").await;
            assert_eq!(select(&body, "label_id").is_none(), skip, "{body}");
            assert_eq!(body.contains(r#"list="label_id_options""#), skip, "{body}");
            QueryCounter::current()
        })
        .await
    };
    let listed = queries(false).await;
    assert_eq!(
        queries(true).await + 1,
        listed,
        "no read of the label table"
    );
}

/// A refused save shows an add row as it was sent, and it can still be
/// cleared: the picked row does not take the blank option away.
async fn a_refused_add_row_can_be_cleared(pool: &Pool) {
    let a = team(pool, "alpha", 1, false).await;
    let t = insert_task(pool, a_task(a)).await;
    let form = format!(
        "title=t&team_id=999999&fks_step-TOTAL_FORMS=1&fks_step-INITIAL_FORMS=0\
         &fks_step-0-team_id={a}&fks_step-0-title=new"
    );
    let (status, body) = post(pool, &format!("/fks_task/{t}"), &form).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(chosen(&body, "fks_step-0-team_id"), a.to_string());
    assert_eq!(labels(&body, "fks_step-0-team_id"), ["", "alpha"]);
}

/// Three FKs to one table, two on the form and one in each inline row, cost
/// one read; more inline rows cost none.
async fn each_target_is_read_once_per_form(pool: &Pool) {
    let a = team(pool, "alpha", 1, false).await;
    let one = insert_task(pool, a_task(a)).await;
    let many = insert_task(pool, a_task(a)).await;
    step(pool, one, a).await;
    for _ in 0..5 {
        step(pool, many, a).await;
    }
    let all = ["fks_task", "fks_step", "fks_label", "fks_key", "fks_place"];
    let count = |id: i64, with_team: bool| async move {
        let mut perms: Vec<String> = all
            .iter()
            .flat_map(|t| {
                [
                    format!("{t}.view"),
                    format!("{t}.change"),
                    format!("{t}.add"),
                ]
            })
            .collect();
        if with_team {
            perms.push("fks_team.view".to_owned());
        }
        QueryCounter::scope(async {
            let admin = admin(pool).with_user_perms(perms);
            let body = page_as(admin, &format!("/fks_task/{id}/edit")).await;
            assert_eq!(select(&body, "team_id").is_some(), with_team, "{body}");
            let inline = select(&body, "fks_step-0-team_id");
            assert_eq!(inline.is_some(), with_team, "{body}");
            QueryCounter::current()
        })
        .await
    };
    let without = count(one, false).await;
    assert_eq!(count(one, true).await, without + 1, "one read for the team");
    assert_eq!(count(many, true).await, without + 1, "no read per row");
}

/// Without `view` on the target the field is a plain input: no row, no name.
async fn no_view_permission_no_list(pool: &Pool) {
    team(pool, "alpha", 1, false).await;
    label(pool, "open").await;
    let perms = ["fks_task.view", "fks_task.add", "fks_label.view"].map(str::to_owned);
    let body = page_as(admin(pool).with_user_perms(perms), "/fks_task/new").await;
    assert!(select(&body, "team_id").is_none(), "{body}");
    assert!(body.contains(r#"name="team_id" id="team_id""#), "{body}");
    assert!(!body.contains("alpha"), "{body}");
    assert_eq!(labels(&body, "label_id"), ["", "open"]);
}

/// A target named by a secret is labelled by its key: in the select, the
/// list, and the suggestions a big table falls back to.
async fn a_secret_never_labels_a_row(pool: &Pool) {
    let mut k = Key {
        id: Auto::default(),
        token: "s3cret".into(),
    };
    k.insert(pool).await.expect("insert key");
    let key = *k.id.get().expect("pk");
    let mut t = a_task(team(pool, "alpha", 1, false).await);
    t.key_id = Some(key);
    let id = insert_task(pool, t).await;
    let edit = page(pool, &format!("/fks_task/{id}/edit")).await;
    assert_eq!(labels(&edit, "key_id"), [String::new(), key.to_string()]);
    for uri in [
        format!("/fks_task/{id}/edit"),
        format!("/fks_task/{id}"),
        "/fks_task".to_owned(),
        "/fks_key/__autocomplete?q=".to_owned(),
    ] {
        let body = page(pool, &uri).await;
        assert!(!body.contains("s3cret"), "{uri}: {body}");
    }
}

/// A key that is a secret itself is no label: the pages a user reads say
/// only that it is set. Links and forms carry the value, as they must.
async fn a_secret_key_is_never_shown_as_text(pool: &Pool) {
    let text = |body: &str| -> String {
        body.split('<')
            .filter_map(|s| s.split_once('>').map(|(_, t)| t))
            .collect()
    };
    let token = "live-tok-7f3a";
    Vault {
        token: token.into(),
        api_key: "s3cret".into(),
    }
    .insert(pool)
    .await
    .expect("insert vault");
    let label_id = label(pool, "open").await;
    let mut l = Loan {
        id: Auto::default(),
        vault_id: token.into(),
        label_id,
    };
    l.insert(pool).await.expect("insert loan");
    let id = *l.id.get().expect("pk");
    for uri in [
        "/fks_loan".to_owned(),
        format!("/fks_loan?vault_id={token}"),
        format!("/fks_loan/{id}"),
        format!("/fks_label/{label_id}"),
    ] {
        let shown = text(&page(pool, &uri).await);
        assert!(!shown.contains(token), "{uri}: {shown}");
        assert!(!shown.contains("s3cret"), "{uri}: {shown}");
    }
    let list = page(pool, "/fks_loan").await;
    assert!(
        list.contains(r#"data-label="Vault ID"><em>set</em></td>"#),
        "{list}"
    );
    for uri in [
        "/fks_vault/__autocomplete?q=",
        "/fks_vault/__autocomplete?q=&from=fks_loan.vault_id",
    ] {
        assert_eq!(page(pool, uri).await, r#"{"results":[]}"#, "{uri}");
    }
}

/// An FK stores the column it names, and a UUID key matches its own option
/// however the backend keeps it.
async fn text_and_uuid_keys_are_selected(pool: &Pool) {
    let p = Place {
        id: uuid::Uuid::now_v7(),
        code: "osl-1".into(),
        name: "Oslo <b>".into(),
    };
    p.insert(pool).await.expect("insert place");
    let mut t = a_task(team(pool, "alpha", 1, false).await);
    t.place_id = Some(p.id);
    t.place_code = Some(p.code.clone());
    let id = insert_task(pool, t).await;
    let edit = page(pool, &format!("/fks_task/{id}/edit")).await;
    for (field, key) in [
        ("place_id", p.id.to_string()),
        ("place_code", p.code.clone()),
    ] {
        assert_eq!(chosen(&edit, field), key, "{field}");
        // Two options: the blank one and the row, so nothing was added for it.
        assert_eq!(labels(&edit, field), ["", "Oslo &lt;b&gt;"], "{field}");
    }
}

/// Rows with one name carry their key, and a row without a name shows it.
async fn equal_and_empty_names_show_the_key(pool: &Pool) {
    let one = label(pool, "same").await;
    let two = label(pool, "same").await;
    let blank = label(pool, "").await;
    label(pool, "zed").await;
    let body = page(pool, "/fks_task/new").await;
    assert_eq!(
        labels(&body, "label_id"),
        [
            String::new(),
            blank.to_string(),
            format!("same ({one})"),
            format!("same ({two})"),
            "zed".to_owned(),
        ]
    );
}

/// Inline rows have the select too. An untouched add row stays unsaved.
async fn inline_rows_have_the_select(pool: &Pool) {
    let a = team(pool, "alpha", 1, false).await;
    let b = team(pool, "beta", 1, false).await;
    let t = insert_task(pool, a_task(a)).await;
    step(pool, t, b).await;
    let edit = page(pool, &format!("/fks_task/{t}/edit")).await;
    assert_eq!(chosen(&edit, "fks_step-0-team_id"), b.to_string());
    let (tag, add) = select(&edit, "fks_step-1-team_id").expect("add row");
    assert!(!tag.contains("required"), "{tag}");
    assert_eq!(add[0], (String::new(), String::new(), false));

    let steps = Step::objects().fetch(pool).await.unwrap();
    let step_id = *steps[0].id.get().expect("pk");
    let form = format!(
        "title=t&team_id={a}&fks_step-TOTAL_FORMS=2&fks_step-INITIAL_FORMS=1\
         &fks_step-0-id={step_id}&fks_step-0-team_id={a}&fks_step-0-title=s\
         &fks_step-1-team_id=&fks_step-1-title="
    );
    let (status, body) = post(pool, &format!("/fks_task/{t}"), &form).await;
    assert!(status.is_redirection(), "{status}: {body}");
    let steps = Step::objects().fetch(pool).await.unwrap();
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0].team_id, a);
}

/// The search input of an inline row posts and lists under the row's name.
async fn inline_rows_fall_back_to_search(pool: &Pool) {
    let a = team(pool, "alpha", 1, false).await;
    for i in 0..100 {
        team(pool, &format!("team-{i:03}"), 1, false).await;
    }
    let t = insert_task(pool, a_task(a)).await;
    step(pool, t, a).await;
    let edit = page(pool, &format!("/fks_task/{t}/edit")).await;
    assert!(select(&edit, "fks_step-0-team_id").is_none(), "{edit}");
    for i in 0..2 {
        let name = format!("fks_step-{i}-team_id");
        assert!(
            edit.contains(&format!(r#"name="{name}" list="{name}_options""#)),
            "{edit}"
        );
        assert!(
            edit.contains(&format!(r#"<datalist id="{name}_options""#)),
            "{edit}"
        );
    }
    assert!(
        edit.contains("__autocomplete?from=fks_step.team_id"),
        "{edit}"
    );
}

/// A field with a widget of its own keeps it, and a read-only one lists nothing.
async fn a_chosen_widget_wins(pool: &Pool) {
    label(pool, "open").await;
    let body = page(pool, "/fks_own/new").await;
    assert!(!body.contains(">open<"), "{body}");
    for name in ["raw_id", "typed_id", "quiet_id", "fixed_id"] {
        assert!(select(&body, name).is_none(), "{name}: {body}");
    }
    assert!(body.contains("raw-id-lookup"), "{body}");
    assert!(body.contains(r#"list="typed_id_options""#), "{body}");
    assert!(body.contains(r#"type="hidden" name="quiet_id""#), "{body}");
}

/// The tenant admin renders the same form over the tenant's own pool.
#[cfg(feature = "tenancy")]
async fn the_tenant_admin_has_the_select(pool: &Pool) {
    team(pool, "alpha", 1, false).await;
    team(pool, "foreign", 2, false).await;
    let body = page_as(admin(pool).tenant_mode(), "/fks_task/new").await;
    assert_eq!(labels(&body, "team_id"), ["", "alpha"]);
}
#[cfg(not(feature = "tenancy"))]
async fn the_tenant_admin_has_the_select(_: &Pool) {}

/// A numeric `display` field names its row in the list and in the suggestions.
async fn a_number_names_a_row(pool: &Pool) {
    let mut gate = Gate {
        id: Auto::default(),
        number: 4711,
    };
    gate.insert(pool).await.expect("gate");
    let mut flight = Flight {
        id: Auto::default(),
        gate_id: *gate.id.get().unwrap(),
    };
    flight.insert(pool).await.expect("flight");
    let list = page(pool, "/fks_flight").await;
    assert!(list.contains("4711"), "{list}");
    let detail = page(pool, &format!("/fks_flight/{}", flight.id.get().unwrap())).await;
    assert!(detail.contains("4711"), "{detail}");
    let found = page(pool, "/fks_gate/__autocomplete").await;
    let found: serde_json::Value = serde_json::from_str(&found).unwrap();
    assert_eq!(found["results"][0]["text"], "4711", "{found}");
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        a_number_names_a_row,
        the_select_lists_only_rows_in_reach,
        blank_choices_follow_the_column,
        a_value_outside_the_list_stays_selected,
        a_forged_value_is_not_saved,
        a_big_target_gets_the_search_input,
        the_search_input_takes_text,
        an_uncounted_target_is_not_listed,
        a_refused_add_row_can_be_cleared,
        each_target_is_read_once_per_form,
        no_view_permission_no_list,
        a_secret_never_labels_a_row,
        a_secret_key_is_never_shown_as_text,
        text_and_uuid_keys_are_selected,
        equal_and_empty_names_show_the_key,
        inline_rows_have_the_select,
        inline_rows_fall_back_to_search,
        a_chosen_widget_wins,
        the_tenant_admin_has_the_select,
    ],
}
