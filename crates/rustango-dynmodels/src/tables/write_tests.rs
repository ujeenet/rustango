//! What a refused write says, in code and over REST, on every backend and in
//! both tenant modes.

use axum::body::{to_bytes, Body};
use axum::http::Request;
use axum::response::IntoResponse as _;
use axum::Router;
use rustango::auth::{AuthenticatedUser, UserId};
use rustango::core::SqlValue;
use rustango::http::api_errors::ApiError;
use rustango::sql;
use rustango::testkit::matrix::live_lock;
use serde_json::{json, Map, Value};

use super::tests::{col, id, model, places, raw, refused, row, table, text, Place};
use super::*;
use crate::{
    DynCheck, DynCondition, DynModel, DynModelError, DynRouter, DynRow, DynSpecs, DynType,
    ReflectOptions,
};

fn rule(name: &str, text: &str) -> DynCheck {
    DynCheck::new(id(name), DynCondition::parse(text).unwrap())
}

/// Goods with every kind of rule.
async fn goods(p: &Place) -> DynModel {
    let e = &p.editor;
    e.create(&table("ud_shops", vec![]), "").await.unwrap();
    let mut spec = table(
        "ud_goods",
        vec![
            text("code", 8).unique(),
            text("state", 8).choices(vec!["new".to_owned(), "sold".to_owned()]),
            col("price", DynType::Decimal).decimal(6, 2),
            col("qty", DynType::I32),
            col("shop", DynType::I64)
                .nullable()
                .references(id("ud_shops"), DynOnDelete::Restrict),
        ],
    );
    spec.checks = vec![
        rule("ud_goods_qty", "qty >= 0"),
        rule("ud_goods_worth", "price * qty <= 5000"),
    ];
    let made = e.create(&spec, "").await;
    made.unwrap_or_else(|x| panic!("{}: {x}", p.label));
    model(e, "ud_goods").await
}

fn good(code: &str) -> Map<String, Value> {
    row(json!({"code": code, "state": "new", "price": "1.50", "qty": 1}))
}

fn with(mut row: Map<String, Value>, column: &str, value: Value) -> Map<String, Value> {
    row.insert(column.to_owned(), value);
    row
}

