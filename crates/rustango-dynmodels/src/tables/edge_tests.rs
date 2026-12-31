//! Data at the edges: large files and tables, nested functions, deleted rows.

#[cfg(feature = "postgres")]
use rustango::sql;
use std::io::Cursor;

use rustango::core::SqlValue;
use rustango::sql::DialectKind;
use rustango::testkit::matrix::live_lock;
use serde_json::{json, Value};

use super::tests::{col, f, id, model, places, refused, row, table, text};
use super::*;
use crate::{CsvExport, CsvImport, DynIndex, DynModelError, DynOnDelete, DynType, ReflectOptions};

fn file(text: String) -> Cursor<Vec<u8>> {
    Cursor::new(text.into_bytes())
}

/// The limit is for one line, however many lines there are.
#[test]
fn a_long_file_has_no_long_line() {
    for end in ["\n", "\r\n"] {
        let mut text = format!("name,n{end}");
        for n in 0..60_000 {
            text += &format!("Ada,{n}{end}");
        }
        let csv = CsvImport::new().max_line(1000);
        let columns = csv.columns(file(text.clone())).unwrap();
        assert_eq!(columns.len(), 2);
        let mut sheet = sheet::Sheet::open(file(text.clone()), b',', 1000, 1 << 30, 9).unwrap();
        let mut lines = 0;
        while let Some(line) = sheet.next().unwrap_or_else(|e| panic!("{end:?}: {e}")) {
            lines += 1;
            assert_eq!(line.line, lines + 1);
        }
        assert_eq!(lines, 60_000);
        // An open quote after all of them is still one line too long.
        let open = format!("{text}\"open{end}{}", format!("x,1{end}").repeat(5000));
        let mut sheet = sheet::Sheet::open(file(open), b',', 1000, 1 << 30, 9).unwrap();
        let why = loop {
            match sheet.next() {
                Ok(Some(_)) => {}
                Ok(None) => panic!("{end:?}: the quote was closed"),
                Err(e) => break e.to_string(),
            }
        };
        assert!(why.contains("line 60002: it is longer than"), "{why}");
    }
}

/// A key of any size is read on after the first 1000 rows.
#[tokio::test]
async fn a_long_table_is_exported_by_every_key() {
    let _g = live_lock().lock().await;
    for p in places("a_long_table_is_exported_by_every_key").await {
        let (e, at) = (&p.editor, p.label);
        for ty in [DynType::I16, DynType::I32, DynType::I64] {
            let mut key = col("id", ty).primary_key();
            if ty != DynType::I16 {
                key = key.auto();
            }
            let spec = DynModelSpec::new(id("ud_long"), vec![key, col("n", DynType::I64)]);
            if ty == DynType::I16 && e.target.kind() == DialectKind::Sqlite {
                let said = refused!(e.create(&spec, "").await, InvalidSpec, at);
                assert!(said.contains("SQLite always numbers"), "{at}: {said}");
                continue;
            }
            e.create(&spec, "").await.unwrap();
            let long = model(e, "ud_long").await;
            let of = |n: i64| match ty {
                DynType::I16 => row(json!({"id": n + 1, "n": n})),
                _ => row(json!({"n": n})),
            };
            let rows: Vec<_> = (0..2500).map(of).collect();
            long.insert_many(&rows, e.pool()).await.unwrap();
            let mut out = Vec::new();
            let csv = CsvExport::new();
            let done = csv.write(long.objects(), &mut out, e.pool()).await;
            let done = done.unwrap_or_else(|x| panic!("{at} {ty:?}: {x}"));
            assert_eq!(done, 2500, "{at} {ty:?}");
            assert_eq!(String::from_utf8(out).unwrap().lines().count(), 2501);
            e.drop_table(&id("ud_long"), DataLoss::Allow).await.unwrap();
        }
    }
}

