//! Queries, strict rows and the target check, on every backend here.

#[cfg(feature = "sqlite")]
use super::model;
use super::*;
use chrono::{DateTime, NaiveDate, Utc};
use rustango::core::{FieldType as F, SqlValue};
#[cfg(feature = "sqlite")]
use rustango::core::{Op, WhereExpr};
use rustango::sql::query_counter::QueryCounter;
use rustango::sql::{raw_execute_pool, Dialect, DialectKind, Pool};
#[cfg(all(any(feature = "admin", feature = "tenancy"), feature = "sqlite"))]
use rustango::testkit::matrix;
use rustango::testkit::matrix::{drop_table, live_lock, Backend};
use serde_json::{json, Value};

pub(super) const BACKENDS: [Backend; 3] = [Backend::Postgres, Backend::MySql, Backend::Sqlite];

pub(super) fn id(s: &str) -> DynIdent {
    DynIdent::new(s).unwrap()
}

pub(super) async fn exec(pool: &Pool, sql: &str, binds: Vec<SqlValue>) {
    raw_execute_pool(sql, binds, pool)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// The live type `ty` reflects as; SQLite reads declared names.
pub(super) fn live_type(d: &dyn Dialect, ty: F) -> String {
    let lite = match ty {
        F::Json => "JSON",
        F::DateTime => "DATETIME",
        F::Date => "DATE",
        F::Time => "TIME",
        F::Uuid => "UUID",
        F::Bool => "BOOLEAN",
        _ => return d.column_type(ty, None),
    };
    match d.kind() {
        DialectKind::Sqlite => lite.into(),
        _ => d.column_type(ty, None),
    }
}

/// `INSERT INTO table (cols) VALUES (binds)` with `pool`'s placeholders.
pub(super) async fn insert(pool: &Pool, table: &str, cols: &[&str], binds: Vec<SqlValue>) {
    let d = pool.dialect();
    let names: Vec<String> = cols.iter().map(|c| d.quote_ident(c)).collect();
    let marks: Vec<String> = (1..=cols.len()).map(|i| d.placeholder(i)).collect();
    let sql = format!(
        "INSERT INTO {} ({}) VALUES ({})",
        d.quote_ident(table),
        names.join(", "),
        marks.join(", ")
    );
    exec(pool, &sql, binds).await;
}

#[allow(dead_code)]
#[derive(rustango::Model, Debug, Clone)]
#[rustango(table = "dyn_golden")]
pub struct Golden {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_length = 40)]
    pub title: String,
    pub views: i32,
    pub data: Value,
    pub created: DateTime<Utc>,
    #[rustango(soft_delete)]
    pub deleted_at: Option<DateTime<Utc>>,
}

