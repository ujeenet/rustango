//! Data at the edges: large files and tables, nested functions, deleted rows.

use std::io::Cursor;

use rustango::sql::DialectKind;
use rustango::testkit::matrix::live_lock;
use serde_json::{json, Value};

use super::tests::{col, f, id, model, places, refused, row, table, text};
use super::*;
use crate::{CsvExport, CsvImport, DynIndex, DynModelError, DynOnDelete, DynType};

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
        let mut sheet = sheet::Sheet::open(file(text.clone()), b',', 1000, 1 << 30).unwrap();
        let mut lines = 0;
        while let Some(line) = sheet.next().unwrap_or_else(|e| panic!("{end:?}: {e}")) {
            lines += 1;
            assert_eq!(line.line, lines + 1);
        }
        assert_eq!(lines, 60_000);
        // An open quote after all of them is still one line too long.
        let open = format!("{text}\"open{end}{}", format!("x,1{end}").repeat(5000));
        let mut sheet = sheet::Sheet::open(file(open), b',', 1000, 1 << 30).unwrap();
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
            let name = format!("ud_{ty:?}").to_ascii_lowercase();
            let spec = DynModelSpec::new(id(&name), vec![key, col("n", DynType::I64)]);
            if ty == DynType::I16 && e.target.kind() == DialectKind::Sqlite {
                let said = refused!(e.create(&spec, "").await, InvalidSpec, at);
                assert!(said.contains("SQLite always numbers"), "{at}: {said}");
                continue;
            }
            e.create(&spec, "").await.unwrap();
            let long = model(e, &name).await;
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
                refused!(done, Exec, at);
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
            let one = row(json!({"day": day}));
            let saved = wide.insert(&one, e.pool()).await;
            let saved = saved.unwrap_or_else(|x| panic!("{at} {day}: {x}"));
            let got = ["y", "q", "m"].map(|c| saved.get(c).unwrap().clone());
            assert_eq!(got, starts.map(Value::from), "{at} {day}");
        }
    }
}

/// The names of a query take no room of the tables' own.
#[tokio::test]
async fn a_full_memory_of_tables_still_joins() {
    let _g = live_lock().lock().await;
    let p = places("a_full_memory_of_tables_still_joins")
        .await
        .swap_remove(0);
    let e = &p.editor;
    let shop = table("ud_shop", vec![text("town", 20)]);
    e.create(&shop, "").await.unwrap();
    let to = col("shop_id", DynType::I64)
        .nullable()
        .references(id("ud_shop"), DynOnDelete::Restrict);
    e.create(&table("ud_sale", vec![to]), "").await.unwrap();
    let (shops, sales) = (model(e, "ud_shop").await, model(e, "ud_sale").await);
    let full = crate::model::interner();
    let old = full.set_cap(full.used());
    let query = sales.objects().left_join("shop_id", &shops);
    let rows = query.columns(&["id", "shop.town"]).fetch(e.pool()).await;
    full.set_cap(old);
    rows.unwrap();
}
