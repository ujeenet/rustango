#![cfg(all(feature = "sqlite", feature = "tenancy"))]
//! Operator console errors log the driver text and show an opaque
//! message.

#[allow(dead_code)]
#[path = "../src/testkit/secrets.rs"]
mod secrets;
use axum::response::Response;
use rustango::auth::passwords;
use rustango::core::tenant::Org;
use rustango::http::url_codec;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;

use axum::body::{to_bytes, Body};
use axum::http::{header, Request};
use rustango::core::tenant::{BackendKind, StorageMode};
use rustango::sql::{sqlx, Auto, FetcherPool as _, Pool, SqlitePool};
use rustango::storage::{BoxedStorage, InMemoryStorage, LocalStorage, Storage, StorageError};
use rustango::tenancy::operator_console::{OperatorConsole, SessionSecret};
use rustango::tenancy::{Operator, TenantPools};
use rustango::testkit;
use tower::ServiceExt;

static UNIQ: AtomicU64 = AtomicU64::new(0);

/// The driver's own words for the fault each test causes.
const DRIVER_TEXT: &str = "no such table";

struct Booted {
    app: axum::Router,
    cookie: String,
    raw: SqlitePool,
    _tmp: tempfile::TempDir,
}

async fn boot() -> Booted {
    let tmp = tempfile::tempdir().expect("tempdir");
    let storage = Arc::new(LocalStorage::new(tmp.path().join("brand")));
    boot_with(tmp, storage).await
}

async fn boot_with(tmp: tempfile::TempDir, storage: BoxedStorage) -> Booted {
    let url = format!("sqlite://{}?mode=rwc", tmp.path().join("reg.db").display());
    let pool = SqlitePool::connect(&url).await.expect("connect");
    let pools = Arc::new(TenantPools::<sqlx::Sqlite>::new(pool.clone()));
    let migrations = tempfile::tempdir().expect("migrations dir");
    let mut buf: Vec<u8> = Vec::new();
    rustango::tenancy::manage::run_with_writer(
        pools.as_ref(),
        &url,
        migrations.path(),
        vec!["migrate-registry".to_owned()],
        &mut buf,
    )
    .await
    .expect("migrate-registry");

    let registry = pools.registry_pool();
    let username = format!(
        "op-{}-{}",
        std::process::id(),
        UNIQ.fetch_add(1, Ordering::SeqCst)
    );
    let password = &secrets::password("letmein");
    let mut op = Operator::new(username.clone(), passwords::hash(password).unwrap());
    op.insert(&registry).await.expect("seed operator");

    let app = OperatorConsole::new(pools.clone(), SessionSecret::from_env_or_random())
        .brand_storage(storage)
        .router();
    let login = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .header("cookie", "rustango_csrf=t")
                .header("x-csrf-token", "t")
                .uri("/login")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "username={username}&password={password}"
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    let cookie = login
        .headers()
        .get("set-cookie")
        .expect("session cookie")
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    Booted {
        app,
        cookie,
        raw: pool,
        _tmp: tmp,
    }
}

/// Make every `rustango_orgs` query fail inside the driver. Operators
/// live in their own table, so the session still authenticates.
/// [`boot`] with the tenant `acme`.
async fn boot_with_tenant() -> Booted {
    let b = boot().await;
    let mut org = testkit::org_with(|o| {
        o.id = Auto::default();
        o.slug = "acme".into();
        o.display_name = "Acme".into();
        o.storage_mode = StorageMode::Database;
        o.backend_kind = BackendKind::Sqlite;
        o.database_url = Some("sqlite::memory:".into());
    });
    org.insert(&Pool::from(b.raw.clone())).await.expect("org");
    b
}

/// Tenants can be read but not saved.
async fn break_org_updates(raw: &SqlitePool) {
    let fault = "CREATE TRIGGER no_save BEFORE UPDATE ON rustango_orgs \
                 BEGIN SELECT RAISE(ABORT, 'no such table'); END";
    sqlx::query(fault).execute(raw).await.expect("trigger");
}