/// The same chain on `QuerySet<Golden>` and on a `DynQuerySet` over
/// `Golden::SCHEMA` writes the same SQL and binds on every dialect.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn golden_chains_compile_alike() {
    use rustango::core::Model as _;
    let pool = Backend::Sqlite.pool().await.unwrap();
    let dm = model::over(Golden::SCHEMA, &pool);
    let dialects: [&dyn Dialect; 3] = [
        &rustango::sql::Postgres,
        &rustango::sql::MySql,
        &rustango::sql::Sqlite,
    ];
    macro_rules! same {
        ($($chain:tt)*) => {{
            let mut a = rustango::query::QuerySet::<Golden>::new()$($chain)*.compile().unwrap();
            let b = dm.objects()$($chain)*.compile().unwrap();
            a.projection = b.projection.clone();
            // It also says whether SQLite warns, which is not in the SQL.
            assert_eq!(a.lock_mode, b.lock_mode, "{}", stringify!($($chain)*));
            for d in dialects {
                let (sa, sb) = (d.compile_select(&a).unwrap(), d.compile_select(&b).unwrap());
                assert_eq!(sa.sql, sb.sql, "{}", stringify!($($chain)*));
                assert_eq!(format!("{:?}", sa.params()), format!("{:?}", sb.params()));
            }
        }};
    }
    same!();
    same!(.filter("title", "a"));
    same!(.filter("title__iexact", "a"));
    same!(.filter("title__contains", "50%"));
    same!(.filter("title__icontains", "a_b"));
    same!(.filter("title__startswith", "a"));
    same!(.filter("title__iendswith", "z"));
    same!(.filter("title__in", SqlValue::List(vec!["a".into(), "b".into()])));
    same!(.filter("title__not_in", SqlValue::List(vec!["a".into()])));
    same!(.filter("title__isnull", true));
    same!(.filter("title__ne", "x"));
    same!(.filter("views__gt", 3_i32));
    same!(.filter("views__gte", 3_i32).filter("views__lt", 9_i32));
    same!(.filter("views__range", SqlValue::List(vec![1_i32.into(), 5_i32.into()])));
    same!(.filter("views__not_between", SqlValue::List(vec![1_i32.into(), 5_i32.into()])));
    same!(.exclude("views", 0_i32));
    same!(.exclude("title__icontains", "spam"));
    same!(.filter("created__year", 2026_i32));
    same!(.filter("created__month__gte", 6_i32));
    same!(.filter("created__date", NaiveDate::from_ymd_opt(2026, 1, 2).unwrap()));
    same!(.filter("data__a", "x"));
    same!(.filter("data__a__b__gt", 3_i64));
    same!(.filter("data__flag", true));
    same!(.filter("data__a__isnull", true));
    same!(.filter_op("views", Op::Lte, 4_i32));
    same!(.order_by_asc("title").order_by_desc("views"));
    same!(.limit(10).offset(20));
    same!(.filter("views__gt", 1_i32).order_by_desc("created").limit(5));
    same!(.where_raw(WhereExpr::And(vec![])));
    same!(.with_trashed().filter("views__gt", 1_i32));
    same!(.only_trashed().order_by_asc("id"));
    same!(.with_trashed().only_trashed());
    same!(.only_trashed().with_trashed());
    same!(.distinct().order_by_asc("title"));
    same!(.select_for_update());
    same!(.skip_locked().limit(1));
    same!(.nowait());
    same!(.select_for_update().nowait().skip_locked());
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn plain_filters_on_json_and_binary_are_refused() {
    use rustango::core::Model as _;
    let pool = Backend::Sqlite.pool().await.unwrap();
    let dm = model::over(Golden::SCHEMA, &pool);
    for qs in [
        dm.objects().filter("data", "x"),
        dm.objects().filter("data__contains", "x"),
        dm.objects().order_by_asc("data"),
        dm.objects().search(&["data"], "x"),
        dm.objects().search(&["views"], "x"),
    ] {
        assert!(
            matches!(qs.compile(), Err(DynModelError::NotFilterable { .. })),
            "plain JSON use"
        );
    }
    assert!(matches!(
        dm.objects().filter("nope", 1_i32).compile(),
        Err(DynModelError::Query(_))
    ));
}

