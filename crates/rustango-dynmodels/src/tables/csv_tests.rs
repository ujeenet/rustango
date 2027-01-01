//! Import and export of CSV files on every backend and tenant mode.

use super::sheet;
use std::io;
use std::io::{Cursor, Read};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use rustango::sql::CounterPool as _;
use rustango::testkit::matrix::live_lock;
use serde_json::json;

use super::import::begin_again;
use super::tests::{col, f, id, model, places, refused, row, table, text};
use super::*;
use crate::{CsvExport, CsvImport, CsvProblem, DynType};

fn file(text: &str) -> Cursor<Vec<u8>> {
    Cursor::new(text.as_bytes().to_vec())
}

fn goods() -> DynModelSpec {
    let spec = table(
        "ud_goods",
        vec![
            text("code", 20).unique(),
            text("full_name", 50).nullable(),
            col("price", DynType::Decimal).decimal(10, 2),
            col("stock", DynType::I64).default(5),
            col("since", DynType::Date).nullable(),
        ],
    );
    spec.calculated(id("worth"), f("price * stock")).unwrap()
}

fn lines(problems: &[CsvProblem]) -> Vec<(u64, Option<&str>)> {
    let at = problems.iter().map(|p| (p.line, p.column.as_deref()));
    at.collect()
}

#[test]
fn a_guess_loses_nothing() {
    let text = "\u{feff}Full name;Zip;Price;Bought on;Paid;Paid;2nd;;Note;At\r\n\
                Ada;01234;1.50;2026-01-02;true;1;7;;;2026-01-02T10:00:00Z\r\n\
                Bob;11111;12;;FALSE;0;-8;x;;\r\n";
    let csv = CsvImport::new().delimiter(b';');
    let columns = csv.columns(file(text)).unwrap();
    let got: Vec<_> = columns.iter().map(|c| (c.name.as_str(), c.ty)).collect();
    use DynType::{Bool, Date, DateTime, Decimal, String, I64};
    assert_eq!(
        got,
        [
            ("full_name", String),
            ("zip", String),
            ("price", Decimal),
            ("bought_on", Date),
            ("paid", Bool),
            ("paid_2", I64),
            ("c_2nd", I64),
            ("column_8", String),
            ("note", String),
            ("at", DateTime),
        ]
    );
    let digits = columns[2].decimal.unwrap();
    assert_eq!((digits.digits, digits.places), (12, 2));
    assert!(columns.iter().all(|c| c.nullable));

    let csv = csv.skip("Zip").column("Price", "cost");
    let names = csv.columns(file(text)).unwrap();
    assert_eq!((names[1].name.as_str(), names.len()), ("cost", 9));
    let long = format!("a,b\n{},{}\n", "x".repeat(300), "9".repeat(30));
    let columns = CsvImport::new().columns(file(&long)).unwrap();
    assert_eq!((columns[0].ty, columns[0].max_length), (String, None));
    assert_eq!((columns[1].ty, columns[1].max_length), (String, Some(255)));
}

#[tokio::test]
async fn a_preview_tells_the_line_and_writes_nothing() {
    let _g = live_lock().lock().await;
    let p = places("a_preview_tells_the_line_and_writes_nothing")
        .await
        .swap_remove(0);
    let e = &p.editor;
    e.create(&goods(), "").await.unwrap();
    let goods = model(e, "ud_goods").await;
    // Empty lines, a line break in a cell, both kinds of line ends.
    for end in ["\n", "\r\n"] {
        let text = [
            "Code,Full name,Price,Since",
            "a,\"Ada",
            "Lovelace\",1.5,2026-01-02",
            "",
            "",
            "b,Bob,much,",
            "c,Cy,1",
            "d,,2,tomorrow",
            ",Eve,2,",
            "f,Fay,2,",
        ]
        .join(end);
        let seen = CsvImport::new().preview(&goods, file(&text), 20).unwrap();
        assert_eq!(seen.rows.len(), 6);
        assert_eq!(seen.rows[0].cells[1], "Ada\nLovelace");
        let at: Vec<_> = seen.rows.iter().map(|r| r.line).collect();
        assert_eq!(at, [2, 6, 7, 8, 9, 10], "{end:?}");
        assert_eq!(
            lines(&seen.problems),
            [
                (6, Some("Price")),
                (7, None),
                (8, Some("Since")),
                (9, Some("Code"))
            ]
        );
        // The words of the admin's forms, and no type of the program.
        assert_eq!(seen.problems[0].why, "it must be a number");
        assert_eq!(seen.problems[2].why, "it must be a date");
        assert_eq!(seen.columns[1].column.as_deref(), Some("full_name"));
        assert_eq!(seen.columns[2].looks_like, DynType::String);
    }
    let first = CsvImport::new().preview(&goods, file("Code,Price,Color,Worth\nx,1,red,2\n"), 1);
    let first = first.unwrap();
    assert_eq!(first.columns[2].column, None);
    assert_eq!(
        lines(&first.problems),
        [(1, Some("Color")), (1, Some("Worth"))]
    );
    assert_eq!(goods.objects().count(e.pool()).await.unwrap(), 0);
}

