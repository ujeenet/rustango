//! An app that keeps rights in its own store: an import that runs later asks
//! that store again. A process has one such store, so this suite is its own.

#![cfg(all(feature = "console", feature = "tenancy"))]

#[path = "console_tri/fixture.rs"]
mod fixture;

use std::sync::Mutex;
use std::time::Duration;

use fixture::Site;
use rustango::auth::permissions::{set_grant_source, GrantQuery, GrantSource, PermissionSource};
use rustango::core::Model as _;
use rustango::jobs::{DatabaseJobQueue, TenantJobs};
use rustango::sql::FetcherPool as _;
use rustango::tenancy::{TenancyError, TenantDb};
use rustango::testkit::two_tenants::{Side, TwoTenants};
use rustango_dynmodels::{
    DynChange, DynColumn, DynIdent, DynImport, DynModelSpec, DynTable, DynType, DynUpload,
    DynUploadState, TableEditor,
};

/// What everyone holds now.
static HELD: Mutex<Vec<&str>> = Mutex::new(Vec::new());

/// One test at a time changes [`HELD`].
static ONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct Own;

#[async_trait::async_trait]
impl PermissionSource for Own {
    async fn codenames(&self, _: &GrantQuery<'_>) -> Result<Vec<String>, TenancyError> {
        let held = HELD.lock().unwrap();
        Ok(held.iter().map(ToString::to_string).collect())
    }
}

async fn the_job_asks_the_apps_own_store<DB: TenantDb>(tt: &TwoTenants<DB>) {
    let _one = ONE.lock().await;
    // The first scenario of the process sets it.
    let _ = set_grant_source(GrantSource::replace(Own));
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
    let name = DynIdent::column("name").unwrap();
    let columns = vec![
        DynColumn::id(DynIdent::column("id").unwrap()),
        DynColumn::new(name, DynType::String).max_length(20),
    ];
    let spec = DynModelSpec::new(DynIdent::new("ud_own").unwrap(), columns);
    tables.unwrap().create(&spec, "Own").await.unwrap();
    let jobs = TenantJobs::new().idle_poll_max(Duration::from_millis(200));
    console.jobs(&jobs).await;
    let pool = tt.pool(Side::A).await.unwrap();
    let user = tt.seed_users(Side::A, &["anna"], "some-password-1").await;
    let user = user.unwrap().remove(0);
    let all = vec!["auth.access_admin", "ud_own.view", "ud_own.add"];
    *HELD.lock().unwrap() = all.clone();
    let site = Site::login(tt, Side::A, &user).with(jobs.clone());

    for (held, ends) in [
        (
            vec!["auth.access_admin", "ud_own.view"],
            DynUploadState::Failed,
        ),
        (all.clone(), DynUploadState::Done),
    ] {
        *HELD.lock().unwrap() = all.clone();
        let sent = site
            .upload("/ud_own/__data/import", "t", "a.csv", "name\nx\n")
            .await;
        assert_eq!(sent.status, 303, "{}", sent.body);
        let form = "was_split=comma&split=comma&c0=name&rows=all&act=run";
        site.post(&sent.location, form).await.saved();
        *HELD.lock().unwrap() = held;
        let running = jobs.start(tt.pools().clone()).await.unwrap();
        let id: i64 = sent.location.rsplit('/').next().unwrap().parse().unwrap();
        let mut row = None;
        for _ in 0..200 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let rows = DynUpload::objects().filter("id", id).fetch(&pool).await;
            row = rows.unwrap().pop();
            let state = row.as_ref().unwrap().state;
            if matches!(state, DynUploadState::Failed | DynUploadState::Done) {
                break;
            }
        }
        let row = row.unwrap();
        assert_eq!(row.state, ends, "{}", row.why);
        running.shutdown().await;
    }
    let model = fixture::live(&pool, "ud_own").await;
    assert_eq!(model.objects().count(&pool).await.unwrap(), 1);
}

rustango::two_tenants_test! {
    scenarios: [the_job_asks_the_apps_own_store],
}
