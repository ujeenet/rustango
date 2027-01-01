//! Reads while a table changes, and updates with formulas, on every backend
//! and in both tenant modes.

use axum::body::Body;
use axum::{body, Router};
use rustango::sql;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
#[cfg(feature = "console")]
use std::sync::Once;

use axum::http::Request;
use rustango::core::{Assignment, BinOp, Expr, Filter, Op, SqlValue, UpdateQuery, WhereExpr};
use rustango::sql::{atomic, Auto, FetcherPool as _};
use rustango::testkit::matrix::live_lock;
use serde_json::{json, Value};

use super::tests::{col, crash, f, id, model, places, raw, refused, row, table, text, Place};
use super::*;
use crate::{
    plan, DynAccess, DynCondition, DynModel, DynRouter, DynSpecs, DynStep, DynType, DynView,
    ReflectOptions,
};

fn when(text: &str) -> DynCondition {
    DynCondition::parse(text).unwrap()
}

async fn asked(app: &Router, uri: &str) -> (u16, bool, String) {
    let req = Request::builder().uri(uri).body(Body::empty());
    let res = tower::ServiceExt::oneshot(app.clone(), req.unwrap()).await;
    let res = res.unwrap();
    let again = res.headers().contains_key("retry-after");
    let status = res.status().as_u16();
    let body = body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
    (status, again, String::from_utf8_lossy(&body).into_owned())
}

fn api(p: &Place) -> Router {
    let public = |v: DynView| Ok(v.public_reads());
    let specs = DynSpecs::new::<DynTable>("ud_").unwrap().view(public);
    let app = DynRouter::new(specs).access(DynAccess::Public);
    app.router("/api", p.editor.pool().clone())
}

/// The admin of `p`, once the console is there.
#[cfg(feature = "console")]
fn admin(p: &Place) -> Router {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| crate::Console::new("ud_").unwrap().install().unwrap());
    let app = rustango::admin::Builder::new(p.editor.pool().clone());
    app.admin_prefix("").build()
}

fn sites(p: &Place) -> Vec<(&'static str, Router)> {
    vec![
        ("/api", api(p)),
        #[cfg(feature = "console")]
        ("", admin(p)),
    ]
}

