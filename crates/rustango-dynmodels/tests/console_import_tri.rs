//! A CSV file goes into a table through the admin and a tenant's worker: who
//! may, what is told before and after, and where the file goes. Two tenants,
//! every backend.

#![cfg(all(feature = "console", feature = "tenancy"))]

#[path = "console_tri/fixture.rs"]
mod fixture;

use std::time::Duration;

use fixture::Site;
use rustango::auth::permissions::{set_user_perm, Grantor};
use rustango::core::{Column as _, Model as _};
use rustango::jobs::{DatabaseJobQueue, TenantJobs};
use rustango::sql::{FetcherPool as _, Pool, UpdaterPool as _};
use rustango::storage::Storage as _;
use rustango::tenancy::TenantDb;
use rustango::testkit::two_tenants::{Side, TwoTenants};
use rustango_dynmodels::{
    DynChange, DynColumn, DynIdent, DynImport, DynModelSpec, DynOnDelete, DynTable, DynType,
    DynUpload, DynUploadState, TableEditor,
};
use serde_json::Value;

const ADMIN: &str = "auth.access_admin";

/// All tests of a process have one storage.
static STORAGE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Tenant A with cities (a code no two have, a name, a country), countries,
/// and the queue the admins of `tt` use.
async fn world<DB: TenantDb>(tt: &TwoTenants<DB>) -> (Pool, TenantJobs) {
    let console = fixture::console();
    let shapes = [
        DynTable::SCHEMA,
        DynChange::SCHEMA,
        DynImport::SCHEMA,
        DynUpload::SCHEMA,
    ];
    tt.create_tables(&shapes).await.unwrap();
    for side in [Side::A, Side::B] {
        let ddl = tt.pools().ddl_pool(tt.org(side)).await.unwrap();
        DatabaseJobQueue::ensure_table(&ddl).await.unwrap();
        rustango::orm::audit::ensure_table(&ddl).await.unwrap();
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
    assert!(site.ok(&at).await.contains("are saved, and 2 are not"));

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
    assert!(ended(&site, &at).await.contains("1 row is saved."));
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

    let writer = [ADMIN, "ud_cities.view", "ud_cities.add"];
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
    assert_eq!(other.post(&at, "act=drop").await.status, 404);
    let wrong_table = at.replace("ud_cities", "ud_countries");
    assert_eq!(anna.get(&wrong_table).await.status, 404);
    anna.post(&at, "act=drop").await.saved();
    assert_eq!(anna.get(&at).await.status, 404);
    assert_eq!(stored().await, 0);
}

rustango::two_tenants_test! {
    scenarios: [
        a_file_is_imported,
        a_lost_import_goes_on,
        only_who_may_imports,
    ],
}
