//! Names, guards, reflection, specs and interning, on every backend here.

// Most cases need SQLite; a build without it uses part of the imports.
#![cfg_attr(not(feature = "sqlite"), allow(unused_imports))]

use super::model;
use super::*;
use rustango::core::FieldType as F;
use rustango::sql::query_counter::QueryCounter;
use rustango::sql::{raw_execute_pool, Auto, DialectKind, Pool};
#[cfg(feature = "sqlite")]
use rustango::testkit::matrix;
use rustango::testkit::matrix::{drop_table, live_lock, Backend};
#[cfg(feature = "sqlite")]
use std::ptr;

const BACKENDS: [Backend; 3] = [Backend::Postgres, Backend::MySql, Backend::Sqlite];

fn id(s: &str) -> DynIdent {
    DynIdent::new(s).unwrap()
}

async fn create(pool: &Pool, table: &str, cols: &[String]) {
    drop_table(pool, table).await;
    let sql = format!(
        "CREATE TABLE {} ({})",
        pool.dialect().quote_ident(table),
        cols.join(", ")
    );
    raw_execute_pool(&sql, Vec::new(), pool)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// Quoted `name type` pairs for `pool`.
fn cols(pool: &Pool, defs: &[(&str, &str)]) -> Vec<String> {
    defs.iter()
        .map(|(n, t)| format!("{} {t}", pool.dialect().quote_ident(n)))
        .collect()
}

#[test]
fn idents_refuse_what_quoting_or_lookups_could_misread() {
    for bad in ["a\"b", "a`b", "", "1a", "a b", "a-b", "é"] {
        assert!(
            matches!(DynIdent::new(bad), Err(DynModelError::InvalidName { .. })),
            "{bad:?}"
        );
    }
    assert!(DynIdent::new("a".repeat(63)).is_ok());
    assert!(DynIdent::new("a".repeat(64)).is_err());
    assert!(serde_json::from_str::<DynIdent>("\"a`b\"").is_err());
    // `__` is a lookup in a column name and plain text in a table name.
    assert!(DynIdent::new("crm_7__deal").is_ok());
    assert!(matches!(
        DynIdent::column("a__b"),
        Err(DynModelError::InvalidName { what: "column", .. })
    ));
    assert_eq!(
        serde_json::from_str::<DynIdent>("\"Notes\"").unwrap(),
        id("Notes")
    );
}

/// Both kinds of junction: a through model's own table, and a bare one.
#[allow(dead_code)]
#[derive(rustango::Model, Debug, Clone)]
#[rustango(
    table = "mt_post",
    m2m(name = "tags", to = "mt_tag", through = MtPostTag, src = "post_id", dst = "tag_id"),
    m2m(name = "marks", to = "mt_tag", through = "dl1399_post_tags", src = "post_id", dst = "tag_id")
)]
pub struct MtPost {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
}

#[allow(dead_code)]
#[derive(rustango::Model, Debug, Clone)]
#[rustango(table = "mt_tag")]
pub struct MtTag {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
}

#[allow(dead_code)]
#[derive(rustango::Model, Debug, Clone)]
#[rustango(table = "mt_post_tag", unique_together = "post_id, tag_id")]
pub struct MtPostTag {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(fk = "mt_post", on = "id", on_delete = "cascade")]
    pub post_id: i64,
    #[rustango(fk = "mt_tag", on = "id", on_delete = "cascade")]
    pub tag_id: i64,
}

