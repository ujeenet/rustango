//! Views and summary tables in the admin: a question is typed in a form,
//! looked at and saved, by who may see every table it reads. Two tenants,
//! every backend.

#![cfg(all(feature = "console", feature = "tenancy"))]

#[path = "console_tri/fixture.rs"]
mod fixture;

use std::time::Duration;

use fixture::Site;
use rustango::auth::object_permissions::ObjectPermission;
use rustango::auth::permissions::{set_user_perm, Grantor};
use rustango::core::Column as _;
use rustango::jobs::{DatabaseJobQueue, TenantJobs};
use rustango::sql::{FetcherPool as _, Pool};
use rustango::tenancy::TenantDb;
use rustango::testkit::matrix::drop_table;
use rustango::testkit::two_tenants::{Side, TwoTenants};
use rustango_dynmodels::{
    DynColumn, DynExpr, DynIdent, DynIndex, DynModelSpec, DynOnDelete, DynQuerySpec, DynReader,
    DynRefresh, DynType, ReflectOptions, TableEditor,
};
use serde_json::{json, Value};

/// A person who may make tables, and see the customers and their orders.
const MAKER: [&str; 7] = [
    "auth.access_admin",
    "dyn_table.view",
    "dyn_table.add",
    "dyn_table.change",
    "dyn_table.delete",
    "ud_customers.view",
    "ud_orders.view",
];

/// Spent by customer, the most first.
const SPENT: &str = "from=ud_orders&keep=view&label=Spent&j0_path=customer_id\
     &c0_of=customer.name&c0_name=customer&c1_show=sum&c1_of=total&c1_name=spent\
     &c2_show=count&c2_name=orders&w0_test=total%20%3E%201&h0_test=spent%20%3E%205\
     &o0_name=spent&o0_desc=1&limit=10";

struct World {
    pool: Pool,
    tables: TableEditor,
    jobs: TenantJobs,
}

fn name(n: &str) -> DynIdent {
    DynIdent::column(n).unwrap()
}

/// Tenant A with customers (`pin` is a secret), their orders, and a queue.
async fn world<DB: TenantDb>(tt: &TwoTenants<DB>) -> World {
    let console = fixture::console();
    tt.create_tables(&fixture::own_tables()).await.unwrap();
    for side in [Side::A, Side::B] {
        let ddl = tt.pools().ddl_pool(tt.org(side)).await.unwrap();
        DatabaseJobQueue::ensure_table(&ddl).await.unwrap();
        rustango::orm::audit::ensure_table(&ddl).await.unwrap();
    }
    let tables = TableEditor::for_tenant(&fixture::rules(), tt.pools(), tt.org(Side::A)).await;
    let tables = tables.unwrap();
    let table = |n: &str| DynIdent::new(n.to_owned()).unwrap();
    let customers = vec![
        DynColumn::id(name("id")),
        DynColumn::new(name("name"), DynType::String).max_length(40),
        DynColumn::new(name("pin"), DynType::String)
            .max_length(9)
            .nullable()
            .secret(),
    ];
    let customers = DynModelSpec::new(table("ud_customers"), customers);
    tables.create(&customers, "Customers").await.unwrap();
    let orders = vec![
        DynColumn::id(name("id")),
        DynColumn::new(name("total"), DynType::I64),
        DynColumn::new(name("customer_id"), DynType::I64)
            .references(table("ud_customers"), DynOnDelete::Restrict),
    ];
    let orders = DynModelSpec::new(table("ud_orders"), orders);
    tables.create(&orders, "Orders").await.unwrap();
    let pool = tt.pool(Side::A).await.unwrap();
    for (who, totals) in [("Ann", vec![40, 2]), ("Bo", vec![9, 1]), ("Cy", vec![3])] {
        let row = json!({ "name": who, "pin": "0000" });
        let id = add(&pool, "ud_customers", &row).await;
        for total in totals {
            let row = json!({ "total": total, "customer_id": id });
            add(&pool, "ud_orders", &row).await;
        }
    }
    let jobs = TenantJobs::new().idle_poll_max(Duration::from_millis(100));
    console.jobs(&jobs).await;
    #[cfg(feature = "schedules")]
    fixture::schedules().install_tenant(&jobs).await.unwrap();
    World { pool, tables, jobs }
}

