//! What an app hides, locks or marks in code holds on every page of the
//! admin, and a table without such columns opens as before. Two tenants,
//! every backend.

#![cfg(all(feature = "console", feature = "tenancy"))]

#[path = "console_tri/fixture.rs"]
mod fixture;

use std::sync::OnceLock;

use fixture::Site;
use rustango::auth::permissions::{set_user_perm, Grantor};
use rustango::auth::UserId;
use rustango::jobs::{DatabaseJobQueue, TenantJobs};
use rustango::sql::Pool;
use rustango::tenancy::TenantDb;
use rustango::testkit::two_tenants::{Side, TwoTenants};
use rustango_dynmodels::{
    Console, DataLoss, DynColumn, DynExpr, DynIdent, DynModelSpec, DynOnDelete, DynQuerySpec,
    DynReader, DynType, DynUpload, DynUploadState, ReflectOptions, TableEditor,
};
use serde_json::{json, Value};

fn name(n: &str) -> DynIdent {
    DynIdent::column(n).unwrap()
}

fn text(n: &str) -> DynColumn {
    DynColumn::new(name(n), DynType::String)
        .max_length(40)
        .nullable()
}

fn console() -> &'static Console {
    static CONSOLE: OnceLock<Console> = OnceLock::new();
    CONSOLE.get_or_init(|| {
        let opts = ReflectOptions::default()
            .skip(&["note"])
            .secret(&["pay"])
            .read_only(&["grade"])
            .audit(&["grade"])
            .soft_delete("gone_at");
        let console = Console::with_rules(fixture::rules()).unwrap().options(opts);
        let console = console.storage(fixture::files().clone());
        console.clone().install().expect("the first one");
        console
    })
}

struct World {
    pool: Pool,
    tables: TableEditor,
    jobs: TenantJobs,
}

/// Staff has all the columns the options name, visits only a link to it, and
/// `gone_at` of the visits is a text.
async fn world<DB: TenantDb>(tt: &TwoTenants<DB>) -> World {
    tt.create_tables(&fixture::own_tables()).await.unwrap();
    for side in [Side::A, Side::B] {
        let ddl = tt.pools().ddl_pool(tt.org(side)).await.unwrap();
        DatabaseJobQueue::ensure_table(&ddl).await.unwrap();
        rustango::orm::audit::ensure_table(&ddl).await.unwrap();
    }
    let tables = TableEditor::for_tenant(&fixture::rules(), tt.pools(), tt.org(Side::A)).await;
    let tables = tables.unwrap();
    let table = |n: &str| DynIdent::new(n.to_owned()).unwrap();
    let gone = DynColumn::new(name("gone_at"), DynType::DateTime).nullable();
    let id = || DynColumn::id(name("id"));
    let columns = vec![
        id(),
        text("name"),
        text("note"),
        text("pay"),
        text("grade"),
        gone,
    ];
    let staff = DynModelSpec::new(table("ud_staff"), columns);
    tables.create(&staff, "Staff").await.unwrap();
    let to = DynColumn::new(name("staff_id"), DynType::I64)
        .references(table("ud_staff"), DynOnDelete::Restrict);
    let visits = DynModelSpec::new(
        table("ud_visits"),
        vec![
            id(),
            text("place"),
            text("pay"),
            text("gone_at"),
            to.nullable(),
        ],
    );
    tables.create(&visits, "Visits").await.unwrap();
    let pool = tt.pool(Side::A).await.unwrap();
    for (who, gone) in [("Ann", None), ("Bo", Some("2026-01-02T03:04:05Z"))] {
        let row = json!({
            "name": who, "note": "hidden-note", "pay": "hidden-pay", "grade": "seven",
            "gone_at": gone,
        });
        add(&pool, "ud_staff", &row).await;
    }
    let row = json!({ "place": "Rome", "pay": "hidden-pay", "gone_at": "a word", "staff_id": 1 });
    add(&pool, "ud_visits", &row).await;
    let jobs = TenantJobs::new().idle_poll_max(std::time::Duration::from_millis(100));
    console().jobs(&jobs).await;
    World { pool, tables, jobs }
}

async fn add(pool: &Pool, table: &str, row: &Value) {
    let model = fixture::live(pool, table).await;
    model.insert(row.as_object().unwrap(), pool).await.unwrap();
}

/// The rows of the table as the database has them, the oldest first.
async fn rows(w: &World, table: &str) -> Vec<Value> {
    let model = fixture::live(&w.pool, table).await;
    let rows = model.objects().order_by_asc("id").fetch(&w.pool).await;
    rows.unwrap().iter().map(|r| json!(r)).collect()
}