/// Filters, search, order, pages, counts, soft delete and hidden
/// credentials on a reflected table.
#[tokio::test]
async fn reflected_tables_query_like_derived_ones() {
    let _g = live_lock().lock().await;
    for b in BACKENDS {
        let Some(pool) = b.pool().await else {
            b.skip_arm("reflected_tables_query_like_derived_ones");
            continue;
        };
        let d = pool.dialect();
        let q = |s: &str| d.quote_ident(s);
        drop_table(&pool, "dyn_q").await;
        exec(
            &pool,
            &format!(
                "CREATE TABLE {} ({} BIGINT PRIMARY KEY, {} VARCHAR(40) NOT NULL, {} BIGINT NOT NULL, {} {} NULL, {} VARCHAR(80) NULL, {} {} NULL)",
                q("dyn_q"),
                q("id"),
                q("title"),
                q("views"),
                q("data"),
                live_type(d, F::Json),
                q("password_hash"),
                q("gone_at"),
                live_type(d, F::DateTime),
            ),
            Vec::new(),
        )
        .await;
        let rows: [(i64, &str, i64, &str, bool); 4] = [
            (1, "50% off", 5, r#"{"a": 1}"#, false),
            (2, "500 off", 9, r#"{"a": 7}"#, false),
            (3, "a_b", 2, r#"{"b": 1}"#, false),
            (4, "retired", 1, r#"{"a": 9}"#, true),
        ];
        for (i, t, v, j, gone) in rows {
            let gone = if gone {
                SqlValue::DateTime(Utc::now())
            } else {
                SqlValue::Null
            };
            insert(
                &pool,
                "dyn_q",
                &["id", "title", "views", "data", "password_hash", "gone_at"],
                vec![
                    i.into(),
                    t.into(),
                    v.into(),
                    SqlValue::Json(serde_json::from_str(j).unwrap()),
                    "secret".into(),
                    gone,
                ],
            )
            .await;
        }
        let m = DynModel::reflect_with(
            &id("dyn_q"),
            ReflectOptions::default().soft_delete("gone_at"),
            &pool,
        )
        .await
        .unwrap();
        let ids = |rows: Vec<DynRow>| -> Vec<i64> {
            rows.iter()
                .map(|r| r.get("id").unwrap().as_i64().unwrap())
                .collect()
        };
        let all = m.objects().order_by_asc("id").fetch(&pool).await.unwrap();
        assert_eq!(ids(all.clone()), [1, 2, 3], "{b:?}: soft-deleted hidden");
        assert!(
            all[0].get("password_hash").is_none(),
            "{b:?}: credential read"
        );
        let with = m
            .objects()
            .with_secrets()
            .first(&pool)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(with.get("password_hash").unwrap(), "secret", "{b:?}");
        assert_eq!(with.get("data").unwrap(), &json!({"a": 1}), "{b:?}");

        let lit = m
            .objects()
            .search(&["title"], "50%")
            .fetch(&pool)
            .await
            .unwrap();
        assert_eq!(ids(lit), [1], "{b:?}: % is literal");
        let us = m
            .objects()
            .filter("title__contains", "_")
            .fetch(&pool)
            .await
            .unwrap();
        assert_eq!(ids(us), [3], "{b:?}: _ is literal");
        let page = m
            .objects()
            .filter("views__gte", 2_i64)
            .order_by_desc("views")
            .limit(1)
            .offset(1)
            .fetch(&pool)
            .await
            .unwrap();
        assert_eq!(ids(page), [1], "{b:?}");
        for sliced in [m.objects().limit(-1), m.objects().offset(-1)] {
            let got = sliced.fetch(&pool).await;
            assert!(
                matches!(
                    &got,
                    Err(DynModelError::Query(e)) if matches!(
                        **e,
                        rustango::core::QueryError::NegativeSlice { value: -1, .. }
                    )
                ),
                "{b:?}: {got:?}"
            );
        }
        let path = m
            .objects()
            .filter("data__a__gt", 3_i64)
            .fetch(&pool)
            .await
            .unwrap();
        assert_eq!(ids(path), [2], "{b:?}: JSON key path");
        assert_eq!(
            m.objects()
                .exclude("views", 9_i64)
                .count(&pool)
                .await
                .unwrap(),
            2
        );
        assert!(
            !m.objects().filter("id", 4_i64).exists(&pool).await.unwrap(),
            "{b:?}"
        );
        assert_eq!(
            m.objects().filter("id", 3_i64).delete(&pool).await.unwrap(),
            1
        );
        assert_eq!(m.objects().count(&pool).await.unwrap(), 2, "{b:?}");
        drop_table(&pool, "dyn_q").await;
    }
}

/// PG `timestamp` reads as UTC; MySQL unsigned ints read in their signed
/// field type, and a value past it fails the strict decode.
#[tokio::test]
async fn legacy_types_decode_through_the_driver_type() {
    let _g = live_lock().lock().await;
    if let Some(pool) = Backend::Postgres.pool().await {
        drop_table(&pool, "dyn_legacy").await;
        exec(
            &pool,
            r#"CREATE TABLE "dyn_legacy" ("id" BIGINT PRIMARY KEY, "at" timestamp NOT NULL)"#,
            Vec::new(),
        )
        .await;
        exec(
            &pool,
            r#"INSERT INTO "dyn_legacy" VALUES (1, '2026-01-02 03:04:05')"#,
            Vec::new(),
        )
        .await;
        let m = DynModel::reflect(&id("dyn_legacy"), &pool).await.unwrap();
        let row = m.objects().first(&pool).await.unwrap().unwrap();
        assert_eq!(row.get("at").unwrap(), "2026-01-02T03:04:05+00:00");
        drop_table(&pool, "dyn_legacy").await;
    } else {
        Backend::Postgres.skip_arm("legacy_types_decode_through_the_driver_type");
    }
    if let Some(pool) = Backend::MySql.pool().await {
        drop_table(&pool, "dyn_legacy").await;
        exec(
            &pool,
            "CREATE TABLE `dyn_legacy` (`id` int unsigned PRIMARY KEY, `big` bigint unsigned NULL, `small` smallint unsigned NULL)",
            Vec::new(),
        )
        .await;
        exec(
            &pool,
            "INSERT INTO `dyn_legacy` VALUES (4000000000, 1, 65535), (2, 18446744073709551615, 1)",
            Vec::new(),
        )
        .await;
        let m = DynModel::reflect(&id("dyn_legacy"), &pool).await.unwrap();
        let row = m
            .objects()
            .filter("id", 4_000_000_000_i64)
            .first(&pool)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.get("id").unwrap(), 4_000_000_000_i64);
        assert_eq!(row.get("small").unwrap(), 65535);
        let past = m.objects().filter("id", 2_i64).fetch(&pool).await;
        assert!(matches!(past, Err(DynModelError::Exec(_))), "{past:?}");
        drop_table(&pool, "dyn_legacy").await;
    } else {
        Backend::MySql.skip_arm("legacy_types_decode_through_the_driver_type");
    }
}

/// A model read from one pool refuses every other pool, before any SQL.
#[tokio::test]
async fn a_model_runs_only_on_its_own_pool() {
    let _g = live_lock().lock().await;
    for p in super::fixture::pairs("a_model_runs_only_on_its_own_pool").await {
        for pool in &p.ddl {
            let d = pool.dialect();
            exec(
                pool,
                &format!(
                    "CREATE TABLE {} ({} INTEGER PRIMARY KEY)",
                    d.quote_ident("dyn_tgt"),
                    d.quote_ident("id")
                ),
                Vec::new(),
            )
            .await;
        }
        let m = DynModel::reflect(&id("dyn_tgt"), &p.a).await.unwrap();
        let (res, n) = QueryCounter::scope(async {
            let r = m.objects().fetch(&p.b).await;
            (r, QueryCounter::current())
        })
        .await;
        assert!(
            matches!(res, Err(DynModelError::WrongTarget { .. })),
            "{}: {res:?}",
            p.label
        );
        assert_eq!(n, 0, "{}", p.label);
        assert!(matches!(
            m.objects().count(&p.b).await,
            Err(DynModelError::WrongTarget { .. })
        ));
        assert!(matches!(
            m.objects().delete(&p.b).await,
            Err(DynModelError::WrongTarget { .. })
        ));
        assert_eq!(m.objects().count(&p.a).await.unwrap(), 0, "{}", p.label);
        for pool in &p.ddl {
            drop_table(pool, "dyn_tgt").await;
        }
    }
}

/// A server-numbered key column for `pool`.
pub(super) fn auto_pk(d: &dyn Dialect) -> String {
    let id = d.quote_ident("id");
    match d.kind() {
        DialectKind::Postgres => format!("{id} BIGSERIAL PRIMARY KEY"),
        DialectKind::Mysql => format!("{id} BIGINT AUTO_INCREMENT PRIMARY KEY"),
        _ => format!("{id} INTEGER PRIMARY KEY"),
    }
}

pub(super) fn obj(v: Value) -> serde_json::Map<String, Value> {
    v.as_object().unwrap().clone()
}

/// Writes take JSON as typed, never write read-only, credential or auto
/// key columns, and bind every value.
#[tokio::test]
async fn writes_bind_typed_json_and_skip_unwritable_columns() {
    let _g = live_lock().lock().await;
    for b in BACKENDS {
        let Some(pool) = b.pool().await else {
            b.skip_arm("writes_bind_typed_json_and_skip_unwritable_columns");
            continue;
        };
        let d = pool.dialect();
        let q = |s: &str| d.quote_ident(s);
        drop_table(&pool, "dyn_w").await;
        exec(
            &pool,
            &format!(
                "CREATE TABLE {} ({}, {} VARCHAR(40) NULL, {} INTEGER NOT NULL, {} INTEGER NULL, {} VARCHAR(80) NULL)",
                q("dyn_w"),
                auto_pk(d),
                q("name"),
                q("n"),
                q("ro"),
                q("password_hash"),
            ),
            Vec::new(),
        )
        .await;
        let m = DynModel::reflect_with(
            &id("dyn_w"),
            ReflectOptions::default().read_only(&["ro"]),
            &pool,
        )
        .await
        .unwrap();
        let row = m
            .insert(&obj(json!({"name": "", "n": 3})), &pool)
            .await
            .unwrap();
        assert_eq!(row.get("name").unwrap(), "", "{b:?}: \"\" stays a string");
        let pk = row.get("id").unwrap().as_i64().unwrap();
        let evil = "x'); DROP TABLE dyn_w; --";
        let row = m
            .insert(&obj(json!({"name": evil, "n": 1})), &pool)
            .await
            .unwrap();
        assert_eq!(row.get("name").unwrap(), evil, "{b:?}");
        for (body, want) in [
            (json!({"n": "x"}), "form"),
            (json!({"name": "a"}), "form"),
            (json!({"n": 1, "ro": 2}), "unknown"),
            (json!({"n": 1, "id": 99}), "unknown"),
            (json!({"n": 1, "nope": 2}), "unknown"),
            (json!({"n": 1, "password_hash": "x"}), "credential"),
        ] {
            let got = match m.insert(&obj(body.clone()), &pool).await {
                Err(DynModelError::Form(_)) => "form",
                Err(DynModelError::UnknownField { .. }) => "unknown",
                Err(DynModelError::CredentialField { .. }) => "credential",
                other => panic!("{b:?} {body}: {other:?}"),
            };
            assert_eq!(got, want, "{b:?} {body}");
        }
        let up = m
            .update(pk, &obj(json!({"n": 9})), &pool)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(up.get("n").unwrap(), 9, "{b:?}");
        assert!(m
            .update(-1_i64, &obj(json!({"n": 9})), &pool)
            .await
            .unwrap()
            .is_none());
        assert!(m.delete(pk, &pool).await.unwrap(), "{b:?}");
        assert!(m.get(pk, &pool).await.unwrap().is_none(), "{b:?}");
        assert!(!m.delete(pk, &pool).await.unwrap(), "{b:?}");
        assert_eq!(
            m.objects().count(&pool).await.unwrap(),
            1,
            "{b:?}: table still there"
        );
        drop_table(&pool, "dyn_w").await;
    }
}

/// Writes refuse a pool the model was not read from, before any SQL.
#[tokio::test]
async fn writes_run_only_on_the_models_pool() {
    let _g = live_lock().lock().await;
    for p in super::fixture::pairs("writes_run_only_on_the_models_pool").await {
        for pool in &p.ddl {
            let d = pool.dialect();
            exec(
                pool,
                &format!(
                    "CREATE TABLE {} ({}, {} INTEGER NULL)",
                    d.quote_ident("dyn_wt"),
                    auto_pk(d),
                    d.quote_ident("n")
                ),
                Vec::new(),
            )
            .await;
        }
        let m = DynModel::reflect(&id("dyn_wt"), &p.a).await.unwrap();
        let body = obj(json!({"n": 1}));
        let (res, n) = QueryCounter::scope(async {
            let r = m.insert(&body, &p.b).await;
            (r, QueryCounter::current())
        })
        .await;
        assert!(
            matches!(res, Err(DynModelError::WrongTarget { .. })),
            "{}: {res:?}",
            p.label
        );
        assert_eq!(n, 0, "{}", p.label);
        assert!(matches!(
            m.delete(1_i64, &p.b).await,
            Err(DynModelError::WrongTarget { .. })
        ));
        assert!(matches!(
            m.update(1_i64, &body, &p.b).await,
            Err(DynModelError::WrongTarget { .. })
        ));
        assert!(m.insert(&body, &p.a).await.is_ok(), "{}", p.label);
        for pool in &p.ddl {
            drop_table(pool, "dyn_wt").await;
        }
    }
}

/// `viewset` refuses unknown and credential names; the router mounts only
/// on the model's pool and a bad cell is a 500, not a `null`.
#[cfg(all(feature = "sqlite", any(feature = "admin", feature = "tenancy")))]
#[tokio::test]
async fn viewset_is_pinned_and_strict() {
    use tower::ServiceExt as _;
    let (pool, other) = (
        matrix::sqlite_file_pool().await,
        matrix::sqlite_file_pool().await,
    );
    exec(
        &pool,
        r#"CREATE TABLE "dyn_vs" ("id" INTEGER PRIMARY KEY, "n" INTEGER NULL, "password_hash" TEXT NULL)"#,
        Vec::new(),
    )
    .await;
    exec(
        &pool,
        r#"INSERT INTO "dyn_vs" VALUES (1, 5, 'x')"#,
        Vec::new(),
    )
    .await;
    let m = DynModel::reflect(&id("dyn_vs"), &pool).await.unwrap();
    assert!(matches!(
        m.viewset(&["id", "nope"]),
        Err(DynModelError::UnknownField { .. })
    ));
    assert!(matches!(
        m.viewset(&["id", "password_hash"]),
        Err(DynModelError::CredentialField { .. })
    ));
    let vs = m.viewset(&["id", "n"]).unwrap().read_only();
    let wrong = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        vs.clone().router("/vs", other.clone())
    }));
    assert!(wrong.is_err(), "mounted on another pool");
    let app = vs.router("/vs", pool.clone());
    let get = || {
        axum::http::Request::get("/vs")
            .body(axum::body::Body::empty())
            .unwrap()
    };
    let res = app.clone().oneshot(get()).await.unwrap();
    assert_eq!(res.status(), 200);
    exec(
        &pool,
        r#"INSERT INTO "dyn_vs" VALUES (2, 'abc', NULL)"#,
        Vec::new(),
    )
    .await;
    let res = app.oneshot(get()).await.unwrap();
    assert_eq!(res.status(), 500, "a bad cell is no null");
}

