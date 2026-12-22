//! Every wrapper once, in one trace called `tour`: a job, a call to another
//! service, the cache, a file, a mail and a sign-in. It needs no server.
//! `docs/telemetry.md` quotes it and has the command.

use std::sync::Arc;
use std::time::Duration;

use axum::routing::get;
use axum::Router;
use rustango::cache::{CacheError, InMemoryCache};
use rustango::email::{ConsoleMailer, Email, MailError};
use rustango::http::http_client::{HttpClient, HttpError};
use rustango::jobs::{
    InMemoryJobQueue, Job, JobError, JobQueue as _, JobRegistry as _, JobSink as _,
};
use rustango::orm::signals::auth::{
    send_user_login_failed, AuthFailureReason, AuthRequestMeta, UserLoginFailedContext,
};
use rustango::storage::{InMemoryStorage, StorageError};
use rustango_telemetry::{
    send, task, trace_logins, traced_cache, traced_mailer, traced_queue, traced_storage, with_trace,
};
use serde::{Deserialize, Serialize};

type Failed = Box<dyn std::error::Error + Send + Sync>;

#[derive(Serialize, Deserialize)]
struct SendWelcome {
    user: i64,
}

impl Job for SendWelcome {
    const NAME: &'static str = "send_welcome";

    async fn run(&self) -> Result<(), JobError> {
        tokio::time::sleep(Duration::from_millis(30)).await;
        Ok(())
    }
}

async fn jobs() -> Result<(), JobError> {
    let queue = traced_queue(InMemoryJobQueue::new());
    queue.register::<SendWelcome>().await;
    queue.start().await;

    queue.dispatch(&SendWelcome { user: 7 }).await?;

    tokio::time::sleep(Duration::from_millis(100)).await;
    queue.shutdown().await;
    Ok(())
}

async fn price(client: &HttpClient, base: &str, product: u32) -> Result<String, HttpError> {
    let url = format!("{base}/prices/{product}");
    let answer = send(client, reqwest::Method::GET, url, "prices", with_trace).await?;
    let text = answer.text().await;
    Ok(text.unwrap_or_default())
}

async fn order(client: &HttpClient, base: &str, product: u32) -> Result<(), HttpError> {
    let url = format!("{base}/orders");
    let body = serde_json::json!({ "product": product });
    send(client, reqwest::Method::POST, url, "orders", |request| {
        request.json(&body)
    })
    .await?;
    Ok(())
}

async fn cache() -> Result<(), CacheError> {
    let cache = traced_cache(Arc::new(InMemoryCache::new()));
    cache.set("greeting", "hello", None).await?;
    cache.get("greeting").await?;
    Ok(())
}

async fn files() -> Result<(), StorageError> {
    let disk = traced_storage(Arc::new(InMemoryStorage::new()));
    disk.save("avatars/7.png", b"not really a picture").await?;
    disk.load("avatars/7.png").await?;
    Ok(())
}

async fn mail() -> Result<(), MailError> {
    let mailer = traced_mailer(Arc::new(ConsoleMailer));
    let mail = Email::new()
        .from("shop@example.com")
        .to("ann@example.com")
        .subject("Welcome")
        .body("Hello Ann");
    mailer.send(&mail).await
}

/// A login page of rustango sends this signal by itself.
async fn a_refused_login() {
    let (name, reason) = (
        Some("ann".to_owned()),
        AuthFailureReason::InvalidCredentials,
    );
    let request = AuthRequestMeta::default();
    send_user_login_failed(UserLoginFailedContext::new("admin", name, reason, request)).await;
}

/// The other service, in this process so that the example needs nothing else.
async fn other_service() -> std::io::Result<String> {
    let app = Router::new()
        .route("/prices/{product}", get(|| async { "12.50" }))
        .route("/orders", axum::routing::post(|| async { "ok" }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move { axum::serve(listener, app).await });
    Ok(base)
}

async fn tour() -> Result<(), Failed> {
    let client = HttpClient::builder().build()?;
    let base = other_service().await?;
    println!("the price is {}", price(&client, &base, 7).await?);
    order(&client, &base, 7).await?;
    cache().await?;
    files().await?;
    mail().await?;
    a_refused_login().await;
    jobs().await?;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Failed> {
    let _telemetry = rustango_telemetry::init()?;
    trace_logins();
    task("tour", tour()).await
}