#[tokio::test]
async fn a_file_that_cannot_be_read_is_refused() {
    let _g = live_lock().lock().await;
    let p = places("a_file_that_cannot_be_read_is_refused")
        .await
        .swap_remove(0);
    let (e, at) = (&p.editor, p.label);
    let pool = e.pool();
    e.create(&goods(), "").await.unwrap();
    let goods = model(e, "ud_goods").await;
    let run = async |csv: CsvImport, text: &str| csv.run(&goods, file(text), pool).await;
    let csv = CsvImport::new;
    let said = async |csv: CsvImport, text: &str| refused!(run(csv, text).await, Csv, at);
    assert!(said(csv(), "").await.contains("empty"));
    let said_long = said(
        csv().max_line(20),
        "code,price\na,1\nbbbbbbbbbbbbbbbbbbbbbbbb,2\nc,3\n",
    );
    let said_long = said_long.await;
    assert!(
        said_long.contains("line 3") && said_long.contains("quote"),
        "{said_long}"
    );
    let open = "code,price\na,1\nb,\"2\nc,3\n";
    let why = said(csv(), open).await;
    assert!(why.contains("line 3: a quote is not closed"), "{why}");
    // It stops while it reads: this line has no end.
    let endless = file("code,price\na,\"").chain(io::repeat(b'x'));
    let endless = csv().max_line(10_000).run(&goods, endless, pool).await;
    assert!(refused!(endless, Csv, at).contains("longer than 10000 bytes"));
    assert!(said(csv().max_bytes(12), "code,price\na,1\n")
        .await
        .contains("larger"));
    for (csv, header, part) in [
        (
            csv(),
            "code,price,color",
            "`color`: the table has no column",
        ),
        (csv(), "code,price,worth", "cannot be written"),
        (csv(), "code,price,id", "cannot be written"),
        (
            csv().column("name", "code"),
            "code,price,name",
            "there twice",
        ),
        (
            csv().skip("gone"),
            "code,price",
            "`gone`: the file has no such",
        ),
        (csv().update_by(&["code"]), "price", "for the key `code`"),
    ] {
        let why = said(csv, &format!("{header}\na,1,2\n")).await;
        assert!(why.contains(part), "{why}");
    }
    refused!(
        run(csv().update_by(&["price"]), "code,price\n").await,
        NotUnique,
        at
    );
    assert_eq!(goods.objects().count(pool).await.unwrap(), 0);
}

