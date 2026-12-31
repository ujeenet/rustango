//! What the console costs a page that shows no runtime table: nothing until it
//! is installed, then one query.

#![cfg(feature = "console")]

#[path = "console_tri/fixture.rs"]
mod fixture;

use fixture::Site;
#[cfg(feature = "tables")]
use rustango::__dynmodels;
use rustango::admin::Builder;
use rustango::sql::query_counter::QueryCounter;
use rustango::sql::Pool;
use rustango::testkit::matrix::{drop_table, fresh_table, live_lock, Backend};
use rustango_dynmodels::{
    DataLoss, DynChange, DynColumn, DynIdent, DynModelSpec, DynOnDelete, DynTable, DynType,
    ReflectOptions, TableEditor,
};
use tokio::sync::OnceCell;

const BACKENDS: [Backend; 3] = [Backend::Postgres, Backend::MySql, Backend::Sqlite];
const PAGES: [&str; 3] = ["/", "/__docs", "/dyn_change"];

async fn queries(pool: &Pool) -> [usize; 3] {
    let app = Builder::new(pool.clone()).admin_prefix("").build();
    let site = Site::new(app, "", String::new());
    let mut n = [0; 3];
    for (n, page) in n.iter_mut().zip(PAGES) {
        *n = QueryCounter::scope(async {
            site.get(page).await;
            QueryCounter::current()
        })
        .await;
    }
    n
}

/// `b` with the console's own tables, empty.
async fn database(b: Backend) -> Option<Pool> {
    let Some(pool) = b.pool().await else {
        b.skip_arm("console_queries_tri");
        return None;
    };
    fresh_table::<DynTable>(&pool).await;
    fresh_table::<DynChange>(&pool).await;
    Some(pool)
}

/// Installs the console, which stays for the whole process. Gives what each
/// page cost before it, whichever test came first. Hold the live lock.
async fn install() -> &'static [(Backend, [usize; 3])] {
    static BEFORE: OnceCell<Vec<(Backend, [usize; 3])>> = OnceCell::const_new();
    BEFORE
        .get_or_init(|| async {
            let mut before = Vec::new();
            for b in BACKENDS {
                if let Some(pool) = database(b).await {
                    before.push((b, queries(&pool).await));
                }
            }
            fixture::console();
            before
        })
        .await
}

#[tokio::test]
async fn a_page_pays_one_query_for_the_side_menu() {
    let _g = live_lock().lock().await;
    for (b, before) in install().await {
        assert_eq!(before[1], 0, "{b:?}: the model reference reads nothing");
        let pool = database(*b).await.expect("configured a moment ago");
        assert_eq!(queries(&pool).await, before.map(|n| n + 1), "{b:?}");
    }
}

