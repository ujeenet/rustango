//! `DynRouter` with both resolvers, schema-mode tenants and aliases.

use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use axum::Router;
use tower::ServiceExt as _;

use super::*;
use crate::sql::query_counter::QueryCounter;
use crate::sql::{raw_execute_pool, Pool};
use crate::testkit::matrix::{drop_table, live_lock, Backend};

const BACKENDS: [Backend; 3] = [Backend::Postgres, Backend::MySql, Backend::Sqlite];

async fn exec(pool: &Pool, sql: &str) {
    raw_execute_pool(sql, Vec::new(), pool)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// `CREATE TABLE` with `pool`'s quoting: `defs` are `name type` pairs.
async fn create(pool: &Pool, table: &str, defs: &[(&str, &str)]) {
    drop_table(pool, table).await;
    let d = pool.dialect();
    let cols: Vec<String> = defs
        .iter()
        .map(|(n, t)| format!("{} {t}", d.quote_ident(n)))
        .collect();
    exec(pool, &format!("CREATE TABLE {} ({})", d.quote_ident(table), cols.join(", "))).await;
}

async fn send(app: &Router, uri: &str) -> (StatusCode, Vec<u8>) {
    let req = Request::get(uri).body(Body::empty()).unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let body = to_bytes(res.into_body(), 1 << 20).await.unwrap().to_vec();
    (status, body)
}

fn rows(body: &[u8]) -> Vec<serde_json::Value> {
    let v: serde_json::Value = serde_json::from_slice(body).unwrap();
    v["results"].as_array().cloned().unwrap_or_default()
}

fn public(v: DynView) -> Result<DynView, DynModelError> {
    Ok(v.read_only().public_reads())
}

/// Refused, invalid, unlisted and missing tables answer the 404 of an
/// unmatched path, byte for byte, without SQL; reads need codenames.
#[tokio::test]
async fn refused_and_unknown_tables_are_one_plain_404() {
    let _g = live_lock().lock().await;
    for b in BACKENDS {
        let Some(pool) = b.pool().await else {
            b.skip_arm("refused_and_unknown_tables_are_one_plain_404");
            continue;
        };
        create(&pool, "dyn_r", &[("id", "INTEGER PRIMARY KEY"), ("n", "INTEGER NULL")]).await;
        create(&pool, "dyn_unlisted", &[("id", "INTEGER PRIMARY KEY")]).await;
        let tables = DynTables::allow(&[("dyn_r", &["id", "n"]), ("dyn_missing", &["id"])]).unwrap();
        let app = DynRouter::new(tables).router("/api", pool.clone());
        let unmatched = send(&app, "/nowhere/at/all").await;
        assert_eq!(unmatched.0, StatusCode::NOT_FOUND);
        for uri in [
            "/api/rustango_users",
            "/api/RUSTANGO_USERS",
            "/api/a__b",
            "/api/dyn_unlisted",
            "/api/dyn_unlisted/1",
            "/api/dyn_missing",
        ] {
            let (got, n) = QueryCounter::scope(async {
                let r = send(&app, uri).await;
                (r, QueryCounter::current())
            })
            .await;
            assert_eq!(got, unmatched, "{b:?} {uri}");
            if uri != "/api/dyn_missing" {
                assert_eq!(n, 0, "{b:?} {uri}: no SQL for a refused name");
            }
        }
        let (status, _) = send(&app, "/api/dyn_r").await;
        assert!(
            status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN,
            "{b:?}: anonymous read must be refused by default, got {status}"
        );
        let open = DynTables::allow(&[("dyn_r", &["id", "n"])]).unwrap().view(public);
        let app = DynRouter::new(open).router("/api", pool.clone());
        let (status, body) = send(&app, "/api/dyn_r").await;
        assert_eq!(status, StatusCode::OK, "{b:?}: {}", String::from_utf8_lossy(&body));
        for t in ["dyn_r", "dyn_unlisted"] {
            drop_table(&pool, t).await;
        }
    }
}

/// A listed table serves its listed columns only; `invalidate` makes an
/// `all_columns` table pick up a new column; `%` searches literally.
#[tokio::test]
async fn listed_columns_and_invalidate() {
    let _g = live_lock().lock().await;
    for b in BACKENDS {
        let Some(pool) = b.pool().await else {
            b.skip_arm("listed_columns_and_invalidate");
            continue;
        };
        create(
            &pool,
            "dyn_l",
            &[("id", "INTEGER PRIMARY KEY"), ("title", "VARCHAR(40) NULL"), ("ssn", "VARCHAR(20) NULL")],
        )
        .await;
        let d = pool.dialect();
        for (i, t) in [(1, "50% off"), (2, "500 off")] {
            exec(
                &pool,
                &format!(
                    "INSERT INTO {} ({}, {}, {}) VALUES ({i}, '{t}', 'x')",
                    d.quote_ident("dyn_l"),
                    d.quote_ident("id"),
                    d.quote_ident("title"),
                    d.quote_ident("ssn")
                ),
            )
            .await;
        }
        fn view(v: DynView) -> Result<DynView, DynModelError> {
            v.search_fields(&["title"]).map(|v| v.read_only().public_reads())
        }
        let listed = DynTables::allow(&[("dyn_l", &["id", "title"])]).unwrap().view(view);
        let app = DynRouter::new(listed).router("/api", pool.clone());
        let (_, body) = send(&app, "/api/dyn_l?search=50%25").await;
        let got = rows(&body);
        assert_eq!(got.len(), 1, "{b:?}: % is literal: {got:?}");
        assert!(got[0].get("ssn").is_none(), "{b:?}: unlisted column served");

        let all = DynTables::allow(&[]).unwrap().all_columns(&["dyn_l"]).unwrap().view(public);
        let router = DynRouter::new(all);
        let app = router.router("/api", pool.clone());
        let (_, body) = send(&app, "/api/dyn_l").await;
        assert!(rows(&body)[0].get("extra").is_none());
        exec(
            &pool,
            &format!("ALTER TABLE {} ADD {} INTEGER NULL", d.quote_ident("dyn_l"), d.quote_ident("extra")),
        )
        .await;
        let (_, body) = send(&app, "/api/dyn_l").await;
        assert!(rows(&body)[0].get("extra").is_none(), "{b:?}: cached until invalidated");
        router.invalidate(&pool, "dyn_l");
        let (_, body) = send(&app, "/api/dyn_l").await;
        assert!(rows(&body)[0].get("extra").is_some(), "{b:?}: invalidate re-reads");
        drop_table(&pool, "dyn_l").await;
    }
}

#[allow(dead_code)]
#[derive(crate::Model, Debug, Clone)]
#[rustango(table = "dyn_spec_rows")]
pub struct SpecRow {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_length = 63)]
    pub name: String,
    pub spec: String,
    pub version: i64,
}

