//! `#[serializer(many(writable))]`: a body's related keys stored with its row,
//! on every backend and in both tenant modes.

#![cfg(all(feature = "admin", feature = "tenancy", feature = "serializer"))]

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{header, request::Parts, Request};
use rustango::api::viewset::{HookError, ViewSet, WriteCtx, WriteHooks};
use rustango::auth::{AuthenticatedUser, UserId};
use rustango::core::{Filter, Model as _, ModelSchema, Op, SqlValue, WhereExpr};
use rustango::http::api_errors::ApiError;
use rustango::sql::{Auto, CounterPool as _, FetcherPool as _, Pool};
use rustango::testkit::assertions::QueryCounter;
use rustango::testkit::two_tenants::{Side, TwoTenants};
use rustango::{tri_dialect_test, Model, Serializer};
use serde_json::{json, Value};
use tower::ServiceExt as _;

/// Name `secret` fails the "view" hook; an inactive one the `related_filter`.
#[derive(Model, Debug, Clone)]
#[rustango(table = "vwl_method", app = "vs_writable_links_tri")]
pub struct Method {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 40)]
    pub name: String,
    pub active: bool,
    #[rustango(soft_delete)]
    pub deleted_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "vwl_label", app = "vs_writable_links_tri")]
pub struct Label {
    #[rustango(primary_key, max_length = 20)]
    pub code: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(
    table = "vwl_service",
    app = "vs_writable_links_tri",
    audit(track = "name"),
    m2m(name = "methods", to = "vwl_method", through = ServiceMethod, src = "service_id", dst = "method_id"),
    m2m(name = "labels", to = "vwl_label", through = ServiceLabel, src = "service_id", dst = "label_id")
)]
pub struct Service {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 40)]
    pub name: String,
    #[rustango(auto_now)]
    pub changed_at: Auto<chrono::DateTime<chrono::Utc>>,
}

#[derive(Model, Debug, Clone)]
#[rustango(
    table = "vwl_service_method",
    app = "vs_writable_links_tri",
    unique_together = "service_id, method_id"
)]
pub struct ServiceMethod {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "vwl_service", on = "id", on_delete = "cascade")]
    pub service_id: i64,
    #[rustango(fk = "vwl_method", on = "id", on_delete = "cascade")]
    pub method_id: i64,
    #[rustango(auto_now_add)]
    pub linked_at: Auto<chrono::DateTime<chrono::Utc>>,
}

#[derive(Model, Debug, Clone)]
#[rustango(
    table = "vwl_service_label",
    app = "vs_writable_links_tri",
    unique_together = "service_id, label_id"
)]
pub struct ServiceLabel {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "vwl_service", on = "id", on_delete = "cascade")]
    pub service_id: i64,
    #[rustango(fk = "vwl_label", on = "code", on_delete = "cascade", max_length = 20)]
    pub label_id: String,
}

fn method_view(_: &Parts, row: Option<&Value>) -> bool {
    row.is_none_or(|r| r["name"] != "secret")
}
rustango::register_object_permission!("vwl_method", "view", method_view);

#[derive(Serializer, Debug, Clone, Default)]
#[serializer(model = Service)]
pub struct ServiceSer {
    #[serializer(read_only)]
    pub id: Auto<i64>,
    pub name: String,
    #[serializer(many(writable))]
    pub methods: Vec<i64>,
    #[serializer(many(writable), source = "labels", requires_perm = "vwl_service.label")]
    pub tags: Vec<String>,
}

async fn setup(pool: &Pool) {
    use rustango::testkit::matrix::{drop_table, fresh_table};
    rustango::testkit::migrate_framework(pool)
        .await
        .expect("framework tables");
    for t in [ServiceMethod::SCHEMA, ServiceLabel::SCHEMA] {
        drop_table(pool, t.table).await;
    }
    fresh_table::<Service>(pool).await;
    fresh_table::<Method>(pool).await;
    fresh_table::<Label>(pool).await;
    fresh_table::<ServiceMethod>(pool).await;
    fresh_table::<ServiceLabel>(pool).await;
    seed(pool).await;
}