#[tokio::test]
async fn all_rows_or_the_good_ones() {
    let _g = live_lock().lock().await;
    for p in places("all_rows_or_the_good_ones").await {
        let (e, at) = (&p.editor, p.label);
        let pool = e.pool();
        e.create(&goods(), "").await.unwrap();
        let goods = model(e, "ud_goods").await;
        let mut text = String::from("Code,Full name,Price,Stock,Note\n");
        for n in 0..1200 {
            text.push_str(&match n {
                // One the file shows, one only the database knows.
                30 => "bad,Bad,much,1,\n".to_owned(),
                700 => "c3,Twice,1,1,\n".to_owned(),
                _ => format!(" c{n},Name {n},{n}.5,,x\n").replacen(' ', "", 1),
            });
        }
        let csv = CsvImport::new().skip("Note");
        let Err(DynModelError::NotImported(report)) = csv.run(&goods, file(&text), pool).await
        else {
            panic!("{at}: imported");
        };
        let wrong = [(32, Some("Price")), (702, None)];
        assert_eq!(lines(&report.problems), wrong, "{at}");
        assert_eq!((report.rows, report.refused), (1200, 2), "{at}");
        assert_eq!(goods.objects().count(pool).await.unwrap(), 0, "{at}");

        let csv = csv.keep_good_rows();
        let report = csv.run(&goods, file(&text), pool).await.unwrap();
        assert_eq!(lines(&report.problems), wrong, "{at}");
        assert_eq!((report.rows, report.saved), (1200, 1198), "{at}");
        assert_eq!(goods.objects().count(pool).await.unwrap(), 1198, "{at}");
        let of = async |code: &str| {
            let found = goods.objects().filter("code", code).first(pool).await;
            found.unwrap().unwrap().into_map()
        };
        // The empty stock took the default, and what is calculated follows.
        assert_eq!(of("c3").await["worth"], "17.50", "{at}");

        let csv = CsvImport::new().update_by(&["code"]);
        let news = "code,price,stock\nc3,1,2\nnew,3,4\n";
        let report = csv.run(&goods, file(news), pool).await.unwrap();
        assert_eq!(report.saved, 2, "{at}");
        assert_eq!(goods.objects().count(pool).await.unwrap(), 1199, "{at}");
        let c3 = of("c3").await;
        assert_eq!(
            (&c3["worth"], &c3["full_name"]),
            (&json!("2.00"), &json!("Name 3"))
        );
    }
}

/// A file whose reading breaks off after so many bytes, as a crash does.
struct Breaks(Cursor<Vec<u8>>, u64);

impl Read for Breaks {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.0.position() >= self.1 {
            panic!("the power is off");
        }
        let n = buf.len().min(1000);
        self.0.read(&mut buf[..n])
    }
}

#[tokio::test]
async fn an_import_goes_on_after_a_crash() {
    let _g = live_lock().lock().await;
    for p in places("an_import_goes_on_after_a_crash").await {
        let (e, at) = (&p.editor, p.label);
        let pool = e.pool();
        let spec = table("ud_log", vec![col("n", DynType::I64)]);
        e.create(&spec, "").await.unwrap();
        let log = model(e, "ud_log").await;
        let mut text = String::from("n\n");
        for n in 0..3000 {
            text.push_str(&if n == 7 {
                "x\n".to_owned()
            } else {
                format!("{n}\n")
            });
        }
        let csv = CsvImport::new().keep_good_rows().resume_as("log-1");
        let half = Breaks(file(&text), 8000);
        let (job, on, to) = (csv.clone(), pool.clone(), log.clone());
        let crash = tokio::spawn(async move { job.run(&to, half, &on).await });
        assert!(crash.await.unwrap_err().is_panic(), "{at}");
        let saved = log.objects().count(pool).await.unwrap();
        assert!((499..2999).contains(&saved), "{at}: {saved}");
        let row = &DynImport::objects().fetch(pool).await.unwrap()[0];
        assert_eq!((row.read_rows, row.finished), (saved + 1, false), "{at}");

        // Another file, or this one with other columns, under the same name.
        let other = text.replacen("1\n", "2\n", 1);
        refused!(csv.run(&log, file(&other), pool).await, Csv, at);
        refused!(csv.run(&log, file("n\n0\n"), pool).await, Csv, at);
        let report = csv.run(&log, file(&text), pool).await.unwrap();
        assert_eq!((report.rows, report.saved, report.refused), (3000, 2999, 1));
        assert_eq!(lines(&report.problems), [(9, Some("n"))], "{at}");
        assert_eq!(log.objects().count(pool).await.unwrap(), 2999, "{at}");

        // The end came, but the answer was lost: nothing twice.
        let again = csv.run(&log, file(&text), pool).await.unwrap();
        assert_eq!(again, report, "{at}");
        let longer = format!("{text}1\n");
        refused!(csv.run(&log, file(&longer), pool).await, Csv, at);
        assert_eq!(log.objects().count(pool).await.unwrap(), 2999, "{at}");

        // All or nothing: a crash leaves no row and no name.
        let csv = CsvImport::new().resume_as("log-2").skip("m");
        let text = "n,m\n1,1\n2,2\n";
        let text = &text.replace("2,2\n", &"2,2\n".repeat(2500));
        let half = Breaks(file(text), 6000);
        let (job, on, to) = (csv.clone(), pool.clone(), log.clone());
        let crash = tokio::spawn(async move { job.run(&to, half, &on).await });
        assert!(crash.await.is_err());
        assert_eq!(log.objects().count(pool).await.unwrap(), 2999, "{at}");
        assert_eq!(DynImport::objects().count(pool).await.unwrap(), 1, "{at}");
        csv.run(&log, file(text), pool).await.unwrap();
        csv.run(&log, file(text), pool).await.unwrap();
        assert_eq!(log.objects().count(pool).await.unwrap(), 5500, "{at}");
    }
}