async fn add(pool: &Pool, table: &str, row: &Value) -> i64 {
    let model = fixture::live(pool, table).await;
    let made = model.insert(row.as_object().unwrap(), pool).await.unwrap();
    serde_json::to_value(made.get("id"))
        .unwrap()
        .as_i64()
        .unwrap()
}

async fn person<DB: TenantDb>(tt: &TwoTenants<DB>, w: &World, who: &str, rights: &[&str]) -> Site {
    let user = tt.seed_users(Side::A, &[who], "some-password-1").await;
    let user = user.unwrap().remove(0);
    let id = user.user_id().unwrap();
    for right in rights {
        let given = set_user_perm(Grantor::System, id, right, true, &w.pool);
        given.await.unwrap();
    }
    Site::login(tt, Side::A, &user).with(w.jobs.clone())
}

/// The page of what `form` made.
async fn made(site: &Site, form: &str) -> String {
    let made = site
        .post("/dyn_table/new-view", &format!("{form}&act=save"))
        .await;
    assert_eq!(made.status, 303, "{}", made.body);
    made.location.split('?').next().unwrap().to_owned()
}

/// `form` posted with the version that the form at `at` has.
async fn change(site: &Site, at: &str, form: &str) -> fixture::Page {
    let shown = site.ok(at).await;
    let version = shown.split("name=\"version\" value=\"").nth(1).unwrap();
    let version = version.split('"').next().unwrap();
    site.post(at, &format!("version={version}&{form}")).await
}

async fn spent(w: &World, table: &str) -> Vec<(String, i64)> {
    let model = w
        .tables
        .model(table, ReflectOptions::default())
        .await
        .unwrap();
    let rows = model
        .objects()
        .order_by_asc("customer")
        .fetch(&w.pool)
        .await;
    let one = |r: &rustango_dynmodels::DynRow| {
        let v = |n: &str| serde_json::to_value(r.get(n)).unwrap();
        let n = v("spent");
        let n = n
            .as_i64()
            .or_else(|| n.as_str()?.split('.').next()?.parse().ok());
        (v("customer").as_str().unwrap().to_owned(), n.unwrap())
    };
    rows.unwrap().iter().map(one).collect()
}

fn pairs(all: &[(&str, i64)]) -> Vec<(String, i64)> {
    all.iter().map(|(n, v)| ((*n).to_owned(), *v)).collect()
}

