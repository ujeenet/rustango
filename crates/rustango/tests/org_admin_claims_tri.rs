//! Org and OrgHost writes through the generic admin claim their host,
//! path prefix and port like the console and CLI do.

#![cfg(all(feature = "admin", feature = "tenancy", feature = "testkit"))]

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use rustango::core::tenant::Org;
use rustango::core::Column as _;
use rustango::sql::{CounterPool as _, FetcherPool as _, Pool};
use rustango::tenancy::org_edit::{apply, OrgPatch};
use rustango::tenancy::{OrgHost, OrgResolver as _, RegisteredHostResolver, TenancyError};
use rustango::tri_dialect_test;
use tower::ServiceExt;

// Extra hosts edited inside the Org page.
rustango::register_admin_inline!(
    parent = "rustango_orgs",
    child = "rustango_org_hosts",
    fk = "org_id",
    fields = &["hostname", "enabled"],
);

async fn setup(pool: &Pool) {
    // Shared registry tables: create what is missing, never drop them.
    rustango::testkit::migrate_framework(pool)
        .await
        .expect("framework tables");
}

/// Unique per run and backend: the shared tables keep earlier rows.
fn name(pool: &Pool, tag: &str) -> String {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("adm-{tag}-{}-{n}", pool.dialect().name())
}

/// A port no tenant in the shared registry holds yet.
async fn port(pool: &Pool, i: u32) -> i32 {
    let run = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_micros()
        % 500;
    let backend = match pool.dialect().kind() {
        rustango::sql::DialectKind::Postgres => 0,
        rustango::sql::DialectKind::Mysql => 1,
        rustango::sql::DialectKind::Sqlite => 2,
        _ => unreachable!("unhandled variant"),
    };
    let mut p = i32::try_from(1_000 + backend * 6_000 + run * 10 + i).unwrap();
    while Org::objects()
        .filter("port", p)
        .count(pool)
        .await
        .expect("count ports")
        > 0
    {
        p += 2;
    }
    p
}

