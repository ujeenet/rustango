//! `DynRouter` with both resolvers, schema-mode tenants and aliases.

use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use axum::Router;
use tower::ServiceExt as _;

use super::*;
use rustango::sql::query_counter::QueryCounter;
use rustango::sql::{raw_execute_pool, Pool};
use rustango::testkit::matrix::{drop_table, live_lock, Backend};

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
    exec(
        pool,
        &format!(
            "CREATE TABLE {} ({})",
            d.quote_ident(table),
            cols.join(", ")
        ),
    )
    .await;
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

/// A router whose resolver runs for anonymous callers, for `public` views.
fn open_router(resolver: impl DynResolve) -> DynRouter {
    DynRouter::new(resolver).access(DynAccess::Public)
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
        create(
            &pool,
            "dyn_r",
            &[("id", "INTEGER PRIMARY KEY"), ("n", "INTEGER NULL")],
        )
        .await;
        create(&pool, "dyn_unlisted", &[("id", "INTEGER PRIMARY KEY")]).await;
        let tables =
            DynTables::allow(&[("dyn_r", &["id", "n"]), ("dyn_missing", &["id"])]).unwrap();
        let app = open_router(tables).router("/api", pool.clone());
        let unmatched = send(&app, "/nowhere/at/all").await;
        assert_eq!(unmatched.0, StatusCode::NOT_FOUND);
        for uri in [
            "/api/rustango_users",
            "/api/RUSTANGO_USERS",
            "/api/a%60b",
            "/api/dyn_7__deal",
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
        let open = DynTables::allow(&[("dyn_r", &["id", "n"])])
            .unwrap()
            .view(public);
        let app = open_router(open).router("/api", pool.clone());
        let (status, body) = send(&app, "/api/dyn_r").await;
        assert_eq!(
            status,
            StatusCode::OK,
            "{b:?}: {}",
            String::from_utf8_lossy(&body)
        );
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
            &[
                ("id", "INTEGER PRIMARY KEY"),
                ("title", "VARCHAR(40) NULL"),
                ("ssn", "VARCHAR(20) NULL"),
            ],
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
            v.search_fields(&["title"])
                .map(|v| v.read_only().public_reads())
        }
        let listed = DynTables::allow(&[("dyn_l", &["id", "title"])])
            .unwrap()
            .view(view);
        let app = open_router(listed).router("/api", pool.clone());
        let (_, body) = send(&app, "/api/dyn_l?search=50%25").await;
        let got = rows(&body);
        assert_eq!(got.len(), 1, "{b:?}: % is literal: {got:?}");
        assert!(got[0].get("ssn").is_none(), "{b:?}: unlisted column served");

        let all = DynTables::allow(&[])
            .unwrap()
            .all_columns(&["dyn_l"])
            .unwrap()
            .view(public);
        let router = open_router(all);
        let app = router.router("/api", pool.clone());
        let (_, body) = send(&app, "/api/dyn_l").await;
        assert!(rows(&body)[0].get("extra").is_none());
        exec(
            &pool,
            &format!(
                "ALTER TABLE {} ADD {} INTEGER NULL",
                d.quote_ident("dyn_l"),
                d.quote_ident("extra")
            ),
        )
        .await;
        let (_, body) = send(&app, "/api/dyn_l").await;
        assert!(
            rows(&body)[0].get("extra").is_none(),
            "{b:?}: cached until invalidated"
        );
        router.invalidate(&pool, "dyn_l");
        let (_, body) = send(&app, "/api/dyn_l").await;
        assert!(
            rows(&body)[0].get("extra").is_some(),
            "{b:?}: invalidate re-reads"
        );
        drop_table(&pool, "dyn_l").await;
    }
}