/// Each portable type reads back as the JSON a derived model's row gives,
/// and NULL as null, on every backend.
#[tokio::test]
async fn values_round_trip_through_strict_reads() {
    let _g = live_lock().lock().await;
    let u = uuid::Uuid::from_u128(0x0123_4567_89ab_cdef_0123_4567_89ab_cdef);
    for b in BACKENDS {
        let Some(pool) = b.pool().await else {
            b.skip_arm("values_round_trip_through_strict_reads");
            continue;
        };
        let d = pool.dialect();
        let ty = |t| live_type(d, t);
        let q = |s: &str| d.quote_ident(s);
        drop_table(&pool, "dyn_rt").await;
        exec(
            &pool,
            &format!(
                "CREATE TABLE {} ({} BIGINT PRIMARY KEY, {} DECIMAL(10,2) NULL, {} {} NULL, {} {} NULL, {} {} NULL, {} {} NULL, {} {} NULL)",
                q("dyn_rt"),
                q("id"),
                q("amount"),
                q("day"),
                ty(F::Date),
                q("at"),
                ty(F::Time),
                q("u"),
                ty(F::Uuid),
                q("flag"),
                ty(F::Bool),
                q("bin"),
                ty(F::Binary),
            ),
            Vec::new(),
        )
        .await;
        let cols = ["id", "amount", "day", "at", "u", "flag", "bin"];
        insert(
            &pool,
            "dyn_rt",
            &cols,
            vec![
                1_i64.into(),
                SqlValue::Decimal(rust_decimal::Decimal::new(1250, 2)),
                SqlValue::Date(NaiveDate::from_ymd_opt(2026, 1, 2).unwrap()),
                SqlValue::Time(chrono::NaiveTime::from_hms_opt(10, 11, 12).unwrap()),
                SqlValue::Uuid(u),
                SqlValue::Bool(true),
                SqlValue::Binary(vec![10, 11]),
            ],
        )
        .await;
        insert(&pool, "dyn_rt", &["id"], vec![2_i64.into()]).await;
        let m = DynModel::reflect(&id("dyn_rt"), &pool).await.unwrap();
        let rows = m.objects().order_by_asc("id").fetch(&pool).await.unwrap();
        let want = json!({
            "id": 1, "amount": "12.50", "day": "2026-01-02", "at": "10:11:12",
            "u": u.to_string(), "flag": true, "bin": "0a0b",
        });
        assert_eq!(Value::from(rows[0].clone()), want, "{b:?}");
        for c in &cols[1..] {
            assert_eq!(rows[1].get(c), Some(&Value::Null), "{b:?} {c}");
        }
        drop_table(&pool, "dyn_rt").await;
    }
}