/// Methods 1–3 fit, 4 is hidden, 5 inactive, 6 soft-deleted, 7–60 fit.
async fn seed(pool: &Pool) {
    for id in 1..=60 {
        Method {
            id: Auto::Unset,
            name: if id == 4 {
                "secret".into()
            } else {
                format!("m{id}")
            },
            active: id != 5,
            deleted_at: (id == 6).then(chrono::Utc::now),
        }
        .insert(pool)
        .await
        .expect("method");
    }
    for code in ["blue", "red"] {
        let label = Label { code: code.into() };
        label.insert(pool).await.expect("label");
    }
}

fn active(
    _: &std::collections::HashMap<String, String>,
    _: &'static ModelSchema,
) -> Vec<WhereExpr> {
    let on = SqlValue::Bool(true);
    vec![WhereExpr::Predicate(Filter::new("active", Op::Eq, on))]
}

fn services() -> ViewSet {
    ViewSet::for_model(Service::SCHEMA, &["id", "name"])
        .allow_anonymous()
        .ordering(&[("id", false)])
        .serializer::<ServiceSer>()
        .related_filter("methods", active)
}

async fn send(app: &axum::Router, line: &str, org: Option<&str>, body: Value) -> (u16, Value) {
    let (method, uri) = line.split_once(' ').unwrap();
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(org) = org {
        req = req.header("x-org", org);
    }
    let body = if body.is_null() {
        Body::empty()
    } else {
        Body::from(body.to_string())
    };
    let resp = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
    let status = resp.status().as_u16();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// `(link row id, method id)` of a service, as stored.
async fn stored(pool: &Pool, service: i64) -> Vec<(i64, i64)> {
    let mut links: Vec<_> = ServiceMethod::objects()
        .fetch(pool)
        .await
        .expect("links")
        .into_iter()
        .filter(|l| l.service_id == service)
        .map(|l| (*l.id.get().unwrap(), l.method_id))
        .collect();
    links.sort_unstable_by_key(|l| l.1);
    links
}

async fn methods_of(pool: &Pool, service: i64) -> Vec<i64> {
    stored(pool, service).await.iter().map(|l| l.1).collect()
}

async fn link(pool: &Pool, service: i64, method: i64) {
    let mut l = ServiceMethod {
        id: Auto::Unset,
        service_id: service,
        method_id: method,
        linked_at: Auto::Unset,
    };
    l.insert(pool).await.expect("link");
}

/// A create stores the keys once each, and every answer shows them sorted.
async fn a_create_stores_and_shows_links(pool: &Pool) {
    let app = services().router("/services", pool.clone());
    let body = json!({"name": "a", "methods": [2, 1, 2]});
    let (status, v) = send(&app, "POST /services", None, body).await;
    assert_eq!((status, &v["methods"]), (201, &json!([1, 2])), "{v}");
    let (status, v) = send(&app, "POST /services", None, json!({"name": "b"})).await;
    assert_eq!((status, &v["methods"]), (201, &json!([])), "{v}");
    let bulk = json!([{"name": "c", "methods": [3]}, {"name": "d", "methods": [1, 3]}]);
    let (status, v) = send(&app, "POST /services", None, bulk).await;
    assert_eq!(status, 201, "{v}");
    assert_eq!(
        (&v[0]["methods"], &v[1]["methods"]),
        (&json!([3]), &json!([1, 3]))
    );
    let (_, v) = send(&app, "GET /services", None, Value::Null).await;
    let shown: Vec<_> = v["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| &r["methods"])
        .collect();
    assert_eq!(
        shown,
        [&json!([1, 2]), &json!([]), &json!([3]), &json!([1, 3])]
    );
    assert_eq!(methods_of(pool, 4).await, [1, 3]);
}

/// Missing, hidden, soft-deleted and filtered targets answer one way, and
/// nothing is stored.
async fn a_target_out_of_reach_is_a_422(pool: &Pool) {
    let app = services().router("/services", pool.clone());
    let (_, v) = send(
        &app,
        "POST /services",
        None,
        json!({"name": "a", "methods": [1]}),
    )
    .await;
    let id = v["id"].as_i64().unwrap();
    for bad in [999, 4, 5, 6] {
        let expected = json!({"methods": [format!("no such object: {bad}")]});
        let body = json!({"name": "x", "methods": [1, bad]});
        let (status, v) = send(&app, "POST /services", None, body.clone()).await;
        assert_eq!((status, &v["details"]), (422, &expected), "{v}");
        let (status, v) = send(&app, &format!("PATCH /services/{id}"), None, body).await;
        assert_eq!((status, &v["details"]), (422, &expected), "{v}");
    }
    let bulk = json!([{"name": "x", "methods": [1]}, {"name": "y", "methods": [4]}]);
    let (status, v) = send(&app, "POST /services", None, bulk).await;
    assert_eq!(status, 422);
    assert_eq!(v["message"], "bulk entry 1: invalid input", "{v}");
    let rows = Service::objects().fetch(pool).await.unwrap();
    assert_eq!((rows.len(), rows[0].name.as_str()), (1, "a"));
    assert_eq!(methods_of(pool, id).await, [1]);
}

/// An update stores the difference; without the key it changes no link.
async fn an_update_stores_the_difference(pool: &Pool) {
    let app = services().router("/services", pool.clone());
    let one = |body: Value| send(&app, "PATCH /services/1", None, body);
    send(
        &app,
        "POST /services",
        None,
        json!({"name": "a", "methods": [1, 2]}),
    )
    .await;
    let before = stored(pool, 1).await;
    let changed = |pool: Pool| async move {
        Service::objects().fetch(&pool).await.unwrap()[0]
            .changed_at
            .clone()
    };
    let at = changed(pool.clone()).await;
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;

    // Only links: still a write, and a kept link keeps its row.
    let (status, v) = one(json!({"methods": [2, 3]})).await;
    assert_eq!((status, &v["methods"]), (200, &json!([2, 3])), "{v}");
    let after = stored(pool, 1).await;
    assert_eq!(after[0], before[1], "link 2 keeps its row");
    assert_eq!(after.iter().map(|l| l.1).collect::<Vec<_>>(), [2, 3]);
    assert_ne!(
        changed(pool.clone()).await.get(),
        at.get(),
        "the row was written"
    );

    let (status, v) = one(json!({"name": "b"})).await;
    assert_eq!((status, &v["methods"]), (200, &json!([2, 3])), "{v}");
    let (status, v) = send(&app, "PUT /services/1", None, json!({"name": "c"})).await;
    assert_eq!((status, &v["methods"]), (200, &json!([2, 3])), "{v}");
    let (status, v) = one(json!({"methods": []})).await;
    assert_eq!((status, &v["methods"]), (200, &json!([])), "{v}");
    assert!(stored(pool, 1).await.is_empty());
    let (status, _) = send(&app, "PATCH /services/9", None, json!({"methods": [1]})).await;
    assert_eq!(status, 404);
}

/// Links to rows the caller cannot see stay, and are never told.
async fn a_hidden_link_stays_and_is_not_told(pool: &Pool) {
    let app = services().router("/services", pool.clone());
    send(
        &app,
        "POST /services",
        None,
        json!({"name": "a", "methods": [1]}),
    )
    .await;
    // 4 is hidden, 6 soft-deleted; 5 is only closed to new links.
    for hidden in [4, 5, 6] {
        link(pool, 1, hidden).await;
    }
    let (_, v) = send(&app, "GET /services/1", None, Value::Null).await;
    assert_eq!(v["methods"], json!([1, 5]), "{v}");
    // Sending back the list one was shown changes nothing.
    let (status, v) = send(&app, "PATCH /services/1", None, json!({"methods": [1, 5]})).await;
    assert_eq!((status, &v["methods"]), (200, &json!([1, 5])), "{v}");
    assert_eq!(methods_of(pool, 1).await, [1, 4, 5, 6]);
    let (status, v) = send(&app, "PATCH /services/1", None, json!({"methods": [2]})).await;
    assert_eq!((status, &v["methods"]), (200, &json!([2])), "{v}");
    assert_eq!(methods_of(pool, 1).await, [2, 4, 6]);
}

/// A stored but hidden key answers as a missing one.
async fn a_hidden_key_sent_back_is_a_missing_one(pool: &Pool) {
    let app = services().router("/services", pool.clone());
    send(
        &app,
        "POST /services",
        None,
        json!({"name": "a", "methods": [2]}),
    )
    .await;
    link(pool, 1, 4).await;
    let (status, v) = send(&app, "PATCH /services/1", None, json!({"methods": [2, 4]})).await;
    assert_eq!(status, 422, "{v}");
    assert_eq!(v["details"], json!({"methods": ["no such object: 4"]}));
}

/// A list that holds no keys is a `422`, also past 1,000.
async fn a_bad_list_is_a_422(pool: &Pool) {
    let app = services().router("/services", pool.clone());
    let many: Vec<i64> = (1..=1001).collect();
    for (bad, why) in [
        (json!(1), "expected a list of keys"),
        (json!(null), "expected a list of keys"),
        (json!(["1"]), "`\"1\"` is not a key"),
        (json!([1.5]), "`1.5` is not a key"),
        (json!(many), "at most 1000 keys"),
    ] {
        let body = json!({"name": "a", "methods": bad});
        let (status, v) = send(&app, "POST /services", None, body).await;
        assert_eq!(
            (status, &v["details"]),
            (422, &json!({"methods": [why]})),
            "{v}"
        );
    }
    // Duplicates count once.
    let body = json!({"name": "a", "methods": vec![1; 1500]});
    assert_eq!(send(&app, "POST /services", None, body).await.0, 201);
}

/// `requires_perm` guards the key both ways, and `strict_bodies` knows it.
async fn the_codename_and_strict_bodies_cover_the_key(pool: &Pool) {
    let anon = services()
        .strict_bodies(true)
        .router("/services", pool.clone());
    let body = json!({"name": "a", "methods": [1]});
    let (status, v) = send(&anon, "POST /services", None, body).await;
    assert_eq!(status, 201, "{v}");
    assert!(v.get("tags").is_none(), "{v}");
    let (status, _) = send(&anon, "PATCH /services/1", None, json!({"tags": ["red"]})).await;
    assert_eq!(status, 403);
    let (status, _) = send(&anon, "PATCH /services/1", None, json!({"labels": ["red"]})).await;
    assert_eq!(status, 400, "the relation's own name is not the key");

    let root = AuthenticatedUser::new(UserId::new(1), "root").superuser(true);
    let app = anon.layer(axum::Extension(root));
    let (status, v) = send(&app, "PATCH /services/1", None, json!({"tags": ["red"]})).await;
    assert_eq!((status, &v["tags"]), (200, &json!(["red"])), "{v}");
    let (status, v) = send(&app, "PATCH /services/1", None, json!({"tags": ["RED"]})).await;
    assert_eq!(status, 422, "keys compare exactly on every database: {v}");
}

static SEEN: Mutex<Vec<Option<Vec<i64>>>> = Mutex::new(Vec::new());

/// Keeps what `links` showed; the name `fail` stops the write at the end.
struct Watch;

impl WriteHooks for Watch {
    type Model = Service;

    async fn before_save(&self, ctx: &mut WriteCtx<'_, Service>) -> Result<(), HookError> {
        let keys = ctx.links("methods").map(|keys| {
            let id = |k: &SqlValue| k.to_display_string().parse().unwrap();
            keys.iter().map(id).collect()
        });
        SEEN.lock().unwrap().push(keys);
        Ok(())
    }

    async fn after_save(&self, ctx: &mut WriteCtx<'_, Service>) -> Result<(), HookError> {
        match ctx.get(Service::name)?.as_deref() {
            Some("fail") => Err(ApiError::conflict("no").into()),
            _ => Ok(()),
        }
    }
}

/// Hooks see the new set, and a hook that fails undoes row and links.
async fn hooks_see_the_links_and_can_undo_them(pool: &Pool) {
    let app = services()
        .write_hooks(Watch)
        .router("/services", pool.clone());
    SEEN.lock().unwrap().clear();
    send(
        &app,
        "POST /services",
        None,
        json!({"name": "a", "methods": [2, 1]}),
    )
    .await;
    send(&app, "PATCH /services/1", None, json!({"name": "b"})).await;
    let body = json!({"name": "fail", "methods": [3]});
    assert_eq!(
        send(&app, "PATCH /services/1", None, body.clone()).await.0,
        409
    );
    assert_eq!(send(&app, "POST /services", None, body).await.0, 409);
    // Refused before app code runs.
    assert_eq!(
        send(&app, "PATCH /services/1", None, json!({"methods": [4]}))
            .await
            .0,
        422
    );
    let seen = SEEN.lock().unwrap().clone();
    assert_eq!(seen, [Some(vec![2, 1]), None, Some(vec![3]), Some(vec![3])]);
    assert_eq!(methods_of(pool, 1).await, [1, 2]);
    assert_eq!(ServiceMethod::objects().count(pool).await.unwrap(), 2);
}

/// The row's audit entry names the changed links, also when only they changed.
async fn the_audit_entry_holds_the_links(pool: &Pool) {
    let app = services().router("/services", pool.clone());
    // The log outlives the scenarios before this one.
    let old = rustango::orm::audit::fetch_for_entity(pool, Service::SCHEMA.table, "1");
    let old = old.await.expect("audit").len();
    send(
        &app,
        "POST /services",
        None,
        json!({"name": "a", "methods": [1, 2]}),
    )
    .await;
    send(&app, "PATCH /services/1", None, json!({"methods": [2, 3]})).await;
    send(
        &app,
        "PATCH /services/1",
        None,
        json!({"name": "b", "methods": [2, 3]}),
    )
    .await;
    let mut log = rustango::orm::audit::fetch_for_entity(pool, Service::SCHEMA.table, "1")
        .await
        .expect("audit");
    log.sort_by_key(|e| e.id);
    let log = &log[old..];
    let links: Vec<_> = log
        .iter()
        .map(|e| e.changes.get("methods").cloned())
        .collect();
    assert_eq!(
        links,
        [
            Some(json!({"added": [1, 2], "removed": []})),
            Some(json!({"added": [3], "removed": [1]})),
            None,
        ],
        "{log:?}"
    );
}

/// The signal comes once per changed row, after the outermost commit.
#[cfg(feature = "signals")]
async fn the_signal_waits_for_the_outer_commit(pool: &Pool) {
    use rustango::orm::signals::m2m::{connect_m2m_changed, disconnect_m2m_changed};
    let got: Arc<Mutex<Vec<String>>> = Arc::default();
    let sink = Arc::clone(&got);
    let id = connect_m2m_changed(move |c| {
        let sink = Arc::clone(&sink);
        async move {
            if c.through == ServiceMethod::SCHEMA.table {
                let keys = |k: &[SqlValue]| -> Vec<String> {
                    k.iter().map(SqlValue::to_display_string).collect()
                };
                let line = format!("+{:?} -{:?}", keys(&c.added), keys(&c.removed));
                sink.lock().unwrap().push(line);
            }
        }
    });
    let app = services().router("/services", pool.clone());
    send(
        &app,
        "POST /services",
        None,
        json!({"name": "a", "methods": [1]}),
    )
    .await;
    send(&app, "PATCH /services/1", None, json!({"methods": [1]})).await;
    let made = std::mem::take(&mut *got.lock().unwrap());
    let (inner, seen) = (app.clone(), Arc::clone(&got));
    let inside = rustango::sql::atomic(pool, move |_| {
        Box::pin(async move {
            send(&inner, "PATCH /services/1", None, json!({"methods": [2]})).await;
            Ok::<_, rustango::sql::ExecError>(seen.lock().unwrap().len())
        })
    })
    .await
    .expect("block");
    let after = got.lock().unwrap().clone();
    disconnect_m2m_changed(id);
    assert_eq!(made, ["+[\"1\"] -[]"]);
    assert_eq!(inside, 0, "not before the outer commit");
    assert_eq!(after, ["+[\"2\"] -[\"1\"]"]);
}

/// The queries one request ran; its counter sees the write's transaction.
async fn queries(app: &axum::Router, line: &str, body: Value) -> usize {
    let (app, line) = (app.clone(), line.to_owned());
    QueryCounter::scope(async move {
        let (status, v) = send(&app, &line, None, body).await;
        assert!(status < 300, "{status} {v}");
        QueryCounter::current()
    })
    .await
}

/// The number of keys, or of rows on a page, adds no query.
async fn queries_do_not_grow_with_the_keys(pool: &Pool) {
    let app = services().router("/services", pool.clone());
    let few = json!({"name": "a", "methods": [1, 2]});
    let lots = json!({"name": "a", "methods": (7..=60).collect::<Vec<i64>>()});
    let create = queries(&app, "POST /services", few.clone()).await;
    let page = queries(&app, "GET /services", Value::Null).await;
    assert!(create > 3, "{create}");
    assert_eq!(create, queries(&app, "POST /services", lots.clone()).await);
    assert_eq!(page, queries(&app, "GET /services", Value::Null).await);
    let shrink = queries(&app, "PATCH /services/2", few.clone()).await;
    assert_eq!(shrink, queries(&app, "PATCH /services/2", lots).await);
    let row = |n: i64| json!({"name": n.to_string(), "methods": [1, n]});
    let two = queries(&app, "POST /services", json!([row(2), row(3)])).await;
    let four = queries(
        &app,
        "POST /services",
        json!([row(2), row(3), row(7), row(8)]),
    )
    .await;
    // Per row: its INSERT, and its audit entry's re-read and INSERT.
    assert!(four - two <= 2 * 3, "{two} then {four}");
}

/// Two writers of one row: one set wins whole.
async fn two_writers_do_not_mix_their_sets(pool: &Pool) {
    let app = services().router("/services", pool.clone());
    send(
        &app,
        "POST /services",
        None,
        json!({"name": "a", "methods": [1]}),
    )
    .await;
    for _ in 0..8 {
        let (a, b) = tokio::join!(
            send(&app, "PATCH /services/1", None, json!({"methods": [2, 3]})),
            send(&app, "PATCH /services/1", None, json!({"methods": [7, 8]})),
        );
        assert_eq!((a.0, b.0), (200, 200), "{} {}", a.1, b.1);
        let now = methods_of(pool, 1).await;
        assert!(now == [2, 3] || now == [7, 8], "{now:?}");
    }
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        a_create_stores_and_shows_links,
        a_target_out_of_reach_is_a_422,
        an_update_stores_the_difference,
        a_hidden_link_stays_and_is_not_told,
        a_hidden_key_sent_back_is_a_missing_one,
        a_bad_list_is_a_422,
        the_codename_and_strict_bodies_cover_the_key,
        hooks_see_the_links_and_can_undo_them,
        the_audit_entry_holds_the_links,
        the_signal_waits_for_the_outer_commit,
        queries_do_not_grow_with_the_keys,
        two_writers_do_not_mix_their_sets,
    ],
}

/// A key only the other tenant has is a missing one.
async fn links_stay_inside_the_tenant<DB: rustango::tenancy::TenantDb>(tt: &TwoTenants<DB>) {
    use rustango::tenancy::{session::SessionSecret, ChainResolver, HeaderResolver};
    tt.create_tables(&[
        Service::SCHEMA,
        Method::SCHEMA,
        Label::SCHEMA,
        ServiceMethod::SCHEMA,
        ServiceLabel::SCHEMA,
    ])
    .await
    .expect("tables");
    seed(&tt.pool(Side::A).await.expect("pool")).await;
    let b = tt.pool(Side::B).await.expect("pool");
    let mut only = Method {
        id: Auto::Unset,
        name: "b's".into(),
        active: true,
        deleted_at: None,
    };
    only.insert(&b).await.expect("method");
    let ctx = Arc::new(rustango::tenancy::extractors::TenantContext::new(
        Arc::clone(tt.pools()),
        ChainResolver::new().push(HeaderResolver::default()),
        SessionSecret::from_bytes(vec![3; 32]),
        SessionSecret::from_bytes(vec![4; 32]),
    ));
    let app = services()
        .tenant_router("/services")
        .layer(axum::Extension(ctx));
    let (in_a, in_b) = (Some(tt.slug(Side::A)), Some(tt.slug(Side::B)));
    let body = json!({"name": "a", "methods": [1, 2]});
    let (status, v) = send(&app, "POST /services", in_a, body.clone()).await;
    assert_eq!((status, &v["methods"]), (201, &json!([1, 2])), "{v}");
    let (status, v) = send(&app, "POST /services", in_b, body).await;
    assert_eq!(
        v["details"],
        json!({"methods": ["no such object: 2"]}),
        "{status} {v}"
    );
    let body = json!({"name": "b", "methods": [1]});
    let (status, v) = send(&app, "POST /services", in_b, body).await;
    assert_eq!((status, &v["methods"]), (201, &json!([1])), "{v}");
    let (_, v) = send(&app, "GET /services/1", in_a, Value::Null).await;
    assert_eq!(
        (&v["name"], &v["methods"]),
        (&json!("a"), &json!([1, 2])),
        "{v}"
    );
}

rustango::two_tenants_test! {
    scenarios: [links_stay_inside_the_tenant],
}

/// Relations a list of keys may not write.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "vwl_odd",
    app = "vs_writable_links_tri",
    m2m(
        name = "codes",
        to = "rustango_permissions",
        through = "vwl_odd_code",
        src = "odd_id",
        dst = "code_id"
    ),
    m2m(
        name = "roles",
        to = "vwl_label",
        through = "rustango_user_roles",
        src = "user_id",
        dst = "role_id",
        auto_create = false
    ),
    m2m(
        name = "ranked",
        to = "vwl_method",
        through = "vwl_ranked",
        src = "odd_id",
        dst = "method_id",
        auto_create = false
    ),
    m2m(
        name = "labels",
        to = "vwl_label",
        through = "vwl_odd_label",
        src = "odd_id",
        dst = "label_id"
    ),
    m2m(
        name = "trashed",
        to = "vwl_method",
        through = "vwl_trashed",
        src = "odd_id",
        dst = "method_id",
        auto_create = false
    )
)]
pub struct Odd {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "vwl_ranked", app = "vs_writable_links_tri")]
pub struct Ranked {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "vwl_odd", on = "id", on_delete = "cascade")]
    pub odd_id: i64,
    #[rustango(fk = "vwl_method", on = "id", on_delete = "cascade")]
    pub method_id: i64,
    pub rank: i64,
}