#[allow(dead_code)]
#[derive(rustango::Model, Debug, Clone)]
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
            &[
                ("id", "INTEGER PRIMARY KEY"),
                ("name", "VARCHAR(63) NOT NULL"),
                ("spec", "TEXT NOT NULL"),
                ("version", "BIGINT NOT NULL"),
            ],
        )
        .await;
        create(
            &pool,
            "ud_notes",
            &[
                ("id", "BIGINT PRIMARY KEY"),
                ("a", "BIGINT NULL"),
                ("b", "BIGINT NULL"),
            ],
        )
        .await;
        create(&pool, "plain", &[("id", "BIGINT PRIMARY KEY")]).await;
        exec(
            &pool,
            &format!("INSERT INTO {} VALUES (1, 2, 3)", d.quote_ident("ud_notes")),
        )
        .await;
        let put = |id: i64, name: &str, cols: serde_json::Value, version: i64| {
            let spec = serde_json::json!({"table": name, "columns": cols}).to_string();
            let pool = pool.clone();
            let name = name.to_owned();
            async move {
                let d = pool.dialect();
                let t = d.quote_ident("dyn_spec_rows");
                exec(
                    &pool,
                    &format!("DELETE FROM {t} WHERE {} = {id}", d.quote_ident("id")),
                )
                .await;
                raw_execute_pool(
                    &format!(
                        "INSERT INTO {t} VALUES ({id}, {}, {}, {version})",
                        d.placeholder(1),
                        d.placeholder(2)
                    ),
                    vec![name.into(), spec.into()],
                    &pool,
                )
                .await
                .unwrap();
            }
        };
        let id_col =
            serde_json::json!({"name": "id", "ty": "i64", "nullable": false, "primary_key": true});
        let col = |n: &str| serde_json::json!({"name": n, "ty": "i64", "nullable": true, "primary_key": false});
        put(1, "ud_notes", serde_json::json!([id_col, col("a")]), 1).await;
        put(2, "plain", serde_json::json!([id_col]), 1).await;
        put(3, "ud_bad", serde_json::json!([id_col, col("zz")]), 1).await;
        create(&pool, "ud_bad", &[("id", "BIGINT PRIMARY KEY")]).await;
        let specs = DynSpecs::new::<SpecRow>("ud_").unwrap().view(public);
        let app = open_router(specs).router("/api", pool.clone());
        let (status, body) = send(&app, "/api/ud_notes").await;
        assert_eq!(
            status,
            StatusCode::OK,
            "{b:?}: {}",
            String::from_utf8_lossy(&body)
        );
        let row = &rows(&body)[0];
        assert!(
            row.get("a").is_some() && row.get("b").is_none(),
            "{b:?}: {row}"
        );
        let unmatched = send(&app, "/nowhere").await;
        assert_eq!(
            send(&app, "/api/plain").await,
            unmatched,
            "{b:?}: no prefix"
        );
        let (status, body) = send(&app, "/api/ud_bad").await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{b:?}");
        assert!(
            !String::from_utf8_lossy(&body).contains("zz"),
            "{b:?}: detail leaked"
        );
        put(
            1,
            "ud_notes",
            serde_json::json!([id_col, col("a"), col("b")]),
            2,
        )
        .await;
        let (_, body) = send(&app, "/api/ud_notes").await;
        assert!(
            rows(&body)[0].get("b").is_some(),
            "{b:?}: version 2 serves b"
        );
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
            create(
                pool,
                "dyn_x",
                &[("id", "INTEGER PRIMARY KEY"), (col, "INTEGER NULL")],
            )
            .await;
        }
        let tables = DynTables::allow(&[])
            .unwrap()
            .all_columns(&["dyn_x"])
            .unwrap()
            .view(public);
        let router = open_router(tables);
        for (pool, col, other) in [(&p.a, "only_a", "only_b"), (&p.b, "only_b", "only_a")] {
            exec(
                pool,
                &format!(
                    "INSERT INTO {} VALUES (1, 1)",
                    pool.dialect().quote_ident("dyn_x")
                ),
            )
            .await;
            let app = router.router("/api", pool.clone());
            let (status, body) = send(&app, "/api/dyn_x").await;
            assert_eq!(status, StatusCode::OK, "{}", p.label);
            let row = &rows(&body)[0];
            assert!(
                row.get(col).is_some() && row.get(other).is_none(),
                "{}: {row}",
                p.label
            );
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
    use rustango::sql::Dialect as _;
    use rustango::testkit::two_tenants::{Side, TwoTenants};
    let _g = live_lock().lock().await;
    for roles in [true, false] {
        let tt = if roles {
            TwoTenants::<rustango::sql::sqlx::Postgres>::schema("schema_mode_always_names").await
        } else {
            TwoTenants::<rustango::sql::sqlx::Postgres>::schema_without_roles(
                "schema_mode_always_names",
            )
            .await
        };
        let Some(tt) = tt.unwrap() else {
            Backend::Postgres.skip_arm("schema_mode_always_names_the_tenant_schema");
            return;
        };
        let reg = tt.registry();
        let pool = tt.pool(Side::A).await.unwrap();
        let schema = tt.schema_name(Side::A).to_owned();
        exec(
            &reg,
            r#"CREATE TABLE public."dyn_pub" ("id" INTEGER PRIMARY KEY)"#,
        )
        .await;
        let res = DynModel::reflect(&DynIdent::new("dyn_pub").unwrap(), &pool).await;
        assert!(
            matches!(res, Err(DynModelError::NotFound { .. })),
            "roles {roles}: {res:?}"
        );

        exec(
            &reg,
            &format!(r#"CREATE TABLE "{schema}"."dyn_s" ("id" INTEGER PRIMARY KEY)"#),
        )
        .await;
        let m = DynModel::reflect(&DynIdent::new("dyn_s").unwrap(), &pool)
            .await
            .unwrap();
        let q = m.objects().compile().unwrap();
        assert!(
            rustango::sql::Postgres.compile_select(&q).is_err(),
            "bare outside a tenant scope"
        );

        exec(&reg, &format!(r#"DROP TABLE "{schema}"."dyn_s""#)).await;
        exec(
            &reg,
            r#"CREATE TABLE public."dyn_s" ("id" INTEGER PRIMARY KEY)"#,
        )
        .await;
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
        matches!(
            &res,
            Err(DynModelError::SchemaAlias(e))
                if matches!(**e, rustango::sql::SchemaAliasError::Unsupported { .. })
        ),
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
        &[
            ("id", "INTEGER PRIMARY KEY"),
            ("data", "JSON NULL"),
            ("n", "INTEGER NULL"),
            ("password_hash", "TEXT NULL"),
        ],
    )
    .await;
    let m = DynModel::reflect(&DynIdent::new("dyn_cfg").unwrap(), &pool)
        .await
        .unwrap();
    let v = || DynView::new(&m, &["id"]).unwrap();
    let cases: Vec<(&str, Box<dyn Fn() -> Result<DynView, DynModelError>>)> = vec![
        ("unknown field", Box::new(|| DynView::new(&m, &["nope"]))),
        (
            "credential field",
            Box::new(|| DynView::new(&m, &["password_hash"])),
        ),
        (
            "unknown filter",
            Box::new(move || v().filter_fields(&["nope"])),
        ),
        (
            "json filter",
            Box::new(move || v().filter_fields(&["data"])),
        ),
        (
            "credential filter",
            Box::new(move || v().filter_fields(&["password_hash"])),
        ),
        (
            "non-text search",
            Box::new(move || v().search_fields(&["n"])),
        ),
        (
            "unknown ordering",
            Box::new(move || v().ordering_fields(&["nope"])),
        ),
        (
            "bad json path",
            Box::new(move || v().filter_json_paths(&[("n__a", rustango::core::JsonAs::Text)])),
        ),
        ("viewset", Box::new(|| m.viewset(&["nope"]).map(|_| v()))),
        (
            "unknown order",
            Box::new(move || v().customize(|t| t.ordering(&[("nope", true)]).page_size(5))),
        ),
        (
            "order by a credential",
            Box::new(move || v().customize(|t| t.ordering(&[("password_hash", false)]))),
        ),
        (
            "unknown cursor",
            Box::new(move || v().customize(|t| t.cursor_pagination("nope"))),
        ),
        (
            "nullable cursor",
            Box::new(|| DynView::new(&m, &["id", "n"])?.customize(|t| t.cursor_pagination("n"))),
        ),
        (
            "cursor without the key",
            Box::new(|| DynView::new(&m, &["n"])?.customize(|t| t.cursor_pagination("id"))),
        ),
    ];
    for (what, case) in cases {
        let got = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| case()));
        assert!(
            matches!(got, Ok(Err(_))),
            "{what}: {:?}",
            got.map(|r| r.map(|_| ()))
        );
    }
}

/// `customize` sets the page size, its cap, the order, the count and cursor
/// pages of one table, and leaves the codenames in place.
#[tokio::test]
async fn customize_sets_pages_and_order() {
    fn newest(v: DynView) -> Result<DynView, DynModelError> {
        public(v)?.customize(|t| {
            t.page_size(2)
                .max_page_size(3)
                .max_offset(3)
                .count(false)
                .ordering(&[("n", true)])
        })
    }
    fn cursor(v: DynView) -> Result<DynView, DynModelError> {
        public(v)?.customize(|t| t.cursor_pagination_desc("id").page_size(2))
    }
    fn closed(v: DynView) -> Result<DynView, DynModelError> {
        v.customize(|t| t.page_size(2))
    }
    let _g = live_lock().lock().await;
    for b in BACKENDS {
        let Some(pool) = b.pool().await else {
            b.skip_arm("customize_sets_pages_and_order");
            continue;
        };
        create(
            &pool,
            "dyn_pages",
            &[("id", "BIGINT PRIMARY KEY"), ("n", "BIGINT NULL")],
        )
        .await;
        let d = pool.dialect();
        for id in 1..=5 {
            let sql = format!(
                "INSERT INTO {} VALUES ({id}, {})",
                d.quote_ident("dyn_pages"),
                id * 10
            );
            exec(&pool, &sql).await;
        }
        let app = |hook: ViewHook| {
            let tables = DynTables::allow(&[("dyn_pages", &["id", "n"])]).unwrap();
            open_router(tables.view(hook)).router("/api", pool.clone())
        };
        let ids = |body: &[u8]| -> Vec<i64> {
            rows(body)
                .iter()
                .map(|r| r["id"].as_i64().unwrap())
                .collect()
        };

        let pages = app(newest);
        for (query, want) in [
            ("", vec![5, 4]),
            ("?page=2", vec![3, 2]),
            ("?page_size=50", vec![5, 4, 3]),
        ] {
            let (status, body) = send(&pages, &format!("/api/dyn_pages{query}")).await;
            assert_eq!(status, StatusCode::OK, "{b:?} {query}");
            assert_eq!(ids(&body), want, "{b:?} {query}");
            let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert!(v["count"].is_null(), "{b:?} {query}: {v}");
        }
        let (status, _) = send(&pages, "/api/dyn_pages?page=3").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{b:?}: past max_offset");

        let walk = app(cursor);
        let mut seen = Vec::new();
        let mut uri = "/api/dyn_pages".to_owned();
        for _ in 0..5 {
            let (status, body) = send(&walk, &uri).await;
            assert_eq!(status, StatusCode::OK, "{b:?} {uri}");
            seen.extend(ids(&body));
            let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let Some(next) = v["next"].as_str() else {
                break;
            };
            uri = format!("/api/dyn_pages?cursor={next}");
        }
        assert_eq!(seen, [5, 4, 3, 2, 1], "{b:?}");

        let (status, _) = send(&app(closed), "/api/dyn_pages").await;
        assert!(
            status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN,
            "{b:?}: customize dropped the codenames: {status}"
        );
        drop_table(&pool, "dyn_pages").await;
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
        rustango::auth::AuthenticatedUser::new(rustango::auth::UserId::new(1), "root")
            .superuser(true),
    );
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = to_bytes(res.into_body(), 1 << 20).await.unwrap();
    let text = || serde_json::Value::String(String::from_utf8_lossy(&bytes).into_owned());
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or_else(|_| text()),
    )
}