/// A crash at each point of a rename and a drop: the old shape as long as the
/// table has it, then 503, and never 404 or 500.
#[tokio::test]
async fn a_changing_table_answers_with_its_old_shape_or_503() {
    let _g = live_lock().lock().await;
    for p in places("a_changing_table_answers_with_its_old_shape_or_503").await {
        let (e, at) = (&p.editor, p.label);
        let q = |s: &str| p.ddl.dialect().quote_ident(s);
        let old = table("ud_goods", vec![text("about", 50)]);
        e.create(&old, "").await.unwrap();
        let goods = model(e, "ud_goods").await;
        goods
            .insert(&row(json!({"about": "red"})), e.pool())
            .await
            .unwrap();
        let warm = sites(&p);
        for (prefix, app) in &warm {
            let (status, _, body) = asked(app, &format!("{prefix}/ud_goods")).await;
            assert_eq!(status, 200, "{at}: {prefix}: {body}");
        }
        let mut new = old.clone();
        new.columns[1].name = id("words");
        let mut steps = plan(&old, &old).unwrap().steps;
        steps.push(DynStep::RenameColumn {
            from: id("about"),
            to: id("words"),
        });
        crash(e, "ud_goods", Some(&old), Some(&new), steps).await;
        let specs = DynSpecs::new::<DynTable>("ud_").unwrap();

        // Nothing ran yet.
        for (prefix, app) in warm.iter().chain(&sites(&p)) {
            let (status, _, body) = asked(app, &format!("{prefix}/ud_goods")).await;
            assert_eq!(status, 200, "{at}: {prefix}: {body}");
            assert!(body.contains("red"), "{at}: {prefix}: {body}");
        }
        assert!(
            specs.load("ud_goods", e.pool()).await.unwrap().is_some(),
            "{at}"
        );

        // The column has its new name.
        let (t, a, b) = (q("ud_goods"), q("about"), q("words"));
        raw(&format!("ALTER TABLE {t} RENAME COLUMN {a} TO {b}"), &p.ddl).await;
        for (prefix, app) in warm.iter().chain(&sites(&p)) {
            for _ in 0..2 {
                let (status, again, body) = asked(app, &format!("{prefix}/ud_goods")).await;
                assert_eq!((status, again), (503, true), "{at}: {prefix}: {body}");
                let (status, again, body) = asked(app, &format!("{prefix}/ud_goods/1")).await;
                assert_eq!((status, again), (503, true), "{at}: {prefix}: {body}");
            }
        }
        // App code: the old spec, whose model says that the table changes.
        let (spec, _) = specs.load("ud_goods", e.pool()).await.unwrap().unwrap();
        let none = DynModel::from_spec(&spec, ReflectOptions::default(), e.pool()).await;
        assert!(none.unwrap_err().table_changed(), "{at}");
        let read = goods.objects().fetch(e.pool()).await;
        assert!(read.unwrap_err().table_changed(), "{at}");

        e.resume(&id("ud_goods")).await.unwrap();
        for (prefix, app) in &warm {
            let (status, _, body) = asked(app, &format!("{prefix}/ud_goods")).await;
            assert_eq!(status, 200, "{at}: {prefix}: {body}");
            assert!(body.contains("red"), "{at}: {prefix}: {body}");
        }

        // A drop, half done.
        crash(e, "ud_goods", Some(&new), None, vec![DynStep::DropTable]).await;
        raw(&format!("DROP TABLE {t}"), &p.ddl).await;
        for (prefix, app) in warm.iter().chain(&sites(&p)) {
            let (status, again, body) = asked(app, &format!("{prefix}/ud_goods")).await;
            assert_eq!((status, again), (503, true), "{at}: {prefix}: {body}");
        }
        e.resume(&id("ud_goods")).await.unwrap();
        for (prefix, app) in &sites(&p) {
            let (status, ..) = asked(app, &format!("{prefix}/ud_goods")).await;
            assert_eq!(status, 404, "{at}: {prefix}");
        }
    }
}

/// Readers that never stop, while columns come, change their name and go.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn readers_meet_no_404_and_no_500_while_a_table_changes() {
    let _g = live_lock().lock().await;
    for p in places("readers_meet_no_404_and_no_500_while_a_table_changes").await {
        let (e, at) = (&p.editor, p.label);
        let t = id("ud_goods");
        e.create(&table("ud_goods", vec![text("about", 50)]), "")
            .await
            .unwrap();
        let goods = model(e, "ud_goods").await;
        goods
            .insert(&row(json!({"about": "red"})), e.pool())
            .await
            .unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let mut readers = Vec::new();
        for (prefix, app) in sites(&p) {
            for uri in [format!("{prefix}/ud_goods"), format!("{prefix}/ud_goods/1")] {
                let (app, stop) = (app.clone(), stop.clone());
                readers.push(tokio::spawn(async move {
                    let mut seen = std::collections::BTreeMap::new();
                    while !stop.load(Ordering::Relaxed) {
                        let (status, again, body) = asked(&app, &uri).await;
                        let fine = status == 200 || (status == 503 && again);
                        assert!(fine, "{at}: {uri}: {status}: {body}");
                        *seen.entry(status).or_insert(0) += 1;
                    }
                    seen
                }));
            }
        }
        for n in 0..4 {
            let (a, b) = (id(&format!("a{n}")), id(&format!("b{n}")));
            e.add_column(&t, col(a.as_str(), DynType::I64).nullable())
                .await
                .unwrap();
            e.rename_column(&t, &a, &b).await.unwrap();
            e.drop_column(&t, &b, DataLoss::Allow).await.unwrap();
        }
        stop.store(true, Ordering::Relaxed);
        for r in readers {
            let seen = r.await.unwrap();
            assert!(seen.get(&200).is_some_and(|n| *n > 0), "{at}: {seen:?}");
        }
    }
}

