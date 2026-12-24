//! Soft-deleted rows of a runtime table: bulk delete, the trash, bulk restore.

use axum::body::{to_bytes, Body};
use axum::http::{header, Request};
use rustango::sql::Pool;
use rustango::testkit::matrix::{drop_table, fresh_table, live_lock, Backend};
use serde_json::json;
use tower::ServiceExt as _;

use super::Console;
use crate::{
    DynChange, DynColumn, DynIdent, DynModelSpec, DynTable, DynType, ReflectOptions, TableEditor,
    TableRules,
};

const TABLE: &str = "ud_restore";

async fn send(pool: &Pool, method: &str, uri: &str, form: &str) -> (u16, String) {
    let app = rustango::admin::Builder::new(pool.clone()).admin_prefix("");
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::COOKIE, "rustango_csrf=t")
        .header("x-csrf-token", "t")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(form.to_owned()))
        .unwrap();
    let r = app.build().oneshot(req).await.unwrap();
    let status = r.status().as_u16();
    let body = to_bytes(r.into_body(), 4 << 20).await.unwrap();
    (status, String::from_utf8_lossy(&body).into_owned())
}

#[tokio::test]
async fn rows_go_to_the_trash_and_come_back() {
    let _g = live_lock().lock().await;
    let rules = TableRules::new("ud_").unwrap();
    let mut console = Console::with_rules(rules.clone()).unwrap();
    let opts = ReflectOptions::default().soft_delete("gone_at");
    console.specs = console.specs.options(opts.clone());
    console.install().unwrap();
    for b in [Backend::Postgres, Backend::MySql, Backend::Sqlite] {
        let Some(pool) = b.pool().await else {
            b.skip_arm("rows_go_to_the_trash_and_come_back");
            continue;
        };
        rustango::orm::audit::ensure_table(&pool).await.unwrap();
        fresh_table::<DynTable>(&pool).await;
        fresh_table::<DynChange>(&pool).await;
        drop_table(&pool, TABLE).await;
        let column = |name: &str, ty| DynColumn::new(DynIdent::column(name).unwrap(), ty);
        let columns = vec![
            DynColumn::id(DynIdent::column("id").unwrap()),
            column("title", DynType::String).max_length(40),
            column("gone_at", DynType::DateTime).nullable(),
        ];
        let spec = DynModelSpec::new(DynIdent::new(TABLE).unwrap(), columns);
        let tables = TableEditor::new(&rules, &pool).unwrap();
        tables.create(&spec, "Restore").await.unwrap();
        let model = tables.model(TABLE, opts.clone()).await.unwrap();
        for title in ["one", "two", "three"] {
            let row = json!({ "title": title });
            model.insert(row.as_object().unwrap(), &pool).await.unwrap();
        }
        let live = || async { model.objects().count(&pool).await.unwrap() };
        let action = format!("/{TABLE}/__action");
        let delete = "action=delete_selected&_selected=1&_selected=2&_confirmed=1&confirm=yes";
        let (status, body) = send(&pool, "POST", &action, delete).await;
        assert_eq!(status, 303, "{b:?}: {body}");
        assert_eq!(live().await, 1, "{b:?}");
        let trash = format!("/{TABLE}?trashed=1");
        let (_, list) = send(&pool, "GET", &trash, "").await;
        assert!(
            list.contains("restore_selected") && list.contains("one") && list.contains("two"),
            "{b:?}: {list}"
        );
        assert!(!list.contains("three"), "{b:?}: {list}");

        let restore = "action=restore_selected&_selected=1&_selected=2";
        let (status, body) = send(&pool, "POST", &action, restore).await;
        assert_eq!(status, 303, "{b:?}: {body}");
        assert_eq!(live().await, 3, "{b:?}");
        let (_, list) = send(&pool, "GET", &trash, "").await;
        assert!(!list.contains(">one<"), "{b:?}: {list}");
        drop_table(&pool, TABLE).await;
    }
}