/// Every refusal comes from the name alone: no SQL runs.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn reserved_registered_and_junction_tables_are_refused_without_sql() {
    let pool = Backend::Sqlite.pool().await.unwrap();
    let cases = [
        ("rustango_x", "reserved"),
        ("RUSTANGO_USERS", "reserved"),
        // What the framework keeps without a model: ledgers, the fleet's
        // runs, a dropped column's values, a table in the middle of a rebuild.
        ("__rustango_migrations__", "reserved"),
        ("__Rustango_System_Migrations__", "reserved"),
        ("__rustango_migrations_v2", "reserved"),
        ("__rustango_tenant_migrations__", "reserved"),
        ("__rustango_fleet_runs__", "reserved"),
        ("__rustango_archive_0123456789abcdef", "reserved"),
        ("_rustango_rebuild_orders", "reserved"),
        ("rustango_events", "reserved"),
        ("tmp_scratch", "reserved"),
        ("TMP_scratch", "reserved"),
        ("sqlite_master", "reserved"),
        // A through model's own table: a junction first.
        ("mt_post_tag", "reserved"),
        ("mt_post", "registered"),
        ("MT_Post", "registered"),
        ("dl1399_post_tags", "reserved"),
    ];
    for (table, want) in cases {
        let (res, n) = QueryCounter::scope(async {
            let r = DynModel::reflect(&id(table), &pool).await;
            (r, QueryCounter::current())
        })
        .await;
        let got = match res {
            Err(DynModelError::ReservedTable { .. }) => "reserved",
            Err(DynModelError::RegisteredTable { .. }) => "registered",
            other => panic!("{table}: {other:?}"),
        };
        assert_eq!((got, n), (want, 0), "{table}");
    }
    // Positive control: an allowed name reaches the catalog.
    let (res, n) = QueryCounter::scope(async {
        let r = DynModel::reflect(&id("dyn_absent"), &pool).await;
        (r, QueryCounter::current())
    })
    .await;
    assert!(
        matches!(res, Err(DynModelError::NotFound { .. })),
        "{res:?}"
    );
    assert!(n >= 1);
}