fn stock_table() -> DynModelSpec {
    let columns = vec![
        text("name", 10),
        text("code", 5).nullable(),
        col("stock", DynType::I32),
        col("sold", DynType::I64).default(crate::DynValue::Int(0)),
        col("price", DynType::Decimal).decimal(6, 2),
        col("small", DynType::I16).nullable(),
        text("state", 9)
            .nullable()
            .choices(vec!["new".to_owned(), "old".to_owned()]),
        text("secret_token", 20).nullable().secret(),
    ];
    table("ud_goods", columns)
}

async fn stocked(e: &TableEditor) -> DynModel {
    e.create(&stock_table(), "").await.unwrap();
    let goods = model(e, "ud_goods").await;
    for (name, stock) in [("pen", 5), ("cup", 2)] {
        let new = json!({"name": name, "stock": stock, "price": "9.99", "small": 30000});
        goods.insert(&row(new), e.pool()).await.unwrap();
    }
    goods
}

async fn cell(goods: &DynModel, key: i64, name: &str, e: &TableEditor) -> Value {
    let row = goods.get(key, e.pool()).await.unwrap().unwrap();
    row.get(name).cloned().unwrap()
}

/// "Take 3 when there are at least 3", in one statement.
#[tokio::test]
async fn an_update_calculates_with_the_row() {
    let _g = live_lock().lock().await;
    for p in places("an_update_calculates_with_the_row").await {
        let (e, at) = (&p.editor, p.label);
        let goods = stocked(e).await;
        let take = |key: i64, n: i64| {
            let rows = goods.objects().filter("id", key);
            let rows = rows.where_(when(&format!("stock >= {n}")));
            let set = [
                ("stock", f(&format!("stock - {n}"))),
                ("sold", f(&format!("sold + {n}"))),
            ];
            let pool = e.pool().clone();
            async move { rows.update(&set, &pool).await.unwrap() }
        };
        assert_eq!(take(1, 3).await, 1, "{at}");
        assert_eq!(take(1, 3).await, 0, "{at}: only 2 are left");
        assert_eq!(take(2, 3).await, 0, "{at}");
        assert_eq!(cell(&goods, 1, "stock", e).await, 2, "{at}");
        assert_eq!(cell(&goods, 1, "sold", e).await, 3, "{at}");
        assert_eq!(cell(&goods, 2, "stock", e).await, 2, "{at}");

        // Every formula reads the row as it was, in any order.
        let set = [("stock", f("stock + 1")), ("sold", f("stock"))];
        let all = goods.objects().update(&set, e.pool()).await.unwrap();
        assert_eq!(all, 2, "{at}");
        assert_eq!(cell(&goods, 1, "sold", e).await, 2, "{at}");

        // Rounded to the places of the column, and a plain value.
        let set = [("price", f("price * 1.255")), ("code", f("'a'"))];
        goods.objects().update(&set, e.pool()).await.unwrap();
        assert_eq!(cell(&goods, 1, "price", e).await, json!("12.54"), "{at}");
        // SQLite would keep the longer number and only show this one.
        let same = goods.objects().where_(when("price = 12.54"));
        assert_eq!(same.count(e.pool()).await.unwrap(), 2, "{at}");
        assert_eq!(cell(&goods, 1, "code", e).await, "a", "{at}");
        let set = [("small", f("floor(price)")), ("state", f("'old'"))];
        goods.objects().update(&set, e.pool()).await.unwrap();
        assert_eq!(cell(&goods, 1, "small", e).await, 12, "{at}");

        // A JSON patch still works, and rows that change nothing count.
        let same = row(json!({"state": "old"}));
        assert_eq!(
            goods.objects().update(&same, e.pool()).await.unwrap(),
            2,
            "{at}"
        );
        let none: [(&str, DynExpr); 0] = [];
        assert_eq!(
            goods.objects().update(&none, e.pool()).await.unwrap(),
            0,
            "{at}"
        );

        // A number past its column ends the statement on every database.
        for set in [
            [("small", f("small * 1000 * 1000"))],
            [("price", f("price * 1000000"))],
            [("stock", f("stock * 2000000000"))],
        ] {
            let done = goods.objects().update(&set, e.pool()).await;
            refused!(done, Exec, at);
        }
        assert_eq!(cell(&goods, 1, "small", e).await, 12, "{at}");

        for (name, formula) in [
            ("stock", "price"),
            ("stock", "name"),
            ("name", "concat(name, name)"),
            ("name", "stock"),
            ("state", "lower(code)"),
            ("state", "'none'"),
            ("stock", "3000000000"),
        ] {
            let set = [(name, f(formula))];
            let done = goods.objects().update(&set, e.pool()).await;
            let done = done.expect_err(formula);
            let fits = matches!(
                done,
                DynModelError::InvalidSpec { .. } | DynModelError::Query(_)
            );
            assert!(fits, "{at}: {name} = {formula}: {done:?}");
        }
        let two = [("stock", f("1")), ("stock", f("2"))];
        refused!(
            goods.objects().update(&two, e.pool()).await,
            InvalidSpec,
            at
        );
        for (set, rows) in [
            ([("id", f("1"))], "stock = 1"),
            ([("nothing", f("1"))], "stock = 1"),
        ] {
            let done = goods.objects().where_(when(rows)).update(&set, e.pool());
            refused!(done.await, UnknownField, at);
        }
        // A secret is not set, not read and not asked.
        for (name, formula) in [
            ("secret_token", "'x'"),
            ("code", "substr(secret_token, 1, 5)"),
        ] {
            let set = [(name, f(formula))];
            refused!(
                goods.objects().update(&set, e.pool()).await,
                CredentialField,
                at
            );
        }
        let asks = goods.objects().where_(when("secret_token = 'x'"));
        refused!(asks.count(e.pool()).await, CredentialField, at);
        let joined = goods.objects().where_(when("other.x = 1"));
        refused!(joined.count(e.pool()).await, InvalidSpec, at);
        let some = goods
            .objects()
            .where_(when("stock >= 3 and lower(name) = 'pen'"));
        assert_eq!(some.count(e.pool()).await.unwrap(), 1, "{at}");
    }
}