/// Someone with every right on the tables.
async fn boss<DB: TenantDb>(tt: &TwoTenants<DB>, w: &World) -> Site {
    let user = tt.seed_users(Side::A, &["boss"], "some-password-1").await;
    let user = user.unwrap().remove(0);
    let id = user.user_id().unwrap();
    let mut rights = vec!["auth.access_admin".to_owned()];
    for table in ["dyn_table", "ud_staff", "ud_visits"] {
        rights.extend(["view", "add", "change", "delete"].map(|r| format!("{table}.{r}")));
    }
    for right in rights {
        let given = set_user_perm(Grantor::System, id, &right, true, &w.pool);
        given.await.unwrap();
    }
    Site::login(tt, Side::A, &user).with(w.jobs.clone())
}

/// Nothing of the hidden columns is on `page`.
fn hides(at: &str, page: &str) {
    for word in ["hidden-note", "hidden-pay", "name=\"note\"", "name=\"pay\""] {
        assert!(!page.contains(word), "{at} has {word}: {page}");
    }
}

/// The table's own page and its forms.
async fn page_of(site: &Site, w: &World, table: &str) -> (String, String) {
    let id = *w.tables.get(table).await.unwrap().id.get().unwrap();
    let at = format!("/dyn_table/{id}");
    let page = site.ok(&at).await;
    (at, page)
}

async fn change(site: &Site, at: &str, path: &str, form: &str) -> fixture::Page {
    let shown = site.ok(&format!("{at}/rename")).await;
    let version = shown.split("name=\"version\" value=\"").nth(1).unwrap();
    let version = version.split('"').next().unwrap();
    let form = format!("version={version}&{form}");
    site.post(&format!("{at}/{path}"), &form).await
}

async fn the_rows_keep_the_options<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let w = world(tt).await;
    let site = boss(tt, &w).await;
    let list = site.ok("/ud_staff").await;
    hides("list", &list);
    assert!(list.contains("Ann") && list.contains("seven"), "{list}");
    assert!(!list.contains(">Bo<"), "a deleted row is shown: {list}");
    let found = site.ok("/ud_staff?q=hidden-pay").await;
    assert!(!found.contains("Ann"), "{found}");
    let found = site.ok("/ud_staff?q=hidden-note").await;
    assert!(!found.contains("Ann"), "{found}");
    assert!(site.ok("/ud_staff?q=seven").await.contains("Ann"));
    let trash = site.ok("/ud_staff?trashed=1").await;
    assert!(trash.contains("Bo") && !trash.contains("Ann"), "{trash}");

    hides("detail", &site.ok("/ud_staff/1").await);
    let form = site.ok("/ud_staff/1/edit").await;
    hides("form", &form);
    let grade = form.split("name=\"grade\"").nth(1);
    let grade = grade.map(|g| g.split('>').next().unwrap());
    assert!(grade.is_none_or(|g| g.contains("readonly")), "{form}");
    let typed = "name=Anna&note=typed&pay=typed&grade=typed";
    site.post("/ud_staff/1", typed).await.saved();
    let row = &rows(&w, "ud_staff").await[0];
    assert_eq!(
        (&row["name"], &row["note"], &row["pay"], &row["grade"]),
        (
            &json!("Anna"),
            &json!("hidden-note"),
            &json!("hidden-pay"),
            &json!("seven")
        )
    );
    site.post("/ud_staff", &typed.replace("Anna", "Cy"))
        .await
        .saved();
    let row = rows(&w, "ud_staff").await.pop().unwrap();
    assert_eq!(
        (&row["name"], &row["note"], &row["pay"], &row["grade"]),
        (&json!("Cy"), &Value::Null, &Value::Null, &Value::Null)
    );

    // Deleted here is marked, not gone.
    site.post("/ud_staff/3/delete", "confirm=yes").await.saved();
    let row = rows(&w, "ud_staff").await.pop().unwrap();
    assert!(row["name"] == "Cy" && !row["gone_at"].is_null(), "{row}");

    let csv = site.ok("/ud_staff/__data/export.csv").await;
    assert_eq!(csv.lines().next(), Some("id,name,grade,gone_at"), "{csv}");
    assert!(csv.contains("Anna") && !csv.contains("Bo"), "{csv}");
    hides("export", &csv);

    // No page of an import offers them, and a form typed by hand does not either.
    let new = "/ud_staff/__data/import";
    let file = "name,note,pay,grade\nDi,typed,typed,typed\n";
    let up = site.upload(new, "t", "staff.csv", file).await;
    assert_eq!(up.status, 303, "{}", up.body);
    let page = site.ok(&up.location).await;
    let offered = |c: &str| page.contains(&format!("<option value=\"{c}\""));
    assert!(offered("name"), "{page}");
    for c in ["note", "pay", "grade"] {
        assert!(!offered(c), "{c}: {page}");
    }
    let form = "was_split=comma&split=comma&c0=name&c1=note&c2=pay&c3=grade&rows=all&act=look";
    let look = site.post(&up.location, form).await;
    for c in ["note", "pay", "grade"] {
        let taken = format!("<option value=\"{c}\"");
        assert!(!look.body.contains(&taken), "{c}: {}", look.body);
    }

    // The options name columns that visits do not have, or not so.
    let list = site.ok("/ud_visits").await;
    assert!(list.contains("Rome") && list.contains("a word"), "{list}");
    assert!(list.contains("Ann"), "the name behind the link: {list}");
    hides("visits", &list);
    site.post("/ud_visits/1", "place=Oslo&gone_at=a+word&staff_id=1")
        .await
        .saved();
}

