//! An import in an app with one database, however the app hands out its queue.

#![cfg(feature = "console")]

#[path = "console_tri/fixture.rs"]
mod fixture;

use std::sync::Arc;
use std::time::Duration;

use axum::Extension;
use fixture::Site;
use rustango::jobs::{DatabaseJobQueue, JobQueue as _};
use rustango::sql::Pool;
use rustango::testkit::matrix::{drop_table, fresh_table, live_lock, Backend};
use rustango_dynmodels::{
    DynChange, DynColumn, DynIdent, DynImport, DynModelSpec, DynRefresh, DynTable, DynType,
    DynUpload, TableEditor,
};

const TABLE: &str = "ud_queued";
const NEW: &str = "/ud_queued/__data/import";

/// As `traced_queue` gives an app: a queue whose type this crate cannot name.
struct Wrapped(#[allow(dead_code)] Arc<DatabaseJobQueue>);

/// The admin of an app that hands out `queue`.
fn site<T: Clone + Send + Sync + 'static>(pool: &Pool, queue: T) -> Site {
    let app = rustango::admin::Builder::new(pool.clone()).admin_prefix("");
    let app = app.build().layer(Extension(queue));
    Site::new(app, "", String::new())
}

async fn setup(pool: &Pool) {
    DatabaseJobQueue::ensure_table(pool).await.unwrap();
    rustango::orm::audit::ensure_table(pool).await.unwrap();
    fresh_table::<DynTable>(pool).await;
    fresh_table::<DynChange>(pool).await;
    fresh_table::<DynImport>(pool).await;
    fresh_table::<DynUpload>(pool).await;
    fresh_table::<DynRefresh>(pool).await;
    drop_table(pool, TABLE).await;
    let columns = vec![
        DynColumn::id(DynIdent::column("id").unwrap()),
        DynColumn::new(DynIdent::column("name").unwrap(), DynType::String).max_length(20),
    ];
    let spec = DynModelSpec::new(DynIdent::new(TABLE).unwrap(), columns);
    let tables = TableEditor::new(&fixture::rules(), pool).unwrap();
    tables.create(&spec, "Queued").await.unwrap();
}

#[tokio::test]
async fn an_import_works_with_a_wrapped_queue() {
    let _g = live_lock().lock().await;
    let console = fixture::console();
    for b in [Backend::Postgres, Backend::MySql, Backend::Sqlite] {
        let Some(pool) = b.pool().await else {
            b.skip_arm("an_import_works_with_a_wrapped_queue");
            continue;
        };
        // The queues of the other databases are no use here.
        setup(&pool).await;
        let page = site(&pool, ()).get(NEW).await;
        assert!(page.body.contains("no workers"), "{b:?}: {}", page.body);
        for (wrapped, name) in [(false, None), (true, None), (true, Some("dyn-reports"))] {
            let at = format!("{b:?} {wrapped} {name:?}");
            setup(&pool).await;
            let mut queue = DatabaseJobQueue::with_workers(pool.clone(), 1)
                .poll_interval(Duration::from_millis(25));
            if let Some(name) = name {
                queue = queue.queue_name(name);
            }
            console.jobs(&queue).await;
            let queue = Arc::new(queue);
            let site = match wrapped {
                true => site(&pool, Arc::new(Wrapped(Arc::clone(&queue)))),
                false => site(&pool, Arc::clone(&queue)),
            };
            site.ok(NEW).await;
            let up = site.upload(NEW, "t", "a.csv", "name\nAnn\nBo\n").await;
            assert_eq!(up.status, 303, "{at}: {}", up.body);
            let form = "was_split=comma&split=comma&c0=name&rows=all&act=run";
            site.post(&up.location, form).await.saved();
            // Only workers of the same name take it.
            queue.start().await;
            let mut page = site.ok(&up.location).await;
            for _ in 0..200 {
                if !page.contains("<progress") {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
                page = site.ok(&up.location).await;
            }
            queue.shutdown().await;
            let rows = fixture::live(&pool, TABLE).await;
            let rows = rows.objects().count(&pool).await.unwrap();
            assert_eq!(rows, 2, "{at}: {page}");
        }
        drop_table(&pool, TABLE).await;
    }
}