/// Ten buyers at once, five pens: nobody buys one that is not there. The sale
/// and a row of a model in code are one transaction.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ten_buyers_cannot_buy_six_of_five() {
    let _g = live_lock().lock().await;
    for p in places("ten_buyers_cannot_buy_six_of_five").await {
        let (e, at) = (&p.editor, p.label);
        let goods = stocked(e).await;
        let buy = |n: usize, fails: bool| {
            let (goods, pool) = (goods.clone(), e.pool().clone());
            async move {
                let on = pool.clone();
                atomic(&on, move |_tx| {
                    Box::pin(async move {
                        let pens = goods
                            .objects()
                            .filter("id", 1_i64)
                            .where_(when("stock >= 1"));
                        let set = [("stock", f("stock - 1"))];
                        let sold = pens.update(&set, &pool).await?;
                        if sold == 1 {
                            let mut note = DynImport {
                                id: Auto::default(),
                                name: format!("sale {n}"),
                                target: String::new(),
                                read_rows: 1,
                                mark: 0,
                                seen: None,
                                report: json!({}),
                                finished: true,
                                created_at: Auto::default(),
                                updated_at: Auto::default(),
                            };
                            note.insert(&pool).await?;
                        }
                        match fails {
                            true => Err(DynModelError::Stale {
                                table: "x".to_owned(),
                            }),
                            false => Ok(sold),
                        }
                    })
                })
                .await
            }
        };
        refused!(buy(99, true).await, Stale, at);
        let all: Vec<_> = (0..10).map(|n| tokio::spawn(buy(n, false))).collect();
        let mut sold = 0;
        for one in all {
            sold += one.await.unwrap().unwrap();
        }
        assert_eq!(sold, 5, "{at}");
        assert_eq!(cell(&goods, 1, "stock", e).await, 0, "{at}");
        let notes = DynImport::objects().fetch(e.pool()).await.unwrap().len();
        assert_eq!(notes, 5, "{at}: a sale that was taken back leaves no note");
    }
}

