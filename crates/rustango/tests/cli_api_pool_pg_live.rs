#![cfg(all(feature = "postgres", feature = "manage"))]
//! `Cli::api()` handlers extract `Extension<rustango::sql::Pool>` on a
//! Postgres build, through a real `runserver`. Reads `DATABASE_URL`; skips if unset.

use axum::extract::Extension;
use axum::routing::get;
use axum::Router;
use rustango::manage::Cli;
use rustango::sql::Pool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn get_status(addr: &str, path: &str) -> Option<String> {
    // TCP to our own server while it boots (not a database): None = not up yet.
    let conn = tokio::net::TcpStream::connect(addr).await;
    let mut s = conn.ok()?;
    let req = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    s.write_all(req.as_bytes()).await.ok()?;
    let mut out = String::new();
    s.read_to_string(&mut out).await.ok()?;
    out.lines().next().map(str::to_owned)
}

#[tokio::test]
async fn api_handler_extracts_the_sql_pool_on_postgres() {
    if std::env::var("DATABASE_URL").is_err() {
        return;
    }
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let addr = format!("127.0.0.1:{port}");
    let dir = std::env::temp_dir().join(format!("rgo_api_pool_{port}"));
    std::fs::create_dir_all(&dir).unwrap();
    let api = Router::new().route(
        "/pool",
        get(|Extension(_p): Extension<Pool>| async { "ok" }),
    );
    // `Cli`'s serve future is not `Send`: give it a thread and runtime of its own.
    let (bind, mig) = (addr.clone(), dir.clone());
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(
                Cli::new()
                    .bind(bind)
                    .migrations_dir(mig)
                    .api(api)
                    .run_with_args(vec!["runserver".into()]),
            )
            .unwrap_or_else(|e| eprintln!("server stopped: {e}"));
    });
    let mut status = None;
    for _ in 0..100 {
        status = get_status(&addr, "/pool").await;
        if status.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(status.as_deref(), Some("HTTP/1.1 200 OK"));
}