/// A server names each column of a file, so a line of equal headers must not
/// keep it busy.
#[test]
fn many_equal_headers_are_refused_or_cheap() {
    let text = vec!["a"; 5000].join(",");
    let csv = CsvImport::new();
    let why = csv.columns(file(&text)).unwrap_err().to_string();
    assert!(why.contains("5000 columns"), "{why}");
    let headers = vec!["a".to_owned(); 20_000];
    let names = sheet::column_names(&headers);
    assert_eq!(names.last().unwrap(), "a_20000");
    // A name that is there already is stepped over.
    let headers = ["a_2", "a", "a", "A"].map(str::to_owned);
    let names = sheet::column_names(&headers);
    assert_eq!(names, ["a_2", "a", "a_3", "a_4"]);
}

/// The table and a column get new names while an import stands still; a table
/// made anew is another one.
#[tokio::test]
async fn a_renamed_table_is_the_same_import() {
    let _g = live_lock().lock().await;
    for p in places("a_renamed_table_is_the_same_import").await {
        let (e, at) = (&p.editor, p.label);
        let pool = e.pool();
        let spec = table("ud_old", vec![col("n", DynType::I64), text("t", 9)]);
        e.create(&spec, "").await.unwrap();
        let rows: String = (0..600).map(|n| format!("{n},x\n")).collect();
        let (good, broken) = (format!("n,t\n{rows}7,y\n"), format!("n,t\n{rows}7,\"y\n"));
        let csv = CsvImport::new().keep_good_rows().resume_as("moved");
        let log = model(e, "ud_old").await;
        refused!(csv.run(&log, file(&broken), pool).await, Csv, at);
        assert_eq!(log.objects().count(pool).await.unwrap(), 600, "{at}");

        e.rename_column(&id("ud_old"), &id("n"), &id("number"))
            .await
            .unwrap();
        e.rename_table(&id("ud_old"), &id("ud_new")).await.unwrap();
        e.rename_column(&id("ud_new"), &id("t"), &id("n"))
            .await
            .unwrap();
        let log = model(e, "ud_new").await;
        // The same names in the other order are other columns.
        let wrong = csv.clone().column("n", "n").column("t", "number");
        refused!(wrong.run(&log, file(&good), pool).await, Csv, at);
        let right = csv.clone().column("n", "number").column("t", "n");
        let report = right.run(&log, file(&good), pool).await.unwrap();
        assert_eq!(report.saved, 601, "{at}");
        assert_eq!(log.objects().count(pool).await.unwrap(), 601, "{at}");

        let again = csv.clone().resume_as("anew");
        e.create(&spec, "").await.unwrap();
        let old = model(e, "ud_old").await;
        refused!(again.run(&old, file(&broken), pool).await, Csv, at);
        e.drop_table(&id("ud_old"), DataLoss::Allow).await.unwrap();
        e.create(&spec, "").await.unwrap();
        let new = model(e, "ud_old").await;
        refused!(again.run(&new, file(&good), pool).await, Csv, at);
        assert_eq!(new.objects().count(pool).await.unwrap(), 0, "{at}");
    }
}

/// A file that waits, while it is read, until the other import is as far.
struct Waits(Cursor<Vec<u8>>, Arc<AtomicUsize>);