/// The view cache holds no pool: once the app and the caller drop theirs,
/// the pool is gone even while the router keeps its views.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn the_view_cache_does_not_keep_a_pool_open() {
    let pool = rustango::testkit::matrix::sqlite_file_pool().await;
    create(&pool, "dyn_ev", &[("id", "INTEGER PRIMARY KEY")]).await;
    let tables = DynTables::allow(&[])
        .unwrap()
        .all_columns(&["dyn_ev"])
        .unwrap()
        .view(public);
    let router = open_router(tables);
    let app = router.router("/api", pool.clone());
    assert_eq!(send(&app, "/api/dyn_ev").await.0, StatusCode::OK);
    assert_eq!(router.cached(), 1);
    let weak = rustango::__dynmodels::TenantPin::of(&pool);
    drop(app);
    drop(pool);
    assert!(weak.is_closed(), "the view cache kept a dropped pool open");
}

/// Resolves only after the test lets it, so an `invalidate` can land mid-resolve.
#[cfg(feature = "sqlite")]
struct Held {
    inner: DynTables,
    entered: std::sync::Arc<tokio::sync::Notify>,
    go: std::sync::Arc<tokio::sync::Notify>,
}

#[cfg(feature = "sqlite")]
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

/// Counts resolves, then answers as `inner`.
#[cfg(feature = "tenancy")]
struct Counted {
    inner: DynTables,
    n: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

#[cfg(feature = "tenancy")]
#[async_trait::async_trait]
impl DynResolve for Counted {
    async fn resolve(
        &self,
        name: &str,
        req: &axum::http::request::Parts,
        pool: &Pool,
        cached: Option<&DynView>,
    ) -> Result<Option<DynView>, DynModelError> {
        self.n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.resolve(name, req, pool, cached).await
    }
}

/// A view resolved across an `invalidate` serves that request but is not kept.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_resolve_that_raced_invalidate_is_not_cached() {
    let pool = rustango::testkit::matrix::sqlite_file_pool().await;
    create(&pool, "dyn_rc", &[("id", "INTEGER PRIMARY KEY")]).await;
    let (entered, go) = (std::sync::Arc::default(), std::sync::Arc::default());
    let held = Held {
        inner: DynTables::allow(&[])
            .unwrap()
            .all_columns(&["dyn_rc"])
            .unwrap()
            .view(public),
        entered: std::sync::Arc::clone(&entered),
        go: std::sync::Arc::clone(&go),
    };
    let router = open_router(held);
    let app = router.router("/api", pool.clone());
    let req = tokio::spawn(async move { send(&app, "/api/dyn_rc").await.0 });
    entered.notified().await;
    router.invalidate(&pool, "dyn_rc");
    go.notify_one();
    assert_eq!(req.await.unwrap(), StatusCode::OK);
    assert_eq!(
        router.cached(),
        0,
        "a view read before the invalidate was cached"
    );
}

/// Resolves, then holds its answer until the test lets it go; only the first call.
#[cfg(feature = "sqlite")]
struct Late {
    inner: DynTables,
    armed: std::sync::atomic::AtomicBool,
    entered: std::sync::Arc<tokio::sync::Notify>,
    go: std::sync::Arc<tokio::sync::Notify>,
}

#[cfg(feature = "sqlite")]
#[async_trait::async_trait]
impl DynResolve for Late {
    async fn resolve(
        &self,
        name: &str,
        req: &axum::http::request::Parts,
        pool: &Pool,
        cached: Option<&DynView>,
    ) -> Result<Option<DynView>, DynModelError> {
        let got = self.inner.resolve(name, req, pool, cached).await;
        if self.armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
            self.entered.notify_one();
            self.go.notified().await;
        }
        got
    }
}

/// A "no such table" read before an `invalidate` is not remembered: the
/// table made meanwhile serves on the next request.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_miss_that_raced_invalidate_is_not_cached() {
    let pool = rustango::testkit::matrix::sqlite_file_pool().await;
    drop_table(&pool, "dyn_late").await;
    let (entered, go) = (std::sync::Arc::default(), std::sync::Arc::default());
    let late = Late {
        inner: DynTables::allow(&[("dyn_late", &["id"])])
            .unwrap()
            .view(public),
        armed: true.into(),
        entered: std::sync::Arc::clone(&entered),
        go: std::sync::Arc::clone(&go),
    };
    let router = open_router(late);
    let app = router.router("/api", pool.clone());
    let first = {
        let app = app.clone();
        tokio::spawn(async move { send(&app, "/api/dyn_late").await.0 })
    };
    entered.notified().await;
    create(&pool, "dyn_late", &[("id", "INTEGER PRIMARY KEY")]).await;
    router.invalidate(&pool, "dyn_late");
    go.notify_one();
    assert_eq!(first.await.unwrap(), StatusCode::NOT_FOUND);
    assert_eq!(
        send(&app, "/api/dyn_late").await.0,
        StatusCode::OK,
        "a stale miss hid the new table"
    );
}

/// Refuses anonymous callers, then answers as `inner`.
#[cfg(all(feature = "sqlite", feature = "tenancy"))]
struct SignedOnly(DynTables);

#[cfg(all(feature = "sqlite", feature = "tenancy"))]
#[async_trait::async_trait]
impl DynResolve for SignedOnly {
    async fn resolve(
        &self,
        name: &str,
        req: &axum::http::request::Parts,
        pool: &Pool,
        cached: Option<&DynView>,
    ) -> Result<Option<DynView>, DynModelError> {
        if req
            .extensions
            .get::<rustango::auth::AuthenticatedUser>()
            .is_none()
        {
            return Ok(None);
        }
        self.0.resolve(name, req, pool, cached).await
    }
}

/// A resolver's refusal of one caller is not cached for the next one.
#[cfg(all(feature = "sqlite", feature = "tenancy"))]
#[tokio::test]
async fn a_refusal_for_one_caller_is_not_cached() {
    let pool = rustango::testkit::matrix::sqlite_file_pool().await;
    create(&pool, "dyn_so", &[("id", "INTEGER PRIMARY KEY")]).await;
    let tables = DynTables::allow(&[("dyn_so", &["id"])])
        .unwrap()
        .view(public);
    let app = open_router(SignedOnly(tables)).router("/api", pool.clone());
    assert_eq!(send(&app, "/api/dyn_so").await.0, StatusCode::NOT_FOUND);
    let (s, body) = call(&app, "GET", "/api/dyn_so", None).await;
    assert_eq!(
        s,
        StatusCode::OK,
        "an anonymous probe hid the table from a signed-in user: {body}"
    );
}

/// Every column for a request with `x-role: hr`, two for the rest.
#[cfg(feature = "sqlite")]
struct PerCaller;

#[cfg(feature = "sqlite")]
#[async_trait::async_trait]
impl DynResolve for PerCaller {
    async fn resolve(
        &self,
        name: &str,
        req: &axum::http::request::Parts,
        pool: &Pool,
        cached: Option<&DynView>,
    ) -> Result<Option<DynView>, DynModelError> {
        let model = match cached {
            Some(v) => v.model().clone(),
            None => DynModel::reflect(&DynIdent::new(name)?, pool).await?,
        };
        let hr = req.headers.contains_key("x-role");
        let fields: &[&str] = if hr { &["id", "pay"] } else { &["id"] };
        public(DynView::new(&model, fields)?).map(Some)
    }
}

/// Two callers in turn each get their own view, and neither is mounted twice.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_view_for_one_caller_is_not_served_to_another() {
    let pool = rustango::testkit::matrix::sqlite_file_pool().await;
    let cols = [("id", "INTEGER PRIMARY KEY"), ("pay", "INTEGER")];
    create(&pool, "dyn_pc", &cols).await;
    exec(&pool, "INSERT INTO dyn_pc VALUES (1, 900)").await;
    let router = open_router(PerCaller);
    let app = router.router("/api", pool.clone());
    for (turn, hr) in [true, false, true, false, false, true]
        .into_iter()
        .enumerate()
    {
        let mut req = Request::get("/api/dyn_pc");
        if hr {
            req = req.header("x-role", "hr");
        }
        let req = req.body(Body::empty()).unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        let body = to_bytes(res.into_body(), 1 << 20).await.unwrap();
        let row = &rows(&body)[0];
        assert_eq!(row.get("pay").is_some(), hr, "turn {turn}: {row}");
    }
    assert_eq!(router.cached(), 2, "one mount per view");
}