/// The form grows, shows the first rows, and saves a view.
async fn a_question_is_typed_looked_at_and_saved<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let w = world(tt).await;
    let maker = person(tt, &w, "maker", &MAKER).await;
    let page = maker.ok("/dyn_table/new-view").await;
    assert!(page.contains("ud_orders") && page.contains("Customers"));
    let page = maker.ok("/dyn_table/new-view?from=ud_orders").await;
    assert!(page.contains("customer_id") && !page.contains("customer.name"));
    // The link is followed: its columns have names now, without the secret.
    let form = "from=ud_orders&keep=view&j0_path=customer_id&_use=1&act=save";
    let page = maker.post("/dyn_table/new-view", form).await;
    assert_eq!(page.status, 200, "{}", page.body);
    assert!(page.body.contains("customer.name") && !page.body.contains("customer.pin"));

    let look = maker
        .post("/dyn_table/new-view", &format!("{SPENT}&act=look"))
        .await;
    assert_eq!(look.status, 200, "{}", look.body);
    let answer = look.body.split("id=\"answer\"").nth(1).unwrap();
    let answer = answer.split("</section>").next().unwrap();
    let (ann, bo) = (answer.find(">Ann<").unwrap(), answer.find(">Bo<").unwrap());
    assert!(ann < bo && !answer.contains("Cy"), "{answer}");
    assert!(
        w.tables.get("ud_spent").await.is_err(),
        "a look saves nothing"
    );

    // What does not fit is told at its field, and all that was typed stays.
    let wrong = SPENT.replace("c1_of=total", "c1_of=totl");
    for act in ["look", "save"] {
        let page = maker
            .post("/dyn_table/new-view", &format!("{wrong}&act={act}"))
            .await;
        assert_eq!(page.status, 422, "{}", page.body);
        assert!(page.body.contains("Column 2") && page.body.contains("totl"));
        assert!(page.body.contains("customer.name"));
        assert_eq!(
            page.body.matches("aria-invalid").count(),
            1,
            "{}",
            page.body
        );
    }

    let at = made(&maker, SPENT).await;
    let page = maker.ok(&at).await;
    assert!(
        page.contains("The question") && page.contains("Sum: total"),
        "{page}"
    );
    assert!(!page.contains("Add column") && !page.contains("Refresh now"));
    assert_eq!(
        spent(&w, "ud_spent").await,
        pairs(&[("Ann", 42), ("Bo", 9)])
    );
    let home = maker.ok("/dyn_table").await;
    assert!(home.contains("Views") && home.contains(&at), "{home}");
    // A view is no table to link to.
    let new = maker.ok("/dyn_table/new").await;
    assert!(new.contains("value=\"ud_orders\"") && !new.contains("value=\"ud_spent\""));

    // The form of the change is the question again.
    let query = format!("{at}/query");
    let page = maker.ok(&query).await;
    for typed in [
        "customer.name",
        "value=\"spent\"",
        "total &gt; 1",
        "spent &gt; 5",
    ] {
        assert!(page.contains(typed), "{typed}: {page}");
    }
    let less = SPENT.replace("spent%20%3E%205", "spent%20%3E%2010");
    let stale = maker
        .post(&query, &format!("version=0&{less}&act=save"))
        .await;
    assert_eq!(stale.status, 409, "{}", stale.body);
    change(&maker, &query, &format!("{less}&act=save"))
        .await
        .saved();
    assert_eq!(spent(&w, "ud_spent").await, pairs(&[("Ann", 42)]));
    let page = maker.ok(&at).await;
    assert!(
        page.contains("spent &gt; 10") && page.contains("maker"),
        "{page}"
    );

    let rename = format!("{at}/rename");
    let page = maker.ok(&rename).await;
    assert!(page.contains("Rename the view"), "{page}");
    change(&maker, &rename, "label=Best%20customers&name=ud_best")
        .await
        .saved();
    assert_eq!(spent(&w, "ud_best").await.len(), 1);
    let drop = format!("{at}/drop");
    let page = maker.ok(&drop).await;
    assert!(page.contains("keep all their rows"), "{page}");
    change(&maker, &drop, "sure=1").await.saved();
    assert_eq!(maker.get(&at).await.status, 404);
    assert_eq!(
        fixture::live(&w.pool, "ud_orders")
            .await
            .objects()
            .count(&w.pool)
            .await
            .unwrap(),
        5
    );
    assert!(!Site::open(tt, Side::B)
        .ok("/dyn_table")
        .await
        .contains("Customers"));
}

/// The rows of a view are a page to read: sorted, filtered and exported, and
/// no address writes them.
async fn an_answer_is_only_read<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let w = world(tt).await;
    let maker = person(tt, &w, "maker", &MAKER).await;
    let form = SPENT.replace("&h0_test=spent%20%3E%205", "");
    made(&maker, &form).await;
    // The rights to write are of no use here.
    let all = ["view", "add", "change", "delete"].map(|r| format!("ud_spent.{r}"));
    let mut rights = vec!["auth.access_admin"];
    rights.extend(all.iter().map(String::as_str));
    let reader = person(tt, &w, "reader", &rights).await;
    let page = reader.ok("/ud_spent").await;
    let order = |page: &str| {
        let mut at: Vec<_> = ["Ann", "Bo", "Cy"]
            .iter()
            .filter_map(|n| Some((page.find(&format!("\"Customer\">{n}<"))?, *n)))
            .collect();
        at.sort_unstable();
        at.into_iter().map(|(_, n)| n).collect::<Vec<_>>()
    };
    assert_eq!(order(&page), ["Ann", "Bo", "Cy"], "{page}");
    let sorted = reader.ok("/ud_spent?sort=-customer").await;
    assert_eq!(order(&sorted), ["Cy", "Bo", "Ann"], "{sorted}");
    let found = reader.ok("/ud_spent?q=Bo").await;
    assert_eq!(order(&found), ["Bo"], "{found}");
    let mine = reader.ok("/ud_spent?customer=Ann").await;
    assert_eq!(order(&mine), ["Ann"], "{mine}");
    let csv = reader.ok("/ud_spent/__data/export.csv").await;
    let mut lines: Vec<_> = csv.lines().collect();
    assert_eq!(lines.remove(0), "customer,spent,orders");
    assert_eq!(lines.len(), 3, "{csv}");
    for text in ["/ud_spent/new", "Delete selected", "__data/import"] {
        assert!(!page.contains(text), "{text}: {page}");
    }
    for (uri, form) in [
        ("/ud_spent", "customer=X&spent=1&orders=1"),
        ("/ud_spent/__action", "action=delete_selected&_selected=1"),
        ("/ud_spent/1", "customer=X"),
        ("/ud_spent/1/delete", ""),
    ] {
        let no = reader.post(uri, form).await;
        assert!(
            [400, 403, 404, 405].contains(&no.status),
            "{uri}: {}",
            no.status
        );
    }
    let no = reader
        .upload("/ud_spent/__data/import", "t", "a.csv", "customer\nX\n")
        .await;
    assert!([403, 404, 409].contains(&no.status), "{}", no.status);
}

