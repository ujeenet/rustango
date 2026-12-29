//! A plain ViewSet, route by route: the exact bytes it answers and what it
//! costs. The opt-in ViewSet features must leave every line of this alone.

#![cfg(all(feature = "admin", feature = "tenancy", feature = "serializer"))]

use axum::body::Body;
use axum::http::{header, Request};
use rustango::api::viewset::ViewSet;
use rustango::core::{InsertQuery, Model as _, SqlValue};
use rustango::sql::{Auto, Pool};
use rustango::testkit::assertions::QueryCounter;
use rustango::testkit::two_tenants::{Side, TwoTenants};
use rustango::{tri_dialect_test, Model, Serializer};
use tower::ServiceExt as _;

#[derive(Model, Debug, Clone)]
#[rustango(table = "vs_pin_item")]
#[rustango(app = "vs_plain_pinned_tri")]
pub struct Item {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_length = 20)]
    pub name: String,
    pub qty: i64,
}

/// The same table's twin with an audit trail, whose create needs a transaction.
#[derive(Model, Debug, Clone)]
#[rustango(table = "vs_pin_audited", audit(track = "name"))]
#[rustango(app = "vs_plain_pinned_tri")]
pub struct Audited {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 20)]
    pub name: String,
}

#[derive(Serializer, serde::Deserialize, Default)]
#[serializer(model = Item)]
struct ItemOut {
    pub id: i64,
    pub name: String,
    #[serializer(source = "qty")]
    pub amount: i64,
}

async fn setup(pool: &Pool) {
    rustango::testkit::matrix::fresh_table::<Item>(pool).await;
    rustango::testkit::matrix::fresh_table::<Audited>(pool).await;
    rustango::orm::audit::ensure_table(pool)
        .await
        .expect("audit table");
}

/// What one request answered and cost.
#[derive(Debug, PartialEq)]
struct Seen {
    status: u16,
    body: String,
    location: Option<String>,
    queries: usize,
    transactions: usize,
}

async fn send(app: &axum::Router, org: Option<&str>, line: &str, body: &str) -> Seen {
    let (method, uri) = line.split_once(' ').expect("`METHOD /uri`");
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(org) = org {
        req = req.header("x-org", org);
    }
    let req = req.body(Body::from(body.to_owned())).unwrap();
    QueryCounter::scope(async {
        let resp = app.clone().oneshot(req).await.unwrap();
        let status = resp.status().as_u16();
        let location = resp
            .headers()
            .get(header::LOCATION)
            .map(|v| v.to_str().unwrap().to_owned());
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        Seen {
            status,
            body: String::from_utf8(bytes.to_vec()).unwrap(),
            location,
            queries: QueryCounter::current(),
            transactions: QueryCounter::transactions(),
        }
    })
    .await
}

const NOT_FOUND: &str = r#"{"error":"not_found","message":"not found","status":404}"#;

/// Every route in order: `(request, body, status, answer, Location, queries,
/// transactions)`. `amount` is `qty`'s key in the answers.
type Line = (
    &'static str,
    &'static str,
    u16,
    String,
    Option<&'static str>,
    usize,
    usize,
);