async fn send(pool: &Pool, method: Method, uri: &str, body: String) -> (StatusCode, String) {
    let app = rustango::admin::Builder::new(pool.clone())
        .admin_prefix("")
        .registry_mode()
        .build();
    let resp = app
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

async fn org(pool: &Pool, slug: &str) -> i64 {
    let mut org = rustango::testkit::org_with(|o| {
        o.slug = slug.to_owned();
        o.display_name = slug.to_owned();
        o.backend_kind = rustango::core::tenant::BackendKind::Sqlite;
        o.database_url = Some("sqlite::memory:".into());
    });
    org.save(pool).await.expect("insert org");
    *org.id.get().expect("org id")
}

async fn org_named(pool: &Pool, slug: &str) -> Option<Org> {
    Org::objects()
        .where_(Org::slug.eq(slug.to_owned()))
        .fetch(pool)
        .await
        .expect("fetch org")
        .into_iter()
        .next()
}

/// The admin's Org form, routing columns as given (empty clears).
fn org_form(slug: &str, host: &str, prefix: &str, port: &str) -> String {
    [
        ("slug", slug),
        ("display_name", slug),
        ("storage_mode", "database"),
        ("backend_kind", "sqlite"),
        ("database_url", "sqlite%3A%3Amemory%3A"),
        ("host_pattern", host),
        ("path_prefix", prefix),
        ("port", port),
        ("active", "true"),
        ("created_at", "2026-01-01T00:00"),
    ]
    .iter()
    .map(|(k, v)| format!("{k}={}", v.replace('/', "%2F")))
    .collect::<Vec<_>>()
    .join("&")
}

/// A tenant holding a host, a prefix and a port.
async fn owner(pool: &Pool) -> (String, String, i32) {
    let slug = name(pool, "owner");
    org(pool, &slug).await;
    let host = format!("{slug}.example.test");
    let prefix = format!("/{slug}");
    let port = port(pool, 0).await;
    let patch = OrgPatch::default()
        .with_host_pattern(Some(host.clone()))
        .with_path_prefix(Some(prefix.clone()))
        .with_port(Some(port.to_string()));
    apply(pool, &slug, &patch).await.expect("owner routing");
    (host, prefix, port)
}

fn refused(status: StatusCode, html: &str, what: &str) {
    assert_eq!(status, StatusCode::OK, "{what}: {html}");
    assert!(
        html.contains("already used"),
        "{what} was not refused: {html}"
    );
}

async fn admin_org_edit_refuses_another_tenants_routing(pool: &Pool) {
    let (host, prefix, port) = owner(pool).await;
    let slug = name(pool, "edit");
    let id = org(pool, &slug).await;
    let uri = format!("/rustango_orgs/{id}");
    for (what, form) in [
        ("host", org_form(&slug, &host, "", "")),
        ("prefix", org_form(&slug, "", &prefix, "")),
        ("port", org_form(&slug, "", "", &port.to_string())),
    ] {
        let (status, html) = send(pool, Method::POST, &uri, form).await;
        refused(status, &html, what);
    }
    let row = org_named(pool, &slug).await.unwrap();
    assert_eq!(
        (row.host_pattern, row.path_prefix, row.port),
        (None, None, None)
    );
}

async fn admin_org_create_refuses_a_taken_host(pool: &Pool) {
    let (host, prefix, port) = owner(pool).await;
    let slug = name(pool, "create");
    for (what, form) in [
        ("host", org_form(&slug, &host, "", "")),
        ("prefix", org_form(&slug, "", &prefix, "")),
        ("port", org_form(&slug, "", "", &port.to_string())),
    ] {
        let (status, html) = send(pool, Method::POST, "/rustango_orgs", form).await;
        refused(status, &html, what);
        assert!(org_named(pool, &slug).await.is_none(), "{what}: created");
    }
}

async fn admin_host_create_refuses_a_base_host(pool: &Pool) {
    let (host, _, _) = owner(pool).await;
    let id = org(pool, &name(pool, "extra")).await;
    let form = format!("org_id={id}&hostname={}&enabled=true", host.to_uppercase());
    let (status, html) = send(pool, Method::POST, "/rustango_org_hosts", form).await;
    refused(status, &html, "extra host");
    let rows: Vec<OrgHost> = OrgHost::objects()
        .where_(OrgHost::org_id.eq(id))
        .fetch(pool)
        .await
        .unwrap();
    assert!(rows.is_empty(), "{rows:?}");
}

/// A tenant's own values are not a clash, and a host is stored normalized.
async fn admin_org_edit_keeps_and_normalizes_its_own_routing(pool: &Pool) {
    let slug = name(pool, "own");
    let id = org(pool, &slug).await;
    let host = format!("{slug}.example.test");
    let port = port(pool, 1).await.to_string();
    let uri = format!("/rustango_orgs/{id}");
    let prefix = format!("/{slug}");
    let form = org_form(&slug, &host.to_uppercase(), &prefix, &port);
    let (status, html) = send(pool, Method::POST, &uri, form.clone()).await;
    assert!(status.is_redirection(), "{status}: {html}");
    let (status, html) = send(pool, Method::POST, &uri, form).await;
    assert!(
        status.is_redirection(),
        "resaving clashed with itself: {status}: {html}"
    );
    let row = org_named(pool, &slug).await.unwrap();
    assert_eq!(row.host_pattern.as_deref(), Some(host.as_str()));
    assert_eq!(row.path_prefix.as_deref(), Some(prefix.as_str()));
}

/// A tenant holding `prefix`, a console route now, written past the
/// validators as an older release could; any earlier holder removed.
async fn legacy_prefix_org(pool: &Pool, tag: &str, prefix: &str) -> (i64, String) {
    Org::objects()
        .filter("path_prefix", prefix)
        .delete_on(pool)
        .await
        .expect("clear the prefix");
    let slug = name(pool, tag);
    let id = org(pool, &slug).await;
    let mut row = org_named(pool, &slug).await.unwrap();
    row.path_prefix = Some(prefix.to_owned());
    row.save(pool).await.expect("legacy prefix");
    (id, slug)
}

/// An unchanged legacy prefix does not block an edit; a new console one does.
async fn admin_org_edit_keeps_a_legacy_console_prefix(pool: &Pool) {
    let (id, slug) = legacy_prefix_org(pool, "legacy", "/audit").await;
    let uri = format!("/rustango_orgs/{id}");
    let (status, html) = send(pool, Method::POST, &uri, org_form(&slug, "", "/audit", "")).await;
    assert!(status.is_redirection(), "{status}: {html}");
    let (status, html) = send(pool, Method::POST, &uri, org_form(&slug, "", "/orgs", "")).await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("operator console route"), "{html}");
    let row = org_named(pool, &slug).await.unwrap();
    assert_eq!(row.path_prefix.as_deref(), Some("/audit"));
}

