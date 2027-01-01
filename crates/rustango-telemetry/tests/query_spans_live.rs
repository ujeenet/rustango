//! Queries on a real server: nothing the ORM does is missed, and a refused one
//! is marked itself. `DATABASE_URL` for `PostgreSQL`, `MYSQL_TEST_URL` for `MySQL`.

#![cfg(all(unix, any(feature = "postgres", feature = "mysql")))]

#[allow(dead_code)]
mod common;

use std::env;
use std::time::Duration;
use tokio::runtime::Runtime;

use axum::body::{Body, Bytes};
use axum::extract::Path;
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::get;
use axum::Router;
use common::{attribute, App, Collector};
use opentelemetry_proto::tonic::trace::v1::Span;
use rustango::manage::Cli;
use rustango::prelude::*;
use rustango::sql::{atomic, ExecError, Pool};
use rustango::testkit::matrix;
use rustango_telemetry::Setup;
use tracing::Instrument as _;

#[derive(Model, Debug, Clone)]
#[rustango(table = "tel_live_books")]
pub struct Book {
    #[rustango(primary_key)]
    id: Auto<i64>,
    #[rustango(unique, max_length = 64)]
    title: String,
    pages: i64,
}

fn book(title: &str) -> Book {
    Book {
        id: Auto::Unset,
        title: title.to_owned(),
        pages: 1,
    }
}

async fn pool() -> Pool {
    Pool::connect(&env::var("DATABASE_URL").unwrap())
        .await
        .unwrap()
}

/// One statement for each line, in this order.
async fn ways() -> &'static str {
    let pool = pool().await;
    let mut zz = book("zzsql");
    zz.insert(&pool).await.unwrap();
    let mut two = [book("two"), book("three")];
    Book::bulk_insert(&mut two, &pool).await.unwrap();
    let all = Book::objects().fetch(&pool).await.unwrap();
    assert_eq!(all.len(), 3);
    assert_eq!(Book::objects().count(&pool).await.unwrap(), 3);
    let sum = Book::objects().sum::<i64>(Book::pages, &pool);
    assert_eq!(sum.await.unwrap(), Some(3));
    let more = Book::objects().where_(Book::title.eq("zzsql")).update();
    more.set("pages", 2_i64).execute(&pool).await.unwrap();
    zz.pages = 3;
    zz.save(&pool).await.unwrap();
    let p = pool.clone();
    atomic(&pool, move |_| {
        Box::pin(async move { book("four").insert(&p).await })
    })
    .await
    .unwrap();
    zz.delete(&pool).await.unwrap();
    "ok"
}

/// Twenty at once in one request; every one after the first is refused.
async fn refused() -> String {
    let pool = pool().await;
    let try_it = || async {
        let refused = book("same").insert(&pool).await;
        if let Err(err) = &refused {
            rustango_telemetry::record_db_error(err);
        }
        refused.map_err(|e: ExecError| e.db_code())
    };
    let all = futures_util::future::join_all((0..20).map(|_| try_it())).await;
    let refused = all.iter().filter(|r| r.is_err()).count();
    refused.to_string()
}

/// A query in a span of the app.
async fn nested() -> &'static str {
    let count = async { Book::objects().count(&pool().await).await };
    count
        .instrument(tracing::info_span!("shelf"))
        .await
        .unwrap();
    "ok"
}

/// The query runs when the handler is over.
async fn stream() -> Response {
    let rows = futures_util::stream::once(async {
        let count = Book::objects().count(&pool().await).await.unwrap();
        Ok::<_, std::io::Error>(Bytes::from(count.to_string()))
    });
    Response::new(Body::from_stream(rustango_telemetry::in_request(rows)))
}

/// Refused, and a 500. The error is told at once, or after another query that
/// went well: in the same step, or in a later one.
async fn fails(Path(when): Path<String>) -> StatusCode {
    let pool = pool().await;
    let err = book("same").insert(&pool).await.unwrap_err();
    if when != "now" {
        let nobody = Book::objects().where_(Book::title.eq("nobody"));
        assert!(nobody.fetch(&pool).await.unwrap().is_empty());
    }
    match when.as_str() {
        "step" => std::thread::sleep(Duration::from_millis(50)),
        "later" => tokio::time::sleep(Duration::from_millis(5)).await,
        _ => {}
    }
    rustango_telemetry::record_db_error(&err);
    StatusCode::INTERNAL_SERVER_ERROR
}

/// The app. The tests start it as a child process.
#[test]
#[ignore = "the cases below start it as a child process"]
fn child() {
    let Ok(args) = env::var("TEL_CHILD") else {
        return;
    };
    let runtime = Runtime::new().unwrap();
    runtime.block_on(async {
        let _telemetry = Setup::new().init().unwrap();
        let routes = Router::new()
            .route("/ways", get(ways))
            .route("/refused", get(refused))
            .route("/nested", get(nested))
            .route("/stream", get(stream))
            .route("/fails/{when}", get(fails));
        Cli::new()
            .migrate_on_boot(false)
            .with_settings_from_env()
            .api(rustango_telemetry::trace(routes))
            .run_with_args(args.split_whitespace().map(str::to_owned).collect())
            .await
            .unwrap();
    });
}

