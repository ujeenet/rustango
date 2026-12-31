//! A CSV file goes into a table through the admin and a tenant's worker: who
//! may, what is told before and after, and where the file goes. Two tenants,
//! every backend.

#![cfg(all(feature = "console", feature = "tenancy"))]

#[path = "console_tri/fixture.rs"]
mod fixture;

use std::time::Duration;
use tokio::sync::Mutex;

use fixture::Site;
use rustango::auth::object_permissions::ObjectPermission;
use rustango::auth::permissions::{set_user_perm, Grantor};
use rustango::auth::User;
use rustango::core::Column as _;
use rustango::jobs::{DatabaseJobQueue, TenantJobs};
use rustango::orm::audit::{self, AuditFilter};
use rustango::sql::{FetcherPool as _, Pool, UpdaterPool as _};
use rustango::storage::Storage as _;
use rustango::tenancy::TenantDb;
use rustango::testkit::two_tenants::{Side, TwoTenants};
use rustango_dynmodels::{
    DataLoss, DynColumn, DynIdent, DynModelSpec, DynOnDelete, DynType, DynUpload, DynUploadState,
    TableEditor,
};
use serde_json::Value;

const ADMIN: &str = "auth.access_admin";

/// All tests of a process have one storage.
static STORAGE: Mutex<()> = Mutex::const_new(());

/// Tenant A with cities (a code no two have, a name, a country), countries,
/// and the queue the admins of `tt` use.
async fn world<DB: TenantDb>(tt: &TwoTenants<DB>) -> (Pool, TenantJobs) {
    let console = fixture::console();
    tt.create_tables(&fixture::own_tables()).await.unwrap();
    for side in [Side::A, Side::B] {
        let ddl = tt.pools().ddl_pool(tt.org(side)).await.unwrap();
        DatabaseJobQueue::ensure_table(&ddl).await.unwrap();
        audit::ensure_table(&ddl).await.unwrap();
    }
    let tables = TableEditor::for_tenant(&fixture::rules(), tt.pools(), tt.org(Side::A)).await;
    let tables = tables.unwrap();
    let id = |n: &str| DynIdent::column(n).unwrap();
    let text = |n: &str| DynColumn::new(id(n), DynType::String).max_length(20);
    let countries = DynModelSpec::new(
        DynIdent::new("ud_countries").unwrap(),
        vec![DynColumn::id(id("id")), text("name")],
    );
    tables.create(&countries, "Countries").await.unwrap();
    let to = DynIdent::new("ud_countries").unwrap();
    let cities = DynModelSpec::new(
        DynIdent::new("ud_cities").unwrap(),
        vec![
            DynColumn::id(id("id")),
            text("code").unique(),
            text("name").nullable(),
            DynColumn::new(id("people"), DynType::I64).nullable(),
            DynColumn::new(id("country_id"), DynType::I64)
                .references(to, DynOnDelete::Restrict)
                .nullable(),
        ],
    );
    tables.create(&cities, "Cities").await.unwrap();
    let jobs = TenantJobs::new().idle_poll_max(Duration::from_millis(200));
    console.jobs(&jobs).await;
    (tt.pool(Side::A).await.unwrap(), jobs)
}

async fn person<DB: TenantDb>(
    tt: &TwoTenants<DB>,
    jobs: &TenantJobs,
    name: &str,
    codenames: &[&str],
) -> Site {
    let pool = tt.pool(Side::A).await.unwrap();
    let user = tt.seed_users(Side::A, &[name], "some-password-1").await;
    let user = user.unwrap().remove(0);
    let id = user.user_id().unwrap();
    for codename in codenames {
        let given = set_user_perm(Grantor::System, id, codename, true, &pool);
        given.await.unwrap();
    }
    Site::login(tt, Side::A, &user).with(jobs.clone())
}

const NEW: &str = "/ud_cities/__data/import";

/// The page of `file` after its upload.
async fn uploaded(site: &Site, file: &str) -> String {
    let page = site.upload(NEW, "t", "cities.csv", file).await;
    assert_eq!(page.status, 303, "{}", page.body);
    page.location
}