/// A decimal takes a string or a whole number; a fraction parsed through
/// an f64 is refused before any SQL.
#[tokio::test]
async fn decimals_take_exact_text() {
    let _g = live_lock().lock().await;
    for b in BACKENDS {
        let Some(pool) = b.pool().await else {
            b.skip_arm("decimals_take_exact_text");
            continue;
        };
        let d = pool.dialect();
        drop_table(&pool, "dyn_dec").await;
        exec(
            &pool,
            &format!(
                "CREATE TABLE {} ({} BIGINT PRIMARY KEY, {} DECIMAL(20,10) NULL)",
                d.quote_ident("dyn_dec"),
                d.quote_ident("id"),
                d.quote_ident("d")
            ),
            Vec::new(),
        )
        .await;
        let m = DynModel::reflect(&id("dyn_dec"), &pool).await.unwrap();
        let (r, n) = QueryCounter::scope(async {
            let r = m
                .insert(&obj(json!({"id": 1, "d": 0.1000000001})), &pool)
                .await;
            (r, QueryCounter::current())
        })
        .await;
        assert!(matches!(r, Err(DynModelError::Form(_))), "{b:?}: {r:?}");
        assert_eq!(n, 0, "{b:?}");
        let row = m
            .insert(&obj(json!({"id": 2, "d": "0.1000000001"})), &pool)
            .await
            .unwrap();
        assert_eq!(row.get("d").unwrap(), "0.1000000001", "{b:?}");
        let row = m
            .insert(&obj(json!({"id": 3, "d": 5})), &pool)
            .await
            .unwrap();
        assert_eq!(row.get("d").unwrap(), "5.0000000000", "{b:?}");
        drop_table(&pool, "dyn_dec").await;
    }
}

