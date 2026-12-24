//! Formulas with a name, in every place.

use rustango::sql::raw_query_pool;
use rustango::testkit::matrix::live_lock;
use serde_json::{json, Value};

use super::tests::{col, id, model, places, raw, refused, row, table, text, Place};
use super::*;
use crate::{DynArg, DynCheck, DynFormula, DynTotal, DynType};

fn money(name: &str) -> DynArg {
    DynArg::decimal(id(name), 10, 2)
}

fn margin(formula: &str) -> DynFormula {
    let args = vec![money("price"), money("cost")];
    DynFormula::new(id("margin"), args, DynExpr::parse(formula).unwrap()).unwrap()
}

async fn all(e: &TableEditor, name: &str) -> Vec<Value> {
    let rows = model(e, name).await.objects().fetch(e.pool()).await;
    let rows = rows.unwrap_or_else(|x| panic!("{name}: {x}")).into_iter();
    rows.map(|r| {
        let mut r = r.into_map();
        r.remove("id");
        Value::Object(r)
    })
    .collect()
}

/// Goods with a calculated `gain`, a rule, a view and a summary table, which
/// all call `margin`.
async fn goods(p: &Place) {
    let (e, at) = (&p.editor, p.label);
    let ok = |x: DynModelError| -> DynModelError { panic!("{at}: {x}") };
    let made = e.create_function(&margin("price - cost"), "Margin").await;
    assert_eq!(made.map_err(ok).unwrap().version, 1, "{at}");
    let all = e.functions().await.unwrap();
    let total = all.parse("margin(price, cost) * n").unwrap();
    let args = vec![
        money("price"),
        money("cost"),
        DynArg::new(id("n"), DynType::I64),
    ];
    let total = DynFormula::new(id("gain"), args, total).unwrap();
    e.create_function(&total, "").await.map_err(ok).unwrap();

    let all = e.functions().await.unwrap();
    let cash = |n: &str| col(n, DynType::Decimal).decimal(12, 4);
    let spec = table(
        "ud_goods",
        vec![
            text("name", 20),
            cash("price"),
            cash("cost"),
            col("n", DynType::I32),
        ],
    )
    .calculated(id("gain"), all.parse("gain(price, cost, n)").unwrap())
    .unwrap()
    .check(DynCheck::new(
        id("ud_goods_no_loss"),
        all.parse_condition("margin(price, cost) >= 0").unwrap(),
    ));
    e.create(&spec, "").await.map_err(ok).unwrap();
    let q = DynQuerySpec::new(id("ud_goods"))
        .show(id("name"), DynExpr::column(id("name")))
        .show(id("one"), all.parse("margin(price, cost)").unwrap())
        .only(all.parse_condition("margin(price, cost) > 1").unwrap());
    e.create_view(&id("ud_best"), &q, "", &DynReader::app())
        .await
        .map_err(ok)
        .unwrap();
    let q = DynQuerySpec::new(id("ud_goods")).total(
        id("sum"),
        DynTotal::Sum,
        all.parse("gain(price, cost, 1)").unwrap(),
    );
    e.create_summary(&id("ud_sums"), &q, "", &DynReader::app())
        .await
        .map_err(ok)
        .unwrap();
    let m = model(e, "ud_goods").await;
    for (name, price, cost, n) in [("pen", "10.0050", "3", 2), ("cup", "4", "3.5", 1)] {
        let new = row(json!({"name": name, "price": price, "cost": cost, "n": n}));
        m.insert(&new, e.pool()).await.map_err(ok).unwrap();
    }
}

async fn gains(e: &TableEditor) -> Vec<Value> {
    let rows = model(e, "ud_goods").await.objects().order_by_asc("id");
    let rows = rows.fetch(e.pool()).await.unwrap().into_iter();
    rows.map(|r| r.get("gain").unwrap().clone()).collect()
}

/// `sql` with one text answer, as another tool of the tenant asks it.
async fn told(sql: &str, e: &TableEditor) -> String {
    let rows: Vec<(String,)> = raw_query_pool(sql, Vec::new(), e.pool()).await.unwrap();
    rows.into_iter().next().unwrap().0
}