/// The console's edit path keeps an unchanged legacy prefix too.
async fn console_edit_keeps_a_legacy_console_prefix(pool: &Pool) {
    let (_, slug) = legacy_prefix_org(pool, "legacy-console", "/account").await;
    let patch = OrgPatch::default()
        .with_display_name(Some("renamed".into()))
        .with_path_prefix(Some("/account".into()));
    apply(pool, &slug, &patch)
        .await
        .expect("edit keeps the prefix");
    let row = org_named(pool, &slug).await.unwrap();
    assert_eq!(row.display_name, "renamed");
    assert_eq!(row.path_prefix.as_deref(), Some("/account"));
    let patch = OrgPatch::default().with_path_prefix(Some("/operators".into()));
    let err = apply(pool, &slug, &patch)
        .await
        .expect_err("a new console prefix");
    assert!(err.to_string().contains("operator console route"), "{err}");
}

/// The admin and the CLI take one free prefix at once: only one gets it.
async fn admin_and_cli_racing_for_a_prefix_one_wins(pool: &Pool) {
    let (a, b) = (name(pool, "race-a"), name(pool, "race-b"));
    let a_id = org(pool, &a).await;
    org(pool, &b).await;
    let mut wins = (0, 0);
    for i in 0..10 {
        let prefix = format!("/{a}-{i}");
        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let admin = {
            let (pool, barrier, form) =
                (pool.clone(), barrier.clone(), org_form(&a, "", &prefix, ""));
            tokio::spawn(async move {
                barrier.wait().await;
                send(&pool, Method::POST, &format!("/rustango_orgs/{a_id}"), form).await
            })
        };
        let cli = {
            let (pool, barrier, b) = (pool.clone(), barrier.clone(), b.clone());
            let patch = OrgPatch::default().with_path_prefix(Some(prefix.clone()));
            tokio::spawn(async move {
                barrier.wait().await;
                apply(&pool, &b, &patch).await
            })
        };
        let ((status, html), cli) = (admin.await.unwrap(), cli.await.unwrap());
        let admin_won = status.is_redirection();
        let cli_refused =
            matches!(&cli, Err(TenancyError::Validation(m)) if m.contains("already used"));
        if admin_won {
            assert!(cli_refused, "round {i}: both got `{prefix}`: {cli:?}");
            wins.0 += 1;
        } else {
            refused(status, &html, "racing admin edit");
            assert!(cli.is_ok(), "round {i}: neither got `{prefix}`: {cli:?}");
            wins.1 += 1;
        }
    }
    eprintln!("admin won {} / cli won {}", wins.0, wins.1);
}