/// Credential columns are never matched, searched or ordered on unless
/// the queryset asked for secrets.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn credentials_are_not_matched_without_secrets() {
    use rustango::core::Filter;
    let pool = Backend::Sqlite.pool().await.unwrap();
    drop_table(&pool, "dyn_cred").await;
    exec(
        &pool,
        "CREATE TABLE \"dyn_cred\" (\"id\" INTEGER PRIMARY KEY, \"name\" TEXT NULL, \"password_hash\" TEXT NULL)",
        Vec::new(),
    )
    .await;
    let m = DynModel::reflect(&id("dyn_cred"), &pool).await.unwrap();
    let raw = || WhereExpr::Predicate(Filter::new("password_hash", Op::Eq, "x"));
    let cases = [
        ("filter", m.objects().filter("password_hash", "x")),
        (
            "lookup",
            m.objects().filter("password_hash__startswith", "x"),
        ),
        ("exclude", m.objects().exclude("password_hash", "x")),
        ("order", m.objects().order_by_asc("password_hash")),
        (
            "search",
            m.objects().search(&["name", "password_hash"], "x"),
        ),
        (
            "where_raw",
            m.objects().where_raw(WhereExpr::Not(Box::new(raw()))),
        ),
    ];
    for (what, qs) in cases {
        assert!(
            matches!(
                qs.clone().compile(),
                Err(DynModelError::CredentialField { .. })
            ),
            "{what}"
        );
        assert!(qs.with_secrets().compile().is_ok(), "{what} with secrets");
    }
    let del = m.objects().filter("password_hash", "x").delete(&pool).await;
    assert!(
        matches!(del, Err(DynModelError::CredentialField { .. })),
        "{del:?}"
    );
    assert!(m.objects().filter("name", "x").compile().is_ok());
    drop_table(&pool, "dyn_cred").await;
}