/// The databases this run has, each with an empty table.
fn databases() -> Vec<String> {
    let mut urls = Vec::new();
    if cfg!(feature = "postgres") {
        urls.extend(matrix::live_url("DATABASE_URL", "postgres"));
    }
    if cfg!(feature = "mysql") {
        urls.extend(matrix::live_url("MYSQL_TEST_URL", "mysql"));
    }
    assert!(!urls.is_empty(), "set DATABASE_URL or MYSQL_TEST_URL");
    urls
}

fn empty_table(url: &str) {
    let runtime = Runtime::new().unwrap();
    runtime.block_on(async {
        let pool = Pool::connect(url).await.unwrap();
        matrix::drop_table(&pool, "tel_live_books").await;
        rustango::testkit::create_tables_for::<Book>(&pool)
            .await
            .unwrap();
    });
}

/// All cases in one test: they share the table.
#[test]
fn no_query_is_missed_and_the_refused_one_is_marked() {
    for url in databases() {
        empty_table(&url);
        let collector = Collector::start();
        let server = App::new(&collector.url).with("DATABASE_URL", &url).serve();
        assert_eq!(server.get("/ways", &[]), "ok");
        assert_eq!(server.get("/refused", &[]), "19");
        assert_eq!(server.get("/nested", &[]), "ok");
        assert!(server.get("/stream", &[]).contains('4'));
        for when in ["now", "step", "later"] {
            server.get(&format!("/fails/{when}"), &[]);
        }
        server.stop();
        let mut spans = collector.spans();
        spans.sort_by_key(|s| s.start_time_unix_nano);

        let request = collector.span("GET /ways");
        let of_request = |s: &&_| -> bool {
            let s: &Span = s;
            s.parent_span_id == request.span_id
        };
        let queries: Vec<_> = spans.iter().filter(of_request).collect();
        let work: Vec<_> = queries
            .iter()
            .map(|s| s.name.as_str())
            .filter(|n| n.contains("tel_live_books"))
            .collect();
        let expected = [
            "INSERT", "INSERT", "SELECT", "SELECT", "SELECT", "UPDATE", "UPDATE", "INSERT",
            "DELETE",
        ]
        .map(|word| format!("{word} tel_live_books"));
        assert_eq!(work, expected, "{url}");

        let system = attribute(queries[0], "db.system.name").unwrap();
        let known = ["postgresql", "mysql", "mariadb"];
        assert!(known.contains(&system.as_str()), "{system}");
        // With tenants nobody is sure which database it was.
        for key in ["server.address", "db.namespace"] {
            let is_named = attribute(queries[0], key).is_some();
            assert_eq!(is_named, !cfg!(feature = "tenancy"), "{key}");
        }

        let request = collector.span("GET /refused");
        let marked = spans.iter().filter(|s| {
            s.parent_span_id == request.span_id && attribute(s, "error.type").is_some()
        });
        for query in marked.clone() {
            assert_eq!(query.name, "INSERT tel_live_books");
            assert_eq!(query.status.as_ref().unwrap().code, 2);
        }
        assert_eq!(marked.count(), 19, "{url}");
        assert_eq!(attribute(&request, "error.type"), None);
        assert!(!collector.has("zzsql"));

        let inside = |parent: &[u8]| -> Vec<&Span> {
            spans
                .iter()
                .filter(|s| s.parent_span_id == parent)
                .collect()
        };
        let shelf = collector.span("shelf");
        assert_eq!(shelf.parent_span_id, collector.span("GET /nested").span_id);
        assert_eq!(inside(&shelf.span_id).len(), 1, "{url}");
        assert_eq!(inside(&collector.span("GET /stream").span_id).len(), 1);

        let code = if system == "postgresql" {
            "23505"
        } else {
            "23000"
        };
        let failed: Vec<_> = spans
            .iter()
            .filter(|s| s.name == "GET /fails/{when}")
            .collect();
        assert_eq!(failed.len(), 3);
        for (request, marked) in failed.into_iter().zip([1, 0, 0]) {
            let said = attribute(request, "error.type");
            assert_eq!(said.as_deref(), Some(code), "{url}");
            let queries = inside(&request.span_id);
            let red = queries
                .iter()
                .filter(|q| attribute(q, "error.type").is_some());
            let red: Vec<_> = red.map(|q| q.name.as_str()).collect();
            assert_eq!(red, vec!["INSERT tel_live_books"; marked], "{url}");
        }
    }
}