async fn the_tables_keep_the_options<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let w = world(tt).await;
    let table = DynIdent::new("ud_staff").unwrap();
    // Changes of code are in the history: its hidden columns stay unnamed.
    let longer = text("note").max_length(50);
    w.tables
        .change_column(&table, longer, DataLoss::Refuse)
        .await
        .unwrap();
    let site = boss(tt, &w).await;
    let (at, page) = page_of(&site, &w, "ud_staff").await;
    assert!(page.contains("grade") && page.contains("Changed something about a hidden column"));
    for c in ["note", "pay"] {
        assert!(!page.contains(&format!("column/{c}")), "{c}: {page}");
        assert!(!page.contains(&format!("column {c}")), "{c}: {page}");
        let gone = site.get(&format!("{at}/column/{c}")).await;
        assert_eq!(gone.status, 404, "{}", gone.body);
    }
    for form in ["new-index", "new-rule", "new-formula"] {
        let page = site.ok(&format!("{at}/{form}")).await;
        for c in ["note", "pay"] {
            assert!(!page.contains(&format!(">{c}<")), "{form} {c}: {page}");
        }
    }
    let home = site.ok("/dyn_table").await;
    assert!(
        home.contains(r#"<td data-label="Columns">4</td>"#),
        "{home}"
    );
    let seen = "formula=concat%28name%2C+pay%29&name=both&act=look";
    let seen = change(&site, &at, "new-formula", seen).await;
    assert_eq!(seen.status, 422, "{}", seen.body);
    assert!(seen.body.contains("no column `pay`"), "{}", seen.body);

    // The code finds these by name, so a new name would open them.
    for c in ["grade", "gone_at"] {
        for (path, form) in [("rename", "name=other"), ("drop", "sure=1")] {
            let no = change(&site, &at, &format!("column/{c}/{path}"), form).await;
            assert_eq!(no.status, 409, "{c} {path}: {}", no.body);
            assert!(no.body.contains("code of the app"), "{}", no.body);
        }
    }
    // And no new column may take a name that no page shows.
    let (visits, _) = page_of(&site, &w, "ud_visits").await;
    for (path, form) in [
        ("new-column", "name=Note&kind=text"),
        ("column/place/rename", "name=note"),
        (
            "new-formula",
            "name=note&formula=concat%28place%2C+place%29",
        ),
    ] {
        let no = change(&site, &visits, path, form).await;
        assert_eq!(no.status, 422, "{path}: {}", no.body);
        assert!(no.body.contains("keeps this name"), "{path}: {}", no.body);
    }
    let form = "label=New&c0_name=note&c0_kind=text&_save=1";
    let no = site.post("/dyn_table/new", form).await;
    assert_eq!(no.status, 422, "{}", no.body);
    assert!(no.body.contains("keeps this name"), "{}", no.body);

    // The other columns change as before, and a rule can still come and go.
    change(&site, &at, "column/grade", "kind=text&size=60")
        .await
        .saved();
    let made = change(
        &site,
        &at,
        "new-rule",
        "name=No+x&formula=name+%3C%3E+%27x%27",
    )
    .await;
    assert_eq!(made.status, 303, "{}", made.body);
    let spec = w
        .tables
        .get("ud_staff")
        .await
        .unwrap()
        .table_spec()
        .unwrap();
    assert!(
        !spec.column("note").unwrap().secret,
        "the options are not written down"
    );
    let rule = &spec.checks[0].name;
    change(&site, &at, &format!("rule/{rule}/drop"), "")
        .await
        .saved();
    let look = "name=both&formula=concat%28name%2C+grade%29&act=look";
    let look = change(&site, &at, "new-formula", look).await;
    assert_eq!(look.status, 200, "{}", look.body);
}