/// SQLite binds a Uuid as a BLOB, which no TEXT key equals: such a key is
/// refused when the model is built, not after a write commits.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_key_no_lookup_can_match_is_refused() {
    let pool = Backend::Sqlite.pool().await.unwrap();
    drop_table(&pool, "dyn_ukey").await;
    exec(
        &pool,
        "CREATE TABLE \"dyn_ukey\" (\"id\" UUID PRIMARY KEY, \"x\" TEXT NULL)",
        Vec::new(),
    )
    .await;
    let r = DynModel::reflect(&id("dyn_ukey"), &pool).await;
    assert!(
        matches!(
            r,
            Err(DynModelError::SpecMismatch {
                why: SpecMismatchKind::KeyType,
                ..
            })
        ),
        "{r:?}"
    );
    drop_table(&pool, "dyn_ukey").await;
}

/// The soft-delete column must be one a delete can stamp: a read-only
/// column is refused on every backend, and so is a PG `timestamp`.
#[tokio::test]
async fn soft_delete_needs_a_writable_timestamp() {
    let _g = live_lock().lock().await;
    for b in BACKENDS {
        let Some(pool) = b.pool().await else {
            b.skip_arm("soft_delete_needs_a_writable_timestamp");
            continue;
        };
        let d = pool.dialect();
        let naive = match d.kind() {
            DialectKind::Postgres => Some("TIMESTAMP NULL"),
            _ => None,
        };
        drop_table(&pool, "dyn_sd").await;
        exec(
            &pool,
            &format!(
                "CREATE TABLE {} ({} BIGINT PRIMARY KEY, {} {} NULL, {} {})",
                d.quote_ident("dyn_sd"),
                d.quote_ident("id"),
                d.quote_ident("gone_at"),
                live_type(d, F::DateTime),
                d.quote_ident("old_at"),
                naive.unwrap_or("INTEGER NULL"),
            ),
            Vec::new(),
        )
        .await;
        let refused = |r: &Result<DynModel, DynModelError>| {
            matches!(
                r,
                Err(DynModelError::SpecMismatch {
                    why: SpecMismatchKind::SoftDelete,
                    ..
                })
            )
        };
        let opts = ReflectOptions::default()
            .soft_delete("gone_at")
            .read_only(&["gone_at"]);
        let r = DynModel::reflect_with(&id("dyn_sd"), opts, &pool).await;
        assert!(refused(&r), "{b:?}: a read-only soft-delete column: {r:?}");
        if naive.is_some() {
            let opts = ReflectOptions::default().soft_delete("old_at");
            let r = DynModel::reflect_with(&id("dyn_sd"), opts, &pool).await;
            assert!(refused(&r), "{b:?}: a PG timestamp: {r:?}");
        }
        let ok = ReflectOptions::default().soft_delete("gone_at");
        assert!(
            DynModel::reflect_with(&id("dyn_sd"), ok, &pool)
                .await
                .is_ok(),
            "{b:?}"
        );
        drop_table(&pool, "dyn_sd").await;
    }
}