/// One router at two prefixes serves both; a missing table and an
/// `invalidate` count for both.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn one_router_serves_two_prefixes() {
    let pool = rustango::testkit::matrix::sqlite_file_pool().await;
    let id = [("id", "INTEGER PRIMARY KEY")];
    create(&pool, "dyn_px", &id).await;
    let tables = DynTables::allow(&[("dyn_px", &["id"]), ("dyn_later", &["id"])]).unwrap();
    let router = open_router(tables.view(public));
    let app = Router::new()
        .merge(router.router("/v1", pool.clone()))
        .merge(router.router("/v2", pool.clone()));
    for uri in ["/v1/dyn_px", "/v2/dyn_px", "/v1/dyn_px", "/v2/dyn_px"] {
        assert_eq!(send(&app, uri).await.0, StatusCode::OK, "{uri}");
    }
    assert_eq!(router.cached(), 2);
    router.invalidate(&pool, "dyn_px");
    assert_eq!(router.cached(), 0, "an invalidate drops every prefix");

    assert_eq!(send(&app, "/v1/dyn_later").await.0, StatusCode::NOT_FOUND);
    create(&pool, "dyn_later", &id).await;
    let miss = send(&app, "/v2/dyn_later").await.0;
    assert_eq!(miss, StatusCode::NOT_FOUND, "a miss is shared");
    router.invalidate(&pool, "dyn_later");
    for uri in ["/v2/dyn_later", "/v1/dyn_later"] {
        assert_eq!(send(&app, uri).await.0, StatusCode::OK, "{uri}");
    }
}

/// More kinds of callers than are kept: each still gets its own view.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn views_per_table_and_in_all_are_capped() {
    struct Versions;
    #[async_trait::async_trait]
    impl DynResolve for Versions {
        async fn resolve(
            &self,
            name: &str,
            req: &axum::http::request::Parts,
            pool: &Pool,
            _: Option<&DynView>,
        ) -> Result<Option<DynView>, DynModelError> {
            let model = DynModel::reflect(&DynIdent::new(name)?, pool).await?;
            let version = req.headers["x-v"].to_str().unwrap().parse().unwrap();
            public(DynView::new(&model, &["id"])?.with_version(version)).map(Some)
        }
    }
    let pool = rustango::testkit::matrix::sqlite_file_pool().await;
    create(&pool, "dyn_cp", &[("id", "INTEGER PRIMARY KEY")]).await;
    for (cap, kept) in [(1024, 8), (3, 3)] {
        let router = open_router(Versions).cache_cap(cap);
        let app = router.router("/api", pool.clone());
        for v in 0..12 {
            let req = Request::get("/api/dyn_cp").header("x-v", v);
            let req = req.body(Body::empty()).unwrap();
            let res = app.clone().oneshot(req).await.unwrap();
            assert_eq!(res.status(), StatusCode::OK);
        }
        assert_eq!(router.cached(), kept, "cap {cap}");
    }
}

/// A 400 for an unknown field names no table.
#[tokio::test]
async fn an_unknown_field_names_no_table() {
    use axum::response::IntoResponse as _;
    let e = DynModelError::UnknownField {
        table: "secret_tbl".to_owned(),
        field: "x".to_owned(),
    };
    let res = rustango::http::api_errors::ApiError::from(e).into_response();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let body = to_bytes(res.into_body(), 1 << 16).await.unwrap();
    assert!(!String::from_utf8_lossy(&body).contains("secret_tbl"));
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
            rustango::sql::DialectKind::Postgres => "TIMESTAMPTZ NULL",
            rustango::sql::DialectKind::Mysql => "DATETIME(6) NULL",
            _ => "DATETIME NULL",
        };
        create(
            &pool,
            "dyn_w",
            &[
                ("id", "BIGINT PRIMARY KEY"),
                ("title", "VARCHAR(40) NULL"),
                ("gone_at", ts),
            ],
        )
        .await;
        let router = DynRouter::new(Soft);
        let app = router.router("/api", pool.clone());
        let (s, body) = call(
            &app,
            "POST",
            "/api/dyn_w",
            Some(serde_json::json!({"id": 1, "title": "a"})),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "{b:?}: {body}");
        let (s, _) = call(
            &app,
            "POST",
            "/api/dyn_w",
            Some(serde_json::json!({"id": 2, "nope": 1})),
        )
        .await;
        assert_eq!(
            s,
            StatusCode::BAD_REQUEST,
            "{b:?}: an unknown key is refused"
        );
        let (s, body) = call(
            &app,
            "PUT",
            "/api/dyn_w/1",
            Some(serde_json::json!({"title": "b"})),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{b:?}: {body}");
        let (s, body) = call(
            &app,
            "PATCH",
            "/api/dyn_w/1",
            Some(serde_json::json!({"title": "c"})),
        )
        .await;
        assert_eq!(
            (s, body["title"].clone()),
            (StatusCode::OK, "c".into()),
            "{b:?}: {body}"
        );
        let mut req = Request::post("/api/dyn_w")
            .header("content-type", "text/plain")
            .body(Body::from("x"))
            .unwrap();
        req.extensions_mut().insert(
            rustango::auth::AuthenticatedUser::new(rustango::auth::UserId::new(1), "root")
                .superuser(true),
        );
        let s = app.clone().oneshot(req).await.unwrap().status();
        assert_eq!(s, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{b:?}");
        let (s, _) = call(&app, "DELETE", "/api/dyn_w/1", None).await;
        assert_eq!(s, StatusCode::NO_CONTENT, "{b:?}");
        let (_, body) = call(&app, "GET", "/api/dyn_w", None).await;
        assert!(
            rows(body.to_string().as_bytes()).is_empty(),
            "{b:?}: a soft-deleted row is listed: {body}"
        );
        assert_eq!(router.cached(), 1);
        exec(
            &pool,
            &format!(
                "ALTER TABLE {} DROP COLUMN {}",
                d.quote_ident("dyn_w"),
                d.quote_ident("title")
            ),
        )
        .await;
        let (s, _) = call(&app, "GET", "/api/dyn_w", None).await;
        assert!(s.is_server_error() || s.is_client_error(), "{b:?}: {s}");
        assert_eq!(router.cached(), 0, "{b:?}: a moved column keeps its view");
        let (s, _) = call(&app, "GET", "/api/dyn_w", None).await;
        assert_eq!(
            s,
            StatusCode::OK,
            "{b:?}: the next request re-reads the table"
        );
        drop_table(&pool, "dyn_w").await;
    }
}