/// Tenants with nothing in common are created and edited at once: MySQL must
/// not lock the gap their new hosts share, which fails some with a deadlock.
async fn unrelated_tenants_claim_at_once(pool: &Pool) {
    let mut tasks = tokio::task::JoinSet::new();
    for t in 0..8 {
        let (pool, a) = (pool.clone(), name(pool, &format!("many-{t}")));
        tasks.spawn(async move {
            org(&pool, &a).await;
            for i in 0..6 {
                let patch = OrgPatch::default()
                    .with_host_pattern(Some(format!("{a}-{i}.test")))
                    .with_path_prefix(Some(format!("/{a}-{i}")));
                apply(&pool, &a, &patch).await.expect("edit");
                let made = format!("{a}-made-{i}");
                let form = org_form(&made, &format!("{made}.test"), "", "");
                let (status, html) = send(&pool, Method::POST, "/rustango_orgs", form).await;
                assert!(status.is_redirection(), "{status}: {html}");
            }
        });
    }
    while let Some(done) = tasks.join_next().await {
        done.expect("a claim failed");
    }
}

/// Two admin creates of one free host: MySQL breaks the tie with a
/// deadlock, which must retry and read "already used", not a failed save.
async fn admin_org_creates_racing_for_a_host_one_wins(pool: &Pool) {
    for i in 0..10 {
        let host = format!("{}.race.test", name(pool, &format!("host{i}")));
        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let create = |slug: String| {
            let (pool, barrier, form) = (
                pool.clone(),
                barrier.clone(),
                org_form(&slug, &host, "", ""),
            );
            tokio::spawn(async move {
                barrier.wait().await;
                send(&pool, Method::POST, "/rustango_orgs", form).await
            })
        };
        let a = create(name(pool, &format!("ra{i}")));
        let b = create(name(pool, &format!("rb{i}")));
        let results = [a.await.unwrap(), b.await.unwrap()];
        let won = results.iter().filter(|(s, _)| s.is_redirection()).count();
        assert_eq!(won, 1, "round {i}: {results:?}");
        let (status, html) = results.iter().find(|(s, _)| !s.is_redirection()).unwrap();
        refused(*status, html, "racing admin create");
    }
}

/// An extra host added inside the Org page is claimed like one added alone.
async fn admin_inline_host_refuses_a_base_host(pool: &Pool) {
    let (host, _, _) = owner(pool).await;
    let slug = name(pool, "inline");
    let id = org(pool, &slug).await;
    let form = format!(
        "{}&rustango_org_hosts-TOTAL_FORMS=1&rustango_org_hosts-INITIAL_FORMS=0\
         &rustango_org_hosts-0-hostname={}&rustango_org_hosts-0-enabled=true",
        org_form(&slug, "", "", ""),
        host.to_uppercase()
    );
    let (status, html) = send(pool, Method::POST, &format!("/rustango_orgs/{id}"), form).await;
    refused(status, &html, "inline extra host");
    let rows: Vec<OrgHost> = OrgHost::objects()
        .where_(OrgHost::org_id.eq(id))
        .fetch(pool)
        .await
        .unwrap();
    assert!(rows.is_empty(), "{rows:?}");
}

/// A rival's base-host claim, committed while an inline extra host of the
/// same name waits on its lock row, is still seen: MySQL's snapshot must
/// not predate it.
async fn admin_inline_host_sees_a_racing_base_claim(pool: &Pool) {
    let slug = name(pool, "inline-race");
    let id = org(pool, &slug).await;
    let rival = name(pool, "inline-rival");
    let rival_id = org(pool, &rival).await;
    let host = format!("{slug}.race.test");
    // The rival's claim as `claim_routing` writes it, left uncommitted.
    let mut tx = rustango::sql::write_transaction(pool).await.unwrap();
    let mut lock = OrgHost::new(rival_id, host.clone());
    lock.insert_tx(&mut tx).await.unwrap();
    let mut row = org_named(pool, &rival).await.unwrap();
    row.host_pattern = Some(host.clone());
    row.save_tx(&mut tx).await.unwrap();
    lock.delete_tx(&mut tx).await.unwrap();

    let form = format!(
        "{}&rustango_org_hosts-TOTAL_FORMS=1&rustango_org_hosts-INITIAL_FORMS=0\
         &rustango_org_hosts-0-hostname={host}&rustango_org_hosts-0-enabled=true",
        org_form(&slug, "", "", ""),
    );
    let save = {
        let pool = pool.clone();
        tokio::spawn(async move {
            send(&pool, Method::POST, &format!("/rustango_orgs/{id}"), form).await
        })
    };
    // Let the save read and then queue on the lock row.
    tokio::time::sleep(std::time::Duration::from_millis(700)).await;
    tx.commit().await.unwrap();
    let (status, html) = save.await.unwrap();
    refused(status, &html, "inline extra host after a racing base claim");
    let rows: Vec<OrgHost> = OrgHost::objects()
        .where_(OrgHost::org_id.eq(id))
        .fetch(pool)
        .await
        .unwrap();
    assert!(rows.is_empty(), "{rows:?}");
}