/// A table with ten links costs as much as one with none, but for the rows of
/// the links; and a new label leaks nothing.
#[cfg(feature = "tables")]
#[tokio::test]
async fn ten_links_cost_a_few_queries() {
    let _g = live_lock().lock().await;
    install().await;
    for b in BACKENDS {
        let Some(pool) = database(b).await else {
            continue;
        };
        rustango::orm::audit::ensure_table(&pool).await.unwrap();
        let name = |n: String| DynIdent::new(n).unwrap();
        let id = || DynColumn::id(DynIdent::column("id").unwrap());
        // Each links to the one before, so the last goes first.
        let all = ["ud_many".to_owned(), "ud_none".to_owned()].into_iter();
        let all: Vec<_> = all
            .chain((0..10).rev().map(|n| format!("ud_to{n}")))
            .collect();
        for t in &all {
            drop_table(&pool, t).await;
        }
        let tables = TableEditor::new(&fixture::rules(), &pool).unwrap();
        let mut many = vec![id()];
        for n in 0..10 {
            let to = name(format!("ud_to{n}"));
            let mut columns = vec![id()];
            let text = DynColumn::new(DynIdent::column("name").unwrap(), DynType::String);
            columns.push(text.max_length(20));
            if n > 0 {
                let before = name(format!("ud_to{}", n - 1));
                let link = DynColumn::new(DynIdent::column("before_id").unwrap(), DynType::I64);
                let link = link.references(before, DynOnDelete::Restrict).nullable();
                columns.push(link);
            }
            tables
                .create(&DynModelSpec::new(to.clone(), columns), "")
                .await
                .unwrap();
            let link = DynIdent::column(format!("to{n}_id")).unwrap();
            let link = DynColumn::new(link, DynType::I64);
            many.push(link.references(to, DynOnDelete::Restrict).nullable());
        }
        let many = DynModelSpec::new(name("ud_many".into()), many);
        tables.create(&many, "Many").await.unwrap();
        let none = DynModelSpec::new(name("ud_none".into()), vec![id()]);
        tables.create(&none, "None").await.unwrap();
        for t in ["ud_many", "ud_none"] {
            let model = tables.model(t, ReflectOptions::default()).await.unwrap();
            let mut row = serde_json::Map::new();
            if t == "ud_many" {
                let to = tables.model("ud_to0", ReflectOptions::default()).await;
                let one = serde_json::json!({ "name": "Zero" });
                let one = to.unwrap().insert(one.as_object().unwrap(), &pool).await;
                row.insert("to0_id".into(), one.unwrap().get("id").unwrap().clone());
            }
            model.insert(&row, &pool).await.unwrap();
        }
        let app = Builder::new(pool.clone()).admin_prefix("");
        let site = Site::new(app.build(), "", String::new());
        assert!(site.ok("/ud_many").await.contains("Zero"), "{b:?}");
        let count = async |page: String| {
            QueryCounter::scope(async {
                site.ok(&page).await;
                QueryCounter::current()
            })
            .await
        };
        for page in ["", "/1", "/new", "/__data/export"] {
            let many = count(format!("/ud_many{page}")).await;
            let none = count(format!("/ud_none{page}")).await;
            println!("{b:?} `{page}`: {many} queries with ten links, {none} without");
            // One for the ten spec rows, and one for the rows of each link.
            let links = match page {
                "/__data/export" => 0,
                _ => 10,
            };
            let specs = if links == 0 { 2 } else { 1 };
            assert!(
                many <= none + specs + links,
                "{b:?} {page}: {many} and {none}"
            );
        }

        let leaked = __dynmodels::leaked_bytes();
        for n in 0..5 {
            let label = format!("Label {n}");
            tables.set_label(&many.table, &label).await.unwrap();
            assert!(site.ok("/ud_many").await.contains(&label), "{b:?}");
            site.ok("/ud_many/new").await;
        }
        assert_eq!(__dynmodels::leaked_bytes(), leaked, "{b:?}");
        // Nor does the name of a rule, which the form tells when a row breaks it.
        // The first change of a table keeps its statements.
        let mut leaked = 0;
        for n in 0..5 {
            let row = tables.get("ud_many").await.unwrap();
            let uri = format!("/dyn_table/{}/new-rule", row.id.get().unwrap());
            let rule = format!("version={}&name=Rule+{n}&formula=to0_id+%3E+0", row.version);
            site.post(&uri, &rule).await.saved();
            let refused = site.post("/ud_many", "to0_id=-1").await.body;
            assert!(refused.contains(&format!("Rule {n}")), "{b:?}: {refused}");
            let ruled = tables.get("ud_many").await.unwrap().table_spec().unwrap();
            let mut free = ruled.clone();
            free.checks.clear();
            let gone = tables.apply(&ruled, &free, DataLoss::Refuse).await;
            gone.unwrap();
            if n == 0 {
                leaked = __dynmodels::leaked_bytes();
            }
        }
        assert_eq!(__dynmodels::leaked_bytes(), leaked, "{b:?}");
        for t in &all {
            drop_table(&pool, t).await;
        }
    }
}