/// A JSON text keeps its quotes: safe in a spreadsheet, and JSON again.
#[tokio::test]
async fn json_goes_out_and_comes_back() {
    let _g = live_lock().lock().await;
    for p in places("json_goes_out_and_comes_back").await {
        let (e, at) = (&p.editor, p.label);
        let columns = vec![col("extra", DynType::Json).nullable()];
        e.create(&table("ud_json", columns), "").await.unwrap();
        let m = model(e, "ud_json").await;
        let all = [
            json!("=1+1"),
            json!("a"),
            json!(-5),
            json!({"a": [1, "=2"]}),
        ];
        for v in &all {
            let one = row(json!({ "extra": v }));
            m.insert(&one, e.pool()).await.unwrap();
        }
        let rows = || m.objects().order_by_asc("id");
        for csv in [CsvExport::new(), CsvExport::new().raw()] {
            let mut out = Vec::new();
            let query = rows().columns(&["extra"]);
            csv.write(query, &mut out, e.pool()).await.unwrap();
            let text = String::from_utf8(out).unwrap();
            let want =
                "extra\n\"\"\"=1+1\"\"\"\n\"\"\"a\"\"\"\n-5\n\"{\"\"a\"\":[1,\"\"=2\"\"]}\"\n";
            assert_eq!(text, want, "{at}");
            m.objects().delete(e.pool()).await.unwrap();
            let read = CsvImport::new().run(&m, file(text), e.pool()).await;
            assert_eq!(read.unwrap().saved, 4, "{at}");
            let back = rows().fetch(e.pool()).await.unwrap();
            let back: Vec<_> = back
                .iter()
                .map(|r| r.get("extra").unwrap().clone())
                .collect();
            assert_eq!(back, all, "{at}");
        }
    }
}

/// MySQL updates the row of any unique index, so a row that only another index
/// finds is refused before a write; elsewhere it is an error of its own.
#[tokio::test]
async fn an_update_by_key_hits_no_other_row() {
    let _g = live_lock().lock().await;
    for p in places("an_update_by_key_hits_no_other_row").await {
        let (e, at) = (&p.editor, p.label);
        let mysql = e.target.kind() == DialectKind::Mysql;
        let spec = table(
            "ud_slots",
            vec![text("code", 20).unique(), col("n", DynType::I64).default(1)],
        );
        let spec = spec.calculated(id("twice"), f("n * 2")).unwrap();
        let on = |name: &str, columns: &[&str]| {
            DynIndex::new(id(name), columns.iter().map(|c| id(c)).collect()).unique()
        };
        // With the number of the row in it, an index never finds another one.
        let spec = spec.index(on("ud_slots_id_n", &["id", "n"]));
        e.create(&spec, "").await.unwrap();
        let slots = model(e, "ud_slots").await;
        let (a, b) = (row(json!({"code": "a"})), row(json!({"code": "b"})));
        // The key alone: saved once, and the same again.
        for _ in 0..2 {
            let done = slots.upsert_many(&[a.clone()], &["code"], e.pool()).await;
            assert_eq!(done.unwrap_or_else(|x| panic!("{at}: {x}")), 1, "{at}");
        }
        assert_eq!(slots.objects().count(e.pool()).await.unwrap(), 1, "{at}");

        let index = on("ud_slots_twice", &["twice"]);
        e.add_index(&id("ud_slots"), index).await.unwrap();
        let slots = model(e, "ud_slots").await;
        let clash = [b.clone(), row(json!({"code": "b", "n": 1}))];
        for one in clash {
            let done = slots.upsert_many(&[one], &["code"], e.pool()).await;
            if mysql {
                let said = refused!(done, NotUnique, at);
                assert!(said.contains("`twice` is unique too"), "{at}: {said}");
            } else {
                let said = refused!(done, Row, at);
                assert!(said.starts_with("row 1: "), "{at}: {said}");
            }
        }
        let rows = slots.objects().fetch(e.pool()).await.unwrap();
        let codes: Vec<_> = rows.iter().map(|r| r.get("code").unwrap()).collect();
        assert_eq!(codes, [&json!("a")], "{at}");
    }
}