#[tokio::test]
async fn reflect_reads_every_portable_type_and_the_key() {
    let _g = live_lock().lock().await;
    let portable = [
        F::I16,
        F::I32,
        F::I64,
        F::F32,
        F::F64,
        F::Bool,
        F::String,
        F::DateTime,
        F::Date,
        F::Time,
        F::Uuid,
        F::Json,
        F::Decimal,
        F::Binary,
    ];
    for b in BACKENDS {
        let Some(pool) = b.pool().await else {
            b.skip_arm("reflect_reads_every_portable_type_and_the_key");
            continue;
        };
        let d = pool.dialect();
        let mut defs = vec![format!("{} BIGINT PRIMARY KEY", d.quote_ident("id"))];
        for (i, t) in portable.iter().enumerate() {
            defs.push(format!(
                "{} {}",
                d.quote_ident(&format!("c{i}")),
                d.column_type(*t, None)
            ));
        }
        defs.push(format!(
            "{} VARCHAR(200) NULL",
            d.quote_ident("password_hash")
        ));
        create(&pool, "dyn_all", &defs).await;
        let m = DynModel::reflect(&id("dyn_all"), &pool).await.unwrap();
        assert_eq!((m.table(), m.pk().unwrap().column), ("dyn_all", "id"));
        assert!(m
            .schema()
            .fields
            .iter()
            .all(|f| !f.primary_key || f.column == "id"));
        let pw = m.columns().find(|f| f.column == "password_hash").unwrap();
        assert!(pw.is_credential() && pw.nullable, "{b:?}");
        assert_eq!(pw.max_length, Some(200), "{b:?}");
        assert_eq!(m.columns().count(), portable.len() + 2);
        let kind = d.kind();
        for (i, ty) in portable.iter().enumerate() {
            // As the type map reads what each dialect writes.
            let want = match (kind, *ty) {
                (DialectKind::Mysql, F::Uuid) => F::String,
                (DialectKind::Sqlite, F::DateTime | F::Date | F::Time | F::Uuid | F::Json) => {
                    F::String
                }
                (DialectKind::Sqlite, F::I16 | F::I32 | F::Bool) => F::I64,
                (DialectKind::Sqlite, F::F32) => F::F64,
                (_, t) => t,
            };
            let f = m.columns().find(|f| f.column == format!("c{i}")).unwrap();
            assert_eq!(f.ty, want, "{b:?} {ty:?}");
        }
        drop_table(&pool, "dyn_all").await;
    }
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_rowid_and_text_keys() {
    let pool = Backend::Sqlite.pool().await.unwrap();
    create(
        &pool,
        "dyn_rowid",
        &cols(&pool, &[("id", "INTEGER PRIMARY KEY"), ("x", "TEXT")]),
    )
    .await;
    let m = DynModel::reflect(&id("dyn_rowid"), &pool).await.unwrap();
    assert!(m.pk().unwrap().auto);
    create(
        &pool,
        "dyn_code",
        &cols(&pool, &[("code", "TEXT PRIMARY KEY"), ("x", "TEXT")]),
    )
    .await;
    let m = DynModel::reflect(&id("dyn_code"), &pool).await.unwrap();
    let pk = m.pk().unwrap();
    assert_eq!((pk.column, pk.auto, pk.ty), ("code", false, F::String));
    // Leaving the one key out is a mistake, not a query-only table.
    let e = DynModel::reflect_with(
        &id("dyn_code"),
        ReflectOptions::default().skip(&["code"]),
        &pool,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(e, DynModelError::NoSinglePrimaryKey { .. }),
        "{e:?}"
    );
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn bad_column_names_and_types_need_skip() {
    let pool = Backend::Sqlite.pool().await.unwrap();
    create(
        &pool,
        "dyn_odd",
        &cols(
            &pool,
            &[
                ("id", "INTEGER PRIMARY KEY"),
                ("a__b", "TEXT"),
                ("g", "GEOGRAPHY"),
            ],
        ),
    )
    .await;
    let e = DynModel::reflect(&id("dyn_odd"), &pool).await.unwrap_err();
    assert!(
        matches!(e, DynModelError::InvalidName { what: "column", .. }),
        "{e:?}"
    );
    let opts = ReflectOptions::default().skip(&["a__b"]);
    let e = DynModel::reflect_with(&id("dyn_odd"), opts, &pool)
        .await
        .unwrap_err();
    assert!(matches!(e, DynModelError::UnsupportedType { .. }), "{e:?}");
    let opts = ReflectOptions::default().skip(&["a__b", "g"]);
    let m = DynModel::reflect_with(&id("dyn_odd"), opts, &pool)
        .await
        .unwrap();
    assert_eq!(m.columns().count(), 1);
    let opts = ReflectOptions::default().read_only(&["nope"]);
    let e = DynModel::reflect_with(&id("dyn_odd"), opts, &pool)
        .await
        .unwrap_err();
    assert!(matches!(e, DynModelError::UnknownField { .. }), "{e:?}");
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn options_set_secret_read_only_type_and_soft_delete() {
    let pool = Backend::Sqlite.pool().await.unwrap();
    create(
        &pool,
        "dyn_opts",
        &cols(
            &pool,
            &[
                ("id", "INTEGER PRIMARY KEY"),
                ("api_token", "TEXT"),
                ("note", "TEXT"),
                ("ref", "TEXT"),
                ("gone", "DATETIME NULL"),
            ],
        ),
    )
    .await;
    let opts = ReflectOptions::default()
        .not_secret(&["api_token"])
        .secret(&["note"])
        .read_only(&["note"])
        .ty("ref", F::Uuid)
        .soft_delete("gone");
    let m = DynModel::reflect_with(&id("dyn_opts"), opts, &pool)
        .await
        .unwrap();
    let f = |c: &str| m.columns().find(|f| f.column == c).unwrap();
    assert!(!f("api_token").is_credential());
    assert!(f("note").is_credential() && !f("note").editable);
    assert_eq!(f("ref").ty, F::Uuid);
    assert_eq!(m.schema().soft_delete_column, Some("gone"));
    // A soft-delete column must be a nullable timestamp.
    let e = DynModel::reflect_with(
        &id("dyn_opts"),
        ReflectOptions::default().soft_delete("note"),
        &pool,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(
            e,
            DynModelError::SpecMismatch {
                why: SpecMismatchKind::SoftDelete,
                ..
            }
        ),
        "{e:?}"
    );
    // Code cannot read an INTEGER key as JSON.
    let e = DynModel::reflect_with(
        &id("dyn_opts"),
        ReflectOptions::default().ty("id", F::Json),
        &pool,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(
            e,
            DynModelError::SpecMismatch {
                why: SpecMismatchKind::Type { .. },
                ..
            }
        ),
        "{e:?}"
    );
}

#[test]
fn spec_json_refuses_unknown_keys() {
    let ok =
        r#"{"table":"t","columns":[{"name":"id","ty":"i64","nullable":false,"primary_key":true}]}"#;
    let spec: DynModelSpec = serde_json::from_str(ok).unwrap();
    assert_eq!(spec.columns[0].ty, DynType::I64);
    for bad in [
        r#"{"table":"t","schema":"public","columns":[]}"#,
        r#"{"table":"t","columns":[{"name":"id","ty":"i64","nullable":false,"primary_key":true,"not_secret":true}]}"#,
        r#"{"table":"a b","columns":[]}"#,
        r#"{"table":"t","columns":[{"name":"a__b","ty":"i64","nullable":false,"primary_key":true}]}"#,
    ] {
        assert!(serde_json::from_str::<DynModelSpec>(bad).is_err(), "{bad}");
    }
}

#[tokio::test]
async fn spec_is_checked_against_the_live_table() {
    let _g = live_lock().lock().await;
    for b in BACKENDS {
        let Some(pool) = b.pool().await else {
            b.skip_arm("spec_is_checked_against_the_live_table");
            continue;
        };
        let d = pool.dialect();
        create(
            &pool,
            "dyn_spec",
            &[
                format!("{} BIGINT PRIMARY KEY", d.quote_ident("id")),
                format!("{} VARCHAR(20) NOT NULL UNIQUE", d.quote_ident("code")),
                format!(
                    "{} {} NOT NULL",
                    d.quote_ident("ext"),
                    d.column_type(F::Uuid, None)
                ),
                format!("{} VARCHAR(100) NULL", d.quote_ident("password_hash")),
                format!("{} BIGINT NOT NULL", d.quote_ident("n")),
            ],
        )
        .await;
        let c = |n: &str, t| DynColumn::new(id(n), t);
        let spec = |cols: Vec<DynColumn>| DynModelSpec::new(id("dyn_spec"), cols);
        let ok = spec(vec![
            c("id", DynType::I64).primary_key(),
            c("ext", DynType::Uuid),
            c("password_hash", DynType::String).nullable(),
            c("n", DynType::I64).secret(),
        ]);
        let m = DynModel::from_spec(&ok, ReflectOptions::default(), &pool)
            .await
            .unwrap();
        assert_eq!(m.columns().count(), 4, "extra live columns are left out");
        let f = |c: &str| m.columns().find(|f| f.column == c).unwrap();
        assert!(
            f("password_hash").is_credential(),
            "spec secret: false keeps the name check"
        );
        assert!(f("n").is_credential());
        assert_eq!(f("ext").ty, F::Uuid);
        // A unique NOT NULL column may be the key.
        let alt = spec(vec![c("code", DynType::String).primary_key()]);
        let m = DynModel::from_spec(&alt, ReflectOptions::default(), &pool)
            .await
            .unwrap();
        assert_eq!(m.pk().unwrap().column, "code");
        let why = |s: DynModelSpec| {
            let pool = pool.clone();
            async move {
                match DynModel::from_spec(&s, ReflectOptions::default(), &pool).await {
                    Err(DynModelError::SpecMismatch { why, .. }) => why,
                    other => panic!("{other:?}"),
                }
            }
        };
        assert_eq!(
            why(spec(vec![c("n", DynType::I64).primary_key()])).await,
            SpecMismatchKind::PrimaryKey,
            "{b:?}"
        );
        assert!(
            matches!(
                why(spec(vec![c("id", DynType::Json).primary_key()])).await,
                SpecMismatchKind::Type { .. }
            ),
            "{b:?}"
        );
        assert_eq!(
            why(spec(vec![
                c("id", DynType::I64).primary_key(),
                c("ext", DynType::Uuid).nullable()
            ]))
            .await,
            SpecMismatchKind::Nullable { live: false }
        );
        assert_eq!(
            why(spec(vec![
                c("id", DynType::I64).primary_key(),
                c("nope", DynType::I64)
            ]))
            .await,
            SpecMismatchKind::Missing
        );
        assert_eq!(
            why(spec(vec![
                c("id", DynType::I64).primary_key(),
                c("code", DynType::String).max_length(21)
            ]))
            .await,
            SpecMismatchKind::MaxLength { live: 20 },
            "{b:?}"
        );
        drop_table(&pool, "dyn_spec").await;
    }
}

/// Repeats and key count are refused before any SQL.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn spec_shape_errors_need_no_sql() {
    let pool = Backend::Sqlite.pool().await.unwrap();
    let c = |n: &str| DynColumn::new(id(n), DynType::I64);
    for (spec, dup) in [
        (
            DynModelSpec::new(id("dyn_x"), vec![c("id").primary_key(), c("id")]),
            true,
        ),
        (DynModelSpec::new(id("dyn_x"), vec![c("a"), c("b")]), false),
    ] {
        let (res, n) = QueryCounter::scope(async {
            let r = DynModel::from_spec(&spec, ReflectOptions::default(), &pool).await;
            (r, QueryCounter::current())
        })
        .await;
        match res {
            Err(DynModelError::SpecMismatch {
                why: SpecMismatchKind::Duplicate,
                ..
            }) if dup => {}
            Err(DynModelError::NoSinglePrimaryKey { .. }) if !dup => {}
            other => panic!("{other:?}"),
        }
        assert_eq!(n, 0);
    }
}

/// Same shape on two pools is one schema; a flag makes another.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn shapes_intern_by_content() {
    let _g = live_lock().lock().await;
    let (a, b) = (
        matrix::sqlite_file_pool().await,
        matrix::sqlite_file_pool().await,
    );
    for p in [&a, &b] {
        create(
            p,
            "dyn_same",
            &cols(p, &[("id", "INTEGER PRIMARY KEY"), ("label", "TEXT")]),
        )
        .await;
    }
    let used = model::interner().used();
    let ma = DynModel::reflect(&id("dyn_same"), &a).await.unwrap();
    let mb = DynModel::reflect(&id("dyn_same"), &b).await.unwrap();
    assert!(ptr::eq(ma.schema(), mb.schema()));
    let secret = ReflectOptions::default().secret(&["label"]);
    let ms = DynModel::reflect_with(&id("dyn_same"), secret, &a)
        .await
        .unwrap();
    assert!(
        !ptr::eq(ma.schema(), ms.schema()),
        "secret is part of the key"
    );
    assert!(model::interner().used() > used);

    // Full: known shapes serve, new ones are refused.
    let old = model::interner().set_cap(model::interner().used());
    let again = DynModel::reflect(&id("dyn_same"), &b).await;
    let ro = ReflectOptions::default().read_only(&["label"]);
    let new = DynModel::reflect_with(&id("dyn_same"), ro, &a).await;
    model::interner().set_cap(old);
    assert!(ptr::eq(again.unwrap().schema(), ma.schema()));
    assert!(
        matches!(new, Err(DynModelError::InternLimit { .. })),
        "{new:?}"
    );
}

/// The fixture's pairs: one table name, two shapes, two models.
#[tokio::test]
async fn one_table_name_reflects_per_pool() {
    let _g = live_lock().lock().await;
    for p in super::fixture::pairs("one_table_name_reflects_per_pool").await {
        for (pool, col) in [(&p.ddl[0], "only_a"), (&p.ddl[1], "only_b")] {
            create(
                pool,
                "dyn_pair",
                &cols(pool, &[("id", "INTEGER PRIMARY KEY"), (col, "INTEGER")]),
            )
            .await;
        }
        for (pool, col) in [(&p.a, "only_a"), (&p.b, "only_b")] {
            let m = DynModel::reflect(&id("dyn_pair"), pool).await.unwrap();
            let names: Vec<&str> = m.columns().map(|f| f.column).collect();
            assert_eq!(names, ["id", col], "{}", p.label);
        }
        for pool in &p.ddl {
            drop_table(pool, "dyn_pair").await;
        }
    }
}

/// A spec built in code meets the same column rule as one read from JSON.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_spec_column_with_a_lookup_separator_is_refused_without_sql() {
    let pool = Backend::Sqlite.pool().await.unwrap();
    let spec = DynModelSpec::new(
        id("dyn_absent"),
        vec![DynColumn::new(id("a__b"), DynType::I64).primary_key()],
    );
    let (res, n) = QueryCounter::scope(async {
        let r = DynModel::from_spec(&spec, ReflectOptions::default(), &pool).await;
        (r, QueryCounter::current())
    })
    .await;
    assert!(
        matches!(res, Err(DynModelError::InvalidName { what: "column", .. })),
        "{res:?}"
    );
    assert_eq!(n, 0);
}