/// `schema()` in the ORM's own queries, in both tenant modes.
#[tokio::test]
async fn the_schema_of_a_runtime_table_works_in_the_orm() {
    let _g = live_lock().lock().await;
    for p in places("the_schema_of_a_runtime_table_works_in_the_orm").await {
        let (e, at) = (&p.editor, p.label);
        let goods = stocked(e).await;
        if let Some(b) = &p.other {
            let theirs = stocked(b).await;
            assert_eq!(cell(&theirs, 1, "stock", b).await, 5, "{at}");
        }
        let one_less = || {
            let value = Expr::BinOp {
                left: Box::new(Expr::Column("stock")),
                op: BinOp::Sub,
                right: Box::new(Expr::Literal(SqlValue::I32(1))),
            };
            let rows = WhereExpr::Predicate(Filter::new("stock", Op::Gte, SqlValue::I32(1)));
            UpdateQuery::new(goods.schema(), vec![Assignment::new("stock", value)], rows)
        };
        let n = sql::update_on(&one_less(), e.pool()).await.unwrap();
        assert_eq!(n, 2, "{at}");
        let mut tx = sql::transaction_pool(e.pool()).await.unwrap();
        let n = sql::update_on(&one_less(), &mut tx).await.unwrap();
        assert_eq!(n, 2, "{at}");
        // The typed update in the same transaction.
        let set = [("sold", f("sold + 1"))];
        let n = goods.objects().update_on(&set, &mut tx).await.unwrap();
        assert_eq!(n, 2, "{at}");
        tx.commit().await.unwrap();
        assert_eq!(cell(&goods, 1, "sold", e).await, 1, "{at}");
        assert_eq!(cell(&goods, 1, "stock", e).await, 3, "{at}");
        if let Some(b) = &p.other {
            let theirs = model(b, "ud_goods").await;
            assert_eq!(cell(&theirs, 1, "stock", b).await, 5, "{at}: the neighbour");
        }
        // A connection that names no tenant says so.
        #[cfg(feature = "postgres")]
        if goods.schema().table_schema.is_some() {
            use rustango::sql::Dialect as _;
            let bare = rustango::sql::Postgres.compile_update(&one_less());
            let why = bare.unwrap_err().to_string();
            assert!(why.contains("names no schema-mode tenant"), "{at}: {why}");
        }
    }
}

/// MariaDB stores JSON of 31 levels: a deeper formula is refused in words.
#[tokio::test]
async fn a_formula_too_deep_to_store_changes_nothing() {
    let _g = live_lock().lock().await;
    for p in places("a_formula_too_deep_to_store_changes_nothing").await {
        let (e, at) = (&p.editor, p.label);
        let deep = (0..14).fold("a".to_owned(), |x, _| format!("lower({x})"));
        let spec = table("ud_deep", vec![text("a", 9)]);
        let spec = spec.calculated(id("b"), f(&deep)).unwrap();
        match e.create(&spec, "").await {
            Ok(_) => {}
            Err(why) => {
                refused!(Err::<(), _>(why), InvalidSpec, at);
                let made = e.create(&table("ud_deep", vec![text("a", 9)]), "").await;
                assert!(made.is_ok(), "{at}: nothing is left of it");
            }
        }
    }
}