/// A link table whose rows a soft delete hides from the link reads.
#[derive(Model, Debug, Clone)]
#[rustango(table = "vwl_trashed", app = "vs_writable_links_tri")]
pub struct Trashed {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "vwl_odd", on = "id", on_delete = "cascade")]
    pub odd_id: i64,
    #[rustango(fk = "vwl_method", on = "id", on_delete = "cascade")]
    pub method_id: i64,
    #[rustango(soft_delete)]
    pub deleted_at: Option<chrono::DateTime<chrono::Utc>>,
}

macro_rules! odd {
    ($ser:ident, $relation:literal) => {
        #[derive(Serializer, Debug, Clone, Default)]
        #[serializer(model = Odd)]
        pub struct $ser {
            #[serializer(many(writable), source = $relation)]
            pub keys: Vec<i64>,
        }
    };
}
odd!(ToCredentials, "codes");
odd!(ThroughGrants, "roles");
odd!(ThroughRanked, "ranked");
odd!(WrongType, "labels");
odd!(NoSuchRelation, "friends");
odd!(ThroughTrashed, "trashed");

/// Each wrong setup stops the mount, with the reason in the message.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn wrong_setups_do_not_mount() {
    let pool = Pool::connect("sqlite::memory:").await.unwrap();
    let mut open = Vec::new();
    let odd = || ViewSet::for_model(Odd::SCHEMA, &["id"]).allow_anonymous();
    for (vs, why) in [
        (
            odd().serializer::<ToCredentials>(),
            "a generic view cannot serve it",
        ),
        (
            odd().serializer::<ThroughGrants>(),
            "holds grants or credentials",
        ),
        (odd().serializer::<ThroughRanked>(), "needs [\"rank\"]"),
        (odd().serializer::<WrongType>(), "its keys are I64"),
        (
            odd().serializer::<NoSuchRelation>(),
            "no m2m relation `friends`",
        ),
        (
            odd().serializer::<ThroughTrashed>(),
            "soft delete or global scopes",
        ),
    ] {
        let pool = pool.clone();
        let mount = std::panic::AssertUnwindSafe(|| vs.router("/x", pool));
        let msg = match std::panic::catch_unwind(mount) {
            Ok(_) => String::new(),
            Err(p) => p.downcast_ref::<String>().cloned().unwrap_or_default(),
        };
        if !msg.contains(why) {
            open.push(format!("wanted {why:?}, got {msg:?}"));
        }
    }
    assert!(open.is_empty(), "{open:#?}");
}

#[cfg(feature = "openapi")]
#[test]
fn the_openapi_body_takes_a_list_of_keys() {
    let paths = services().openapi_paths("/services", "Service");
    let doc: Vec<Value> = paths
        .into_iter()
        .map(|(_, item)| serde_json::to_value(item).unwrap())
        .collect();
    let body = doc
        .iter()
        .find_map(|item| item.pointer("/post/requestBody"))
        .expect("a create body")
        .to_string();
    assert!(
        body.contains("\"methods\":{") && body.contains("\"tags\":{"),
        "{body}"
    );
    assert!(body.contains("\"type\":\"array\""), "{body}");
}