/// A row marked as deleted is told of, and stays as it is.
#[tokio::test]
async fn an_update_by_key_leaves_a_deleted_row_alone() {
    let _g = live_lock().lock().await;
    for p in places("an_update_by_key_leaves_a_deleted_row_alone").await {
        let (e, at) = (&p.editor, p.label);
        let spec = table(
            "ud_people",
            vec![
                text("mail", 40),
                text("town", 20),
                col("points", DynType::I64).default(0),
                col("deleted_at", DynType::DateTime).nullable(),
            ],
        );
        let pair = DynIndex::new(id("ud_people_key"), vec![id("mail"), id("town")]).unique();
        e.create(&spec.index(pair), "").await.unwrap();
        let opts = ReflectOptions::default().soft_delete("deleted_at");
        let people = e.model("ud_people", opts).await.unwrap();
        let (pool, by) = (e.pool(), ["mail", "town"]);
        let one =
            |mail: &str, points: i64| row(json!({"mail": mail, "town": "x", "points": points}));
        let rows: Vec<_> = (0..450).map(|n| one(&format!("p{n}"), 1)).collect();
        people.insert_many(&rows, pool).await.unwrap();
        let gone = people.objects().filter("mail", "p430").first(pool).await;
        let gone = gone.unwrap().unwrap().get("id").unwrap().as_i64().unwrap();
        assert!(people.delete(gone, pool).await.unwrap(), "{at}");

        // Nothing of the call is saved, and the reason names the row.
        let all: Vec<_> = (0..450).map(|n| one(&format!("p{n}"), 2)).collect();
        let said = refused!(people.upsert_many(&all, &by, pool).await, Row, at);
        assert!(said.starts_with("row 431: "), "{at}: {said}");
        assert!(said.contains("is deleted"), "{at}: {said}");
        let twos = people.objects().filter("points", 2_i64);
        assert_eq!(twos.count(pool).await.unwrap(), 0, "{at}");
        // Nor can the mark be taken off this way, in a later run of rows.
        let mut back = one("p430", 3);
        back.insert("deleted_at".to_owned(), Value::Null);
        let said = refused!(
            people.upsert_many(&[one("p1", 3), back], &by, pool).await,
            Row,
            at
        );
        assert!(said.starts_with("row 2: "), "{at}: {said}");

        let text = "mail,town,points\np1,x,5\np430,x,5\nnew,x,5\n".to_owned();
        let csv = CsvImport::new().update_by(&by);
        let none = csv.run(&people, file(text.clone()), pool).await;
        let said = refused!(none, NotImported, at);
        assert!(said.contains("line 3: "), "{at}: {said}");
        let some = csv.keep_good_rows().run(&people, file(text), pool).await;
        let some = some.unwrap();
        assert_eq!((some.saved, some.refused), (2, 1), "{at}");
        assert_eq!(some.problems[0].line, 3, "{at}");
        assert!(
            some.problems[0].why.contains("is deleted"),
            "{at}: {some:?}"
        );
        let plain = model(e, "ud_people").await;
        let still = plain.get(gone, pool).await.unwrap().unwrap();
        assert_eq!(still.get("points"), Some(&json!(1)), "{at}");
        assert!(!still.get("deleted_at").unwrap().is_null(), "{at}");
    }
}