/// `read_back` is 1 where a write returns no row, so its answer is read back.
fn script(qty: &str, read_back: usize) -> Vec<Line> {
    let row = |id: i64, name: &str, n: i64| {
        // serde_json sorts keys.
        let mut kv = [
            ("id", id.to_string()),
            ("name", format!("\"{name}\"")),
            (qty, n.to_string()),
        ];
        kv.sort();
        let kv: Vec<String> = kv.iter().map(|(k, v)| format!("\"{k}\":{v}")).collect();
        format!("{{{}}}", kv.join(","))
    };
    let body = |json: &'static str, other: &'static str| if qty == "qty" { json } else { other };
    vec![
        (
            "POST /items",
            body(
                r#"{"id":1,"name":"a","qty":5}"#,
                r#"{"id":1,"name":"a","amount":5}"#,
            ),
            201,
            row(1, "a", 5),
            Some("/items/1"),
            1 + read_back,
            0,
        ),
        (
            "POST /items",
            body(
                r#"[{"id":2,"name":"b","qty":6},{"id":3,"name":"c","qty":7}]"#,
                r#"[{"id":2,"name":"b","amount":6},{"id":3,"name":"c","amount":7}]"#,
            ),
            201,
            format!("[{},{}]", row(2, "b", 6), row(3, "c", 7)),
            None,
            3,
            1,
        ),
        (
            "GET /items",
            "",
            200,
            format!(
                r#"{{"count":3,"last_page":1,"page":1,"page_size":20,"results":[{},{},{}]}}"#,
                row(1, "a", 5),
                row(2, "b", 6),
                row(3, "c", 7)
            ),
            None,
            // The last page shows the count.
            1,
            0,
        ),
        ("GET /items/2", "", 200, row(2, "b", 6), None, 1, 0),
        (
            "PUT /items/2",
            body(r#"{"name":"bb","qty":8}"#, r#"{"name":"bb","amount":8}"#),
            200,
            row(2, "bb", 8),
            None,
            2 + read_back,
            1,
        ),
        // A serializer's PATCH checks the merge on the locked row.
        (
            "PATCH /items/2",
            r#"{"name":"b3"}"#,
            200,
            row(2, "b3", 8),
            None,
            2 + read_back,
            1,
        ),
        // Refused writes; the lines after them give their rollbacks time to run.
        (
            "PATCH /items/2",
            "{}",
            400,
            r#"{"error":"bad_request","message":"no fields to update","status":400}"#.into(),
            None,
            1,
            1,
        ),
        (
            "PUT /items/9",
            body(r#"{"name":"x","qty":1}"#, r#"{"name":"x","amount":1}"#),
            404,
            NOT_FOUND.into(),
            None,
            1,
            1,
        ),
        ("DELETE /items/9", "", 404, NOT_FOUND.into(), None, 1, 1),
        ("GET /items/9", "", 404, NOT_FOUND.into(), None, 1, 0),
        ("DELETE /items/3", "", 204, String::new(), None, 2, 1),
        ("GET /items/2", "", 200, row(2, "b3", 8), None, 1, 0),
    ]
}

async fn run_script(app: &axum::Router, org: Option<&str>, qty: &str, returns: bool) {
    let script = script(qty, usize::from(!returns));
    for (line, body, status, answer, location, queries, transactions) in script {
        let want = Seen {
            status,
            body: answer,
            location: location.map(str::to_owned),
            queries,
            transactions,
        };
        assert_eq!(send(app, org, line, body).await, want, "{line} {body}");
    }
}

fn plain() -> ViewSet {
    ViewSet::for_model(Item::SCHEMA, &["id", "name", "qty"]).allow_anonymous()
}

async fn a_plain_viewset_answers_and_costs_the_same(pool: &Pool) {
    let returns = pool.dialect().supports_returning();
    run_script(
        &plain().router("/items", pool.clone()),
        None,
        "qty",
        returns,
    )
    .await;
}

async fn one_serializer_answers_and_costs_the_same(pool: &Pool) {
    let app = plain()
        .serializer::<ItemOut>()
        .router("/items", pool.clone());
    run_script(&app, None, "amount", pool.dialect().supports_returning()).await;
}

/// The counter sees the statements inside a transaction, and the
/// transaction itself: without this the counts above could hide one.
async fn the_counter_sees_transactions(pool: &Pool) {
    let insert = |id: i64| {
        InsertQuery::new(
            Item::SCHEMA,
            vec!["id", "name", "qty"],
            vec![SqlValue::I64(id), SqlValue::from("t"), SqlValue::I64(1)],
        )
    };
    let count = QueryCounter::scope(async {
        let mut tx = rustango::sql::transaction_pool(pool).await.unwrap();
        rustango::sql::insert_tx(&insert(70), &mut tx)
            .await
            .unwrap();
        rustango::sql::insert_tx(&insert(71), &mut tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        (QueryCounter::current(), QueryCounter::transactions())
    })
    .await;
    assert_eq!(count, (2, 1));

    // An audited create is the plain one plus a transaction.
    let audited = ViewSet::for_model(Audited::SCHEMA, &["id", "name"])
        .allow_anonymous()
        .router("/items", pool.clone());
    let seen = send(&audited, None, "POST /items", r#"{"name":"a"}"#).await;
    assert_eq!((seen.status, seen.transactions), (201, 1), "{seen:?}");
    // INSERT and entry; without RETURNING the entry and the answer each read back.
    let returns = pool.dialect().supports_returning();
    assert_eq!(seen.queries, if returns { 2 } else { 4 }, "{seen:?}");

    let nested = QueryCounter::scope(async {
        QueryCounter::scope(async {
            let tx = rustango::sql::transaction_pool(pool).await.unwrap();
            tx.rollback().await.unwrap();
        })
        .await;
        QueryCounter::transactions()
    })
    .await;
    assert_eq!(nested, 1, "an outer scope counts the inner one's");
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        a_plain_viewset_answers_and_costs_the_same,
        one_serializer_answers_and_costs_the_same,
        the_counter_sees_transactions,
    ],
}

/// The same script per tenant. The tenant lookup is warm by then.
async fn a_tenant_router_answers_and_costs_the_same<DB: rustango::tenancy::TenantDb>(
    tt: &TwoTenants<DB>,
) {
    use rustango::tenancy::{session::SessionSecret, ChainResolver, HeaderResolver};
    tt.create_tables(&[Item::SCHEMA]).await.expect("tables");
    let ctx = std::sync::Arc::new(rustango::tenancy::extractors::TenantContext::new(
        std::sync::Arc::clone(tt.pools()),
        ChainResolver::new().push(HeaderResolver::default()),
        SessionSecret::from_bytes(vec![3; 32]),
        SessionSecret::from_bytes(vec![4; 32]),
    ));
    let app = plain().tenant_router("/items").layer(axum::Extension(ctx));
    let returns = tt.registry().dialect().supports_returning();
    for side in [Side::A, Side::B] {
        send(&app, Some(tt.slug(side)), "GET /items", "").await;
    }
    for side in [Side::A, Side::B] {
        run_script(&app, Some(tt.slug(side)), "qty", returns).await;
    }
}

rustango::two_tenants_test! {
    scenarios: [a_tenant_router_answers_and_costs_the_same],
}