/// `customize` drops one write route, caps a bulk create, narrows the rows and
/// limits the requests of one table, and leaves the codenames in place.
#[cfg(feature = "tenancy")]
#[tokio::test]
async fn customize_sets_writes_filters_and_throttles() {
    use rustango::api::viewset::{ThrottleRule, ViewSetThrottle, WriteAction};
    use rustango::core::{Filter, Op, SqlValue, WhereExpr};
    use serde_json::json;

    fn one_team(
        _: &std::collections::HashMap<String, String>,
        _: &'static rustango::core::ModelSchema,
    ) -> Vec<WhereExpr> {
        let mine = Filter::new("team", Op::Eq, SqlValue::I64(7));
        vec![WhereExpr::Predicate(mine)]
    }
    fn tuned(v: DynView) -> Result<DynView, DynModelError> {
        v.customize(|t| {
            t.without(WriteAction::Destroy)
                .max_bulk_create(2)
                .filter_backend(one_team)
                .throttle(
                    ViewSetThrottle::default().with_retrieve(Some(ThrottleRule::new(2, 3600))),
                )
        })
    }
    let _g = live_lock().lock().await;
    for b in BACKENDS {
        let Some(pool) = b.pool().await else {
            b.skip_arm("customize_sets_writes_filters_and_throttles");
            continue;
        };
        create(
            &pool,
            "dyn_tune",
            &[("id", "BIGINT PRIMARY KEY"), ("team", "BIGINT NOT NULL")],
        )
        .await;
        let tables = DynTables::allow(&[("dyn_tune", &["id", "team"])]).unwrap();
        let app = DynRouter::new(tables.view(tuned)).router("/api", pool.clone());

        let (anonymous, _) = send(&app, "/api/dyn_tune").await;
        assert_eq!(anonymous, StatusCode::UNAUTHORIZED, "{b:?}");
        let post = |body| call(&app, "POST", "/api/dyn_tune", Some(body));
        let (s, body) = post(json!({"id": 1, "team": 7})).await;
        assert_eq!(s, StatusCode::CREATED, "{b:?}: {body}");
        // No write may put a row outside the filter, and a refused one is undone.
        for (method, uri, body) in [
            ("POST", "/api/dyn_tune", json!({"id": 2, "team": 8})),
            (
                "POST",
                "/api/dyn_tune",
                json!([{"id": 2, "team": 7}, {"id": 3, "team": 8}]),
            ),
            ("PATCH", "/api/dyn_tune/1", json!({"team": 8})),
            ("PUT", "/api/dyn_tune/1", json!({"team": 8})),
        ] {
            let sent = format!("{b:?} {method} {body}");
            let (s, body) = call(&app, method, uri, Some(body)).await;
            assert_eq!(s, StatusCode::FORBIDDEN, "{sent}: {body}");
        }
        let model = DynModel::reflect(&DynIdent::new("dyn_tune").unwrap(), &pool)
            .await
            .unwrap();
        let count = || async { model.objects().fetch(&pool).await.unwrap().len() };
        assert_eq!(count().await, 1, "{b:?}: a refused write left a row");
        let (s, body) = call(&app, "PATCH", "/api/dyn_tune/1", Some(json!({"team": 7}))).await;
        assert_eq!(s, StatusCode::OK, "{b:?}: {body}");

        // A PUT that creates the row, on a view mounted by hand.
        let upsert = model
            .viewset(&["id", "team"])
            .unwrap()
            .filter_backend(one_team)
            .upsert_on_put()
            .allow_anonymous()
            .router("/up", pool.clone());
        for (team, want, left) in [(8, StatusCode::FORBIDDEN, 1), (7, StatusCode::CREATED, 2)] {
            let (s, body) = call(&upsert, "PUT", "/up/9", Some(json!({"team": team}))).await;
            assert_eq!(s, want, "{b:?} team {team}: {body}");
            assert_eq!(count().await, left, "{b:?} team {team}");
        }
        exec(
            &pool,
            &format!(
                "INSERT INTO {} VALUES (2, 8)",
                pool.dialect().quote_ident("dyn_tune")
            ),
        )
        .await;
        let three: Vec<_> = (3..6).map(|i| json!({"id": i, "team": 7})).collect();
        let (s, _) = post(json!(three)).await;
        assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE, "{b:?}");

        let (_, body) = call(&app, "GET", "/api/dyn_tune", None).await;
        assert_eq!(rows(body.to_string().as_bytes()).len(), 2, "{b:?}: {body}");
        let (s, _) = call(&app, "DELETE", "/api/dyn_tune/1", None).await;
        assert_eq!(s, StatusCode::METHOD_NOT_ALLOWED, "{b:?}");
        for (uri, want) in [
            ("/api/dyn_tune/2", StatusCode::NOT_FOUND),
            ("/api/dyn_tune/1", StatusCode::OK),
            ("/api/dyn_tune/1", StatusCode::TOO_MANY_REQUESTS),
        ] {
            let (s, body) = call(&app, "GET", uri, None).await;
            assert_eq!(s, want, "{b:?} {uri}: {body}");
        }
        drop_table(&pool, "dyn_tune").await;
    }
}

// The fixture macro's arms import `super::*` for scenarios that need it.
#[cfg(feature = "tenancy")]
#[allow(unused_imports)]
mod tenants {
    use super::*;

    /// Behind `tenant_router` a signed-in user of the request's tenant is
    /// served under its codenames; a credential bound to the other tenant is refused.
    async fn tenant_router_checks_the_callers_tenant<DB: rustango::tenancy::TenantDb>(
        tt: &rustango::testkit::two_tenants::TwoTenants<DB>,
    ) {
        use rustango::auth::permissions::{set_user_perm, Grantor};
        use rustango::core::tenant::TenantSlug;
        use rustango::tenancy::{session::SessionSecret, ChainResolver, HeaderResolver};
        use rustango::testkit::two_tenants::Side;
        let mut users = Vec::new();
        for side in [Side::A, Side::B] {
            let ddl = tt.pools().ddl_pool(tt.org(side)).await.unwrap();
            create(
                &ddl,
                "dyn_tt",
                &[("id", "BIGINT PRIMARY KEY"), ("n", "BIGINT NULL")],
            )
            .await;
            let pool = tt.pool(side).await.unwrap();
            exec(
                &pool,
                &format!(
                    "INSERT INTO {} VALUES (1, 1)",
                    pool.dialect().quote_ident("dyn_tt")
                ),
            )
            .await;
            let u = tt
                .seed_users(
                    side,
                    &["dyn-owner"],
                    &rustango::testkit::secrets::password("user"),
                )
                .await
                .unwrap()
                .remove(0);
            let id = *u.id.get().unwrap();
            set_user_perm(
                Grantor::System,
                rustango::auth::UserId::new(id),
                "dyn_tt.view",
                true,
                &pool,
            )
            .await
            .unwrap();
            users.push((side, id));
        }
        let ctx = std::sync::Arc::new(rustango::tenancy::extractors::TenantContext::new(
            std::sync::Arc::clone(tt.pools()),
            ChainResolver::new().push(HeaderResolver::default()),
            SessionSecret::from_bytes(vec![3; 32]),
            SessionSecret::from_bytes(vec![4; 32]),
        ));
        let tables = DynTables::allow(&[("dyn_tt", &["id", "n"])]).unwrap();
        let app = DynRouter::new(tables)
            .tenant_router("/api")
            .layer(axum::Extension(ctx));
        let get = |host: Side, bound: Side, id: i64| {
            let app = app.clone();
            let (host, bound) = (tt.org(host).clone(), tt.org(bound).clone());
            async move {
                let mut req = Request::get("/api/dyn_tt")
                    .header("x-org", &host.slug)
                    .body(Body::empty())
                    .unwrap();
                req.extensions_mut()
                    .insert(rustango::auth::AuthenticatedUser::new(
                        rustango::auth::UserId::new(id),
                        "dyn-owner".to_owned(),
                    ));
                req.extensions_mut()
                    .insert(TenantSlug::of(&bound).expect("saved org"));
                app.oneshot(req).await.unwrap().status()
            }
        };
        for (side, id) in &users {
            assert_eq!(
                get(*side, *side, *id).await,
                StatusCode::OK,
                "{side:?}'s own user"
            );
            assert_eq!(
                get(*side, side.other(), *id).await,
                StatusCode::FORBIDDEN,
                "{side:?} with the other tenant's token"
            );
        }
        for side in [Side::A, Side::B] {
            drop_table(&tt.pools().ddl_pool(tt.org(side)).await.unwrap(), "dyn_tt").await;
        }
    }