async fn break_org_table(raw: &SqlitePool) {
    sqlx::query("DROP TABLE rustango_orgs")
        .execute(raw)
        .await
        .expect("drop rustango_orgs");
}

#[tokio::test]
async fn a_failed_tenant_probe_withholds_the_driver_text() {
    let b = boot().await;
    break_org_table(&b.raw).await;
    let resp = b
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/orgs/acme/test-connection")
                .header("x-csrf-token", "t")
                .header(header::COOKIE, format!("rustango_csrf=t; {}", b.cookie))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let body =
        String::from_utf8(to_bytes(resp.into_body(), 1 << 20).await.unwrap().to_vec()).unwrap();
    assert!(!body.contains(DRIVER_TEXT), "driver text leaked: {body}");
    assert!(body.contains("Could not read the tenant"), "{body}");
}

/// A registry that cannot be read is an outage, not "no such tenant".
#[tokio::test]
async fn the_hosts_page_tells_an_outage_from_a_missing_tenant() {
    let b = boot().await;
    let status = || async {
        let req = Request::builder()
            .uri("/orgs/acme/hosts")
            .header(header::COOKIE, &b.cookie)
            .body(Body::empty());
        let resp = b.app.clone().oneshot(req.unwrap()).await.unwrap();
        resp.status()
    };
    assert_eq!(status().await, 404);
    break_org_table(&b.raw).await;
    assert_eq!(status().await, 500);
}

#[tokio::test]
async fn a_failed_branding_save_withholds_the_driver_text() {
    let b = boot_with_tenant().await;
    break_org_updates(&b.raw).await;
    let boundary = "b";
    let mut body = Vec::new();
    body.extend_from_slice(
        b"--b\r\nContent-Disposition: form-data; name=\"logo\"; filename=\"logo\"\r\n\
          Content-Type: image/png\r\n\r\npng\r\n--b--\r\n",
    );
    let resp = b
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/orgs/acme/edit/branding")
                .header("x-csrf-token", "t")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .header(header::COOKIE, format!("rustango_csrf=t; {}", b.cookie))
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    let location = resp
        .headers()
        .get(header::LOCATION)
        .expect("redirect back to the form")
        .to_str()
        .unwrap()
        .to_owned();
    let shown = url_codec::url_decode(&location);
    assert!(!shown.contains(DRIVER_TEXT), "driver text leaked: {shown}");
    assert!(shown.contains("Could not save the branding"), "{shown}");
}

/// A form POST as the signed-in operator.
async fn post_form(b: &Booted, uri: &str, form: &str) -> Response {
    b.app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("x-csrf-token", "t")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .header(header::COOKIE, format!("rustango_csrf=t; {}", b.cookie))
                .body(Body::from(form.to_owned()))
                .unwrap(),
        )
        .await
        .unwrap()
}

/// The decoded `Location` of a redirect.
fn shown_location(resp: &Response) -> String {
    let location = resp
        .headers()
        .get(header::LOCATION)
        .expect("a redirect")
        .to_str()
        .unwrap();
    url_codec::url_decode(location)
}