/// Small whole numbers do not run over inside a function, and small floats
/// keep the digits of a large one, as the formula's type says.
#[tokio::test]
async fn a_formula_calculates_in_its_own_type() {
    let _g = live_lock().lock().await;
    for p in places("a_formula_calculates_in_its_own_type").await {
        let (e, at) = (&p.editor, p.label);
        let mut spec = table(
            "ud_wide",
            vec![
                col("qty", DynType::I32).nullable(),
                col("rate", DynType::F32).nullable(),
                col("day", DynType::Date).nullable(),
                col("at", DynType::DateTime).nullable(),
            ],
        );
        for (name, formula) in [
            ("a", "coalesce(qty, 0) * qty"),
            ("b", "if(qty > 0, qty, 0) * qty"),
            ("c", "nullif(qty, 0) + 2000000000 + qty"),
            ("d", "abs(qty) * qty"),
            ("r", "rate * rate"),
            ("s", "coalesce(rate, 0) * rate"),
            ("y", "start_of_year(day)"),
            ("q", "start_of_quarter(day)"),
            ("m", "start_of_month(day)"),
            ("ym", "start_of_year(at)"),
            ("qm", "start_of_quarter(at)"),
            ("mm", "start_of_month(at)"),
        ] {
            spec = spec.calculated(id(name), f(formula)).unwrap();
        }
        e.create(&spec, "").await.unwrap();
        let wide = model(e, "ud_wide").await;
        let one = row(json!({"qty": 100_000, "rate": 0.1}));
        let saved = wide.insert(&one, e.pool()).await;
        let saved = saved.unwrap_or_else(|x| panic!("{at}: {x}"));
        for (name, want) in [
            ("a", 10_000_000_000_i64),
            ("b", 10_000_000_000),
            ("c", 2_000_200_000),
            ("d", 10_000_000_000),
        ] {
            assert_eq!(saved.get(name), Some(&json!(want)), "{at} {name}");
        }
        for name in ["r", "s"] {
            let got = saved.get(name).unwrap().as_f64().unwrap();
            let want = f64::from(0.1_f32) * f64::from(0.1_f32);
            assert!((got - want).abs() < 1e-12, "{at} {name}: {got}");
        }
        for (day, starts) in [
            ("0001-05-20", ["0001-01-01", "0001-04-01", "0001-05-01"]),
            ("0050-11-20", ["0050-01-01", "0050-10-01", "0050-11-01"]),
            ("0099-12-31", ["0099-01-01", "0099-10-01", "0099-12-01"]),
            ("0100-03-31", ["0100-01-01", "0100-01-01", "0100-03-01"]),
            ("2024-02-29", ["2024-01-01", "2024-01-01", "2024-02-01"]),
            ("9999-12-31", ["9999-01-01", "9999-10-01", "9999-12-01"]),
        ] {
            let time = format!("{day}T23:59:59Z");
            let one = row(json!({"day": day, "at": time}));
            let saved = wide.insert(&one, e.pool()).await;
            let saved = saved.unwrap_or_else(|x| panic!("{at} {day}: {x}"));
            let got = ["y", "q", "m"].map(|c| saved.get(c).unwrap().clone());
            assert_eq!(got, starts.map(Value::from), "{at} {day}");
            let got = ["ym", "qm", "mm"].map(|c| saved.get(c).unwrap().clone());
            assert_eq!(got, starts.map(Value::from), "{at} {time}");
            let back = saved.get("at").unwrap().as_str().unwrap();
            assert!(back.starts_with(&time[..19]), "{at}: {back} for {time}");
        }
    }
}

/// Only the model store keeps names for good: joins, formulas, checks and
/// indexes of ever new names add nothing beside it.
#[tokio::test]
async fn new_names_fill_no_memory_but_the_models_own() {
    let _g = live_lock().lock().await;
    let test = "new_names_fill_no_memory_but_the_models_own";
    let p = places(test).await.swap_remove(0);
    let e = &p.editor;
    let shop = table("ud_shop", vec![text("town", 20)]);
    e.create(&shop, "").await.unwrap();
    let shops = model(e, "ud_shop").await;
    let mut before = None;
    for n in 0..5 {
        let (to, x) = (format!("shop{n}_id"), format!("x{n}"));
        let to_shop = col(&to, DynType::I64).references(id("ud_shop"), DynOnDelete::Restrict);
        let ready = |x: &str| crate::DynCondition::parse(&format!("{x} > 5")).unwrap();
        let spec = table(&format!("ud_sale{n}"), vec![to_shop, col(&x, DynType::I64)]);
        let spec = spec.calculated(id("next"), f(&format!("{x} + 1"))).unwrap();
        let index = DynIndex::new(id(&format!("ud_ix{n}")), vec![id(&to)]).only(ready(&x));
        let check = crate::DynCheck::new(id(&format!("ud_ck{n}")), ready(&x));
        e.create(&spec.index(index).check(check), "").await.unwrap();
        let sales = model(e, &format!("ud_sale{n}")).await;
        let query = sales.objects().join(&to, &shops);
        let town = format!("shop{n}.town");
        let query = query.columns(&["id", town.as_str()]).order_by_asc(&town);
        query.fetch(e.pool()).await.unwrap();
        // The first round also builds what is made once.
        let beside = rustango::__dynmodels::leaked_bytes() - crate::model::interner().used();
        assert_eq!(*before.get_or_insert(beside), beside, "round {n}");
    }
}

fn ok<'a, T>(at: &'a str, what: &'a str) -> impl FnOnce(DynModelError) -> T + 'a {
    move |x| panic!("{at}, {what}: {x}")
}