    /// A request to `app` on `host`'s routes, as `who`: a user id, the tenant
    /// its token is bound to, and the superuser bit.
    async fn as_user(
        app: &Router,
        method: &str,
        uri: &str,
        host: &rustango::core::tenant::Org,
        who: Option<(i64, &rustango::core::tenant::Org, bool)>,
        body: Option<serde_json::Value>,
    ) -> (StatusCode, serde_json::Value) {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("x-org", &host.slug)
            .header("content-type", "application/json")
            .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
            .unwrap();
        if let Some((id, bound, superuser)) = who {
            req.extensions_mut().insert(
                rustango::auth::AuthenticatedUser::new(
                    rustango::auth::UserId::new(id),
                    "dyn-owner".to_owned(),
                )
                .superuser(superuser),
            );
            req.extensions_mut()
                .insert(rustango::core::tenant::TenantSlug::of(bound).expect("saved org"));
        }
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = to_bytes(res.into_body(), 1 << 20).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
        )
    }

    /// `tt`'s routes for `resolver`, resolving tenants by the `x-org` header.
    fn tenant_app<DB: rustango::tenancy::TenantDb>(
        tt: &rustango::testkit::two_tenants::TwoTenants<DB>,
        router: &DynRouter,
    ) -> Router {
        use rustango::tenancy::{session::SessionSecret, ChainResolver, HeaderResolver};
        let ctx = std::sync::Arc::new(rustango::tenancy::extractors::TenantContext::new(
            std::sync::Arc::clone(tt.pools()),
            ChainResolver::new().push(HeaderResolver::default()),
            SessionSecret::from_bytes(vec![3; 32]),
            SessionSecret::from_bytes(vec![4; 32]),
        ));
        router.tenant_router("/api").layer(axum::Extension(ctx))
    }

    /// `table` with `defs` on side A, and a user there holding `codenames`.
    async fn table_and_user<DB: rustango::tenancy::TenantDb>(
        tt: &rustango::testkit::two_tenants::TwoTenants<DB>,
        side: rustango::testkit::two_tenants::Side,
        table: &str,
        defs: &[(&str, &str)],
        codenames: &[&str],
    ) -> i64 {
        use rustango::auth::permissions::{set_user_perm, Grantor};
        let ddl = tt.pools().ddl_pool(tt.org(side)).await.unwrap();
        create(&ddl, table, defs).await;
        let pool = tt.pool(side).await.unwrap();
        let name = format!("dyn-{side:?}-{table}").to_lowercase();
        let u = tt
            .seed_users(
                side,
                &[name.as_str()],
                &rustango::testkit::secrets::password("user"),
            )
            .await
            .unwrap()
            .remove(0);
        let id = *u.id.get().unwrap();
        for c in codenames {
            set_user_perm(
                Grantor::System,
                rustango::auth::UserId::new(id),
                c,
                true,
                &pool,
            )
            .await
            .unwrap();
        }
        id
    }

    /// A delete that takes or empties rows of other tables, over two links
    /// too, needs the rights there; one that takes none needs no more.
    async fn a_delete_needs_the_rights_behind_its_links<DB: rustango::tenancy::TenantDb>(
        tt: &rustango::testkit::two_tenants::TwoTenants<DB>,
    ) {
        use rustango::auth::permissions::{set_user_perm, Grantor};
        use rustango::orm::audit;
        use rustango::testkit::two_tenants::Side;
        let ddl = tt.pools().ddl_pool(tt.org(Side::A)).await.unwrap();
        for table in ["dyn_l_note", "dyn_l_line", "dyn_l_order"] {
            drop_table(&ddl, table).await;
        }
        let first = [("id", "BIGINT PRIMARY KEY")];
        let held = ["dyn_l_pa.view", "dyn_l_pa.delete"];
        let id = table_and_user(tt, Side::A, "dyn_l_pa", &first, &held).await;
        audit::ensure_table(&ddl).await.unwrap();
        let q = |s: &str| ddl.dialect().quote_ident(s);
        for (table, parent, does) in [
            ("dyn_l_order", "dyn_l_pa", "CASCADE"),
            ("dyn_l_line", "dyn_l_order", "CASCADE"),
            ("dyn_l_note", "dyn_l_order", "SET NULL"),
        ] {
            let sql = format!(
                "CREATE TABLE {} ({} BIGINT PRIMARY KEY, {up} BIGINT NULL, \
                 FOREIGN KEY ({up}) REFERENCES {} ({}) ON DELETE {does})",
                q(table),
                q("id"),
                q(parent),
                q("id"),
                up = q("up")
            );
            exec(&ddl, &sql).await;
        }
        let pool = tt.pool(Side::A).await.unwrap();
        let read = async |table: &str| {
            let table = DynIdent::parse("table", table.to_owned()).unwrap();
            DynModel::reflect(&table, &pool).await.unwrap()
        };
        let row = |v: serde_json::Value| v.as_object().unwrap().clone();
        let parents = read("dyn_l_pa").await;
        for n in [1, 2, 3] {
            let one = row(serde_json::json!({"id": n}));
            parents.insert(&one, &pool).await.unwrap();
        }
        for table in ["dyn_l_order", "dyn_l_line", "dyn_l_note"] {
            let one = row(serde_json::json!({"id": 1, "up": 1}));
            read(table).await.insert(&one, &pool).await.unwrap();
        }
        let names = ["dyn_l_pa", "dyn_l_order", "dyn_l_line", "dyn_l_note"];
        let all: Vec<(&str, &[&str])> = names.iter().map(|n| (*n, &["id"][..])).collect();
        let logged = ReflectOptions::default().audit_all();
        let tables = DynTables::allow(&all).unwrap().options(logged);
        let app = tenant_app(tt, &DynRouter::new(tables));
        let a = tt.org(Side::A);
        let who = Some((id, a, false));
        let gone = async |n: i64| {
            let uri = format!("/api/dyn_l_pa/{n}");
            as_user(&app, "DELETE", &uri, a, who, None).await
        };
        assert_eq!(
            gone(2).await.0,
            StatusCode::NO_CONTENT,
            "nothing links to it"
        );
        for (right, table) in [
            ("dyn_l_order.delete", "dyn_l_order"),
            ("dyn_l_line.delete", "dyn_l_line"),
            ("dyn_l_note.change", "dyn_l_note"),
        ] {
            let (status, body) = gone(1).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "without {right}: {body}");
            let left = read(table).await.objects().count(&pool).await.unwrap();
            assert_eq!(left, 1, "without {right}");
            let id = rustango::auth::UserId::new(id);
            let given = set_user_perm(Grantor::System, id, right, true, &pool);
            given.await.unwrap();
        }
        let (status, body) = gone(1).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
        let mut log = Vec::new();
        for table in names {
            let of = audit::AuditFilter::default().with_entity_table(Some(table.to_owned()));
            for e in audit::list(&pool, &of, 100, 0).await.unwrap() {
                log.push((table, e.operation, e.entity_pk));
            }
        }
        log.sort();
        let one = |t, op: &str, k: &str| (t, op.to_owned(), k.to_owned());
        let want = [
            one("dyn_l_line", "delete", "1"),
            one("dyn_l_note", "update", "1"),
            one("dyn_l_order", "delete", "1"),
            one("dyn_l_pa", "delete", "1"),
            one("dyn_l_pa", "delete", "2"),
        ];
        assert_eq!(log, want);
        for table in ["dyn_l_note", "dyn_l_line", "dyn_l_order", "dyn_l_pa"] {
            drop_table(&ddl, table).await;
        }
    }

    /// Anonymous callers, callers without the action's codename and foreign
    /// tokens are refused before the resolver runs; the codenames are read
    /// once per request, shared by the router and the view.
    async fn access_is_checked_before_resolving<DB: rustango::tenancy::TenantDb>(
        tt: &rustango::testkit::two_tenants::TwoTenants<DB>,
    ) {
        use rustango::testkit::two_tenants::Side;
        use std::sync::atomic::Ordering;
        let defs = [("id", "BIGINT PRIMARY KEY"), ("n", "BIGINT NULL")];
        let id = table_and_user(tt, Side::A, "dyn_ac", &defs, &["dyn_ac.view"]).await;
        // B's user holds nothing: a read in the wrong schema refuses A's user.
        let other = table_and_user(tt, Side::B, "dyn_ac", &defs, &[]).await;
        let none = tt
            .seed_users(
                Side::A,
                &["dyn-a-none"],
                &rustango::testkit::secrets::password("user"),
            )
            .await
            .unwrap()
            .remove(0);
        let none = *none.id.get().unwrap();
        let (a, b) = (tt.org(Side::A), tt.org(Side::B));
        let n = std::sync::Arc::default();
        let counted = |n: &std::sync::Arc<_>| Counted {
            inner: DynTables::allow(&[("dyn_ac", &["id", "n"])]).unwrap(),
            n: std::sync::Arc::clone(n),
        };
        let app = tenant_app(tt, &DynRouter::new(counted(&n)));
        let user = Some((id, a, false));
        let nobody = Some((none, a, false));
        for (method, uri, who, want) in [
            ("GET", "/api/dyn_ac", None, StatusCode::UNAUTHORIZED),
            ("GET", "/api/dyn_nope", None, StatusCode::UNAUTHORIZED),
            // Who may not view a table gets the answer of a missing one.
            ("GET", "/api/dyn_nope", user, StatusCode::NOT_FOUND),
            ("GET", "/api/dyn_ac", nobody, StatusCode::NOT_FOUND),
            ("POST", "/api/dyn_ac", nobody, StatusCode::NOT_FOUND),
            ("DELETE", "/api/dyn_ac/1", nobody, StatusCode::NOT_FOUND),
            // Who may view it is told that the rest is not theirs.
            ("POST", "/api/dyn_ac", user, StatusCode::FORBIDDEN),
            ("DELETE", "/api/dyn_ac/1", user, StatusCode::FORBIDDEN),
            (
                "GET",
                "/api/dyn_ac",
                Some((other, b, false)),
                StatusCode::FORBIDDEN,
            ),
        ] {
            let body = (method == "POST").then(|| serde_json::json!({"id": 1}));
            let (s, _) = as_user(&app, method, uri, a, who, body).await;
            assert_eq!(s, want, "{method} {uri} as {who:?}");
        }
        assert_eq!(
            n.load(Ordering::SeqCst),
            0,
            "a refused caller ran the resolver"
        );
        assert_eq!(
            as_user(&app, "GET", "/api/dyn_ac", a, user, None).await.0,
            StatusCode::OK
        );
        assert_eq!(n.load(Ordering::SeqCst), 1);

        let signed_in = tenant_app(tt, &DynRouter::new(counted(&n)).access(DynAccess::SignedIn));
        assert_eq!(
            as_user(&signed_in, "GET", "/api/dyn_ac", a, None, None)
                .await
                .0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            n.load(Ordering::SeqCst),
            1,
            "SignedIn ran the resolver for an anonymous caller"
        );

        // A superuser reads no codenames; a user reads them once.
        let pool = tt.pool(Side::A).await.unwrap();
        let (_, read) = QueryCounter::scope(async {
            let mut ext = axum::http::Extensions::new();
            let uid = rustango::auth::UserId::new(id);
            let r = rustango::auth::permissions::CallerPerms::read(&mut ext, uid, &pool).await;
            (r.unwrap(), QueryCounter::current())
        })
        .await;
        assert!(read > 0, "the codename read ran no counted query");
        let mut counts = Vec::new();
        for su in [true, false] {
            as_user(&app, "GET", "/api/dyn_ac", a, Some((id, a, su)), None).await;
            let (s, q) = QueryCounter::scope(async {
                let r = as_user(&app, "GET", "/api/dyn_ac", a, Some((id, a, su)), None).await;
                (r.0, QueryCounter::current())
            })
            .await;
            assert_eq!(s, StatusCode::OK);
            counts.push(q);
        }
        assert_eq!(
            counts[1] - counts[0],
            read,
            "codenames read more than once per request"
        );
        for side in [Side::A, Side::B] {
            drop_table(&tt.pools().ddl_pool(tt.org(side)).await.unwrap(), "dyn_ac").await;
        }
    }

    fn owned(v: DynView) -> Result<DynView, DynModelError> {
        v.owned_by(rustango::api::viewset::OwnedBy::column("owner_id"))
    }

    /// `owned_by` scopes reads to the caller's rows and pins the owner on create.
    async fn owned_by_scopes_rows_to_the_caller<DB: rustango::tenancy::TenantDb>(
        tt: &rustango::testkit::two_tenants::TwoTenants<DB>,
    ) {
        use rustango::testkit::two_tenants::Side;
        let defs = [
            ("id", "BIGINT PRIMARY KEY"),
            ("owner_id", "BIGINT NULL"),
            ("n", "BIGINT NULL"),
        ];
        let id = table_and_user(
            tt,
            Side::A,
            "dyn_own",
            &defs,
            &["dyn_own.view", "dyn_own.add"],
        )
        .await;
        let pool = tt.pool(Side::A).await.unwrap();
        let t = pool.dialect().quote_ident("dyn_own");
        exec(
            &pool,
            &format!("INSERT INTO {t} VALUES (1, {id}, 1), (2, {}, 2)", id + 1000),
        )
        .await;
        let tables = DynTables::allow(&[("dyn_own", &["id", "owner_id", "n"])])
            .unwrap()
            .view(owned);
        let app = tenant_app(tt, &DynRouter::new(tables));
        let a = tt.org(Side::A);
        let user = Some((id, a, false));
        let (s, body) = as_user(&app, "GET", "/api/dyn_own", a, user, None).await;
        assert_eq!(s, StatusCode::OK, "{body}");
        let ids: Vec<i64> = rows(body.to_string().as_bytes())
            .iter()
            .filter_map(|r| r["id"].as_i64())
            .collect();
        assert_eq!(ids, [1], "another owner's row was listed");
        assert_eq!(
            as_user(&app, "GET", "/api/dyn_own/2", a, user, None)
                .await
                .0,
            StatusCode::NOT_FOUND
        );
        let (s, body) = as_user(
            &app,
            "POST",
            "/api/dyn_own",
            a,
            user,
            Some(serde_json::json!({"id": 3, "n": 3})),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "{body}");
        assert_eq!(
            body["owner_id"].as_i64(),
            Some(id),
            "the owner was not pinned: {body}"
        );
        drop_table(&tt.pools().ddl_pool(a).await.unwrap(), "dyn_own").await;
    }

    /// Two tenants own a table of one name with other columns. One router,
    /// asked in turn, gives each its own columns and row, also from its cache.
    async fn one_table_name_in_two_tenants_never_crosses<DB: rustango::tenancy::TenantDb>(
        tt: &rustango::testkit::two_tenants::TwoTenants<DB>,
    ) {
        use rustango::testkit::two_tenants::Side;
        let sides = [
            (Side::A, "only_a", "only_b", 1),
            (Side::B, "only_b", "only_a", 2),
        ];
        let mut ids = Vec::new();
        for (side, col, _, n) in sides {
            let defs = [("id", "BIGINT PRIMARY KEY"), (col, "BIGINT NULL")];
            ids.push(table_and_user(tt, side, "dyn_ab", &defs, &["dyn_ab.view"]).await);
            let pool = tt.pool(side).await.unwrap();
            let t = pool.dialect().quote_ident("dyn_ab");
            exec(&pool, &format!("INSERT INTO {t} VALUES ({n}, {n})")).await;
        }
        let tables = DynTables::allow(&[])
            .unwrap()
            .all_columns(&["dyn_ab"])
            .unwrap();
        let router = DynRouter::new(tables);
        let app = tenant_app(tt, &router);
        for round in 1..=2 {
            for ((side, col, other, n), id) in sides.into_iter().zip(&ids) {
                let org = tt.org(side);
                let who = Some((*id, org, false));
                let (s, body) = as_user(&app, "GET", "/api/dyn_ab", org, who, None).await;
                assert_eq!(s, StatusCode::OK, "{side:?} round {round}: {body}");
                let got = rows(body.to_string().as_bytes());
                assert_eq!(got.len(), 1, "{side:?} round {round}: {body}");
                assert_eq!(got[0][col].as_i64(), Some(n), "{side:?} round {round}");
                assert!(
                    got[0].get(other).is_none(),
                    "{side:?} round {round}: {body}"
                );
            }
        }
        assert_eq!(router.cached(), 2, "one view per tenant");
        for side in [Side::A, Side::B] {
            drop_table(&tt.pools().ddl_pool(tt.org(side)).await.unwrap(), "dyn_ab").await;
        }
    }

    /// Removes the alias rule when a test ends, even on a panic.
    struct AliasRule;

    impl Drop for AliasRule {
        fn drop(&mut self) {
            rustango::testkit::reset_schema_aliases();
        }
    }

    /// The tenant's schema, or in database mode its database.
    async fn own_name(org: &rustango::core::tenant::Org, pool: &Pool) -> String {
        use rustango::sql::DialectKind;
        let sql = match (org.storage_mode, pool.dialect().kind()) {
            (rustango::core::tenant::StorageMode::Schema, _) => "SELECT current_schema()::text",
            (_, DialectKind::Postgres) => "SELECT current_database()::text",
            _ => "SELECT DATABASE()",
        };
        let rows: Vec<(String,)> = rustango::sql::raw_query_pool(sql, Vec::new(), pool)
            .await
            .unwrap();
        rows[0].0.clone()
    }

    /// One alias names each tenant's own sibling: a model reflected through a
    /// tenant's pool reads that tenant's columns and rows.
    async fn aliases_resolve_per_tenant<DB: rustango::tenancy::TenantDb>(
        tt: &rustango::testkit::two_tenants::TwoTenants<DB>,
    ) {
        use rustango::sql::DialectKind;
        use rustango::testkit::two_tenants::Side;
        let pools = [
            tt.pool(Side::A).await.unwrap(),
            tt.pool(Side::B).await.unwrap(),
        ];
        if pools[0].dialect().kind() == DialectKind::Sqlite {
            return; // No aliases; `sqlite_aliases_are_refused_without_sql`.
        }
        let mut names = Vec::new();
        for (side, pool) in [Side::A, Side::B].into_iter().zip(&pools) {
            names.push(own_name(tt.org(side), pool).await);
        }
        let rule = rustango::tenancy::SchemaAliasRule::new(
            &format!("(?P<prefix>{}|{})", names[0], names[1]),
            rustango::tenancy::NoTenant::Logical,
            [("dw", "{prefix}_dw")],
        )
        .unwrap();
        rustango::testkit::reset_schema_aliases();
        rustango::tenancy::install_schema_aliases(rule).unwrap();
        let _rule = AliasRule;
        for (side, name, col) in [
            (Side::A, &names[0], "only_a"),
            (Side::B, &names[1], "only_b"),
        ] {
            let ddl = tt.pools().ddl_pool(tt.org(side)).await.unwrap();
            let d = ddl.dialect();
            let dw = d.quote_ident(&format!("{name}_dw"));
            let at = format!("{dw}.{}", d.quote_ident("dyn_facts"));
            let mut sql = Vec::new();
            if d.kind() == DialectKind::Postgres {
                sql.push(format!("DROP SCHEMA IF EXISTS {dw} CASCADE"));
                sql.push(format!("CREATE SCHEMA {dw}"));
            } else {
                sql.push(format!("DROP DATABASE IF EXISTS {dw}"));
                sql.push(format!("CREATE DATABASE {dw}"));
            }
            sql.push(format!(
                "CREATE TABLE {at} ({} BIGINT PRIMARY KEY, {} BIGINT NULL)",
                d.quote_ident("id"),
                d.quote_ident(col)
            ));
            sql.push(format!("INSERT INTO {at} VALUES (1, 7)"));
            if d.kind() == DialectKind::Postgres {
                // Schema-mode tenants log in as their own role.
                sql.push(format!("GRANT USAGE ON SCHEMA {dw} TO PUBLIC"));
                sql.push(format!("GRANT SELECT ON {at} TO PUBLIC"));
            }
            for q in sql {
                exec(&ddl, &q).await;
            }
        }
        for (pool, col, other) in [
            (&pools[0], "only_a", "only_b"),
            (&pools[1], "only_b", "only_a"),
        ] {
            let opts = ReflectOptions::default().in_schema("dw");
            let m = DynModel::reflect_with(&DynIdent::new("dyn_facts").unwrap(), opts, pool)
                .await
                .unwrap();
            let cols: Vec<&str> = m.columns().map(|f| f.name).collect();
            assert!(
                cols.contains(&col) && !cols.contains(&other),
                "{col}: {cols:?}"
            );
            assert_eq!(m.objects().fetch(pool).await.unwrap().len(), 1, "{col}");
        }
        for (side, name) in [(Side::A, &names[0]), (Side::B, &names[1])] {
            let ddl = tt.pools().ddl_pool(tt.org(side)).await.unwrap();
            let d = ddl.dialect();
            let dw = d.quote_ident(&format!("{name}_dw"));
            let drop = if d.kind() == DialectKind::Postgres {
                "SCHEMA"
            } else {
                "DATABASE"
            };
            let cascade = if d.kind() == DialectKind::Postgres {
                " CASCADE"
            } else {
                ""
            };
            exec(&ddl, &format!("DROP {drop} IF EXISTS {dw}{cascade}")).await;
        }
    }

    /// Writing a link must not tell which keys a table has that the caller
    /// may not view: an existing and a missing key get one answer.
    async fn a_link_tells_nothing_of_a_closed_table<DB: rustango::tenancy::TenantDb>(
        tt: &rustango::testkit::two_tenants::TwoTenants<DB>,
    ) {
        use rustango::testkit::two_tenants::Side;
        let a = tt.org(Side::A);
        let ddl = tt.pools().ddl_pool(a).await.unwrap();
        drop_table(&ddl, "dyn_kid").await;
        let id = [("id", "BIGINT PRIMARY KEY")];
        let all = ["dyn_kid.view", "dyn_kid.add", "dyn_kid.change"];
        let clerk = table_and_user(tt, Side::A, "dyn_par", &id, &all).await;
        let d = ddl.dialect();
        let [kid, par, key, link] =
            ["dyn_kid", "dyn_par", "id", "par_id"].map(|n| d.quote_ident(n));
        let columns = format!("{key} BIGINT PRIMARY KEY, {link} BIGINT NULL");
        let fk = format!("FOREIGN KEY ({link}) REFERENCES {par} ({key})");
        exec(&ddl, &format!("CREATE TABLE {kid} ({columns}, {fk})")).await;
        let pool = tt.pool(Side::A).await.unwrap();
        exec(&pool, &format!("INSERT INTO {par} VALUES (1), (2)")).await;
        exec(&pool, &format!("INSERT INTO {kid} VALUES (1, 1)")).await;
        let tables = DynTables::allow(&[("dyn_kid", &["id", "par_id"])]).unwrap();
        let app = tenant_app(tt, &DynRouter::new(tables));
        let write = |method: &'static str, uri: &'static str, body: serde_json::Value, su| {
            let app = app.clone();
            async move { as_user(&app, method, uri, a, Some((clerk, a, su)), Some(body)).await }
        };
        for (method, uri) in [("POST", "/api/dyn_kid"), ("PATCH", "/api/dyn_kid/1")] {
            let to = |par: i64| match method {
                "POST" => serde_json::json!({"id": 3, "par_id": par}),
                _ => serde_json::json!({"par_id": par}),
            };
            let there = write(method, uri, to(2), false).await;
            let gone = write(method, uri, to(9), false).await;
            assert_eq!(
                there, gone,
                "{method}: a key that exists has its own answer"
            );
            assert_eq!(
                there.0,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{method}: {}",
                there.1
            );
        }
        // What the row holds may be sent back, and no link is a link less.
        for par in [serde_json::json!(1), serde_json::Value::Null] {
            let same = serde_json::json!({"par_id": par});
            let (s, body) = write("PATCH", "/api/dyn_kid/1", same, false).await;
            assert_eq!(s, StatusCode::OK, "{body}");
        }
        let two = serde_json::json!({"id": 2, "par_id": 2});
        let (s, body) = write("POST", "/api/dyn_kid", two.clone(), true).await;
        assert_eq!(s, StatusCode::CREATED, "a superuser: {body}");
        use rustango::auth::permissions::{set_user_perm, Grantor};
        let who = rustango::auth::UserId::new(clerk);
        let view = "dyn_par.view";
        set_user_perm(Grantor::System, who, view, true, &pool)
            .await
            .unwrap();
        let (s, body) = write(
            "PATCH",
            "/api/dyn_kid/1",
            serde_json::json!({"par_id": 2}),
            false,
        )
        .await;
        assert_eq!(s, StatusCode::OK, "with {view}: {body}");
        drop_table(&ddl, "dyn_kid").await;
        drop_table(&ddl, "dyn_par").await;
    }

    rustango::two_tenants_test! {
        scenarios: [
            tenant_router_checks_the_callers_tenant,
            access_is_checked_before_resolving,
            a_delete_needs_the_rights_behind_its_links,
            owned_by_scopes_rows_to_the_caller,
            one_table_name_in_two_tenants_never_crosses,
            aliases_resolve_per_tenant,
            a_link_tells_nothing_of_a_closed_table,
        ],
    }
}