/// Rows without a number to read them by are read in one go, so the page takes
/// only so many of them.
#[cfg(feature = "console")]
#[tokio::test]
async fn a_page_exports_only_so_many_rows_in_one_go() {
    use crate::{DynExpr, DynQuerySpec};
    let _g = live_lock().lock().await;
    for p in places("a_page_exports_only_so_many_rows_in_one_go").await {
        let (e, at) = (&p.editor, p.label);
        // This admin knows no tenant, and there a schema is needed.
        if at == "pg schema tenant" {
            continue;
        }
        let spec = table("ud_goods", vec![text("a", 9)]);
        e.create(&spec, "").await.unwrap();
        let goods = model(e, "ud_goods").await;
        for a in ["few", "many"] {
            goods
                .insert(&row(json!({ "a": a })), e.pool())
                .await
                .unwrap();
        }
        let q = |s: &str| p.ddl.dialect().quote_ident(s);
        for _ in 0..17 {
            let (t, a) = (q("ud_goods"), q("a"));
            let more = format!("INSERT INTO {t} ({a}) SELECT {a} FROM {t} WHERE {a} = 'many'");
            raw(&more, &p.ddl).await;
        }
        let a = DynExpr::parse("a").unwrap();
        let view = DynQuerySpec::new(id("ud_goods")).show(id("a"), a);
        let app = DynReader::app();
        e.create_view(&id("ud_all"), &view, "", &app).await.unwrap();
        let admin = admin(&p);
        let file = async |uri: &str| {
            let req = Request::builder().uri(uri).body(Body::empty());
            let res = tower::ServiceExt::oneshot(admin.clone(), req.unwrap()).await;
            let res = res.unwrap();
            let status = res.status().as_u16();
            let body = body::to_bytes(res.into_body(), 4 << 20).await.unwrap();
            (status, String::from_utf8_lossy(&body).into_owned())
        };
        let (status, body) = file("/ud_all/__data/export.csv").await;
        assert_eq!(status, 409, "{at}: {}", body.len());
        assert!(
            body.contains("100,000 rows") && body.contains("summary table"),
            "{at}: {body}"
        );
        let (status, body) = file("/ud_all/__data/export.csv?a=few").await;
        assert_eq!((status, body.as_str()), (200, "a\nfew\n"), "{at}");
        // A table is read in parts, however long it is.
        let (status, body) = file("/ud_goods/__data/export.csv").await;
        assert_eq!((status, body.lines().count()), (200, 131_074), "{at}");
    }
}

/// A database that is away is a 503 on each page, as elsewhere in the admin.
#[cfg(feature = "console")]
#[tokio::test]
async fn a_database_that_is_away_is_a_503() {
    use rustango::__dynmodels::{FindLinks as _, LinksError};
    let _g = live_lock().lock().await;
    for p in places("a_database_that_is_away_is_a_503").await {
        // The others share their connections with the registry.
        if p.other.is_some() {
            continue;
        }
        let (e, at) = (&p.editor, p.label);
        let old = table("ud_goods", vec![text("about", 50)]);
        e.create(&old, "").await.unwrap();
        let goods = model(e, "ud_goods").await;
        let app = admin(&p);
        for uri in ["/ud_goods", "/dyn_table"] {
            let (status, _, body) = asked(&app, uri).await;
            assert_eq!(status, 200, "{at}: {uri}: {body}");
        }
        e.pool().close().await;
        for uri in ["/ud_goods", "/dyn_table"] {
            let (status, again, body) = asked(&app, uri).await;
            assert_eq!((status, again), (503, true), "{at}: {uri}: {body}");
        }
        let links = goods.links_or_why(e.pool()).await;
        assert!(matches!(links, Err(LinksError::Database(_))), "{at}");
    }
}