/// Every way to a row of `ud_sale`, joined to `ud_shop`: numbers have the type
/// `n`, and keys the type `key`.
async fn use_both(e: &TableEditor, n: DynType, key: DynType, at: &str) {
    let pool = e.pool();
    let value = |v: i64, ty: DynType| crate::DynValue::Int(v).as_type(ty.field_type()).unwrap();
    let int = |v: SqlValue| match v {
        SqlValue::I32(v) => i64::from(v),
        SqlValue::I64(v) => v,
        other => panic!("{other:?}"),
    };
    let (shops, sales) = (model(e, "ud_shop").await, model(e, "ud_sale").await);
    let shop = shops.insert(&row(json!({"n": 7})), pool).await;
    let shop = shop
        .unwrap_or_else(ok(at, "insert"))
        .get("id")
        .unwrap()
        .as_i64()
        .unwrap();
    let one = |code: &str, x: i64| row(json!({"code": code, "x": x, "shop_id": shop}));
    sales
        .objects()
        .delete(pool)
        .await
        .unwrap_or_else(ok(at, "delete all"));
    let many = [one("a", 1), one("b", 2), one("c", 3)];
    sales
        .insert_many(&many, pool)
        .await
        .unwrap_or_else(ok(at, "bulk"));
    let some = [one("a", 5), one("d", 4)];
    sales
        .upsert_many(&some, &["code"], pool)
        .await
        .unwrap_or_else(ok(at, "upsert"));
    let five = || sales.objects().filter("x", value(5, n));
    let found = five().first(pool).await.unwrap_or_else(ok(at, "filter"));
    let found = found.unwrap().get("id").unwrap().as_i64().unwrap();
    assert_eq!(five().count(pool).await.unwrap_or_else(ok(at, "count")), 1);
    sales
        .get(value(found, key), pool)
        .await
        .unwrap_or_else(ok(at, "get"))
        .unwrap();
    let patch = row(json!({"x": 6}));
    let done = sales.update(value(found, key), &patch, pool).await;
    done.unwrap_or_else(ok(at, "update")).unwrap();
    let two = sales.objects().filter("x", value(2, n));
    two.update(&patch, pool)
        .await
        .unwrap_or_else(ok(at, "update many"));
    // The value is one of the other table's.
    let joined = || sales.objects().join("shop_id", &shops);
    let of = joined()
        .filter("shop.n", value(7, n))
        .filter("x", value(6, n));
    let of = of.columns(&["id", "x", "shop.n"]).fetch(pool).await;
    let of = of.unwrap_or_else(ok(at, "join"));
    assert_eq!(of.len(), 2, "{at}");
    assert_eq!(of[0].get("shop.n"), Some(&json!(7)), "{at}");
    let total = joined()
        .values(&["shop.n"])
        .annotate("s", crate::aggregates::sum("x"));
    let total = total.fetch(pool).await.unwrap_or_else(ok(at, "totals"));
    assert_eq!(int(total[0]["s"].clone()), 19, "{at}");

    let mut out = Vec::new();
    let query = sales
        .objects()
        .filter("x", value(6, n))
        .columns(&["code", "x", "shop_id"]);
    let csv = CsvExport::new();
    let done = csv.write(query.order_by_asc("code"), &mut out, pool).await;
    done.unwrap_or_else(ok(at, "export"));
    let text = String::from_utf8(out).unwrap();
    let want = format!("code,x,shop_id\na,6,{shop}\nb,6,{shop}\n");
    assert_eq!(text, want, "{at}");
    let csv = CsvImport::new().update_by(&["code"]);
    csv.run(&sales, file(text), pool)
        .await
        .unwrap_or_else(ok(at, "import"));
    sales
        .delete(value(found, key), pool)
        .await
        .unwrap_or_else(ok(at, "delete"));

    #[cfg(any(feature = "admin", feature = "tenancy"))]
    over_http(&sales, pool, at).await;
}