/// Every console redirect withholds the driver text.
#[tokio::test]
async fn failed_org_actions_withhold_the_driver_text() {
    let mut wrong = Vec::new();
    for (uri, form, what) in [
        ("/orgs/acme/deactivate", "", "Could not deactivate"),
        ("/orgs/acme/purge", "confirm=acme", "Could not purge"),
        ("/orgs/prewarm", "", "Pre-warm failed"),
        (
            "/orgs/acme/edit",
            "display_name=x&active=on",
            "Could not save",
        ),
    ] {
        let b = boot().await;
        break_org_table(&b.raw).await;
        let shown = shown_location(&post_form(&b, uri, form).await);
        if shown.contains(DRIVER_TEXT) || !shown.contains(what) {
            wrong.push(format!("{uri}: {shown}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A failed operator write withholds the driver text.
#[tokio::test]
async fn a_failed_operator_create_withholds_the_driver_text() {
    let b = boot().await;
    sqlx::query(
        "CREATE TRIGGER no_new_ops BEFORE INSERT ON rustango_operators \
         BEGIN SELECT RAISE(ABORT, 'TRIGGERSECRET'); END",
    )
    .execute(&b.raw)
    .await
    .expect("trigger");
    let pw = "Kq7-violet-harbor-91";
    let resp = post_form(
        &b,
        "/operators",
        &format!("username=newop&password={pw}&confirm_password={pw}"),
    )
    .await;
    let body =
        String::from_utf8(to_bytes(resp.into_body(), 1 << 20).await.unwrap().to_vec()).unwrap();
    assert!(
        !body.contains("TRIGGERSECRET"),
        "driver text leaked: {body}"
    );
    assert!(body.contains("Could not create the operator"), "{body}");
}

/// A failed operator save (reset password, deactivate) withholds
/// the driver text.
#[tokio::test]
async fn failed_operator_saves_withhold_the_driver_text() {
    let b = boot().await;
    let mut other = Operator::new(
        format!("other-{}", UNIQ.fetch_add(1, Ordering::SeqCst)),
        passwords::hash(&secrets::password("x")).unwrap(),
    );
    other
        .insert(&rustango::sql::Pool::from(b.raw.clone()))
        .await
        .expect("seed operator");
    let id = *other.id.get().unwrap();
    sqlx::query(
        "CREATE TRIGGER no_op_updates BEFORE UPDATE ON rustango_operators \
         BEGIN SELECT RAISE(ABORT, 'TRIGGERSECRET'); END",
    )
    .execute(&b.raw)
    .await
    .expect("trigger");
    let pw = "Kq7-violet-harbor-91";
    let mut wrong = Vec::new();
    for (uri, form) in [
        (
            format!("/operators/{id}/reset-password"),
            format!("password={pw}&confirm_password={pw}"),
        ),
        (format!("/operators/{id}/active"), String::new()),
    ] {
        let resp = post_form(&b, &uri, &form).await;
        let body =
            String::from_utf8(to_bytes(resp.into_body(), 1 << 20).await.unwrap().to_vec()).unwrap();
        if body.contains("TRIGGERSECRET") || !body.contains("Could not save") {
            wrong.push(format!("{uri}: {body}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[tokio::test]
async fn a_cut_off_upload_is_a_client_error() {
    let b = boot_with_tenant().await;
    // The file part never ends: no closing boundary.
    let body = b"--b\r\nContent-Disposition: form-data; name=\"logo\"; filename=\"logo\"\r\n\
          Content-Type: image/png\r\n\r\npng-without-an-end"
        .to_vec();
    let resp = b
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/orgs/acme/edit/branding")
                .header("x-csrf-token", "t")
                .header(header::CONTENT_TYPE, "multipart/form-data; boundary=b")
                .header(header::COOKIE, format!("rustango_csrf=t; {}", b.cookie))
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    let location = resp
        .headers()
        .get(header::LOCATION)
        .expect("redirect back to the form")
        .to_str()
        .unwrap()
        .to_owned();
    let shown = url_codec::url_decode(&location);
    assert!(shown.contains("upload too large or incomplete"), "{shown}");
    assert!(!shown.contains("internal server error"), "{shown}");
}

/// The location a logo of `len` bytes is answered with.
async fn upload_logo(len: usize) -> String {
    let b = boot_with_tenant().await;
    let mut body = b"--b\r\nContent-Disposition: form-data; name=\"logo\"; filename=\"logo\"\r\n\
          Content-Type: image/png\r\n\r\n"
        .to_vec();
    body.resize(body.len() + len, b'p');
    body.extend_from_slice(b"\r\n--b--\r\n");
    let req = Request::builder()
        .method("POST")
        .uri("/orgs/acme/edit/branding")
        .header("x-csrf-token", "t")
        .header(header::CONTENT_TYPE, "multipart/form-data; boundary=b")
        .header(header::COOKIE, format!("rustango_csrf=t; {}", b.cookie))
        .body(Body::from(body))
        .unwrap();
    let resp = b.app.clone().oneshot(req).await.unwrap();
    let location = resp.headers()[header::LOCATION].to_str().unwrap();
    url_codec::url_decode(location)
}

/// Past axum's default body limit the brand cap still decides, and a form
/// larger than any two brand files says so, not "no file chosen".
#[tokio::test]
async fn a_large_logo_is_judged_by_the_brand_cap() {
    let shown = upload_logo((2 << 20) + 1024).await;
    assert!(shown.contains("file too large: 2098176 bytes"), "{shown}");
    let shown = upload_logo(3 << 20).await;
    assert!(shown.contains("upload too large or incomplete"), "{shown}");
}

/// Holds its first delete until `go`, or for a second.
struct SlowDelete {
    files: InMemoryStorage,
    held: AtomicU64,
    at_delete: Notify,
    go: Notify,
}

#[async_trait::async_trait]
impl Storage for SlowDelete {
    async fn save(&self, key: &str, data: &[u8]) -> Result<(), StorageError> {
        self.files.save(key, data).await
    }
    async fn load(&self, key: &str) -> Result<Vec<u8>, StorageError> {
        self.files.load(key).await
    }
    async fn delete(&self, key: &str) -> Result<(), StorageError> {
        if self.held.fetch_add(1, Ordering::SeqCst) == 0 {
            self.at_delete.notify_one();
            let _ = tokio::time::timeout(Duration::from_secs(1), self.go.notified()).await;
        }
        self.files.delete(key).await
    }
    async fn exists(&self, key: &str) -> Result<bool, StorageError> {
        self.files.exists(key).await
    }
    fn url(&self, _: &str) -> Option<String> {
        None
    }
}

/// Two uploads of one tenant's logo in different formats: whichever is named
/// last, its file is there.
#[tokio::test]
async fn an_upload_does_not_delete_the_logo_of_another() {
    let files = Arc::new(SlowDelete {
        files: InMemoryStorage::new(),
        held: AtomicU64::new(0),
        at_delete: Notify::new(),
        go: Notify::new(),
    });
    let b = boot_with(tempfile::tempdir().expect("tempdir"), files.clone()).await;
    let registry = rustango::sql::Pool::from(b.raw.clone());
    let mut org = Org::new("acme");
    org.insert(&registry).await.expect("org");
    let upload = |ty: &str| {
        let body = format!(
            "--b\r\nContent-Disposition: form-data; name=\"logo\"; filename=\"l\"\r\n\
             Content-Type: image/{ty}\r\n\r\n{ty}\r\n--b--\r\n"
        );
        let req = Request::builder()
            .method("POST")
            .uri("/orgs/acme/edit/branding")
            .header("x-csrf-token", "t")
            .header(header::CONTENT_TYPE, "multipart/form-data; boundary=b")
            .header(header::COOKIE, format!("rustango_csrf=t; {}", b.cookie))
            .body(Body::from(body))
            .unwrap();
        let app = b.app.clone();
        async move {
            let resp = app.oneshot(req).await.unwrap();
            url_codec::url_decode(resp.headers()[header::LOCATION].to_str().unwrap())
        }
    };
    // The second upload runs while the first cleans up after itself.
    let second = async {
        files.at_delete.notified().await;
        let shown = upload("webp").await;
        files.go.notify_one();
        shown
    };
    let (first, second) = tokio::join!(upload("png"), second);
    for shown in [first, second] {
        assert!(shown.contains("uploaded 1 brand asset"), "{shown}");
    }
    let org = Org::objects()
        .fetch(&registry)
        .await
        .expect("org")
        .remove(0);
    let logo = org.logo_path.expect("a logo is named");
    assert_eq!(logo, "logo.webp", "the later one");
    assert!(files.exists("acme/logo.webp").await.unwrap(), "its file");
    assert!(!files.exists("acme/logo.png").await.unwrap(), "the old one");
}