rustango::inventory::submit! {
    ObjectPermission::new("ud_ruled", "view", |_, _| false)
}

/// A table of old rows is a table that its people only read: its page has no
/// question and offers no change of a column.
async fn old_rows_are_shown_and_only_read<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let w = world(tt).await;
    let keeps = w.tables.keep_old_rows(&name("ud_customers")).await;
    keeps.unwrap();
    let cy = add(&w.pool, "ud_customers", &json!({ "name": "Cy" })).await;
    let model = fixture::live(&w.pool, "ud_customers").await;
    let new = json!({ "id": cy, "name": "Cyd" });
    let new = [new.as_object().unwrap().clone()];
    assert_eq!(model.update_many(&new, &w.pool).await.unwrap(), 1);

    let site = Site::open(tt, Side::A);
    let old = rustango_dynmodels::DynTable::objects()
        .where_(rustango_dynmodels::DynTable::name.eq("ud_customers_old"))
        .fetch(&w.pool);
    let at = format!("/dyn_table/{}", old.await.unwrap()[0].id.get().unwrap());
    let list = site.ok("/dyn_table").await;
    assert!(list.contains(&at), "{list}");
    let page = site.ok(&at).await;
    assert!(page.contains("table of old rows"), "{page}");
    assert!(!page.contains("new-column"), "{page}");
    assert!(site.ok("/ud_customers_old").await.contains(">Cy<"));
    assert!(site.get("/ud_customers_old/new").await.status >= 400);
    for (path, status) in [("query", 404), ("new-column", 409)] {
        let refused = site.get(&format!("{at}/{path}")).await;
        assert_eq!(refused.status, status, "{path}: {}", refused.body);
    }
    site.ok(&format!("{at}/drop")).await;
}