impl Read for Waits {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.0.position() > 3000 {
            self.1.fetch_add(1, Ordering::SeqCst);
            let start = std::time::Instant::now();
            while self.1.load(Ordering::SeqCst) < 2 && start.elapsed().as_secs() < 3 {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        let n = buf.len().min(1000);
        self.0.read(&mut buf[..n])
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_workers_write_no_row_twice() {
    let _g = live_lock().lock().await;
    for p in places("two_workers_write_no_row_twice").await {
        let (e, at) = (&p.editor, p.label);
        let pool = e.pool();
        let spec = table("ud_log", vec![col("n", DynType::I64)]);
        e.create(&spec, "").await.unwrap();
        let log = model(e, "ud_log").await;
        let text: String = (0..3000).map(|n| format!("{n}\n")).collect();
        let text = format!("n\n{text}");
        let csv = CsvImport::new().keep_good_rows().resume_as("log");
        let both = Arc::new(AtomicUsize::new(0));
        let run = || {
            let (job, on, to) = (csv.clone(), pool.clone(), log.clone());
            let file = Waits(file(&text), both.clone());
            tokio::spawn(async move { job.run(&to, file, &on).await })
        };
        let (a, b) = (run(), run());
        let (a, b) = (a.await.unwrap(), b.await.unwrap());
        for done in [&a, &b] {
            match done {
                Ok(report) => assert_eq!(report.saved, 3000, "{at}"),
                Err(DynModelError::Busy { .. }) => {}
                Err(DynModelError::Exec(e)) if e.is_transient() => {}
                Err(e) => panic!("{at}: {e:?}"),
            }
        }
        if a.is_err() && b.is_err() {
            csv.run(&log, file(&text), pool).await.unwrap();
        }
        assert_eq!(log.objects().count(pool).await.unwrap(), 3000, "{at}");
    }
}

/// A worker that read "nothing done" just before another one saved its first
/// rows must not set the progress back: those rows would go in twice.
#[tokio::test]
async fn a_late_start_keeps_the_progress_of_the_other_worker() {
    let _g = live_lock().lock().await;
    for p in places("a_late_start_keeps_the_progress_of_the_other_worker").await {
        let (e, at) = (&p.editor, p.label);
        let pool = e.pool();
        e.create(&table("ud_late", vec![col("n", DynType::I64)]), "")
            .await
            .unwrap();
        let log = model(e, "ud_late").await;
        let rows: String = (0..600).map(|n| format!("{n}\n")).collect();
        let csv = CsvImport::new().keep_good_rows().resume_as("late");
        // It stops at the broken line, with 600 rows saved.
        let broken = format!("n\n{rows}\"7\n");
        refused!(csv.run(&log, file(&broken), pool).await, Csv, at);
        let read = || async {
            let all = DynImport::objects().fetch(pool).await.unwrap();
            all.into_iter().find(|r| r.name == "late").unwrap()
        };
        let before = read().await;
        assert_eq!(before.read_rows, 600, "{at}");
        let begun = begin_again(before.id.clone(), ("ud_late", 1, 1), pool);
        assert!(!begun.await.unwrap(), "{at}");
        let after = read().await;
        assert_eq!((after.read_rows, after.mark), (600, before.mark), "{at}");
    }
}

#[tokio::test]
async fn an_export_is_safe_and_complete() {
    let _g = live_lock().lock().await;
    for p in places("an_export_is_safe_and_complete").await {
        let (e, at) = (&p.editor, p.label);
        let pool = e.pool();
        let shops = table(
            "ud_shops",
            vec![text("name", 50), text("pin", 9).secret().nullable()],
        );
        e.create(&shops, "").await.unwrap();
        let shop = col("shop_id", DynType::I64)
            .nullable()
            .references(id("ud_shops"), DynOnDelete::SetNull);
        let price = col("price", DynType::Decimal).decimal(10, 2);
        let open = col("open", DynType::Bool);
        let note = text("note", 50);
        let sales = table("ud_sales", vec![note, price, open, shop]);
        e.create(&sales, "").await.unwrap();
        let (shops, sales) = (model(e, "ud_shops").await, model(e, "ud_sales").await);
        let write = async |csv: CsvExport, q: crate::DynQuerySet| {
            let mut out = Vec::new();
            let n = csv.write(q, &mut out, pool).await.unwrap();
            (n, String::from_utf8(out).unwrap())
        };
        let (n, empty) = write(CsvExport::new(), shops.objects()).await;
        assert_eq!((n, empty.as_str()), (0, "id,name\n"), "{at}");

        let shop = row(json!({"name": "@SUM(1)"}));
        let key = shops.insert(&shop, pool).await.unwrap();
        let key = &key.as_map()["id"];
        let notes = ["=1+1", "-2", "+3", "\tx", "a,\"b\"", "fine", "＝1"];
        let rows =
            notes.map(|n| row(json!({"note": n, "price": "-1.50", "open": true, "shop_id": key})));
        sales.insert_many(&rows, pool).await.unwrap();
        let q = sales.objects().join("shop_id", &shops).columns(&[
            "note",
            "price",
            "open",
            "shop.name",
        ]);
        let (n, safe) = write(CsvExport::new(), q.clone()).await;
        assert_eq!(n, 7);
        let want = "note,price,open,shop.name\n'=1+1,-1.50,true,'@SUM(1)\n'-2,-1.50,true,'@SUM(1)\n'+3,-1.50,true,'@SUM(1)\n'\tx,-1.50,true,'@SUM(1)\n\"a,\"\"b\"\"\",-1.50,true,'@SUM(1)\nfine,-1.50,true,'@SUM(1)\n'＝1,-1.50,true,'@SUM(1)\n";
        assert_eq!(safe, want, "{at}");
        let (_, raw) = write(CsvExport::new().raw().delimiter(b';'), q.clone()).await;
        assert!(raw.contains("\n=1+1;-1.50;true;@SUM(1)\n"), "{at}: {raw}");
        let (n, two) = write(CsvExport::new(), q.order_by_desc("id").limit(2)).await;
        assert_eq!((n, two.lines().count()), (2, 3));

        // More than one part, each row once.
        let many: Vec<_> = (0..2500)
            .map(|n| row(json!({"note": format!("n{n}"), "price": "1", "open": false})))
            .collect();
        sales.insert_many(&many, pool).await.unwrap();
        let q = sales.objects().filter("open", false).columns(&["note"]);
        let (n, all) = write(CsvExport::new(), q).await;
        let mut all: Vec<_> = all.lines().skip(1).collect();
        assert_eq!((n, all.len()), (2500, 2500), "{at}");
        all.sort_unstable();
        all.dedup();
        assert_eq!(all.len(), 2500, "{at}");
    }
}

/// A refresh between two parts would give the rows twice: the file ends with an
/// error, also over a view of the summary table.
#[tokio::test]
async fn an_export_ends_when_its_table_is_refreshed() {
    let _g = live_lock().lock().await;
    for p in places("an_export_ends_when_its_table_is_refreshed").await {
        let (e, at) = (&p.editor, p.label);
        let pool = e.pool();
        e.create(&table("ud_goods", vec![col("n", DynType::I64)]), "")
            .await
            .unwrap();
        let rows: Vec<_> = (0..1500).map(|n| row(json!({ "n": n }))).collect();
        let goods = model(e, "ud_goods").await;
        goods.insert_many(&rows, pool).await.unwrap();
        let (sum, view, app) = (id("ud_sum"), id("ud_view"), DynReader::app());
        let q = DynQuerySpec::new(id("ud_goods")).show(id("n"), f("n"));
        e.create_summary(&sum, &q, "", &app).await.unwrap();
        e.refresh(&sum).await.unwrap();
        let q = DynQuerySpec::new(sum.clone())
            .show(id("id"), f("id"))
            .show(id("n"), f("n"));
        e.create_view(&view, &q, "", &app).await.unwrap();
        for name in ["ud_sum", "ud_view"] {
            let m = model(e, name).await;
            let mut parts = CsvExport::new().parts(m.objects()).unwrap();
            let first = parts.next(pool).await.unwrap().expect("the first part");
            assert_eq!(first.iter().filter(|b| **b == b'\n').count(), 1001, "{at}");
            e.refresh(&sum).await.unwrap();
            let next = parts.next(pool).await;
            let next = next.map(|part| part.map(|p| p.len()));
            assert!(next.is_err(), "{at}, {name}: {next:?}");
            // Undisturbed it is whole.
            let mut out = Vec::new();
            let n = CsvExport::new().write(m.objects(), &mut out, pool).await;
            assert_eq!(n.unwrap(), 1500, "{at}, {name}");
        }
    }
}