#[tokio::test]
async fn a_formula_with_a_name_works_everywhere() {
    let _g = live_lock().lock().await;
    for p in places("a_formula_with_a_name_works_everywhere").await {
        let (e, at) = (&p.editor, p.label);
        goods(&p).await;
        // 10.0050 is 10.01 for `margin`, which takes 2 places.
        assert_eq!(gains(e).await, [json!("14.02"), json!("0.50")], "{at}");
        assert_eq!(
            all(e, "ud_best").await,
            [json!({"name": "pen", "one": "7.01"})],
            "{at}"
        );
        e.refresh(&id("ud_sums")).await.unwrap();
        assert_eq!(all(e, "ud_sums").await, [json!({"sum": "7.51"})], "{at}");
        let goods = model(e, "ud_goods").await;
        let loss = row(json!({"name": "x", "price": "1", "cost": "2", "n": 1}));
        assert!(goods.insert(&loss, e.pool()).await.is_err(), "{at}");
        let set = [(
            "cost",
            e.functions()
                .await
                .unwrap()
                .parse("margin(price, 1)")
                .unwrap(),
        )];
        let rows = goods.objects().filter("name", "pen");
        assert_eq!(rows.update(&set, e.pool()).await.unwrap(), 1, "{at}");
        assert_eq!(
            gains(e).await[0],
            json!("2.00"),
            "{at}: 10.01 - 9.01, two of them"
        );

        let postgres = p.label.starts_with("p");
        if postgres {
            assert_eq!(
                told("SELECT ud_gain(10.0050, 3, 2)::text", e).await,
                "14.02",
                "{at}"
            );
        }

        // Another definition changes all of it.
        let half = margin("(price - cost) * 0.5");
        let changed = e
            .change_function(&half)
            .await
            .unwrap_or_else(|x| panic!("{at}: {x}"));
        assert_eq!(changed.version, 2, "{at}");
        assert_eq!(gains(e).await, [json!("1.000"), json!("0.250")], "{at}");
        assert_eq!(
            all(e, "ud_best").await,
            Vec::<Value>::new(),
            "{at}: 0.5 is not over 1"
        );
        e.refresh(&id("ud_sums")).await.unwrap();
        assert_eq!(all(e, "ud_sums").await, [json!({"sum": "0.750"})], "{at}");
        if postgres {
            assert_eq!(
                told("SELECT ud_gain(10, 3, 2)::text", e).await,
                "7.000",
                "{at}"
            );
        }
        for name in ["ud_goods", "ud_best", "ud_sums"] {
            e.check(&id(name))
                .await
                .unwrap_or_else(|x| panic!("{at}: {name}: {x}"));
        }
        // The same again finds nothing to do.
        let before = e.get("ud_goods").await.unwrap().version;
        assert_eq!(e.change_function(&half).await.unwrap().version, 2, "{at}");
        assert_eq!(e.get("ud_goods").await.unwrap().version, before, "{at}");
        let past = e.function_history("margin", 9).await.unwrap();
        assert_eq!(past.len(), 2, "{at}");
        assert!(past[0].before.is_some() && past[1].before.is_none(), "{at}");
    }
}