impl DynSpecSource for SpecRow {}

/// Specs need the prefix, a matching table and a live check; a new spec
/// version remounts with the new column; a bad spec is an opaque 500.
#[tokio::test]
async fn specs_need_the_prefix_and_follow_the_version() {
    let _g = live_lock().lock().await;
    for b in BACKENDS {
        let Some(pool) = b.pool().await else {
            b.skip_arm("specs_need_the_prefix_and_follow_the_version");
            continue;
        };
        let d = pool.dialect();
        create(
            &pool,
            "dyn_spec_rows",
            &[("id", "INTEGER PRIMARY KEY"), ("name", "VARCHAR(63) NOT NULL"), ("spec", "TEXT NOT NULL"), ("version", "BIGINT NOT NULL")],
        )
        .await;
        create(&pool, "ud_notes", &[("id", "BIGINT PRIMARY KEY"), ("a", "BIGINT NULL"), ("b", "BIGINT NULL")]).await;
        create(&pool, "plain", &[("id", "BIGINT PRIMARY KEY")]).await;
        exec(&pool, &format!("INSERT INTO {} VALUES (1, 2, 3)", d.quote_ident("ud_notes"))).await;
        let put = |id: i64, name: &str, cols: serde_json::Value, version: i64| {
            let spec = serde_json::json!({"table": name, "columns": cols}).to_string();
            let pool = pool.clone();
            let name = name.to_owned();
            async move {
                let d = pool.dialect();
                let t = d.quote_ident("dyn_spec_rows");
                exec(&pool, &format!("DELETE FROM {t} WHERE {} = {id}", d.quote_ident("id"))).await;
                raw_execute_pool(
                    &format!("INSERT INTO {t} VALUES ({id}, {}, {}, {version})", d.placeholder(1), d.placeholder(2)),
                    vec![name.into(), spec.into()],
                    &pool,
                )
                .await
                .unwrap();
            }
        };
        let id_col = serde_json::json!({"name": "id", "ty": "i64", "nullable": false, "primary_key": true});
        let col = |n: &str| serde_json::json!({"name": n, "ty": "i64", "nullable": true, "primary_key": false});
        put(1, "ud_notes", serde_json::json!([id_col, col("a")]), 1).await;
        put(2, "plain", serde_json::json!([id_col]), 1).await;
        put(3, "ud_bad", serde_json::json!([id_col, col("zz")]), 1).await;
        create(&pool, "ud_bad", &[("id", "BIGINT PRIMARY KEY")]).await;
        let specs = DynSpecs::new::<SpecRow>("ud_").unwrap().view(public);
        let app = DynRouter::new(specs).router("/api", pool.clone());
        let (status, body) = send(&app, "/api/ud_notes").await;
        assert_eq!(status, StatusCode::OK, "{b:?}: {}", String::from_utf8_lossy(&body));
        let row = &rows(&body)[0];
        assert!(row.get("a").is_some() && row.get("b").is_none(), "{b:?}: {row}");
        let unmatched = send(&app, "/nowhere").await;
        assert_eq!(send(&app, "/api/plain").await, unmatched, "{b:?}: no prefix");
        let (status, body) = send(&app, "/api/ud_bad").await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{b:?}");
        assert!(!String::from_utf8_lossy(&body).contains("zz"), "{b:?}: detail leaked");
        put(1, "ud_notes", serde_json::json!([id_col, col("a"), col("b")]), 2).await;
        let (_, body) = send(&app, "/api/ud_notes").await;
        assert!(rows(&body)[0].get("b").is_some(), "{b:?}: version 2 serves b");
        for t in ["dyn_spec_rows", "ud_notes", "plain", "ud_bad"] {
            drop_table(&pool, t).await;
        }
    }
}