async fn resolve(pool: &Pool, host: &str) -> Option<String> {
    let (parts, ()) = Request::builder()
        .uri("/")
        .header(header::HOST, host)
        .body(())
        .unwrap()
        .into_parts();
    let org = RegisteredHostResolver::new("apex.invalid")
        .resolve(&parts, pool)
        .await
        .unwrap();
    org.map(|o| o.slug)
}

/// A tenant suspended or a host removed in the admin stops resolving at
/// once, not when the process cache expires.
async fn admin_writes_clear_the_org_cache(pool: &Pool) {
    let slug = name(pool, "cache");
    let id = org(pool, &slug).await;
    let host = format!("{slug}.cache.test");
    let form = format!("org_id={id}&hostname={host}&enabled=true");
    let (status, html) = send(pool, Method::POST, "/rustango_org_hosts", form).await;
    assert!(status.is_redirection(), "{status}: {html}");
    assert_eq!(resolve(pool, &host).await.as_deref(), Some(slug.as_str()));
    let suspend = org_form(&slug, "", "", "").replace("&active=true", "");
    let (status, html) = send(pool, Method::POST, &format!("/rustango_orgs/{id}"), suspend).await;
    assert!(status.is_redirection(), "{status}: {html}");
    assert_eq!(
        resolve(pool, &host).await,
        None,
        "a suspended tenant still resolved"
    );

    let slug = name(pool, "cache2");
    let id = org(pool, &slug).await;
    let host = format!("{slug}.cache.test");
    let mut row = OrgHost::new(id, host.clone());
    row.save(pool).await.unwrap();
    assert_eq!(resolve(pool, &host).await.as_deref(), Some(slug.as_str()));
    let hid = row.id.get().unwrap();
    let uri = format!("/rustango_org_hosts/{hid}/delete");
    let (status, html) = send(pool, Method::POST, &uri, String::new()).await;
    assert!(status.is_redirection(), "{status}: {html}");
    assert_eq!(
        resolve(pool, &host).await,
        None,
        "a deleted host still resolved"
    );
}

/// A REST delete of an extra host stops it resolving at once.
async fn viewset_writes_clear_the_host_cache(pool: &Pool) {
    let slug = name(pool, "vs");
    let id = org(pool, &slug).await;
    let host = format!("{slug}.cache.test");
    let mut row = OrgHost::new(id, host.clone());
    row.save(pool).await.unwrap();
    assert_eq!(resolve(pool, &host).await.as_deref(), Some(slug.as_str()));
    use rustango::core::Model as _;
    let app = rustango::api::viewset::ViewSet::for_model(OrgHost::SCHEMA, &["id", "hostname"])
        .allow_anonymous()
        .router("/hosts", pool.clone());
    let uri = format!("/hosts/{}", row.id.get().unwrap());
    let req = Request::builder()
        .method(Method::DELETE)
        .uri(uri)
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert!(resp.status().is_success(), "{}", resp.status());
    assert_eq!(
        resolve(pool, &host).await,
        None,
        "a deleted host still resolved"
    );
}

const ORG_FIELDS: &[&str] = &[
    "id",
    "slug",
    "display_name",
    "storage_mode",
    "backend_kind",
    "host_pattern",
    "path_prefix",
    "port",
    "active",
    "created_at",
];