#[tokio::test]
async fn a_formula_in_use_stays_right() {
    let _g = live_lock().lock().await;
    for p in places("a_formula_in_use_stays_right").await {
        let (e, at) = (&p.editor, p.label);
        goods(&p).await;
        let why = refused!(e.drop_function(&id("margin")).await, StillUsed, at);
        for by in ["formula gain", "table ud_goods", "view ud_best"] {
            assert!(why.contains(by), "{at}: {why}");
        }
        // The nested one counts for the summary table too.
        assert!(why.contains("summary table ud_sums"), "{at}: {why}");
        refused!(
            e.create_function(&margin("cost - price"), "").await,
            Exists,
            at
        );
        refused!(e.drop_function(&id("none")).await, NotFound, at);

        // Nothing changes when one of them cannot follow.
        for (name, formula) in [
            ("margin", "if(price > cost, 'yes', 'no')"),
            ("gain", "if(price > cost, 'yes', text(n))"),
        ] {
            let mut to = e.functions().await.unwrap().get(name).unwrap().clone();
            to.formula = DynExpr::parse(formula).unwrap();
            let why = refused!(e.change_function(&to).await, InvalidSpec, at);
            let who = if name == "margin" {
                "gain"
            } else {
                "summary table ud_sums"
            };
            assert!(why.contains(who), "{at}: {why}");
        }
        assert_eq!(gains(e).await, [json!("14.02"), json!("0.50")], "{at}");
        assert_eq!(
            e.functions().await.unwrap().get("margin"),
            Some(&margin("price - cost"))
        );

        // A page that was open before the change does not bring the old one back.
        let old = e
            .functions()
            .await
            .unwrap()
            .parse("margin(price, 1)")
            .unwrap();
        // The table is not as it should be, so it does not follow at first.
        let q = |s: &str| p.ddl.dialect().quote_ident(s);
        let column = format!(
            "ALTER TABLE {} ADD COLUMN {} INTEGER",
            q("ud_goods"),
            q("odd")
        );
        raw(&column, &p.ddl).await;
        let more = margin("price - cost + 1");
        refused!(e.change_function(&more).await, Drifted, at);
        assert_eq!(gains(e).await, [json!("14.02"), json!("0.50")], "{at}");
        let column = format!("ALTER TABLE {} DROP COLUMN {}", q("ud_goods"), q("odd"));
        raw(&column, &p.ddl).await;
        e.change_function(&more)
            .await
            .unwrap_or_else(|x| panic!("{at}: {x}"));
        assert_eq!(gains(e).await, [json!("16.02"), json!("1.50")], "{at}");
        let one = e.set_formula(&id("ud_goods"), &id("more"), old).await;
        let why = refused!(one, InvalidSpec, at);
        assert!(why.contains("was changed"), "{at}: {why}");

        if p.label.starts_with("p") {
            // Another tool's function stays its own.
            raw(
                "CREATE FUNCTION ud_alien(n int) RETURNS int LANGUAGE sql AS 'SELECT 1'",
                &p.ddl,
            )
            .await;
            let args = vec![DynArg::new(id("n"), DynType::I64)];
            let alien = DynFormula::new(id("alien"), args, DynExpr::parse("n").unwrap()).unwrap();
            refused!(e.create_function(&alien, "").await, Exists, at);
            assert_eq!(told("SELECT ud_alien(5)::text", e).await, "1", "{at}");
        }
        if let Some(other) = &p.other {
            assert_eq!(other.functions().await.unwrap().iter().count(), 0, "{at}");
            other
                .create_function(&margin("price - cost"), "")
                .await
                .unwrap();
        }
        for name in ["ud_best", "ud_sums", "ud_goods"] {
            e.drop_table(&id(name), DataLoss::Allow).await.unwrap();
        }
        let used = e
            .functions()
            .await
            .unwrap()
            .parse("gain(price, cost, 1)")
            .unwrap();
        for name in ["gain", "margin"] {
            e.drop_function(&id(name))
                .await
                .unwrap_or_else(|x| panic!("{at}: {x}"));
        }
        if p.label.starts_with("p") {
            let left = "SELECT count(*)::text FROM pg_proc WHERE pronamespace = \
                        current_schema()::regnamespace AND proname LIKE 'ud\\_%'";
            assert_eq!(told(left, e).await, "1", "{at}: the other tool's");
        }
        let spec = table(
            "ud_late",
            vec![col("price", DynType::I64), col("cost", DynType::I64)],
        );
        let spec = spec.calculated(id("g"), used).unwrap();
        let why = refused!(e.create(&spec, "").await, InvalidSpec, at);
        assert!(why.contains("there is no formula"), "{at}: {why}");
        assert_eq!(e.functions().await.unwrap().iter().count(), 0, "{at}");
    }
}