/// The page once no worker is at it any more.
async fn ended(site: &Site, at: &str) -> String {
    for _ in 0..200 {
        let page = site.ok(at).await;
        if !page.contains("<progress") {
            return page;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("it still runs");
}

async fn cities(pool: &Pool) -> Vec<(String, String)> {
    let model = fixture::live(pool, "ud_cities").await;
    let rows = model.objects().order_by_asc("code").fetch(pool).await;
    let text = |v: Option<&Value>| v.and_then(Value::as_str).unwrap_or_default().to_owned();
    let rows = rows.unwrap();
    rows.iter()
        .map(|r| (text(r.get("code")), text(r.get("name"))))
        .collect()
}

fn pairs(all: &[(&str, &str)]) -> Vec<(String, String)> {
    let own = |(a, b): &(&str, &str)| ((*a).to_owned(), (*b).to_owned());
    all.iter().map(own).collect()
}

async fn stored() -> usize {
    let all = fixture::files().list("dyn-imports/", None, 1000).await;
    all.unwrap().objects.len()
}

/// Upload, look, all or nothing, then the good rows, then an update by key.
async fn a_file_is_imported<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let _one = STORAGE.lock().await;
    let (pool, jobs) = world(tt).await;
    let running = jobs.start(tt.pools().clone()).await.unwrap();
    let rights = [ADMIN, "ud_cities.view", "ud_cities.add", "ud_cities.change"];
    let site = person(tt, &jobs, "anna", &rights).await;
    assert!(site.ok("/ud_cities").await.contains(NEW));
    site.ok(NEW).await;

    let file = "code;Full name;people\nro;Rome;3\nos;Oslo;many\nro;Again;1\n";
    let at = uploaded(&site, file).await;
    let page = site.ok(&at).await;
    // Found by itself: the semicolon, and the columns with the same name.
    assert!(page.contains(r#"value="semicolon" selected"#), "{page}");
    assert!(page.contains("Rome, Oslo, Again"), "{page}");
    assert!(page.contains("Wrong rows: 1 of 3."), "{page}");
    // Enter presses the first button of the form.
    let (_, form) = page.split_once(r#"class="change-form">"#).unwrap();
    let (_, first) = form.split_once("<button").unwrap();
    let (first, _) = first.split_once('>').unwrap();
    assert!(first.contains(r#"value="look""#), "{first}");
    let form = "was_split=semicolon&split=semicolon&c0=code&c1=name&c2=people&rows=all";
    let look = site.post(&at, &format!("{form}&act=look")).await;
    assert_eq!(look.status, 200, "{}", look.body);
    assert!(look.body.contains(r#"<option value="name" selected>"#));
    let same = form.replace("c1=name", "c1=code");
    let same = site.post(&at, &format!("{same}&act=run")).await;
    assert_eq!(same.status, 422, "{}", same.body);
    assert_eq!(cities(&pool).await, []);

    site.post(&at, &format!("{form}&act=run")).await.saved();
    let page = ended(&site, &at).await;
    assert!(page.contains("Wrong rows: 2 of 3."), "{page}");
    assert!(
        page.contains("A row with these values already exists."),
        "{page}"
    );
    assert_eq!(cities(&pool).await, []);
    assert!(site
        .ok(&format!("{at}?change=1"))
        .await
        .contains("Which column"));
    site.post(&at, "act=good").await.saved();
    let page = ended(&site, &at).await;
    assert!(page.contains("Rows saved: 1. Rows left out: 2."), "{page}");
    assert_eq!(cities(&pool).await, pairs(&[("ro", "Rome")]));
    assert_eq!(stored().await, 0, "the file is still there");
    // Done is done.
    site.post(&at, "act=again").await.saved();
    site.post(&at, &format!("{form}&act=run")).await.saved();
    assert!(site.ok(&at).await.contains("Rows left out: 2."));

    let at = uploaded(&site, "code,name\nro,Roma\nos,Oslo\n").await;
    let page = site.ok(&at).await;
    assert!(page.contains("Update the row with the same code"), "{page}");
    let form = "was_split=comma&split=comma&c0=code&c1=name&by=code&rows=all&act=run";
    site.post(&at, form).await.saved();
    let page = ended(&site, &at).await;
    assert!(page.contains("Rows saved: 2."), "{page}");
    let now = pairs(&[("os", "Oslo"), ("ro", "Roma")]);
    assert_eq!(cities(&pool).await, now);
    running.shutdown().await;

    // One entry for each file that saved rows, and none for the refused one.
    let of = AuditFilter::default().with_entity_table(Some("dyn_table".to_owned()));
    let log = audit::list(&pool, &of, 100, 0).await.unwrap();
    let mut said: Vec<_> = log.iter().map(|e| e.changes["change"].clone()).collect();
    said.reverse();
    let files = [
        "Imported 1 rows from cities.csv",
        "Imported 2 rows from cities.csv",
    ];
    assert_eq!(said, files);

    let b = tt.pool(Side::B).await.unwrap();
    assert_eq!(DynUpload::objects().fetch(&b).await.unwrap().len(), 0);
    tt.assert_not_in_registry("dyn_upload").await;
}

/// The worker went away: the page says so after a while, and "Try again" ends
/// it, once.
async fn a_lost_import_goes_on<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let _one = STORAGE.lock().await;
    let (pool, jobs) = world(tt).await;
    let site = person(
        tt,
        &jobs,
        "anna",
        &[ADMIN, "ud_cities.view", "ud_cities.add"],
    )
    .await;
    let at = uploaded(&site, "code,name\nro,Rome\n").await;
    let form = "was_split=comma&split=comma&c0=code&c1=name&rows=all&act=run";
    site.post(&at, form).await.saved();
    let waits = site.ok(&at).await;
    assert!(waits.contains("Waiting for a worker"), "{waits}");
    // Not while it may still run.
    site.post(&at, "act=drop").await.saved();
    assert!(site.ok(&at).await.contains("Waiting for a worker"));

    let old = chrono::Utc::now() - chrono::Duration::hours(1);
    let late = DynUpload::objects()
        .where_(DynUpload::state.eq(DynUploadState::Waiting))
        .update()
        .set("updated_at", old);
    assert_eq!(late.execute(&pool).await.unwrap(), 1);
    let page = site.ok(&at).await;
    assert!(
        page.contains("Nothing has happened for 10 minutes"),
        "{page}"
    );
    site.post(&at, "act=again").await.saved();
    // Two jobs wait now, and one of them finds nothing to do.
    let running = jobs.start(tt.pools().clone()).await.unwrap();
    assert!(ended(&site, &at).await.contains("Rows saved: 1."));
    tokio::time::sleep(Duration::from_millis(500)).await;
    running.shutdown().await;
    assert_eq!(cities(&pool).await, pairs(&[("ro", "Rome")]));

    // What nobody touches for a week goes, with its file.
    uploaded(&site, "code\nx\n").await;
    let all = DynUpload::objects()
        .update()
        .set("updated_at", old - chrono::Duration::days(8));
    all.execute(&pool).await.unwrap();
    uploaded(&site, "code\ny\n").await;
    assert_eq!(DynUpload::objects().fetch(&pool).await.unwrap().len(), 1);
    assert_eq!(stored().await, 1);
}

/// Only who may add rows, only their own files, and no word about a table
/// that is closed for them.
async fn only_who_may_imports<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let _one = STORAGE.lock().await;
    let (_, jobs) = world(tt).await;
    let reader = person(tt, &jobs, "reader", &[ADMIN, "ud_cities.view"]).await;
    assert!(!reader.ok("/ud_cities").await.contains(NEW));
    assert_eq!(reader.get(NEW).await.status, 403);
    let file = "code,country_id\nro,1\n";
    let refused = reader.upload(NEW, "t", "a.csv", file).await;
    assert_eq!(refused.status, 403, "{}", refused.body);

    let writer = [ADMIN, "dyn_table.view", "ud_cities.view", "ud_cities.add"];
    let anna = person(tt, &jobs, "anna", &writer).await;
    assert_eq!(anna.upload(NEW, "x", "a.csv", file).await.status, 403);
    let large = "x".repeat(fixture::LARGEST + 1);
    let large = anna.upload(NEW, "t", "a.csv", &large).await;
    assert_eq!(large.status, 413, "{}", large.body);
    assert!(large.body.contains("larger than 64 KB"), "{}", large.body);
    let picture = anna.upload(NEW, "t", "a.png", file).await;
    assert_eq!(picture.status, 422, "{}", picture.body);
    assert_eq!(stored().await, 0);

    let at = uploaded(&anna, file).await;
    let page = anna.ok(&at).await;
    // Anna may not open the countries, and may not change rows.
    assert!(!page.contains(r#"<option value="country_id""#), "{page}");
    assert!(!page.contains("Update the row"), "{page}");
    let form = "was_split=comma&split=comma&c0=code&c1=country_id&rows=all";
    let look = anna.post(&at, &format!("{form}&act=look")).await;
    assert!(
        !look.body.contains(r#"value="country_id" selected"#),
        "{}",
        look.body
    );
    let key = anna.post(&at, &format!("{form}&by=code&act=run")).await;
    assert_eq!(key.status, 403, "{}", key.body);

    let other = person(tt, &jobs, "other", &writer).await;
    assert_eq!(other.get(&at).await.status, 404);

    // However many newer files others gave, her own stays on her lists.
    let theirs = uploaded(&other, file).await;
    let pool = tt.pool(Side::A).await.unwrap();
    let newest = DynUpload::objects().order_by(&[("id", true)]).limit(1);
    let row = newest.fetch(&pool).await.unwrap().remove(0);
    for _ in 0..200 {
        let mut more = row.clone();
        more.id = rustango::Auto::Unset;
        more.file.clear();
        more.insert(&pool).await.unwrap();
    }
    for list in [NEW, "/dyn_table"] {
        let page = anna.ok(list).await;
        assert!(page.contains(&at), "{list}: {page}");
        assert!(!page.contains(&theirs), "{list}: {page}");
    }
    other.post(&theirs, "act=drop").await.saved();
    assert_eq!(other.post(&at, "act=drop").await.status, 404);
    let wrong_table = at.replace("ud_cities", "ud_countries");
    assert_eq!(anna.get(&wrong_table).await.status, 404);
    anna.post(&at, "act=drop").await.saved();
    assert_eq!(anna.get(&at).await.status, 404);
    assert_eq!(stored().await, 0);
}

/// `form` of a file with a code, a name and a country.
const LINKED: &str = "was_split=comma&split=comma&c0=code&c1=name&c2=country_id";

/// The job asks for the rights again, and for the table: a page is not enough
/// for work that runs later.
async fn rights_are_asked_again<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let _one = STORAGE.lock().await;
    let (pool, jobs) = world(tt).await;
    let writer = [
        ADMIN,
        "ud_cities.view",
        "ud_cities.add",
        "ud_cities.change",
        "ud_countries.view",
    ];
    let file = "code,name,country_id\nro,Rome,\n";
    let queued = async |name: &str, form: &str| {
        let site = person(tt, &jobs, name, &writer).await;
        let at = uploaded(&site, file).await;
        let form = format!("{LINKED}&rows=all&act=run{form}");
        site.post(&at, &form).await.saved();
        (site, at)
    };
    let user = async |name: &str| {
        let rows = User::objects().where_(User::username.eq(name.to_owned()));
        rows.fetch(&pool).await.unwrap().remove(0)
    };
    let mut stopped = Vec::new();
    for (name, codename, form) in [
        ("anna", "ud_cities.add", ""),
        ("bob", "ud_cities.view", ""),
        ("cleo", "ud_countries.view", ""),
        ("dan", "ud_cities.change", "&by=code"),
    ] {
        let (site, at) = queued(name, form).await;
        let id = user(name).await.user_id().unwrap();
        let taken = set_user_perm(Grantor::System, id, codename, false, &pool);
        taken.await.unwrap();
        stopped.push((site, at, codename));
    }
    let (_, gone) = queued("eve", "").await;
    let mut eve = user("eve").await;
    eve.active = false;
    eve.save(&pool).await.unwrap();
    // Without the right to change rows an insert is still fine.
    let (fred, fine) = queued("fred", "").await;
    let id = user("fred").await.user_id().unwrap();
    let taken = set_user_perm(Grantor::System, id, "ud_cities.change", false, &pool);
    taken.await.unwrap();

    let running = jobs.start(tt.pools().clone()).await.unwrap();
    assert!(ended(&fred, &fine).await.contains("Rows saved: 1."));
    for (_, at, codename) in &stopped {
        let why = why_of(&pool, at).await;
        assert!(why.contains(codename), "{codename}: {why}");
    }
    let why = why_of(&pool, &gone).await;
    assert!(why.contains("may not import it any more"), "{why}");
    assert_eq!(cities(&pool).await, pairs(&[("ro", "Rome")]));
    running.shutdown().await;

    // "Try again" asks the same, with the columns.
    let (site, at, _) = &stopped[2];
    let again = site.post(at, "act=again").await;
    assert_eq!(again.status, 403, "{}", again.body);
    assert!(again.body.contains("country_id"), "{}", again.body);
}

/// Why the import at the page `at` stopped, once it did.
async fn why_of(pool: &Pool, at: &str) -> String {
    let id: i64 = at.rsplit('/').next().unwrap().parse().unwrap();
    for _ in 0..200 {
        let rows = DynUpload::objects().filter("id", id).fetch(pool).await;
        let row = rows.unwrap().remove(0);
        if row.state == DynUploadState::Failed {
            return row.why;
        }
        assert_ne!(row.state, DynUploadState::Done, "it was saved");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("it still runs");
}

/// A half-done import goes on after the table and its columns got new names,
/// and never into a new table with the old name.
async fn a_renamed_table_gets_the_rest<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let _one = STORAGE.lock().await;
    let (pool, jobs) = world(tt).await;
    let writer = [ADMIN, "ud_cities.view", "ud_cities.add"];
    let anna = person(tt, &jobs, "anna", &writer).await;
    let running = jobs.start(tt.pools().clone()).await.unwrap();
    let form = "was_split=comma&split=comma&c0=code&c1=name&rows=good&act=run";
    let rows: String = (100..700).map(|n| format!("{n},x\n")).collect();
    // The last line has an open quote; then the file is mended.
    let (broken, good) = (
        format!("code,name\n{rows}ro,\"Rom\n"),
        format!("code,name\n{rows}ro,Rome\n"),
    );
    let half = async || {
        let at = uploaded(&anna, &broken).await;
        anna.post(&at, form).await.saved();
        let page = ended(&anna, &at).await;
        assert!(page.contains("Rows saved already: 600."), "{page}");
        let all = fixture::files().list("dyn-imports/", None, 1000).await;
        for file in all.unwrap().objects {
            fixture::files()
                .save(&file.key, good.as_bytes())
                .await
                .unwrap();
        }
        at
    };
    let tables = TableEditor::for_tenant(&fixture::rules(), tt.pools(), tt.org(Side::A)).await;
    let tables = tables.unwrap();
    let name = |n: &str| DynIdent::new(n.to_owned()).unwrap();

    let at = half().await;
    tables
        .rename_column(&name("ud_cities"), &name("name"), &name("title"))
        .await
        .unwrap();
    tables
        .rename_table(&name("ud_cities"), &name("ud_towns"))
        .await
        .unwrap();
    let at = at.replace("ud_cities", "ud_towns");
    anna.post(&at, "act=again").await.saved();
    let page = ended(&anna, &at).await;
    assert!(page.contains("Rows saved: 601."), "{page}");
    let model = fixture::live(&pool, "ud_towns").await;
    let last = model
        .objects()
        .filter("code", "ro")
        .fetch(&pool)
        .await
        .unwrap();
    assert_eq!(last[0].get("title"), Some(&Value::from("Rome")));

    // Back to the old names, and then a new table takes them.
    tables
        .rename_table(&name("ud_towns"), &name("ud_cities"))
        .await
        .unwrap();
    let spec = tables.get("ud_cities").await.unwrap().table_spec().unwrap();
    model_rows_gone(&pool).await;
    let form_now = form.replace("c1=name", "c1=title");
    let at = uploaded(&anna, &broken).await;
    anna.post(&at, &form_now).await.saved();
    ended(&anna, &at).await;
    tables
        .drop_table(&name("ud_cities"), DataLoss::Allow)
        .await
        .unwrap();
    tables.create(&spec, "Cities").await.unwrap();
    for user in User::objects().fetch(&pool).await.unwrap() {
        for codename in &writer {
            let id = user.user_id().unwrap();
            let given = set_user_perm(Grantor::System, id, codename, true, &pool);
            given.await.unwrap();
        }
    }
    let again = anna.post(&at, "act=again").await;
    assert_eq!(again.status, 409, "{}", again.body);
    assert!(again.body.contains("new table"), "{}", again.body);
    assert_eq!(cities(&pool).await, pairs(&[]));
    running.shutdown().await;
}

async fn model_rows_gone(pool: &Pool) {
    let model = fixture::live(pool, "ud_cities").await;
    model.objects().delete(pool).await.unwrap();
}

rustango::inventory::submit! {
    ObjectPermission::new("ud_judged", "add", |_, _| false)
}

/// The app decides about single rows of this table, so there is no way past it.
async fn a_table_with_rules_for_rows_has_no_import<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let _one = STORAGE.lock().await;
    let (_, jobs) = world(tt).await;
    let tables = TableEditor::for_tenant(&fixture::rules(), tt.pools(), tt.org(Side::A)).await;
    let columns = vec![DynColumn::id(DynIdent::column("id").unwrap())];
    let spec = DynModelSpec::new(DynIdent::new("ud_judged").unwrap(), columns);
    tables.unwrap().create(&spec, "Judged").await.unwrap();
    let rights = [ADMIN, "ud_judged.view", "ud_judged.add"];
    let anna = person(tt, &jobs, "anna", &rights).await;
    let new = "/ud_judged/__data/import";
    assert!(!anna.ok("/ud_judged").await.contains(new));
    let page = anna.get(new).await;
    assert_eq!(page.status, 403, "{}", page.body);
    assert!(page.body.contains("rules for the rows"), "{}", page.body);
    let sent = anna.upload(new, "t", "a.csv", "id\n1\n").await;
    assert_eq!(sent.status, 403, "{}", sent.body);
    assert_eq!(stored().await, 0);
}

rustango::two_tenants_test! {
    scenarios: [
        a_file_is_imported,
        a_lost_import_goes_on,
        only_who_may_imports,
        rights_are_asked_again,
        a_renamed_table_gets_the_rest,
        a_table_with_rules_for_rows_has_no_import,
    ],
}