/// A JSON request to REST ViewSets over the two routing tables.
async fn api(
    pool: &Pool,
    method: Method,
    uri: &str,
    body: serde_json::Value,
) -> (StatusCode, String) {
    use rustango::api::viewset::ViewSet;
    use rustango::core::Model as _;
    let app = ViewSet::for_model(Org::SCHEMA, ORG_FIELDS)
        .allow_anonymous()
        .router("/orgs", pool.clone())
        .merge(
            ViewSet::for_model(OrgHost::SCHEMA, &["id", "org_id", "hostname", "enabled"])
                .allow_anonymous()
                .router("/hosts", pool.clone()),
        );
    let resp = app
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

fn api_refused(status: StatusCode, body: &str, what: &str) {
    assert_eq!(status, StatusCode::CONFLICT, "{what}: {body}");
    assert!(body.contains("already used"), "{what}: {body}");
}

fn org_json(slug: &str, host: &str) -> serde_json::Value {
    serde_json::json!({
        "slug": slug,
        "display_name": slug,
        "storage_mode": "database",
        "backend_kind": "sqlite",
        "host_pattern": host,
        "active": true,
        "created_at": "2026-01-01T00:00:00Z",
    })
}

/// A REST extra host cannot take another tenant's base host.
async fn viewset_host_create_refuses_a_base_host(pool: &Pool) {
    let (host, _, _) = owner(pool).await;
    let id = org(pool, &name(pool, "vs-extra")).await;
    let body = serde_json::json!({"org_id": id, "hostname": host.to_uppercase(), "enabled": true});
    let (status, text) = api(pool, Method::POST, "/hosts", body).await;
    api_refused(status, &text, "REST extra host");
    let rows: Vec<OrgHost> = OrgHost::objects()
        .where_(OrgHost::org_id.eq(id))
        .fetch(pool)
        .await
        .unwrap();
    assert!(rows.is_empty(), "{rows:?}");
}

/// A REST edit cannot take another tenant's host, path prefix or port.
async fn viewset_org_edit_refuses_another_tenants_routing(pool: &Pool) {
    let (host, prefix, port) = owner(pool).await;
    let slug = name(pool, "vs-edit");
    let id = org(pool, &slug).await;
    let uri = format!("/orgs/{id}");
    for (what, body) in [
        ("host", serde_json::json!({"host_pattern": host})),
        ("prefix", serde_json::json!({"path_prefix": prefix})),
        ("port", serde_json::json!({"port": port})),
    ] {
        let (status, text) = api(pool, Method::PATCH, &uri, body).await;
        api_refused(status, &text, what);
    }
    let row = org_named(pool, &slug).await.unwrap();
    assert_eq!(
        (row.host_pattern, row.path_prefix, row.port),
        (None, None, None)
    );
    // Its own values are no clash.
    let own = format!("{slug}.example.test");
    let (status, text) = api(
        pool,
        Method::PATCH,
        &uri,
        serde_json::json!({"host_pattern": own.to_uppercase()}),
    )
    .await;
    assert!(status.is_success(), "{status}: {text}");
    let (status, text) = api(
        pool,
        Method::PATCH,
        &uri,
        serde_json::json!({"host_pattern": own}),
    )
    .await;
    assert!(status.is_success(), "resaving clashed: {status}: {text}");
    let row = org_named(pool, &slug).await.unwrap();
    assert_eq!(row.host_pattern.as_deref(), Some(own.as_str()));
}

/// Two REST creates of one free host: one gets it, the other is refused
/// (MySQL's deadlock is retried), never both.
async fn viewset_org_creates_racing_for_a_host_one_wins(pool: &Pool) {
    for i in 0..10 {
        let host = format!("{}.vsrace.test", name(pool, &format!("vh{i}")));
        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let create = |slug: String| {
            let (pool, barrier, body) = (pool.clone(), barrier.clone(), org_json(&slug, &host));
            tokio::spawn(async move {
                barrier.wait().await;
                api(&pool, Method::POST, "/orgs", body).await
            })
        };
        let a = create(name(pool, &format!("va{i}")));
        let b = create(name(pool, &format!("vb{i}")));
        let results = [a.await.unwrap(), b.await.unwrap()];
        let won = results.iter().filter(|(s, _)| s.is_success()).count();
        assert_eq!(won, 1, "round {i}: {results:?}");
        let (status, text) = results.iter().find(|(s, _)| !s.is_success()).unwrap();
        api_refused(*status, text, "racing REST create");
    }
}

/// A hook that reads in the write's transaction, then lets another tenant
/// claim the host this write is about to take.
struct Overtaken {
    pool: Pool,
    slug: String,
    host: String,
}

impl rustango::api::viewset::WriteHooks for Overtaken {
    type Model = OrgHost;

    async fn before_save(
        &self,
        ctx: &mut rustango::api::viewset::WriteCtx<'_, OrgHost>,
    ) -> Result<(), rustango::api::viewset::HookError> {
        use rustango::sql::FetcherTx as _;
        Org::objects().fetch_tx(ctx.tx()).await?;
        let patch = OrgPatch::default().with_host_pattern(Some(self.host.clone()));
        apply(&self.pool, &self.slug, &patch)
            .await
            .expect("other claim");
        Ok(())
    }
}

/// A claim committed after a write hook's read is still seen.
async fn viewset_hooked_host_sees_a_claim_made_meanwhile(pool: &Pool) {
    use rustango::core::Model as _;
    if pool.dialect().kind() == rustango::sql::DialectKind::Sqlite {
        return; // One writer: nobody claims inside another's transaction.
    }
    let (mine, slug) = (name(pool, "hk-a"), name(pool, "hk-b"));
    let id = org(pool, &mine).await;
    org(pool, &slug).await;
    let host = format!("{slug}.hooked.test");
    let hooks = Overtaken {
        pool: pool.clone(),
        slug,
        host: host.clone(),
    };
    let fields = &["id", "org_id", "hostname", "enabled"];
    let app = rustango::api::viewset::ViewSet::for_model(OrgHost::SCHEMA, fields)
        .write_hooks(hooks)
        .allow_anonymous()
        .router("/hosts", pool.clone());
    let body = serde_json::json!({"org_id": id, "hostname": host, "enabled": true});
    let req = Request::builder()
        .method(Method::POST)
        .uri("/hosts")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    api_refused(status, &String::from_utf8_lossy(&bytes), "hooked host");
}

/// Turn tenant `id` off, with the run that made it in `state`.
async fn half_made(pool: &Pool, slug: &str, id: i64, state: &str) {
    use rustango::sql::UpdaterPool as _;
    use rustango::tenancy::provision_store::{attach_org, open_run, ProvisioningRun};
    let run = open_run(pool, slug, "database", "sqlite", None, Some("test"), None)
        .await
        .expect("open run")
        .id
        .get()
        .copied()
        .unwrap();
    attach_org(pool, run, id).await.expect("link");
    ProvisioningRun::objects()
        .where_(ProvisioningRun::id.eq(run))
        .update()
        .set("state", state)
        .execute(pool)
        .await
        .expect("state");
    Org::objects()
        .where_(Org::id.eq(id))
        .update()
        .set("active", false)
        .execute(pool)
        .await
        .expect("inactive");
}

/// A tenant whose create failed or still runs is not put live by the admin
/// form or by REST; every other edit of it works.
async fn a_half_made_tenant_is_not_activated(pool: &Pool) {
    for (state, why) in [
        ("failed", "left inactive by failed provision run"),
        ("running", "has not finished"),
    ] {
        let slug = name(pool, state);
        let id = org(pool, &slug).await;
        half_made(pool, &slug, id, state).await;

        let uri = format!("/rustango_orgs/{id}");
        let (status, html) = send(pool, Method::POST, &uri, org_form(&slug, "", "", "")).await;
        assert!(html.contains(why), "admin, {state}: {status}: {html}");
        assert!(
            !org_named(pool, &slug).await.unwrap().active,
            "admin, {state}"
        );

        let uri = format!("/orgs/{id}");
        let live = serde_json::json!({"active": true});
        let (status, text) = api(pool, Method::PATCH, &uri, live).await;
        assert_eq!(status, StatusCode::CONFLICT, "REST, {state}: {text}");
        assert!(text.contains(why), "REST, {state}: {text}");
        assert!(
            !org_named(pool, &slug).await.unwrap().active,
            "REST, {state}"
        );

        let named = serde_json::json!({"display_name": "Renamed"});
        let (status, text) = api(pool, Method::PATCH, &uri, named).await;
        assert!(status.is_success(), "{status}: {text}");
        let row = org_named(pool, &slug).await.unwrap();
        assert_eq!((row.display_name.as_str(), row.active), ("Renamed", false));
    }
}

/// A finished tenant someone turned off comes back on both ways.
async fn a_finished_tenant_is_activated(pool: &Pool) {
    let slug = name(pool, "done");
    let id = org(pool, &slug).await;
    half_made(pool, &slug, id, "succeeded").await;
    let form = org_form(&slug, "", "", "");
    let (status, html) = send(pool, Method::POST, &format!("/rustango_orgs/{id}"), form).await;
    assert!(status.is_redirection(), "{status}: {html}");
    assert!(org_named(pool, &slug).await.unwrap().active);

    half_made(pool, &slug, id, "succeeded").await;
    let live = serde_json::json!({"active": true});
    let (status, text) = api(pool, Method::PATCH, &format!("/orgs/{id}"), live).await;
    assert!(status.is_success(), "{status}: {text}");
    assert!(org_named(pool, &slug).await.unwrap().active);
}

/// A live tenant with an old failed run, as one resumed before it was
/// unlinked, is switched off and on again by the admin form.
async fn a_live_tenant_comes_back_after_the_admin_switched_it_off(pool: &Pool) {
    use rustango::sql::UpdaterPool as _;
    let slug = name(pool, "offon");
    let id = org(pool, &slug).await;
    half_made(pool, &slug, id, "failed").await;
    Org::objects()
        .where_(Org::id.eq(id))
        .update()
        .set("active", true)
        .execute(pool)
        .await
        .expect("live");
    let uri = format!("/rustango_orgs/{id}");
    let on = org_form(&slug, "", "", "");
    let off = on.replace("&active=true", "");
    for (form, active) in [(off, false), (on, true)] {
        let (status, html) = send(pool, Method::POST, &uri, form).await;
        assert!(status.is_redirection(), "{status}: {html}");
        assert_eq!(org_named(pool, &slug).await.unwrap().active, active);
    }
}

tri_dialect_test! {
    setup: setup,
    sqlite: file,
    scenarios: [
        viewset_host_create_refuses_a_base_host,
        viewset_org_edit_refuses_another_tenants_routing,
        viewset_org_creates_racing_for_a_host_one_wins,
        viewset_hooked_host_sees_a_claim_made_meanwhile,
        admin_org_creates_racing_for_a_host_one_wins,
        admin_inline_host_refuses_a_base_host,
        admin_inline_host_sees_a_racing_base_claim,
        admin_writes_clear_the_org_cache,
        viewset_writes_clear_the_host_cache,
        admin_org_edit_refuses_another_tenants_routing,
        admin_org_create_refuses_a_taken_host,
        admin_host_create_refuses_a_base_host,
        admin_org_edit_keeps_and_normalizes_its_own_routing,
        admin_and_cli_racing_for_a_prefix_one_wins,
        unrelated_tenants_claim_at_once,
        admin_org_edit_keeps_a_legacy_console_prefix,
        console_edit_keeps_a_legacy_console_prefix,
        a_half_made_tenant_is_not_activated,
        a_finished_tenant_is_activated,
        a_live_tenant_comes_back_after_the_admin_switched_it_off,
    ],
}