/// A person asks only what they may see, at each of the ways to ask.
async fn nobody_asks_a_table_they_may_not_see<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let w = world(tt).await;
    let ruled = DynModelSpec::new(
        DynIdent::new("ud_ruled".to_owned()).unwrap(),
        vec![DynColumn::id(name("id"))],
    );
    w.tables.create(&ruled, "Ruled").await.unwrap();
    let maker = person(tt, &w, "maker", &MAKER).await;
    let at = made(&maker, SPENT).await;

    // This one sees the orders, but not who made them.
    let rights: Vec<&str> = MAKER
        .into_iter()
        .filter(|r| *r != "ud_customers.view")
        .collect();
    let clerk = person(tt, &w, "clerk", &[&rights[..], &["ud_ruled.view"]].concat()).await;
    let page = clerk.ok("/dyn_table/new-view").await;
    let offers = |t: &str| page.contains(&format!("<option value=\"{t}\">"));
    assert!(offers("ud_orders") && !offers("ud_customers"), "{page}");
    assert!(!offers("ud_ruled"), "the app has its own rules: {page}");
    let page = clerk.ok("/dyn_table/new-view?from=ud_orders").await;
    assert!(
        !page.contains("customer_id (") && !page.contains("Customers"),
        "{page}"
    );
    for act in ["look", "save"] {
        for form in [
            SPENT.to_owned(),
            SPENT.replace(
                "j0_path=customer_id",
                "j0_path=customer_id&j0_name=customer&j0_was=customer_id",
            ),
            "from=ud_customers&keep=view&label=Names&c0_of=name".to_owned(),
            "from=ud_customers&keep=view&label=Many&c0_show=count".to_owned(),
            "from=ud_ruled&keep=view&label=Ruled%20ones&c0_show=count".to_owned(),
        ] {
            let page = clerk
                .post("/dyn_table/new-view", &format!("{form}&act={act}"))
                .await;
            assert!(
                [403, 404, 422].contains(&page.status),
                "{act} {form}: {} {}",
                page.status,
                page.body
            );
            assert!(!page.body.contains("Ann") && !page.body.contains("Customers"));
        }
    }
    let no = clerk.get(&format!("{at}/query")).await;
    assert!([403, 404].contains(&no.status), "{}", no.status);
    // The rows were shared with this one: the page does not tell of the table
    // behind them.
    let user = tt.seed_users(Side::A, &["guest"], "some-password-1").await;
    let user = user.unwrap().remove(0);
    for right in [&rights[..], &["ud_spent.view"]].concat() {
        let id = user.user_id().unwrap();
        let given = set_user_perm(Grantor::System, id, right, true, &w.pool);
        given.await.unwrap();
    }
    let guest = Site::login(tt, Side::A, &user);
    let page = guest.ok(&at).await;
    assert!(page.contains("a table you may not see"), "{page}");
    assert!(
        !page.contains("Customers") && !page.contains("customer.name"),
        "{page}"
    );
    for act in ["look", "save"] {
        let form = format!("version=1&from=ud_orders&keep=view&c0_of=total&act={act}");
        let no = guest.post(&format!("{at}/query"), &form).await;
        assert_eq!(no.status, 403, "{}", no.body);
    }
    assert_eq!(
        spent(&w, "ud_spent").await.len(),
        2,
        "the question is the old one"
    );
    // The orders cannot go while a view reads them; this one learns no name.
    let other = person(
        tt,
        &w,
        "other",
        &[&MAKER[..], &["ud_orders.delete"]].concat(),
    )
    .await;
    let orders = w
        .tables
        .get("ud_orders")
        .await
        .unwrap()
        .id
        .get()
        .copied()
        .unwrap();
    let column = format!("/dyn_table/{orders}/column/total/drop");
    for uri in [column, format!("/dyn_table/{orders}/drop")] {
        let page = other.ok(&uri).await;
        assert!(!page.contains("ud_spent"), "{page}");
        let v = page.split("name=\"version\" value=\"").nth(1);
        let v = v.map_or("1", |v| v.split('"').next().unwrap());
        let no = other
            .post(&uri, &format!("version={v}&sure=1&lose=1"))
            .await;
        assert_eq!(no.status, 409, "{}", no.body);
        assert!(no.body.contains("may not see"), "{}", no.body);
        assert!(!no.body.contains("ud_spent"), "{}", no.body);
    }
    // A secret is in no answer, whoever asks.
    for act in ["look", "save"] {
        let form = "from=ud_customers&keep=view&label=Pins&c0_of=pin";
        let no = maker
            .post("/dyn_table/new-view", &format!("{form}&act={act}"))
            .await;
        assert_eq!(no.status, 422, "{}", no.body);
        assert!(!no.body.contains("0000"), "{}", no.body);
    }
}

/// Two people save at the same moment: one of them is told to look again, as
/// their form shows what is not there any more.
async fn of_two_saves_at_once_one_wins<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let w = world(tt).await;
    let maker = person(tt, &w, "maker", &MAKER).await;
    let rights = [&MAKER[..], &["ud_spent.view"]].concat();
    let other = person(tt, &w, "other", &rights).await;
    made(&maker, SPENT).await;
    let less = |n: u32| SPENT.replace("limit=10", &format!("limit={n}&act=save"));
    let size = |n: u32| format!("kind=text&required=1&size={n}");
    for round in 0..3 {
        let n = 50 + round * 2;
        for (table, path, forms) in [
            ("ud_spent", "query", [less(n), less(n + 1)]),
            ("ud_customers", "column/name", [size(n), size(n + 1)]),
        ] {
            let row = w.tables.get(table).await.unwrap();
            let at = format!("/dyn_table/{}/{path}", row.id.get().unwrap());
            let [a, b] = forms.map(|f| format!("version={}&{f}", row.version));
            let (a, b) = tokio::join!(maker.post(&at, &a), other.post(&at, &b));
            let mut both = [a.status, b.status];
            both.sort_unstable();
            assert_eq!(both, [303, 409], "{table}: {} {}", a.body, b.body);
            let now = w.tables.get(table).await.unwrap();
            assert_eq!(now.version, row.version + 1, "{table}");
        }
    }
}