async fn a_question_keeps_the_options<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let w = world(tt).await;
    let site = boss(tt, &w).await;
    let form = site.ok("/dyn_table/new-view?from=ud_visits").await;
    assert!(form.contains("place"), "{form}");
    assert!(!form.contains("pay ("), "{form}");
    let ask = |of: &str, name: &str| {
        format!("from=ud_visits&keep=view&label=Seen&c0_of={of}&c0_name={name}")
    };
    let no = site
        .post(
            "/dyn_table/new-view",
            &format!("{}&act=look", ask("pay", "x")),
        )
        .await;
    assert_eq!(no.status, 422, "{}", no.body);
    let no = site
        .post(
            "/dyn_table/new-view",
            &format!("{}&act=save", ask("place", "pay")),
        )
        .await;
    assert_eq!(no.status, 422, "a column nobody would see: {}", no.body);
    let made = site
        .post(
            "/dyn_table/new-view",
            &format!("{}&act=save", ask("place", "at")),
        )
        .await;
    assert_eq!(made.status, 303, "{}", made.body);
}

/// Someone with `rights`, and the queue of `w`.
async fn person<DB: TenantDb>(
    tt: &TwoTenants<DB>,
    w: &World,
    who: &str,
    rights: &[&str],
) -> (Site, UserId) {
    let user = tt.seed_users(Side::A, &[who], "some-password-1").await;
    let user = user.unwrap().remove(0);
    let id = user.user_id().unwrap();
    for right in rights {
        let given = set_user_perm(Grantor::System, id, right, true, &w.pool);
        given.await.unwrap();
    }
    (Site::login(tt, Side::A, &user).with(w.jobs.clone()), id)
}