/// Spec JSON: no schema key, no unknown key.
#[test]
fn spec_json_has_no_schema_key() {
    let bad = r#"{"table": "ud_x", "schema": "public", "columns": []}"#;
    assert!(serde_json::from_str::<DynModelSpec>(bad).is_err());
}

/// The same table name on two pools of a pair: each router serves its own
/// pool's columns, and a view never mounts on another pool.
#[tokio::test]
async fn one_router_per_pool_never_crosses() {
    let _g = live_lock().lock().await;
    for p in super::fixture::pairs("one_router_per_pool_never_crosses").await {
        for (pool, col) in [(&p.ddl[0], "only_a"), (&p.ddl[1], "only_b")] {
            create(pool, "dyn_x", &[("id", "INTEGER PRIMARY KEY"), (col, "INTEGER NULL")]).await;
        }
        let tables = DynTables::allow(&[]).unwrap().all_columns(&["dyn_x"]).unwrap().view(public);
        let router = DynRouter::new(tables);
        for (pool, col, other) in [(&p.a, "only_a", "only_b"), (&p.b, "only_b", "only_a")] {
            exec(
                pool,
                &format!("INSERT INTO {} VALUES (1, 1)", pool.dialect().quote_ident("dyn_x")),
            )
            .await;
            let app = router.router("/api", pool.clone());
            let (status, body) = send(&app, "/api/dyn_x").await;
            assert_eq!(status, StatusCode::OK, "{}", p.label);
            let row = &rows(&body)[0];
            assert!(row.get(col).is_some() && row.get(other).is_none(), "{}: {row}", p.label);
        }
        assert_eq!(router.cached(), 2, "{}", p.label);
        for pool in &p.ddl {
            drop_table(pool, "dyn_x").await;
        }
    }
}