/// What a refusal would say of a table that this one may not see stays unsaid.
async fn a_refusal_names_no_hidden_table<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let w = world(tt).await;
    let table = |n: &str| DynIdent::new(n.to_owned()).unwrap();
    // Its index has the name that a link table "Pairs" would give one.
    let hidden = vec![
        DynColumn::id(name("id")),
        DynColumn::new(name("n"), DynType::I64),
    ];
    let hidden = DynModelSpec::new(table("ud_hidden"), hidden);
    let hidden = hidden.index(DynIndex::new(table("ud_pairs_pair"), vec![name("n")]));
    w.tables.create(&hidden, "").await.unwrap();
    // A calculated column that a view reads as a text.
    let notes = vec![DynColumn::id(name("id")), {
        let n = DynColumn::new(name("word"), DynType::String);
        n.max_length(20)
    }];
    let e = |t: &str| DynExpr::parse(t).unwrap();
    let notes = DynModelSpec::new(table("ud_notes"), notes);
    let notes = notes.calculated(name("loud"), e("upper(word)")).unwrap();
    w.tables.create(&notes, "Notes").await.unwrap();
    let q = DynQuerySpec::new(table("ud_notes")).show(name("innermost"), e("lower(loud)"));
    let app = DynReader::app();
    let lower = table("ud_lower");
    let made = w.tables.create_view(&lower, &q, "", &app);
    made.await.unwrap();

    let maker = person(tt, &w, "maker", &[&MAKER[..], &["ud_notes.view"]].concat()).await;
    let form = "label=Pairs&left=ud_orders&right=ud_customers";
    let no = maker.post("/dyn_table/new-link", form).await;
    assert_eq!(no.status, 409, "{}", no.body);
    assert!(
        no.body.contains("ud_pairs_pair") && no.body.contains("a table you may not see"),
        "{}",
        no.body
    );
    assert!(!no.body.contains("ud_hidden"), "{}", no.body);
    let row = w.tables.get("ud_notes").await.unwrap();
    let at = format!("/dyn_table/{}/column/loud", row.id.get().unwrap());
    let form = format!("version={}&formula=length%28word%29&act=save", row.version);
    let no = maker.post(&at, &form).await;
    assert_eq!(no.status, 409, "{}", no.body);
    assert!(
        no.body.contains("a view you may not see could not read it"),
        "{}",
        no.body
    );
    for word in ["ud_lower", "innermost"] {
        assert!(!no.body.contains(word), "{word}: {}", no.body);
    }
    // Who may see it is told what is wrong.
    let all = [&MAKER[..], &["ud_notes.view", "ud_lower.view"]].concat();
    let no = person(tt, &w, "boss", &all).await.post(&at, &form).await;
    assert_eq!(no.status, 409, "{}", no.body);
    assert!(
        no.body.contains("ud_lower") && no.body.contains("innermost"),
        "{}",
        no.body
    );
}