/// What each kind of refusal is: `(column, value, status, field in details)`.
fn wrongs() -> [(&'static str, Value, u16, bool); 7] {
    [
        ("state", json!("lost"), 422, true),
        ("code", json!("much too long"), 422, true),
        ("price", json!("1.555"), 422, true),
        ("qty", json!(-5), 422, true),
        ("price", json!("5000.01"), 400, false),
        ("code", json!("there"), 409, false),
        ("shop", json!(77), 400, false),
    ]
}

/// Whatever is wrong with one row of many, its number is told and nothing is
/// written.
#[tokio::test]
async fn the_wrong_row_of_many_has_its_number() {
    let _g = live_lock().lock().await;
    for p in places("the_wrong_row_of_many_has_its_number").await {
        let (at, pool) = (p.label, p.editor.pool());
        let goods = goods(&p).await;
        goods.insert(&good("there"), pool).await.unwrap();
        let mut rows: Vec<_> = (0..300).map(|n| good(&format!("g{n}"))).collect();
        // Another list of columns, so there are three statements.
        rows[100].insert("shop".to_owned(), Value::Null);
        for (column, value, ..) in wrongs() {
            let mut wrong = rows.clone();
            wrong[217].insert(column.to_owned(), value.clone());
            let said = refused!(goods.insert_many(&wrong, pool).await, Row, at);
            assert!(
                said.starts_with("row 218: "),
                "{at}: {column} {value}: {said}"
            );
            assert_eq!(goods.objects().count(pool).await.unwrap(), 1, "{at}");
            if (column, &value) == ("code", &json!("there")) {
                continue;
            }
            let said = refused!(goods.upsert_many(&wrong, &["code"], pool).await, Row, at);
            assert!(
                said.starts_with("row 218: "),
                "{at}: {column} {value}: {said}"
            );
            assert_eq!(goods.objects().count(pool).await.unwrap(), 1, "{at}");
        }
        // The second of two that are alike is the wrong one, and the first of two wrong ones.
        let mut twice = rows.clone();
        twice[299] = good("g5");
        twice[250] = good("g4");
        let said = refused!(goods.insert_many(&twice, pool).await, Row, at);
        assert!(said.starts_with("row 251: "), "{at}: {said}");
        assert_eq!(goods.insert_many(&rows, pool).await.unwrap(), 300, "{at}");
    }
}

async fn post(app: &Router, body: &Map<String, Value>) -> (u16, Value) {
    post_to(app, "/api/ud_goods", body).await
}

async fn post_to(app: &Router, to: &str, body: &Map<String, Value>) -> (u16, Value) {
    let req = Request::post(to).header("content-type", "application/json");
    let mut req = req.body(Body::from(json!(body).to_string())).unwrap();
    let root = AuthenticatedUser::new(UserId::new(1), "root").superuser(true);
    req.extensions_mut().insert(root);
    answer(tower::ServiceExt::oneshot(app.clone(), req).await.unwrap()).await
}

async fn answer(res: axum::response::Response) -> (u16, Value) {
    let status = res.status().as_u16();
    let body = to_bytes(res.into_body(), 1 << 20).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

/// A handler of the app that uses `?` answers as `DynRouter` does.
#[tokio::test]
async fn a_refused_value_is_no_server_error() {
    let _g = live_lock().lock().await;
    for p in places("a_refused_value_is_no_server_error").await {
        let (at, pool) = (p.label, p.editor.pool());
        let goods = goods(&p).await;
        goods.insert(&good("there"), pool).await.unwrap();
        let specs = DynSpecs::new::<DynTable>("ud_").unwrap();
        let app = DynRouter::new(specs).router("/api", pool.clone());
        for (column, value, status, field) in wrongs() {
            let wrong = with(good("x"), column, value.clone());
            let what = format!("{at}: {column} = {value}");
            let (s, rest) = post(&app, &wrong).await;
            assert_eq!(s, status, "{what}: {rest}");
            assert_eq!(
                rest["details"][column][0].is_string(),
                field,
                "{what}: {rest}"
            );
            for driver in [
                "constraint",
                "CHECK",
                "ud_goods_qty",
                "duplicate",
                "Duplicate",
            ] {
                assert!(!rest.to_string().contains(driver), "{what}: {rest}");
            }

            let e = goods.insert(&wrong, pool).await.unwrap_err();
            let own = answer(ApiError::from(e).into_response()).await;
            assert_eq!(own, (s, rest.clone()), "{what}");
            // One of many: the same with the number in the message.
            let many = goods.insert_many(&[good("y"), wrong], pool).await;
            let (s, many) = answer(ApiError::from(many.unwrap_err()).into_response()).await;
            assert_eq!(s, status, "{what}: {many}");
            assert_eq!(many["details"], rest["details"], "{what}");
            let said = many["message"].as_str().unwrap();
            assert!(said.starts_with("row 2: "), "{what}: {said}");
        }
        assert_eq!(goods.objects().count(pool).await.unwrap(), 1, "{at}");
        let (s, body) = post(&app, &good("fine")).await;
        assert_eq!(s, 201, "{at}: {body}");
        // An update too.
        let patch = row(json!({"qty": -1}));
        let e = goods.objects().update(&patch, pool).await.unwrap_err();
        let (s, body) = answer(ApiError::from(e).into_response()).await;
        assert_eq!(s, 422, "{at}: {body}");
        assert!(body["details"]["qty"][0].is_string(), "{at}: {body}");
    }
}

/// The database is away: 503, and nothing of its text.
#[tokio::test]
async fn an_outage_in_a_handler_is_a_503() {
    let away = rustango::sql::sqlx::Error::PoolClosed;
    let e = DynModelError::from(rustango::sql::ExecError::Driver(away));
    let res = ApiError::from(e).into_response();
    assert!(res.headers().contains_key("retry-after"));
    let (status, body) = answer(res).await;
    assert_eq!(status, 503, "{body}");
    assert!(!body.to_string().contains("pool"), "{body}");
}

/// A rule in a spec that only the database can keep, and does not have.
#[tokio::test]
async fn a_rule_only_in_the_spec_is_refused() {
    let _g = live_lock().lock().await;
    for p in places("a_rule_only_in_the_spec_is_refused").await {
        let (at, pool) = (p.label, p.editor.pool());
        let q = |s: &str| p.ddl.dialect().quote_ident(s);
        let mut spec = table("ud_own", vec![col("qty", DynType::I32)]);
        spec.columns[0].auto = false;
        let columns = format!(
            "{} BIGINT PRIMARY KEY, {} INTEGER NOT NULL",
            q("id"),
            q("qty")
        );
        raw(&format!("CREATE TABLE {} ({columns})", q("ud_own")), &p.ddl).await;
        spec.checks = vec![rule("own_min", "qty >= 0")];
        let opts = ReflectOptions::default;
        let said = DynModel::from_spec(&spec, opts(), pool).await;
        let said = said.expect_err(at).to_string();
        assert!(said.contains("`own_min`"), "{at}: {said}");
        raw(&format!("DROP TABLE {}", q("ud_own")), &p.ddl).await;
        let columns = format!(
            "{columns}, CONSTRAINT {} CHECK ({} >= 0)",
            q("own_min"),
            q("qty")
        );
        raw(&format!("CREATE TABLE {} ({columns})", q("ud_own")), &p.ddl).await;
        let own = DynModel::from_spec(&spec, opts(), pool).await.unwrap();
        let low = own.insert(&row(json!({"id": 1, "qty": -5})), pool).await;
        let (s, body) = answer(ApiError::from(low.unwrap_err()).into_response()).await;
        assert_eq!(s, 422, "{at}: {body}");
        own.insert(&row(json!({"id": 1, "qty": 5})), pool)
            .await
            .unwrap();
    }
}

/// A column with another type is a changed table, a wrong value in a row is not.
#[tokio::test]
async fn another_type_is_a_changed_table() {
    let _g = live_lock().lock().await;
    for p in places("another_type_is_a_changed_table").await {
        let (e, at, pool) = (&p.editor, p.label, p.editor.pool());
        let q = |s: &str| p.ddl.dialect().quote_ident(s);
        let old = table("ud_goods", vec![col("n", DynType::I32), text("about", 20)]);
        e.create(&old, "").await.unwrap();
        let was = model(e, "ud_goods").await;
        was.insert(&row(json!({"n": 1, "about": "red"})), pool)
            .await
            .unwrap();

        // A wider number, once a value needs it.
        let mut new = old.clone();
        new.columns[1].ty = DynType::I64;
        e.apply(&old, &new, DataLoss::Refuse).await.unwrap();
        let now = model(e, "ud_goods").await;
        now.objects()
            .update(&row(json!({"n": 5_000_000_000_i64})), pool)
            .await
            .unwrap();
        let err = was.objects().fetch(pool).await.expect_err(at);
        assert!(err.table_changed(), "{at}: {err:?}");

        // Dropped, and added again as something else.
        let mut without = new.clone();
        without.columns.remove(1);
        e.apply(&new, &without, DataLoss::Allow).await.unwrap();
        let mut texts = without.clone();
        texts.columns.push(text("n", 9).nullable());
        e.apply(&without, &texts, DataLoss::Refuse).await.unwrap();
        let after = model(e, "ud_goods").await;
        after
            .objects()
            .update(&row(json!({"n": "many"})), pool)
            .await
            .unwrap();
        let err = now.objects().fetch(pool).await.expect_err(at);
        assert!(err.table_changed(), "{at}: {err:?}");
        // The old number is not in the type of the text either.
        let mut numbers = without.clone();
        numbers.columns.remove(1);
        numbers.columns.push(col("about", DynType::I64).nullable());
        let mut bare = without.clone();
        bare.columns.remove(1);
        e.apply(&texts, &bare, DataLoss::Allow).await.unwrap();
        e.apply(&bare, &numbers, DataLoss::Refuse).await.unwrap();
        let last = model(e, "ud_goods").await;
        last.objects()
            .update(&row(json!({"about": 7})), pool)
            .await
            .unwrap();
        let err = after
            .objects()
            .columns(&["about"])
            .fetch(pool)
            .await
            .expect_err(at);
        assert!(err.table_changed(), "{at}: {err:?}");

        // Only SQLite lets a text into a number: the row is wrong, not the model.
        if at.starts_with("sqlite") {
            let sql = format!("UPDATE {} SET {} = 'x'", q("ud_goods"), q("about"));
            raw(&sql, &p.ddl).await;
            let err = last.objects().fetch(pool).await.expect_err(at);
            assert!(!err.table_changed(), "{at}: {err:?}");
        }
    }
}

/// A connection that ran the query before knows the column's type of now.
#[tokio::test]
async fn a_used_connection_sees_the_new_type() {
    let _g = live_lock().lock().await;
    for p in places("a_used_connection_sees_the_new_type").await {
        let (e, at, pool) = (&p.editor, p.label, p.editor.pool());
        let bare = table("ud_goods", vec![]);
        let (mut numbers, mut texts) = (bare.clone(), bare.clone());
        numbers.columns.push(col("about", DynType::I64).nullable());
        texts.columns.push(text("about", 9).nullable());
        e.create(&numbers, "").await.unwrap();
        let was = model(e, "ud_goods").await;
        was.insert(&row(json!({"about": 7})), pool).await.unwrap();
        let mut conn = pool.acquire().await.unwrap();
        was.objects().fetch_on(&mut conn).await.expect(at);

        e.apply(&numbers, &bare, DataLoss::Allow).await.unwrap();
        e.apply(&bare, &texts, DataLoss::Refuse).await.unwrap();
        let now = model(e, "ud_goods").await;
        let all = now.objects();
        all.update(&row(json!({"about": "many"})), pool)
            .await
            .unwrap();
        let err = was.objects().fetch_on(&mut conn).await.expect_err(at);
        assert!(err.table_changed(), "{at}: {err:?}");
    }
}

/// A joined column takes date parts and JSON keys, as a plain one does.
#[tokio::test]
async fn a_joined_column_takes_every_lookup() {
    let _g = live_lock().lock().await;
    for p in places("a_joined_column_takes_every_lookup").await {
        let (e, at, pool) = (&p.editor, p.label, p.editor.pool());
        let people = vec![
            col("joined", DynType::DateTime),
            col("data", DynType::Json).nullable(),
        ];
        e.create(&table("ud_people", people), "").await.unwrap();
        let to = col("person_id", DynType::I64)
            .nullable()
            .references(id("ud_people"), DynOnDelete::Restrict);
        e.create(&table("ud_orders", vec![to]), "").await.unwrap();
        let (people, orders) = (model(e, "ud_people").await, model(e, "ud_orders").await);
        for v in [
            json!({"joined": "2026-03-04T05:06:07Z", "data": {"tier": 2, "at": {"city": "Kyiv"}}}),
            json!({"joined": "2025-12-31T23:00:00Z", "data": {"tier": 1}}),
        ] {
            people.insert(&row(v), pool).await.unwrap();
        }
        for v in [json!(1), json!(1), json!(2), Value::Null] {
            orders
                .insert(&row(json!({"person_id": v})), pool)
                .await
                .unwrap();
        }
        let left = orders.objects().left_join("person_id", &people);
        let day = chrono::NaiveDate::from_ymd_opt(2026, 3, 4).unwrap();
        for (key, value, is, is_not) in [
            ("person.joined__year", SqlValue::I64(2026), 2, 2),
            ("person.joined__year__lt", SqlValue::I64(2026), 1, 3),
            ("person.joined__month", SqlValue::I64(12), 1, 3),
            ("person.joined__date", SqlValue::Date(day), 2, 2),
            ("person.data__tier", SqlValue::I64(2), 2, 2),
            ("person.data__tier__gte", SqlValue::I64(1), 3, 1),
            ("person.data__at__city", SqlValue::from("Kyiv"), 2, 2),
        ] {
            let what = format!("{at}: {key}");
            let n = left.clone().filter(key, value.clone()).count(pool).await;
            assert_eq!(n.unwrap_or_else(|x| panic!("{what}: {x}")), is, "{what}");
            let n = left.clone().exclude(key, value).count(pool).await;
            assert_eq!(n.unwrap(), is_not, "not {what}");
        }
        let bad = left.clone().filter("person.data", 2_i64).count(pool).await;
        refused!(bad, NotFilterable, at);
    }
}

/// `n` rows with their own numbers: what each is worth.
async fn worth(m: &DynModel, pool: &Pool) -> Vec<(String, i64)> {
    let rows = m.objects().order_by_asc("code").fetch(pool).await.unwrap();
    let of = |r: DynRow| {
        let code = r.get("code").unwrap().as_str().unwrap().to_owned();
        (code, r.get("n").unwrap().as_i64().unwrap())
    };
    rows.into_iter().map(of).collect()
}

/// Codes with a number, a mark of deleted rows and the time of the last change.
async fn codes(p: &Place) -> DynModel {
    let e = &p.editor;
    let mut spec = table(
        "ud_codes",
        vec![
            text("code", 8).unique(),
            text("label", 8).nullable().unique(),
            col("n", DynType::I32),
            col("gone", DynType::DateTime).nullable(),
            col("changed", DynType::DateTime).nullable(),
        ],
    );
    spec = spec.soft_delete(id("gone")).touched(id("changed"));
    spec.checks = vec![rule("ud_codes_n", "n >= 0")];
    let made = e.create(&spec, "").await;
    made.unwrap_or_else(|x| panic!("{}: {x}", p.label));
    model(e, "ud_codes").await
}

fn code(code: &str, n: i64) -> Map<String, Value> {
    row(json!({"code": code, "n": n}))
}

/// Found, or made with the defaults; twenty calls at once make one row.
#[tokio::test(flavor = "multi_thread")]
async fn a_row_is_found_or_made_once() {
    let _g = live_lock().lock().await;
    for p in places("a_row_is_found_or_made_once").await {
        let (at, pool) = (p.label, p.editor.pool());
        let m = codes(&p).await;
        let by = row(json!({"code": "a"}));
        let n = |n: i64| row(json!({"n": n}));
        let (made, new) = m.get_or_create(&by, &n(1), pool).await.unwrap();
        assert!(new && made.get("n") == Some(&json!(1)), "{at}: {made:?}");
        let (found, new) = m.get_or_create(&by, &n(2), pool).await.unwrap();
        assert!(!new && found == made, "{at}: {found:?}");
        let (row_a, new) = m.update_or_create(&by, &n(3), pool).await.unwrap();
        assert!(!new && row_a.get("n") == Some(&json!(3)), "{at}: {row_a:?}");
        assert_eq!(row_a.get("id"), made.get("id"), "{at}");
        // An update that changes nothing finds the row too.
        let same = m.update_or_create(&by, &n(3), pool).await.unwrap();
        assert!(!same.1 && same.0.get("n") == Some(&json!(3)), "{at}");
        let b = row(json!({"code": "b"}));
        let (made, new) = m.update_or_create(&b, &n(7), pool).await.unwrap();
        assert!(new && made.get("n") == Some(&json!(7)), "{at}");

        for change in [false, true] {
            let by = row(json!({"code": if change { "two" } else { "one" }}));
            let calls = (0..20).map(|i| {
                let (m, pool, by, n) = (m.clone(), pool.clone(), by.clone(), n(i));
                tokio::spawn(async move {
                    match change {
                        false => m.get_or_create(&by, &n, &pool).await,
                        true => m.update_or_create(&by, &n, &pool).await,
                    }
                })
            });
            let mut new = 0;
            let mut ids = std::collections::BTreeSet::new();
            for call in calls.collect::<Vec<_>>() {
                let (row, made) = call
                    .await
                    .unwrap()
                    .unwrap_or_else(|e| panic!("{at}: {e:?}"));
                new += usize::from(made);
                ids.insert(row.get("id").unwrap().to_string());
            }
            assert_eq!((new, ids.len()), (1, 1), "{at}: change {change}");
        }

        // What cannot be one row, or is a wrong one.
        let none = Map::new();
        refused!(m.get_or_create(&none, &n(1), pool).await, NotUnique, at);
        refused!(m.get_or_create(&n(1), &by, pool).await, NotUnique, at);
        let null = row(json!({"label": null}));
        refused!(m.get_or_create(&null, &code("x", 1), pool).await, Form, at);
        refused!(m.update_or_create(&by, &n(-1), pool).await, BrokenRule, at);
        let other = row(json!({"code": "new"}));
        refused!(m.get_or_create(&other, &n(-1), pool).await, BrokenRule, at);
        // Another unique column is taken: that is not the row asked for.
        m.insert(&row(json!({"code": "c", "label": "L", "n": 1})), pool)
            .await
            .unwrap();
        let taken = row(json!({"label": "L", "n": 1}));
        let e = m.get_or_create(&other, &taken, pool).await.unwrap_err();
        assert!(
            matches!(&e, DynModelError::Exec(e) if e.is_unique_violation()),
            "{at}: {e:?}"
        );
        // A deleted row is there, and nobody sees it.
        let id = made.get("id").unwrap().as_i64().unwrap();
        assert!(m.delete(id, pool).await.unwrap(), "{at}");
        refused!(m.get_or_create(&b, &n(1), pool).await, Deleted, at);
        refused!(m.update_or_create(&b, &n(1), pool).await, Deleted, at);
    }
}

/// The new rows go in, and those that are there stay as they are.
#[tokio::test(flavor = "multi_thread")]
async fn only_the_missing_rows_go_in() {
    let _g = live_lock().lock().await;
    for p in places("only_the_missing_rows_go_in").await {
        let (at, pool) = (p.label, p.editor.pool());
        let m = codes(&p).await;
        m.insert(&code("b", 1), pool).await.unwrap();
        let was = m.objects().fetch(pool).await.unwrap();
        let rows = [code("a", 2), code("b", 2), code("c", 2), code("a", 3)];
        assert_eq!(
            m.insert_missing(&rows, &["code"], pool).await.unwrap(),
            2,
            "{at}"
        );
        let all = [("a", 2), ("b", 1), ("c", 2)].map(|(c, n)| (c.to_owned(), n));
        assert_eq!(worth(&m, pool).await, all, "{at}");
        // Not even its time of change moves.
        let b = m.objects().filter("code", "b").fetch(pool).await.unwrap();
        assert_eq!(b, was, "{at}");
        assert_eq!(
            m.insert_missing(&rows, &["code"], pool).await.unwrap(),
            0,
            "{at}"
        );
        assert_eq!(
            m.insert_missing(&[], &["code"], pool).await.unwrap(),
            0,
            "{at}"
        );

        // Any other refusal stops it, with the row's number.
        let wrong = [code("d", 1), code("b", 1), code("e", -1)];
        let said = refused!(m.insert_missing(&wrong, &["code"], pool).await, Row, at);
        assert!(said.starts_with("row 3: "), "{at}: {said}");
        m.insert(&row(json!({"code": "l", "label": "L", "n": 1})), pool)
            .await
            .unwrap();
        let taken = [
            code("d", 1),
            row(json!({"code": "e", "label": "L", "n": 1})),
        ];
        let said = refused!(m.insert_missing(&taken, &["code"], pool).await, Row, at);
        assert!(said.starts_with("row 2: "), "{at}: {said}");
        refused!(m.insert_missing(&rows, &["n"], pool).await, NotUnique, at);
        assert_eq!(worth(&m, pool).await.len(), 4, "{at}");
        let id = b[0].get("id").unwrap().as_i64().unwrap();
        m.delete(id, pool).await.unwrap();
        let said = refused!(m.insert_missing(&rows, &["code"], pool).await, Row, at);
        assert!(
            said.starts_with("row 2: ") && said.contains("deleted"),
            "{at}: {said}"
        );

        // Two calls at once with the same rows.
        let many: Vec<_> = (0..250).map(|n| code(&format!("r{n}"), n)).collect();
        let calls = [0, 1, 2, 3].map(|_| {
            let (m, pool, many) = (m.clone(), pool.clone(), many.clone());
            tokio::spawn(async move { m.insert_missing(&many, &["code"], &pool).await })
        });
        let mut made = 0;
        for call in calls {
            made += call
                .await
                .unwrap()
                .unwrap_or_else(|e| panic!("{at}: {e:?}"));
        }
        assert_eq!(made, 250, "{at}");
    }
}

/// Every row gets its own values, by its key.
#[tokio::test]
async fn many_rows_get_their_own_values() {
    let _g = live_lock().lock().await;
    for p in places("many_rows_get_their_own_values").await {
        let (at, pool) = (p.label, p.editor.pool());
        let m = codes(&p).await;
        let rows: Vec<_> = (0..300).map(|n| code(&format!("c{n:03}"), n)).collect();
        m.insert_many(&rows, pool).await.unwrap();
        let ids = m.objects().order_by_asc("code").fetch(pool).await.unwrap();
        let ids: Vec<_> = ids.iter().map(|r| r.get("id").unwrap().clone()).collect();
        let to = |i: usize, n: i64| row(json!({"id": ids[i], "n": n}));
        let mut set: Vec<_> = (0..300).map(|i| to(i, 1000 + i as i64)).collect();
        // Other columns, one key twice, and one that is not there.
        set[5] = row(json!({"id": ids[5], "label": "five"}));
        set.push(to(6, 1));
        set.push(row(json!({"id": 999_999, "n": 1})));
        assert_eq!(m.update_many(&set, pool).await.unwrap(), 301, "{at}");
        let now = worth(&m, pool).await;
        for (i, (_, n)) in now.iter().enumerate() {
            let want = match i {
                5 => 5,
                6 => 1,
                i => 1000 + i as i64,
            };
            assert_eq!(*n, want, "{at}: row {i}");
        }
        let five = m
            .objects()
            .filter("label", "five")
            .count(pool)
            .await
            .unwrap();
        assert_eq!(five, 1, "{at}");
        // An empty value in every row of a statement.
        let empty = [5, 6].map(|i| row(json!({"id": ids[i], "label": null})));
        assert_eq!(m.update_many(&empty, pool).await.unwrap(), 2, "{at}");

        // A wrong row leaves all as they were, and says which it is.
        for (wrong, says) in [
            (to(200, -1), "ud_codes_n"),
            (row(json!({"n": 1})), "id"),
            (row(json!({"id": ids[7], "n": "x"})), "n"),
            (row(json!({"id": ids[7], "code": "much too long"})), "code"),
            (row(json!({"id": ids[7], "code": "c001"})), ""),
        ] {
            let mut set: Vec<_> = (0..300).map(|i| to(i, 5)).collect();
            set[222] = wrong;
            let said = refused!(m.update_many(&set, pool).await, Row, at);
            let named = said.contains(says) || says == "ud_codes_n";
            assert!(said.starts_with("row 223: ") && named, "{at}: {said}");
            assert_eq!(worth(&m, pool).await, now, "{at}: {said}");
        }
        let id = ids[3].as_i64().unwrap();
        m.delete(id, pool).await.unwrap();
        let said = refused!(m.update_many(&[to(2, 1), to(3, 1)], pool).await, Row, at);
        assert!(
            said.starts_with("row 2: ") && said.contains("deleted"),
            "{at}: {said}"
        );
    }
}

/// In the caller's transaction: a refusal takes back its own rows only, and
/// a rollback all of them.
#[tokio::test]
async fn many_rows_in_the_callers_transaction() {
    let _g = live_lock().lock().await;
    for p in places("many_rows_in_the_callers_transaction").await {
        let (at, pool) = (p.label, p.editor.pool());
        let m = codes(&p).await;
        for commit in [false, true] {
            let mut tx = sql::transaction_pool(pool).await.unwrap();
            let t = &mut tx;
            m.insert_many_on(&[code("a", 1), code("b", 1)], t)
                .await
                .unwrap();
            let e = m.insert_many_on(&[code("c", 1), code("a", 1)], t).await;
            let said = refused!(e, Row, at);
            assert!(said.starts_with("row 2: "), "{at}: {said}");
            let n = m
                .insert_missing_on(&[code("a", 5), code("c", 1)], &["code"], t)
                .await;
            assert_eq!(n.unwrap(), 1, "{at}");
            let e = m
                .insert_missing_on(&[code("d", 5), code("e", -1)], &["code"], t)
                .await;
            assert!(refused!(e, Row, at).starts_with("row 2: "), "{at}");
            let by = row(json!({"code": "d"}));
            let n = |n: i64| row(json!({"n": n}));
            let (row_d, new) = m.get_or_create_on(&by, &n(1), t).await.unwrap();
            assert!(new, "{at}");
            let (_, new) = m.update_or_create_on(&by, &n(4), t).await.unwrap();
            assert!(!new, "{at}");
            refused!(m.update_or_create_on(&by, &n(-4), t).await, BrokenRule, at);
            let set = |n: i64| row(json!({"id": row_d.get("id").unwrap(), "n": n}));
            assert_eq!(m.update_many_on(&[set(5)], t).await.unwrap(), 1, "{at}");
            refused!(m.update_many_on(&[set(6), set(-6)], t).await, Row, at);
            if commit {
                tx.commit().await.unwrap();
            } else {
                tx.rollback().await.unwrap();
                assert!(worth(&m, pool).await.is_empty(), "{at}");
            }
        }
        let all = [("a", 1), ("b", 1), ("c", 1), ("d", 5)].map(|(c, n)| (c.to_owned(), n));
        assert_eq!(worth(&m, pool).await, all, "{at}");
    }
}

/// `upsert_many_on` too, on a table whose only key it is.
#[tokio::test]
async fn an_upsert_in_the_callers_transaction() {
    let _g = live_lock().lock().await;
    for p in places("an_upsert_in_the_callers_transaction").await {
        let (at, pool) = (p.label, p.editor.pool());
        let mut spec = table(
            "ud_codes",
            vec![text("code", 8).unique(), col("n", DynType::I32)],
        );
        spec.checks = vec![rule("ud_codes_n", "n >= 0")];
        p.editor.create(&spec, "").await.unwrap();
        let m = model(&p.editor, "ud_codes").await;
        m.insert(&code("a", 1), pool).await.unwrap();
        let mut tx = sql::transaction_pool(pool).await.unwrap();
        m.upsert_many_on(&[code("a", 2), code("b", 2)], &["code"], &mut tx)
            .await
            .unwrap();
        let wrong = [code("a", 3), code("c", -3)];
        let said = m.upsert_many_on(&wrong, &["code"], &mut tx).await;
        assert!(refused!(said, Row, at).starts_with("row 2: "), "{at}");
        tx.commit().await.unwrap();
        let all = [("a", 2), ("b", 2)].map(|(c, n)| (c.to_owned(), n));
        assert_eq!(worth(&m, pool).await, all, "{at}");
    }
}

/// Every column but some.
#[tokio::test]
async fn a_read_leaves_columns_out() {
    let _g = live_lock().lock().await;
    for p in places("a_read_leaves_columns_out").await {
        let (at, pool) = (p.label, p.editor.pool());
        let m = codes(&p).await;
        m.insert(&code("a", 1), pool).await.unwrap();
        let names = |r: &DynRow| r.as_map().keys().cloned().collect::<Vec<_>>();
        let read = m.objects().defer(&["label", "gone"]).defer(&["changed"]);
        let rows = read.fetch(pool).await.unwrap();
        let mut got = names(&rows[0]);
        got.sort();
        assert_eq!(got, ["code", "id", "n"], "{at}");
        let both = m.objects().columns(&["code", "n"]).defer(&["n"]);
        assert_eq!(names(&both.fetch(pool).await.unwrap()[0]), ["code"], "{at}");
        let e = m.objects().defer(&["none"]).fetch(pool).await;
        refused!(e, UnknownField, at);
        let e = m.objects().columns(&["n"]).defer(&["n"]).fetch(pool).await;
        refused!(e, Join, at);
    }
}

/// A delete that other rows forbid is a conflict, in a handler too.
#[tokio::test]
async fn a_row_others_point_to_is_a_conflict() {
    let _g = live_lock().lock().await;
    for p in places("a_row_others_point_to_is_a_conflict").await {
        let (at, pool) = (p.label, p.editor.pool());
        let goods = goods(&p).await;
        let shops = model(&p.editor, "ud_shops").await;
        let shop = shops.insert(&Map::new(), pool).await.unwrap();
        let shop = shop.get("id").unwrap().clone();
        goods
            .insert(&with(good("a"), "shop", shop.clone()), pool)
            .await
            .unwrap();
        for e in [
            shops.delete(shop.as_i64().unwrap(), pool).await.map(drop),
            shops.objects().delete(pool).await.map(drop),
        ] {
            let e = e.unwrap_err();
            assert!(
                matches!(e, DynModelError::StillReferenced { .. }),
                "{at}: {e:?}"
            );
            let (s, body) = answer(ApiError::from(e).into_response()).await;
            assert_eq!(s, 409, "{at}: {body}");
            assert!(!body.to_string().contains("ud_"), "{at}: {body}");
        }
    }
}

/// The checks of the framework, by name, on a runtime column.
#[tokio::test]
async fn a_text_passes_its_validators() {
    let _g = live_lock().lock().await;
    for p in places("a_text_passes_its_validators").await {
        let (e, at, pool) = (&p.editor, p.label, p.editor.pool());
        let mail = || text("mail", 40).validator("email");
        let refused_by = |c: DynColumn| {
            let e = e.clone();
            async move {
                let made = e.create(&table("ud_people", vec![c]), "").await;
                refused!(made, InvalidSpec, at)
            }
        };
        let said = refused_by(text("mail", 40).validator("e_mail")).await;
        assert!(
            said.contains("`e_mail`") && said.contains("email, url"),
            "{at}: {said}"
        );
        refused_by(col("n", DynType::I32).validator("integer")).await;
        refused_by(mail().default("nobody")).await;
        refused_by(mail().choices(vec!["a@b.co".to_owned(), "b".to_owned()])).await;

        let plain = table(
            "ud_people",
            vec![text("mail", 40), text("site", 40).nullable()],
        );
        e.create(&plain, "").await.unwrap();
        let mut spec = plain.clone();
        spec.columns[1] = mail();
        spec.columns[2].validators = vec!["url".to_owned()];
        e.apply(&plain, &spec, DataLoss::Refuse).await.unwrap();
        assert_eq!(
            e.get("ud_people").await.unwrap().table_spec().unwrap(),
            spec,
            "{at}"
        );
        let m = model(e, "ud_people").await;
        let good = row(json!({"mail": "a@b.co", "site": null}));
        let id = m
            .insert(&good, pool)
            .await
            .unwrap()
            .get("id")
            .unwrap()
            .clone();
        let bad = with(good.clone(), "mail", json!("nobody"));

        let app = DynRouter::new(DynSpecs::new::<DynTable>("ud_").unwrap());
        let app = app.router("/api", pool.clone());
        let (s, rest) = post_to(&app, "/api/ud_people", &bad).await;
        assert_eq!(s, 422, "{at}: {rest}");
        assert!(rest["details"]["mail"][0].is_string(), "{at}: {rest}");
        let patch = row(json!({"mail": "nobody"}));
        let id = id.as_i64().unwrap();
        let formula = [("mail", crate::DynExpr::parse("concat(mail, 'x')").unwrap())];
        refused!(m.objects().update(&formula, pool).await, InvalidSpec, at);
        for e in [
            m.insert(&bad, pool).await.map(drop),
            m.update(id, &patch, pool).await.map(drop),
            m.objects().update(&patch, pool).await.map(drop),
        ] {
            let own = answer(ApiError::from(e.unwrap_err()).into_response()).await;
            assert_eq!(own, (422, rest.clone()), "{at}");
        }
        let said = refused!(m.insert_many(&[good.clone(), bad], pool).await, Row, at);
        assert!(said.starts_with("row 2: "), "{at}: {said}");

        let file = "mail,site\nc@d.co,https://d.co\nnobody,\ne@f.co,nowhere\n";
        let look = CsvImport::new().preview(&m, file.as_bytes(), 9).unwrap();
        let lines: Vec<_> = look.problems.iter().map(|p| p.line).collect();
        assert_eq!(lines, [3, 4], "{at}: {:?}", look.problems);
        for p in &look.problems {
            assert!(!p.why.contains("ud_people"), "{at}: {p:?}");
        }
        let import = CsvImport::new().keep_good_rows();
        let done = import.run(&m, file.as_bytes(), pool).await.unwrap();
        assert_eq!((done.saved, done.refused), (1, 2), "{at}: {done:?}");

        // A spec of the app's own, with a name nobody knows.
        let mut own = spec.clone();
        own.columns[1].validators = vec!["nothing".to_owned()];
        let e = DynModel::from_spec(&own, ReflectOptions::default(), pool).await;
        refused!(e, InvalidSpec, at);
    }
}

/// A write that sets the soft-delete mark is saved, and says so.
#[tokio::test]
async fn a_write_may_set_the_mark() {
    let _g = live_lock().lock().await;
    for p in places("a_write_may_set_the_mark").await {
        let (at, pool) = (p.label, p.editor.pool());
        let m = codes(&p).await;
        let gone = json!("2026-01-02T03:04:05Z");
        let new = row(json!({"code": "a", "n": 1, "gone": gone}));
        let made = m.insert(&new, pool).await;
        let made = made.unwrap_or_else(|e| panic!("{at}: {e:?}"));
        assert_eq!(made.get("code"), Some(&json!("a")), "{at}");

        let made = m.insert(&code("b", 1), pool).await.unwrap();
        let key = made.get("id").and_then(Value::as_i64).unwrap();
        let mark = row(json!({ "gone": gone }));
        let marked = m.update(key, &mark, pool).await.unwrap();
        let marked = marked.unwrap_or_else(|| panic!("{at}: it was saved"));
        assert!(marked.get("gone").is_some_and(Value::is_string), "{at}");
        // It is no live row any more.
        let late = m.update(key, &row(json!({"n": 2})), pool).await.unwrap();
        assert_eq!(late, None, "{at}");
        assert_eq!(m.get(key, pool).await.unwrap(), None, "{at}");
    }
}

/// An insert into a column that is gone tells of a changed table, as a read does.
#[tokio::test]
async fn an_insert_into_a_dropped_column_is_a_changed_table() {
    let _g = live_lock().lock().await;
    for p in places("an_insert_into_a_dropped_column_is_a_changed_table").await {
        let (e, at, pool) = (&p.editor, p.label, p.editor.pool());
        let old = table("ud_goods", vec![col("n", DynType::I32), text("about", 20)]);
        e.create(&old, "").await.unwrap();
        let was = model(e, "ud_goods").await;
        let gone = id("n");
        e.drop_column(&id("ud_goods"), &gone, DataLoss::Allow)
            .await
            .unwrap();
        let new = row(json!({"n": 1, "about": "red"}));
        let err = was.insert(&new, pool).await.expect_err(at);
        assert!(err.table_changed(), "{at}: {err:?}");
    }
}