/// Schema mode: a table only in `public` is not the tenant's, and every
/// statement names the tenant schema, so a dropped table never falls
/// through to `public`.
#[cfg(all(feature = "tenancy", feature = "postgres"))]
#[tokio::test]
async fn schema_mode_always_names_the_tenant_schema() {
    use crate::sql::Dialect as _;
    use crate::testkit::two_tenants::{Side, TwoTenants};
    let _g = live_lock().lock().await;
    for roles in [true, false] {
        let tt = if roles {
            TwoTenants::<sqlx::Postgres>::schema("schema_mode_always_names").await
        } else {
            TwoTenants::<sqlx::Postgres>::schema_without_roles("schema_mode_always_names").await
        };
        let Some(tt) = tt.unwrap() else {
            Backend::Postgres.skip_arm("schema_mode_always_names_the_tenant_schema");
            return;
        };
        let reg = tt.registry();
        let pool = tt.pool(Side::A).await.unwrap();
        let schema = tt.schema_name(Side::A).to_owned();
        exec(&reg, r#"CREATE TABLE public."dyn_pub" ("id" INTEGER PRIMARY KEY)"#).await;
        let res = DynModel::reflect(&DynIdent::new("dyn_pub").unwrap(), &pool).await;
        assert!(matches!(res, Err(DynModelError::NotFound { .. })), "roles {roles}: {res:?}");

        exec(&reg, &format!(r#"CREATE TABLE "{schema}"."dyn_s" ("id" INTEGER PRIMARY KEY)"#)).await;
        let m = DynModel::reflect(&DynIdent::new("dyn_s").unwrap(), &pool).await.unwrap();
        let q = m.objects().compile().unwrap();
        let sql = crate::sql::schema_alias::in_tenant_schema(Some(schema.as_str().into()), async {
            crate::sql::Postgres.compile_select(&q).unwrap().sql
        })
        .await;
        assert!(sql.contains(&format!(r#""{schema}"."dyn_s""#)), "{sql}");
        assert!(crate::sql::Postgres.compile_select(&q).is_err(), "bare outside a tenant scope");

        exec(&reg, &format!(r#"DROP TABLE "{schema}"."dyn_s""#)).await;
        exec(&reg, r#"CREATE TABLE public."dyn_s" ("id" INTEGER PRIMARY KEY)"#).await;
        exec(&reg, r#"INSERT INTO public."dyn_s" VALUES (1)"#).await;
        let fell = m.objects().fetch(&pool).await;
        assert!(fell.is_err(), "roles {roles}: read public's rows: {fell:?}");
        for t in ["dyn_pub", "dyn_s"] {
            exec(&reg, &format!(r#"DROP TABLE IF EXISTS public."{t}""#)).await;
        }
    }
}

/// Aliases on SQLite fail before any SQL.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_aliases_are_refused_without_sql() {
    let pool = Backend::Sqlite.pool().await.unwrap();
    let opts = ReflectOptions::default().in_schema("dw");
    let (res, n) = QueryCounter::scope(async {
        let r = DynModel::reflect_with(&DynIdent::new("facts").unwrap(), opts, &pool).await;
        (r, QueryCounter::current())
    })
    .await;
    assert!(
        matches!(res, Err(DynModelError::SchemaAlias(crate::sql::SchemaAliasError::Unsupported { .. }))),
        "{res:?}"
    );
    assert_eq!(n, 0);
}

/// Every bad name a view builder takes is an `Err`, never a panic.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn bad_view_config_is_an_error_not_a_panic() {
    let pool = Backend::Sqlite.pool().await.unwrap();
    create(
        &pool,
        "dyn_cfg",
        &[("id", "INTEGER PRIMARY KEY"), ("data", "JSON NULL"), ("n", "INTEGER NULL"), ("password_hash", "TEXT NULL")],
    )
    .await;
    let m = DynModel::reflect(&DynIdent::new("dyn_cfg").unwrap(), &pool).await.unwrap();
    let v = || DynView::new(&m, &["id"]).unwrap();
    let cases: Vec<(&str, Box<dyn Fn() -> Result<DynView, DynModelError>>)> = vec![
        ("unknown field", Box::new(|| DynView::new(&m, &["nope"]))),
        ("credential field", Box::new(|| DynView::new(&m, &["password_hash"]))),
        ("unknown filter", Box::new(move || v().filter_fields(&["nope"]))),
        ("json filter", Box::new(move || v().filter_fields(&["data"]))),
        ("credential filter", Box::new(move || v().filter_fields(&["password_hash"]))),
        ("non-text search", Box::new(move || v().search_fields(&["n"]))),
        ("unknown ordering", Box::new(move || v().ordering_fields(&["nope"]))),
        ("bad json path", Box::new(move || v().filter_json_paths(&[("n__a", crate::core::JsonAs::Text)]))),
        ("viewset", Box::new(|| m.viewset(&["nope"]).map(|_| v()))),
    ];
    for (what, case) in cases {
        let got = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| case()));
        assert!(matches!(got, Ok(Err(_))), "{what}: {:?}", got.map(|r| r.map(|_| ())));
    }
}

/// A superuser's request with `method` and a JSON body.
#[cfg(feature = "tenancy")]
async fn call(
    app: &Router,
    method: &str,
    uri: &str,
    body: Option<serde_json::Value>,
) -> (StatusCode, serde_json::Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
        .unwrap();
    let mut req = req;
    req.extensions_mut().insert(
        crate::auth::AuthenticatedUser::new(crate::auth::UserId::new(1), "root").superuser(true),
    );
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = to_bytes(res.into_body(), 1 << 20).await.unwrap();
    let text = || serde_json::Value::String(String::from_utf8_lossy(&bytes).into_owned());
    (status, serde_json::from_slice(&bytes).unwrap_or_else(|_| text()))
}

/// The view cache holds no pool: once the app and the caller drop theirs,
/// the pool is gone even while the router keeps its views.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn the_view_cache_does_not_keep_a_pool_open() {
    let pool = crate::testkit::matrix::sqlite_file_pool().await;
    create(&pool, "dyn_ev", &[("id", "INTEGER PRIMARY KEY")]).await;
    let tables = DynTables::allow(&[]).unwrap().all_columns(&["dyn_ev"]).unwrap().view(public);
    let router = DynRouter::new(tables);
    let app = router.router("/api", pool.clone());
    assert_eq!(send(&app, "/api/dyn_ev").await.0, StatusCode::OK);
    assert_eq!(router.cached(), 1);
    let weak = crate::sql::PoolRef::of(&pool);
    drop(app);
    drop(pool);
    assert!(weak.is_closed(), "the view cache kept a dropped pool open");
}

/// Resolves only after the test lets it, so an `invalidate` can land mid-resolve.
struct Held {
    inner: DynTables,
    entered: std::sync::Arc<tokio::sync::Notify>,
    go: std::sync::Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl DynResolve for Held {
    async fn resolve(
        &self,
        name: &str,
        req: &axum::http::request::Parts,
        pool: &Pool,
        cached: Option<&DynView>,
    ) -> Result<Option<DynView>, DynModelError> {
        self.entered.notify_one();
        self.go.notified().await;
        self.inner.resolve(name, req, pool, cached).await
    }
}

/// A view resolved across an `invalidate` serves that request but is not kept.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_resolve_that_raced_invalidate_is_not_cached() {
    let pool = crate::testkit::matrix::sqlite_file_pool().await;
    create(&pool, "dyn_rc", &[("id", "INTEGER PRIMARY KEY")]).await;
    let (entered, go) = (std::sync::Arc::default(), std::sync::Arc::default());
    let held = Held {
        inner: DynTables::allow(&[]).unwrap().all_columns(&["dyn_rc"]).unwrap().view(public),
        entered: std::sync::Arc::clone(&entered),
        go: std::sync::Arc::clone(&go),
    };
    let router = DynRouter::new(held);
    let app = router.router("/api", pool.clone());
    let req = tokio::spawn(async move { send(&app, "/api/dyn_rc").await.0 });
    entered.notified().await;
    router.invalidate(&pool, "dyn_rc");
    go.notify_one();
    assert_eq!(req.await.unwrap(), StatusCode::OK);
    assert_eq!(router.cached(), 0, "a view read before the invalidate was cached");
}

/// `dyn_w` with every column, soft-deleted by `gone_at`, writable by anyone.
#[cfg(feature = "tenancy")]
struct Soft;

#[cfg(feature = "tenancy")]
#[async_trait::async_trait]
impl DynResolve for Soft {
    async fn resolve(
        &self,
        name: &str,
        _req: &axum::http::request::Parts,
        pool: &Pool,
        cached: Option<&DynView>,
    ) -> Result<Option<DynView>, DynModelError> {
        if name != "dyn_w" {
            return Ok(None);
        }
        if let Some(v) = cached {
            return Ok(Some(v.clone()));
        }
        let opts = ReflectOptions::default().soft_delete("gone_at");
        let m = DynModel::reflect_with(&DynIdent::new(name)?, opts, pool).await?;
        let cols: Vec<&str> = m.columns().map(|f| f.name).collect();
        DynView::new(&m, &cols).map(Some)
    }
}

#[cfg(feature = "tenancy")]
/// REST writes through the router on every backend: unknown keys are a
/// 400, soft-deleted rows leave the list, a non-JSON body is a 415, and a
/// moved column drops the cached view.
#[tokio::test]
async fn http_writes_soft_delete_and_a_moved_column() {
    let _g = live_lock().lock().await;
    for b in BACKENDS {
        let Some(pool) = b.pool().await else {
            b.skip_arm("http_writes_soft_delete_and_a_moved_column");
            continue;
        };
        let d = pool.dialect();
        let ts = match d.kind() {
            crate::sql::DialectKind::Postgres => "TIMESTAMPTZ NULL",
            crate::sql::DialectKind::Mysql => "DATETIME(6) NULL",
            crate::sql::DialectKind::Sqlite => "DATETIME NULL",
        };
        create(
            &pool,
            "dyn_w",
            &[("id", "BIGINT PRIMARY KEY"), ("title", "VARCHAR(40) NULL"), ("gone_at", ts)],
        )
        .await;
        let router = DynRouter::new(Soft);
        let app = router.router("/api", pool.clone());
        let (s, body) = call(&app, "POST", "/api/dyn_w", Some(serde_json::json!({"id": 1, "title": "a"}))).await;
        assert_eq!(s, StatusCode::CREATED, "{b:?}: {body}");
        let (s, _) = call(&app, "POST", "/api/dyn_w", Some(serde_json::json!({"id": 2, "nope": 1}))).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{b:?}: an unknown key is refused");
        let (s, body) = call(&app, "PUT", "/api/dyn_w/1", Some(serde_json::json!({"id": 1, "title": "b"}))).await;
        assert_eq!(s, StatusCode::OK, "{b:?}: {body}");
        let (s, body) = call(&app, "PATCH", "/api/dyn_w/1", Some(serde_json::json!({"title": "c"}))).await;
        assert_eq!((s, body["title"].clone()), (StatusCode::OK, "c".into()), "{b:?}: {body}");
        let mut req = Request::post("/api/dyn_w").header("content-type", "text/plain").body(Body::from("x")).unwrap();
        req.extensions_mut().insert(
            crate::auth::AuthenticatedUser::new(crate::auth::UserId::new(1), "root").superuser(true),
        );
        let s = app.clone().oneshot(req).await.unwrap().status();
        assert_eq!(s, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{b:?}");
        let (s, _) = call(&app, "DELETE", "/api/dyn_w/1", None).await;
        assert_eq!(s, StatusCode::NO_CONTENT, "{b:?}");
        let (_, body) = call(&app, "GET", "/api/dyn_w", None).await;
        assert!(rows(body.to_string().as_bytes()).is_empty(), "{b:?}: a soft-deleted row is listed: {body}");
        assert_eq!(router.cached(), 1);
        if d.kind() == crate::sql::DialectKind::Sqlite {
            // SQLite reads a missing double-quoted column as a string literal:
            // a changed type, which no longer decodes, moves the table instead.
            create(&pool, "dyn_w", &[("id", "BIGINT PRIMARY KEY"), ("title", "INTEGER NULL"), ("gone_at", ts)]).await;
            exec(&pool, "INSERT INTO \"dyn_w\" (\"id\", \"title\") VALUES (5, 7)").await;
        } else {
            exec(&pool, &format!("ALTER TABLE {} DROP COLUMN {}", d.quote_ident("dyn_w"), d.quote_ident("title"))).await;
        }
        let (s, _) = call(&app, "GET", "/api/dyn_w", None).await;
        assert!(s.is_server_error() || s.is_client_error(), "{b:?}: {s}");
        assert_eq!(router.cached(), 0, "{b:?}: a moved column keeps its view");
        let (s, _) = call(&app, "GET", "/api/dyn_w", None).await;
        assert_eq!(s, StatusCode::OK, "{b:?}: the next request re-reads the table");
        drop_table(&pool, "dyn_w").await;
    }
}

// The fixture macro's arms import `super::*` for scenarios that need it.
#[cfg(feature = "tenancy")]
#[allow(unused_imports)]
mod tenants {
use super::*;

/// Behind `tenant_router` a signed-in user of the request's tenant is
/// served under its codenames; a credential bound to the other tenant is refused.
async fn tenant_router_checks_the_callers_tenant<DB: crate::tenancy::TenantDb>(
    tt: &crate::testkit::two_tenants::TwoTenants<DB>,
) {
    use crate::auth::permissions::{set_user_perm, Grantor};
    use crate::core::tenant::TenantSlug;
    use crate::tenancy::{session::SessionSecret, ChainResolver, HeaderResolver};
    use crate::testkit::two_tenants::Side;
    let mut users = Vec::new();
    for side in [Side::A, Side::B] {
        let ddl = tt.pools().ddl_pool(tt.org(side)).await.unwrap();
        create(&ddl, "dyn_tt", &[("id", "BIGINT PRIMARY KEY"), ("n", "BIGINT NULL")]).await;
        let pool = tt.pool(side).await.unwrap();
        exec(&pool, &format!("INSERT INTO {} VALUES (1, 1)", pool.dialect().quote_ident("dyn_tt"))).await;
        let u = tt.seed_users(side, &["dyn-owner"], "a-long-test-password").await.unwrap().remove(0);
        let id = *u.id.get().unwrap();
        set_user_perm(Grantor::System, crate::auth::UserId::new(id), "dyn_tt.view", true, &pool)
            .await
            .unwrap();
        users.push((side, id));
    }
    let ctx = std::sync::Arc::new(crate::tenancy::extractors::TenantContext::new(
        std::sync::Arc::clone(tt.pools()),
        ChainResolver::new().push(HeaderResolver::default()),
        SessionSecret::from_bytes(vec![3; 32]),
        SessionSecret::from_bytes(vec![4; 32]),
    ));
    let tables = DynTables::allow(&[("dyn_tt", &["id", "n"])]).unwrap();
    let app = DynRouter::new(tables).tenant_router("/api").layer(axum::Extension(ctx));
    let get = |host: Side, bound: Side, id: i64| {
        let app = app.clone();
        let (host, bound) = (tt.org(host).clone(), tt.org(bound).clone());
        async move {
            let mut req = Request::get("/api/dyn_tt").header("x-org", &host.slug).body(Body::empty()).unwrap();
            req.extensions_mut()
                .insert(crate::auth::AuthenticatedUser::new(crate::auth::UserId::new(id), "dyn-owner".to_owned()));
            req.extensions_mut().insert(TenantSlug::of(&bound).expect("saved org"));
            app.oneshot(req).await.unwrap().status()
        }
    };
    for (side, id) in &users {
        assert_eq!(get(*side, *side, *id).await, StatusCode::OK, "{side:?}'s own user");
        assert_eq!(get(*side, side.other(), *id).await, StatusCode::FORBIDDEN, "{side:?} with the other tenant's token");
    }
    for side in [Side::A, Side::B] {
        drop_table(&tt.pools().ddl_pool(tt.org(side)).await.unwrap(), "dyn_tt").await;
    }
}

crate::two_tenants_test! {
    scenarios: [tenant_router_checks_the_callers_tenant],
}
}