/// The page at `at` once its table is not refreshed any more.
async fn settled(site: &Site, at: &str) -> String {
    for _ in 0..300 {
        let page = site.ok(at).await;
        if !page.contains("It is being refreshed") {
            return page;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("it is still refreshed");
}

/// A summary table keeps its rows until a person, or an import, asks anew.
async fn a_summary_is_refreshed<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let w = world(tt).await;
    let rights = [&MAKER[..], &["ud_orders.add"]].concat();
    let maker = person(tt, &w, "maker", &rights).await;
    let running = w.jobs.start(tt.pools().clone()).await.unwrap();
    let form = SPENT.replace("keep=view", "keep=summary");
    let at = made(&maker, &form).await;
    let page = settled(&maker, &at).await;
    assert!(
        page.contains("Refresh now") && page.contains("Last refresh"),
        "{page}"
    );
    let old = pairs(&[("Ann", 42), ("Bo", 9)]);
    assert_eq!(spent(&w, "ud_spent").await, old);

    let ann = fixture::live(&w.pool, "ud_customers").await;
    let ann = ann
        .objects()
        .filter("name", "Ann")
        .fetch(&w.pool)
        .await
        .unwrap();
    let ann = serde_json::to_value(ann[0].get("id"))
        .unwrap()
        .as_i64()
        .unwrap();
    add(
        &w.pool,
        "ud_orders",
        &json!({ "total": 100, "customer_id": ann }),
    )
    .await;
    assert_eq!(spent(&w, "ud_spent").await, old, "until the next refresh");
    maker.post(&format!("{at}/refresh"), "").await.saved();
    settled(&maker, &at).await;
    assert_eq!(spent(&w, "ud_spent").await[0].1, 142);

    // After an import, once a person said so.
    let when = format!("{at}/when");
    let version = |page: String| {
        let v = page.split("name=\"version\" value=\"").nth(1).unwrap();
        v.split('"').next().unwrap().to_owned()
    };
    let v = version(maker.ok(&at).await);
    maker
        .post(&when, &format!("version={v}&after_import=1"))
        .await
        .saved();
    let file = format!("total,customer_id\n1000,{ann}\n");
    let sent = maker
        .upload("/ud_orders/__data/import", "t", "a.csv", &file)
        .await;
    assert_eq!(sent.status, 303, "{}", sent.body);
    let form = "was_split=comma&split=comma&c0=total&c1=customer_id&rows=all&act=run";
    maker.post(&sent.location, form).await.saved();
    let mut now = 0;
    for _ in 0..200 {
        now = spent(&w, "ud_spent").await[0].1;
        if now == 1142 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(now, 1142);
    settled(&maker, &at).await;

    // What went wrong is on the page, and on the start page; the rows stay.
    let ddl = tt.pools().ddl_pool(tt.org(Side::A)).await.unwrap();
    drop_table(&ddl, "ud_orders").await;
    maker.post(&format!("{at}/refresh"), "").await.saved();
    let mut failed = None;
    for _ in 0..200 {
        let notes = DynRefresh::objects().fetch(&w.pool).await.unwrap();
        failed = notes[0].failed_at.and(notes[0].error.clone());
        if failed.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    failed.expect("the refresh failed");
    let page = maker.ok("/dyn_table").await;
    assert!(page.contains("Refresh failed"), "{page}");
    let page = maker.ok(&at).await;
    assert!(
        page.contains("failed, and the older rows are shown"),
        "{page}"
    );
    assert!(page.contains("The reason:"), "{page}");
    let reader = ["auth.access_admin", "dyn_table.view", "ud_spent.view"];
    let reader = person(tt, &w, "reader", &reader).await;
    let page = reader.ok(&at).await;
    assert!(
        page.contains("older rows are shown") && !page.contains("The reason:"),
        "{page}"
    );
    assert!(!page.contains("Refresh now"), "{page}");
    assert_eq!(reader.post(&format!("{at}/refresh"), "").await.status, 403);
    assert_eq!(reader.post(&when, "version=1").await.status, 403);
    assert_eq!(spent(&w, "ud_spent").await[0].1, 1142);
    running.shutdown().await;
}

/// The start page tells what runs, and lists no import of another person.
async fn the_start_page_tells_what_runs<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let w = world(tt).await;
    let rights = [&MAKER[..], &["ud_customers.add"]].concat();
    let maker = person(tt, &w, "maker", &rights).await;
    // No worker runs: both wait.
    made(&maker, &SPENT.replace("keep=view", "keep=summary")).await;
    let file = "name,pin\nDi,1\n";
    let sent = maker
        .upload("/ud_customers/__data/import", "t", "di.csv", file)
        .await;
    assert_eq!(sent.status, 303, "{}", sent.body);
    let form = "was_split=comma&split=comma&c0=name&rows=all&act=run";
    maker.post(&sent.location, form).await.saved();
    let page = maker.ok("/dyn_table").await;
    assert!(
        page.contains("It is being refreshed.") && page.contains("di.csv"),
        "{page}"
    );
    assert!(page.contains("waits for a worker"), "{page}");
    let other = person(tt, &w, "other", &rights).await;
    let page = other.ok("/dyn_table").await;
    assert!(
        page.contains("Customers") && !page.contains("di.csv"),
        "{page}"
    );
    assert!(!page.contains("ud_spent"), "{page}");
}

/// A timetable is one schedule: it follows a new name, and goes with the table.
#[cfg(feature = "schedules")]
async fn a_summary_has_a_timetable<DB: TenantDb>(tt: &TwoTenants<DB>) {
    use rustango_schedules::{Schedule, ScheduleRow};
    let w = world(tt).await;
    let maker = person(tt, &w, "maker", &MAKER).await;
    let at = made(&maker, &SPENT.replace("keep=view", "keep=summary")).await;
    let rows = async || ScheduleRow::objects().fetch(&w.pool).await.unwrap();
    let when = format!("{at}/when");
    let post = async |form: &str| {
        let page = maker.ok(&at).await;
        let v = page.split("name=\"version\" value=\"").nth(1).unwrap();
        let v = v.split('"').next().unwrap();
        maker.post(&when, &format!("version={v}&{form}")).await
    };
    let page = maker.ok(&at).await;
    assert!(page.contains("Refresh by itself"), "{page}");
    post("every=never").await.saved();
    assert!(rows().await.is_empty());
    for wrong in [
        "time=25:00&zone=UTC",
        "time=&zone=UTC",
        "time=03:00&zone=Mars",
    ] {
        let no = post(&format!("every=day&{wrong}")).await;
        assert_eq!(no.status, 422, "{wrong}: {}", no.body);
        assert!(rows().await.is_empty(), "{wrong}");
    }
    post("every=week&day=1&time=03:05&zone=Europe/Berlin")
        .await
        .saved();
    let row = rows().await.remove(0);
    let monday = Schedule::cron("5 3 * * 1").zone("Europe/Berlin");
    assert_eq!(row.schedule(), Some(monday));
    assert!(row.payload.contains("ud_spent"), "{}", row.payload);
    let page = maker.ok(&at).await;
    assert!(
        page.contains("value=\"03:05\"") && page.contains("Next: "),
        "{page}"
    );
    // What only the page of the schedule sets, this form leaves alone.
    use rustango::sql::UpdaterPool as _;
    let set = ScheduleRow::objects().update().set("enabled", false);
    let set = set.set("spread_secs", 90_i64).set("catch_up", true);
    set.execute(&w.pool).await.unwrap();
    let same = "every=week&day=1&time=03:05&zone=Europe/Berlin";
    post(&format!("{same}&after_import=1")).await.saved();
    let row = rows().await.remove(0);
    assert_eq!(
        (row.enabled, row.spread_secs, row.catch_up),
        (false, 90, true)
    );
    let notes = DynRefresh::objects().fetch(&w.pool).await.unwrap();
    assert!(notes[0].after_import);
    post("every=hour&zone=UTC").await.saved();
    let row = rows().await.remove(0);
    let hourly = Schedule::every(Duration::from_secs(3600));
    let hourly = hourly.spread(Duration::from_secs(90)).catch_up(true);
    assert_eq!((row.schedule(), row.enabled), (Some(hourly), false));

    change(&maker, &format!("{at}/rename"), "label=Best&name=ud_best")
        .await
        .saved();
    let all = rows().await;
    assert_eq!(all.len(), 1);
    assert!(all[0].payload.contains("ud_best"), "{}", all[0].payload);
    change(&maker, &format!("{at}/drop"), "sure=1")
        .await
        .saved();
    assert!(rows().await.is_empty());
    assert!(ScheduleRow::objects()
        .where_(ScheduleRow::enabled.eq(true))
        .fetch(&tt.pool(Side::B).await.unwrap())
        .await
        .unwrap()
        .is_empty());
}

#[cfg(feature = "schedules")]
rustango::two_tenants_test! {
    scenarios: [
        a_question_is_typed_looked_at_and_saved,
        an_answer_is_only_read,
        old_rows_are_shown_and_only_read,
        nobody_asks_a_table_they_may_not_see,
        a_summary_is_refreshed,
        of_two_saves_at_once_one_wins,
        a_refusal_names_no_hidden_table,
        the_start_page_tells_what_runs,
        a_summary_has_a_timetable,
    ],
}
#[cfg(not(feature = "schedules"))]
rustango::two_tenants_test! {
    scenarios: [
        a_question_is_typed_looked_at_and_saved,
        an_answer_is_only_read,
        old_rows_are_shown_and_only_read,
        nobody_asks_a_table_they_may_not_see,
        a_summary_is_refreshed,
        of_two_saves_at_once_one_wins,
        a_refusal_names_no_hidden_table,
        the_start_page_tells_what_runs,
    ],
}