/// By a filter and by the key.
#[cfg(any(feature = "admin", feature = "tenancy"))]
async fn over_http(sales: &DynModel, pool: &rustango::sql::Pool, at: &str) {
    let public = |v: crate::DynView| {
        v.filter_fields(&["x"])
            .map(|v| v.read_only().public_reads())
    };
    let specs = crate::DynSpecs::new::<DynTable>("ud_")
        .unwrap()
        .view(public);
    let app = crate::DynRouter::new(specs).access(crate::DynAccess::Public);
    let app = app.router("/api", pool.clone());
    let left = sales.objects().first(pool).await.unwrap().unwrap();
    let left = left.get("id").unwrap().clone();
    for uri in [
        "/api/ud_sale?x=3".to_owned(),
        format!("/api/ud_sale/{left}"),
    ] {
        let req = axum::http::Request::get(&uri)
            .body(axum::body::Body::empty())
            .unwrap();
        let res = tower::ServiceExt::oneshot(app.clone(), req).await.unwrap();
        assert_eq!(res.status(), 200, "{at}: {uri}");
    }
}

/// One server changes the types; the other one goes on with connections that
/// ran every statement for the old ones.
#[tokio::test]
async fn a_warm_server_reads_and_writes_the_new_types() {
    let _g = live_lock().lock().await;
    for p in places("a_warm_server_reads_and_writes_the_new_types").await {
        let (a, at) = (&p.editor, p.label);
        // Plain SQLite has one server.
        let b = p.server.as_ref().unwrap_or(a);
        let spec = |n: DynType, key: DynType| {
            let id_of = || col("id", key).primary_key().auto();
            let to = col("shop_id", key).references(id("ud_shop"), DynOnDelete::Restrict);
            [
                DynModelSpec::new(id("ud_shop"), vec![id_of(), col("n", n)]),
                DynModelSpec::new(
                    id("ud_sale"),
                    vec![id_of(), text("code", 9).unique(), col("x", n), to],
                ),
            ]
        };
        let (small, big) = (DynType::I32, DynType::I64);
        for s in &spec(small, big) {
            a.create(s, "").await.unwrap();
        }
        for _ in 0..12 {
            use_both(b, small, big, &format!("{at}, before")).await;
        }
        for (was, now) in spec(small, big).iter().zip(&spec(big, big)) {
            a.apply(was, now, DataLoss::Refuse).await.unwrap();
        }
        for _ in 0..12 {
            use_both(b, big, big, &format!("{at}, widened")).await;
        }
        for t in ["ud_sale", "ud_shop"] {
            a.drop_table(&id(t), DataLoss::Allow).await.unwrap();
        }
        for s in &spec(small, small) {
            a.create(s, "").await.unwrap();
        }
        for _ in 0..12 {
            use_both(b, small, small, &format!("{at}, made again")).await;
        }
    }
}

/// The driver keeps 100 statements for a connection and closes older ones, so
/// a table that often changes does not fill a server.
#[cfg(feature = "postgres")]
#[tokio::test]
async fn many_shapes_leave_few_statements_open() {
    let _g = live_lock().lock().await;
    let all = places("many_shapes_leave_few_statements_open").await;
    let Some(p) = all.iter().find(|p| p.label == "postgres") else {
        return;
    };
    let e = &p.editor;
    let names: Vec<_> = (0..8).map(|n| format!("c{n}")).collect();
    let columns = names.iter().map(|n| col(n, DynType::I64).nullable());
    e.create(&table("ud_t", columns.collect()), "")
        .await
        .unwrap();
    let pool = e.pool().clone();
    sql::atomic(&pool.clone(), move |_tx| {
        Box::pin(async move {
            for shape in 0..150_u32 {
                let fixed = names.iter().enumerate();
                let fixed = fixed.filter(|(i, _)| shape & (1 << i) != 0);
                let fixed: Vec<_> = fixed.map(|(_, n)| n.as_str()).collect();
                let opts = ReflectOptions::default().read_only(&fixed);
                let m = DynModel::reflect_with(&id("ud_t"), opts, &pool).await?;
                m.objects().fetch(&pool).await?;
            }
            let sql =
                "SELECT COUNT(*) AS n FROM pg_prepared_statements WHERE statement LIKE '%ud_t%'";
            let open = sql::raw_query_rows(sql, vec![], &pool).await?;
            let Some(SqlValue::I64(open)) = open.rows()[0].get("n") else {
                panic!("a count is a number");
            };
            assert!((50..=100).contains(open), "{open}");
            Ok::<_, DynModelError>(())
        })
    })
    .await
    .unwrap();
}