/// Writes run inside a spawned task, on a pool and in a transaction, and on a
/// table with `__` in its name.
#[tokio::test]
async fn writes_run_in_a_spawned_task() {
    let _g = live_lock().lock().await;
    for b in BACKENDS {
        let Some(pool) = b.pool().await else {
            b.skip_arm("writes_run_in_a_spawned_task");
            continue;
        };
        let d = pool.dialect();
        let table = "dyn_7__deal";
        drop_table(&pool, table).await;
        let ddl = format!(
            "CREATE TABLE {} ({}, {} INTEGER NOT NULL)",
            d.quote_ident(table),
            auto_pk(d),
            d.quote_ident("n"),
        );
        exec(&pool, &ddl, Vec::new()).await;
        let m = DynModel::reflect(&id(table), &pool).await.unwrap();

        let (model, on) = (m.clone(), pool.clone());
        let left = tokio::spawn(async move {
            let row = model.insert(&obj(json!({"n": 1})), &on).await?;
            let pk = row.get("id").and_then(Value::as_i64).unwrap();
            let up = model.update(pk, &obj(json!({"n": 2})), &on).await?;
            assert_eq!(up.unwrap().get("n").unwrap(), 2);
            assert!(model.delete(pk, &on).await?);
            model.objects().count(&on).await
        })
        .await
        .unwrap();
        assert_eq!(left.unwrap(), 0, "{b:?}");

        let (model, on) = (m.clone(), pool.clone());
        let kept = tokio::spawn(async move {
            let mut tx = rustango::sql::transaction_pool(&on).await?;
            let mut keys = Vec::new();
            for n in [1, 2] {
                let row = model.insert_on(&obj(json!({"n": n})), &mut tx).await?;
                keys.push(row.get("id").and_then(Value::as_i64).unwrap());
            }
            model
                .update_on(keys[0], &obj(json!({"n": 9})), &mut tx)
                .await?;
            assert!(model.delete_on(keys[1], &mut tx).await?);
            tx.commit().await?;
            model.objects().fetch(&on).await
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(kept.len(), 1, "{b:?}");
        assert_eq!(kept[0].get("n").unwrap(), 9, "{b:?}");
        drop_table(&pool, table).await;
    }
}

/// A table with a composite key or none takes queries and filtered deletes;
/// a call that needs one key is refused before any SQL.
#[tokio::test]
async fn a_table_without_a_single_key_is_query_only() {
    let _g = live_lock().lock().await;
    for b in BACKENDS {
        let Some(pool) = b.pool().await else {
            b.skip_arm("a_table_without_a_single_key_is_query_only");
            continue;
        };
        let d = pool.dialect();
        let q = |s: &str| d.quote_ident(s);
        let composite = format!(", PRIMARY KEY ({}, {})", q("owner_id"), q("name"));
        for (table, key) in [("dyn_pair", composite.as_str()), ("dyn_loose", "")] {
            drop_table(&pool, table).await;
            let ddl = format!(
                "CREATE TABLE {} ({} BIGINT NOT NULL, {} VARCHAR(20) NOT NULL{key})",
                q(table),
                q("owner_id"),
                q("name"),
            );
            exec(&pool, &ddl, Vec::new()).await;
            for (owner, name) in [(1_i64, "a"), (1, "b"), (2, "a")] {
                let binds = vec![owner.into(), name.into()];
                insert(&pool, table, &["owner_id", "name"], binds).await;
            }
            let m = DynModel::reflect(&id(table), &pool).await.unwrap();
            assert!(m.pk().is_none(), "{b:?} {table}");

            let one = || m.objects().filter("owner_id", 1_i64);
            assert_eq!(one().fetch(&pool).await.unwrap().len(), 2, "{b:?} {table}");
            assert_eq!(one().count(&pool).await.unwrap(), 2, "{b:?} {table}");
            assert!(one().exists(&pool).await.unwrap(), "{b:?} {table}");
            let last = one().order_by_desc("name").first(&pool).await.unwrap();
            assert_eq!(last.unwrap().get("name").unwrap(), "b", "{b:?} {table}");
            assert!(m.objects().first(&pool).await.unwrap().is_some());

            let (refused, n) = QueryCounter::scope(async {
                let body = obj(json!({"owner_id": 3, "name": "c"}));
                let refused = [
                    m.get(1_i64, &pool).await.err(),
                    m.insert(&body, &pool).await.err(),
                    m.update(1_i64, &body, &pool).await.err(),
                    m.delete(1_i64, &pool).await.err(),
                    #[cfg(any(feature = "admin", feature = "tenancy"))]
                    m.viewset(&["name"]).err(),
                    #[cfg(any(feature = "admin", feature = "tenancy"))]
                    DynView::new(&m, &["name"]).err(),
                ];
                (refused, QueryCounter::current())
            })
            .await;
            for (i, e) in refused.iter().enumerate() {
                assert!(
                    matches!(e, Some(DynModelError::NoSinglePrimaryKey { .. })),
                    "{b:?} {table} call {i}: {e:?}"
                );
            }
            assert_eq!(n, 0, "{b:?} {table}");

            assert_eq!(one().delete(&pool).await.unwrap(), 2, "{b:?} {table}");
            assert_eq!(m.objects().count(&pool).await.unwrap(), 1, "{b:?} {table}");
            drop_table(&pool, table).await;
        }
    }
}