/// Views and summary tables of the time before the app hid `pay` and `note`:
/// what came from them is hidden too, and nothing new is read from them.
async fn an_older_question_keeps_the_options<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let w = world(tt).await;
    let table = |n: &str| DynIdent::new(n.to_owned()).unwrap();
    let e = |t: &str| DynExpr::parse(t).unwrap();
    let app = DynReader::app();
    let [ud_v, ud_s, ud_o, ud_p] = ["ud_v", "ud_s", "ud_o", "ud_p"].map(table);
    let staff = || DynQuerySpec::new(table("ud_staff")).show(name("who"), e("name"));
    let view = staff()
        .show(name("money"), e("upper(pay)"))
        .order_by(name("money"), false);
    let made = w.tables.create_view(&ud_v, &view, "", &app);
    made.await.unwrap();
    let sum = staff().show(name("money"), e("concat(pay, note)"));
    let made = w.tables.create_summary(&ud_s, &sum, "", &app);
    made.await.unwrap();
    // As before the options were there.
    w.tables.refresh(&table("ud_s")).await.unwrap();
    let over = DynQuerySpec::new(table("ud_s"))
        .show(name("who"), e("who"))
        .show(name("encore"), e("money"));
    let made = w.tables.create_summary(&ud_o, &over, "", &app);
    made.await.unwrap();
    w.tables.refresh(&table("ud_o")).await.unwrap();
    let only = DynQuerySpec::new(table("ud_staff")).show(name("money"), e("pay"));
    let made = w.tables.create_view(&ud_p, &only, "", &app);
    made.await.unwrap();

    let hidden = |at: &str, page: &str| {
        for word in ["hidden-", "HIDDEN-", "money", "encore"] {
            assert!(!page.contains(word), "{at} has {word}: {page}");
        }
    };
    let mut rights = vec!["auth.access_admin".to_owned()];
    rights.extend(["view", "add", "change"].map(|r| format!("dyn_table.{r}")));
    rights.extend(["staff", "v", "s", "o", "p"].map(|t| format!("ud_{t}.view")));
    let rights: Vec<&str> = rights.iter().map(String::as_str).collect();
    let (site, _) = person(tt, &w, "asker", &rights).await;
    // Nothing of this one is left to show.
    assert_eq!(site.get("/ud_p").await.status, 404);
    for t in ["ud_v", "ud_s", "ud_o"] {
        for uri in [
            format!("/{t}"),
            format!("/{t}?q=hidden"),
            format!("/{t}/__data/export.csv"),
        ] {
            let page = site.ok(&uri).await;
            hidden(&uri, &page);
            let shows = page.contains("Ann");
            assert_eq!(shows, !uri.contains("?q="), "{uri}: {page}");
        }
        let (at, page) = page_of(&site, &w, t).await;
        hidden(&at, &page);
        assert!(page.contains("the app hides now"), "{t}: {page}");
        let form = site.ok(&format!("{at}/query")).await;
        hidden(&at, &form);
        assert!(form.contains("the app hides now"), "{t}: {form}");
    }
    // A question over the older one does not get it out either.
    let (at, _) = page_of(&site, &w, "ud_s").await;
    let form = site.ok("/dyn_table/new-view?from=ud_s").await;
    assert!(form.contains("value=\"who\""), "{form}");
    hidden("new view", &form);
    for act in ["look", "save"] {
        let form = format!("from=ud_s&keep=view&label=Out&c0_of=money&act={act}");
        let no = site.post("/dyn_table/new-view", &form).await;
        assert_eq!(no.status, 422, "{}", no.body);
        assert!(!no.body.contains("hidden-pay"), "{}", no.body);
    }

    // A refresh reads it no more, in the request and in a worker.
    let running = w.jobs.start(tt.pools().clone()).await.unwrap();
    for t in ["ud_s", "ud_o"] {
        let (at, _) = page_of(&site, &w, t).await;
        site.post(&format!("{at}/refresh"), "").await.saved();
        let why = why_of(&w, t).await;
        assert!(why.contains("the app hides"), "{t}: {why}");
        let page = site.ok(&at).await;
        hidden(&at, &page);
        assert!(page.contains("the app hides now"), "{t}: {page}");
        // Not the name of a style.
        let page = page.replace("empty-note", "");
        for name in ["pay", "note"] {
            assert!(!page.contains(name), "{t} tells of {name}: {page}");
        }
        assert!(site.ok(&format!("/{t}")).await.contains("Ann"), "{t}");
    }
    // Another question mends it.
    let q = DynQuerySpec::new(table("ud_visits")).show(name("who"), e("place"));
    let loss = DataLoss::Allow;
    w.tables.drop_table(&ud_o, loss).await.unwrap();
    w.tables.change_query(&ud_s, &q, &app).await.unwrap();
    site.post(&format!("{at}/refresh"), "").await.saved();
    for _ in 0..200 {
        let note = w.tables.last_refresh(&table("ud_s")).await.unwrap();
        if note.is_some_and(|n| n.finished_at.is_some()) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let note = w
        .tables
        .last_refresh(&table("ud_s"))
        .await
        .unwrap()
        .unwrap();
    assert!(note.failed_at.is_none(), "{note:?}");
    let page = site.ok(&at).await;
    assert!(!page.contains("the app hides now"), "{page}");
    running.shutdown().await;
}

/// Why the last refresh of `table` failed.
async fn why_of(w: &World, table: &str) -> String {
    let table = DynIdent::new(table.to_owned()).unwrap();
    for _ in 0..200 {
        let note = w.tables.last_refresh(&table).await.unwrap();
        if let Some(why) = note.and_then(|n| n.error) {
            return why;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("it did not fail");
}

/// Neither the table nor the one that links to it has all the columns the
/// options name: a delete follows the link all the same.
async fn a_delete_reaches_a_table_without_the_options<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let w = world(tt).await;
    let table = |n: &str| DynIdent::new(n.to_owned()).unwrap();
    let id = || DynColumn::id(name("id"));
    let teams = DynModelSpec::new(table("ud_teams"), vec![id(), text("name"), text("note")]);
    w.tables.create(&teams, "Teams").await.unwrap();
    let to = DynColumn::new(name("team_id"), DynType::I64)
        .references(table("ud_teams"), DynOnDelete::Cascade);
    let posts = DynModelSpec::new(table("ud_posts"), vec![id(), text("name"), to]);
    w.tables.create(&posts, "Posts").await.unwrap();
    for n in 1..=2 {
        add(&w.pool, "ud_teams", &json!({"name": format!("team {n}")})).await;
        let post = json!({"name": "first", "team_id": n});
        add(&w.pool, "ud_posts", &post).await;
    }
    let rights = ["auth.access_admin", "ud_teams.view", "ud_teams.delete"];
    let rights = [&rights[..], &["ud_posts.view", "ud_posts.delete"]].concat();
    let (clerk, _) = person(tt, &w, "clerk", &rights).await;
    clerk.post("/ud_teams/1/delete", "").await.saved();
    let many = "action=delete_selected&_selected=2";
    let ask = format!("{many}&_ask=1");
    let asked = clerk.post("/ud_teams/__action", &ask).await.body;
    assert!(asked.contains("1 row of Posts is deleted too"), "{asked}");
    clerk.post("/ud_teams/__action", many).await.saved();
    assert_eq!(rows(&w, "ud_posts").await, [] as [Value; 0]);
}

/// A row with a time in the soft-delete column is in the trash, so who fills
/// that column needs the right to delete.
async fn an_import_deletes_only_with_the_right<DB: TenantDb>(tt: &TwoTenants<DB>) {
    use rustango::sql::FetcherPool as _;
    let w = world(tt).await;
    let table = DynIdent::new("ud_crew".to_owned()).unwrap();
    let gone = DynColumn::new(name("gone_at"), DynType::DateTime).nullable();
    let columns = vec![DynColumn::id(name("id")), text("name"), gone];
    let crew = DynModelSpec::new(table, columns);
    w.tables.create(&crew, "Crew").await.unwrap();
    let rights = ["auth.access_admin", "ud_crew.view", "ud_crew.add"];
    let rights = [&rights[..], &["ud_crew.change"]].concat();
    let (clerk, _) = person(tt, &w, "clerk", &rights).await;
    let all = [&rights[..], &["ud_crew.delete"]].concat();
    let (chief, chief_id) = person(tt, &w, "chief", &all).await;
    let form = "was_split=comma&split=comma&c0=name&c1=gone_at&rows=all&act=run";
    let mut at = Vec::new();
    // The chief may, until the right is gone: the worker asks again.
    for (site, who) in [(&clerk, "Ann"), (&chief, "Bo"), (&chief, "Cy")] {
        let file = format!("name,gone_at\n{who},2026-01-02T03:04:05Z\n");
        let new = "/ud_crew/__data/import";
        let up = site.upload(new, "t", "a.csv", &file).await;
        assert_eq!(up.status, 303, "{}", up.body);
        let page = site.ok(&up.location).await;
        let offers = page.contains("<option value=\"gone_at\"");
        assert_eq!(offers, who != "Ann", "{who}: {page}");
        at.push(up.location);
    }
    let may = async |yes: bool| {
        let given = set_user_perm(Grantor::System, chief_id, "ud_crew.delete", yes, &w.pool);
        given.await.unwrap();
    };
    // Each import once it is over, the oldest first.
    let over = async |n: usize| {
        for _ in 0..200 {
            let all = DynUpload::objects().order_by(&[("id", false)]);
            let all = all.fetch(&w.pool).await.unwrap();
            let ends = [DynUploadState::Done, DynUploadState::Failed];
            if all.iter().filter(|u| ends.contains(&u.state)).count() == n {
                return all;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("the imports are not over");
    };
    clerk.post(&at[0], form).await.saved();
    chief.post(&at[1], form).await.saved();
    may(false).await;
    let running = w.jobs.start(tt.pools().clone()).await.unwrap();
    let all = over(2).await;
    assert_eq!(all[1].state, DynUploadState::Failed);
    assert!(all[1].why.contains("ud_crew.delete"), "{}", all[1].why);
    let crew = async || {
        let rows = rows(&w, "ud_crew").await;
        let of = |r: &Value| {
            (
                r["name"].as_str().unwrap().to_owned(),
                r["gone_at"].is_null(),
            )
        };
        rows.iter().map(of).collect::<Vec<_>>()
    };
    // The clerk's row is there and not deleted: that column was left out.
    assert_eq!(crew().await, [("Ann".to_owned(), true)]);
    may(true).await;
    chief.post(&at[2], form).await.saved();
    over(3).await;
    let now = [("Ann".to_owned(), true), ("Cy".to_owned(), false)];
    assert_eq!(crew().await, now);
    running.shutdown().await;
}

rustango::two_tenants_test! {
    scenarios: [
        the_rows_keep_the_options,
        the_tables_keep_the_options,
        a_question_keeps_the_options,
        an_older_question_keeps_the_options,
        a_delete_reaches_a_table_without_the_options,
        an_import_deletes_only_with_the_right,
    ],
}
