//! Every call on every backend and tenant mode this build can reach.
//! `MYSQL_TEST_URL` may name MySQL or MariaDB.

#[cfg(feature = "tenancy")]
use crate::DynSpecs;
use chrono::NaiveDate;
use rustango::testkit;
use std::any::Any;
use std::sync::atomic::AtomicUsize;

use rustango::core::FieldType;
use rustango::sql::{raw_execute_pool, DialectKind, FetcherPool as _, Pool};
use rustango::testkit::matrix::{live_lock, sqlite_file_pool};
#[cfg(any(feature = "postgres", feature = "mysql"))]
use rustango::testkit::matrix::{Backend, ScratchDb};
use serde_json::{json, Map, Value};

use super::*;
use crate::{
    DynCheck, DynCondition, DynExpr, DynIndexMethod, DynModel, DynOp, DynStep, DynType, DynValue,
    ReflectOptions,
};

/// One place tables can be made in; `_keep` drops its database.
pub(super) struct Place {
    pub(super) label: &'static str,
    pub(super) editor: TableEditor,
    /// A neighbour on the same server: the other tenant, when there is one.
    pub(super) other: Option<TableEditor>,
    /// The same database from another server, with connections of its own.
    pub(super) server: Option<TableEditor>,
    /// For raw DDL in tests.
    pub(super) ddl: Pool,
    _keep: Box<dyn Any + Send>,
}

/// Raw DDL. SQLite runs a cached `ALTER TABLE` as it was first read, so each
/// text is new.
pub(super) async fn raw(sql: &str, pool: &Pool) {
    static N: AtomicUsize = AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let sql = format!("{sql} /* {n} */");
    raw_execute_pool(&sql, Vec::new(), pool).await.unwrap();
}

fn rules() -> TableRules {
    TableRules::new("ud_").unwrap()
}

pub(super) async fn own(label: &'static str, pool: Pool, keep: Box<dyn Any + Send>) -> Place {
    testkit::create_tables_for::<DynTable>(&pool).await.unwrap();
    testkit::create_tables_for::<DynChange>(&pool)
        .await
        .unwrap();
    testkit::create_tables_for::<DynImport>(&pool)
        .await
        .unwrap();
    testkit::create_tables_for::<DynRefresh>(&pool)
        .await
        .unwrap();
    testkit::create_tables_for::<DynSavedFormula>(&pool)
        .await
        .unwrap();
    Place {
        label,
        editor: TableEditor::new(&rules(), &pool).unwrap(),
        other: None,
        server: None,
        ddl: pool,
        _keep: keep,
    }
}

#[cfg(feature = "tenancy")]
async fn tenant<DB: rustango::tenancy::TenantDb>(
    label: &'static str,
    tt: Option<rustango::testkit::two_tenants::TwoTenants<DB>>,
) -> Option<Place> {
    use rustango::core::Model as _;
    use rustango::testkit::two_tenants::Side;
    let tt = tt?;
    tt.create_tables(&[
        DynTable::SCHEMA,
        DynChange::SCHEMA,
        DynImport::SCHEMA,
        DynRefresh::SCHEMA,
        DynSavedFormula::SCHEMA,
    ])
    .await
    .unwrap();
    let on = async |s| {
        TableEditor::for_tenant(&rules(), tt.pools(), tt.org(s))
            .await
            .unwrap()
    };
    let again = DB::connect_registry(tt.registry_url()).await.unwrap();
    let again = rustango::tenancy::TenantPools::new(again);
    #[cfg(feature = "postgres")]
    let again = {
        use rustango::auth::signed_cookie::SessionSecret;
        use rustango::testkit::two_tenants::ROLE_SECRET;
        let secret = SessionSecret::from_bytes(ROLE_SECRET.to_vec());
        again.login_secrets(rustango::tenancy::logins::LoginDeriver::new(secret, None))
    };
    let again = std::sync::Arc::new(again);
    let server = TableEditor::for_tenant(&rules(), &again, tt.org(Side::A))
        .await
        .unwrap();
    Some(Place {
        label,
        server: Some(server),
        editor: on(Side::A).await,
        other: Some(on(Side::B).await),
        ddl: tt.pools().ddl_pool(tt.org(Side::A)).await.unwrap(),
        _keep: Box::new(tt),
    })
}

pub(super) async fn places(test: &str) -> Vec<Place> {
    let mut out = Vec::new();
    out.push(own("sqlite", sqlite_file_pool().await, Box::new(())).await);
    #[cfg(any(feature = "postgres", feature = "mysql"))]
    for (label, backend) in [
        #[cfg(feature = "postgres")]
        ("postgres", Backend::Postgres),
        #[cfg(feature = "mysql")]
        ("mysql", Backend::MySql),
    ] {
        if let Some(url) = backend.admin_url(test) {
            let db = ScratchDb::create(&url, "tapi_dyn").await;
            let pool = Pool::connect(db.url()).await.unwrap();
            let again = Pool::connect(db.url()).await.unwrap();
            let mut place = own(label, pool, Box::new(db)).await;
            place.server = Some(TableEditor::new(&rules(), &again).unwrap());
            out.push(place);
        }
    }
    #[cfg(feature = "tenancy")]
    {
        use rustango::sql::sqlx;
        use rustango::testkit::two_tenants::TwoTenants as T;
        out.extend(
            tenant(
                "sqlite tenant",
                T::<sqlx::Sqlite>::database(test).await.unwrap(),
            )
            .await,
        );
        #[cfg(feature = "mysql")]
        out.extend(
            tenant(
                "mysql tenant",
                T::<sqlx::MySql>::database(test).await.unwrap(),
            )
            .await,
        );
        #[cfg(feature = "postgres")]
        {
            let pg = T::<sqlx::Postgres>::database(test).await.unwrap();
            out.extend(tenant("pg database tenant", pg).await);
            let pg = T::<sqlx::Postgres>::schema(test).await.unwrap();
            out.extend(tenant("pg schema tenant", pg).await);
        }
    }
    let labels: Vec<_> = out.iter().map(|p| p.label).collect();
    println!("{test} on {labels:?}");
    out
}

pub(super) fn id(name: &str) -> DynIdent {
    DynIdent::new(name).unwrap()
}

pub(super) fn col(name: &str, ty: DynType) -> DynColumn {
    DynColumn::new(id(name), ty)
}

pub(super) fn text(name: &str, n: u32) -> DynColumn {
    col(name, DynType::String).max_length(n)
}

pub(super) fn table(name: &str, columns: Vec<DynColumn>) -> DynModelSpec {
    let mut all = vec![DynColumn::id(id("id"))];
    all.extend(columns);
    DynModelSpec::new(id(name), all)
}

fn c(name: &str) -> DynExpr {
    DynExpr::column(id(name))
}

pub(super) fn row(v: Value) -> Map<String, Value> {
    v.as_object().unwrap().clone()
}

pub(super) async fn model(e: &TableEditor, name: &str) -> DynModel {
    e.model(name, ReflectOptions::default()).await.unwrap()
}

async fn live(e: &TableEditor, name: &str) -> bool {
    match DynModel::reflect(&id(name), e.pool()).await {
        Ok(_) => true,
        Err(DynModelError::NotFound { .. }) => false,
        Err(e) => panic!("{e}"),
    }
}

/// `$e` failed with this variant.
macro_rules! refused {
    ($e:expr, $variant:ident, $at:expr) => {
        match $e {
            Err(e @ DynModelError::$variant { .. }) => e.to_string(),
            Err(e) => panic!("{}: {e:?}", $at),
            Ok(_) => panic!("{}: not refused", $at),
        }
    };
}
pub(super) use refused;

/// All types, defaults, a relation, a one-to-one, indexes and checks.
#[tokio::test]
async fn a_table_with_everything_is_made_and_used() {
    let _g = live_lock().lock().await;
    for p in places("a_table_with_everything_is_made_and_used").await {
        let (e, at) = (&p.editor, p.label);
        let shops = table("ud_shops", vec![text("name", 50).unique()]);
        let made = e.create(&shops, "Shops").await.unwrap();
        assert_eq!((made.version, made.state), (1, DynState::Ready), "{at}");
        assert_eq!(made.label, "Shops");
        let day = NaiveDate::from_ymd_opt(2026, 1, 2).unwrap();
        let mut spec = table(
            "ud_sales",
            vec![
                col("shop", DynType::I64).references(id("ud_shops"), DynOnDelete::Cascade),
                col("main", DynType::I64)
                    .nullable()
                    .unique()
                    .references(id("ud_shops"), DynOnDelete::SetNull),
                col("small", DynType::I16).default(3),
                col("mid", DynType::I32).default(-4),
                col("big", DynType::I64).default(5_000_000_000_i64),
                col("f", DynType::F64).default(1.5),
                col("f4", DynType::F32).default(0.5),
                col("yes", DynType::Bool).default(true),
                text("kind", 40)
                    .default("it's a \"new\" ü::one")
                    .choices(vec!["it's a \"new\" ü::one".to_owned(), "old".to_owned()]),
                col("note", DynType::String).default("-"),
                col("price", DynType::Decimal)
                    .decimal(12, 2)
                    .default("9.50".parse::<rust_decimal::Decimal>().unwrap()),
                col("day", DynType::Date).default(day),
                col("at_time", DynType::Time)
                    .default(chrono::NaiveTime::from_hms_opt(7, 8, 9).unwrap()),
                col("made", DynType::DateTime).default_now(),
                col("fixed", DynType::DateTime).default(
                    "2026-01-02T03:04:05Z"
                        .parse::<chrono::DateTime<chrono::Utc>>()
                        .unwrap(),
                ),
                col("extra", DynType::Json).nullable(),
                col("tag", DynType::Uuid).nullable(),
                col("raw", DynType::Binary).nullable(),
            ],
        )
        .index(DynIndex::new(
            id("ud_sales_kind_day"),
            vec![id("kind"), id("day")],
        ))
        .index(DynIndex::new(id("ud_sales_uniq"), vec![id("shop"), id("mid")]).unique())
        .check(DynCheck::new(
            id("ud_sales_price"),
            c("price").compare(DynOp::Gte, DynExpr::value(0)),
        ));
        if e.target.kind() == DialectKind::Postgres {
            spec = spec
                .index(
                    DynIndex::new(id("ud_sales_gin"), vec![id("extra")])
                        .method(DynIndexMethod::Gin),
                )
                .index(DynIndex::new(id("ud_sales_inc"), vec![id("big")]).include(vec![id("mid")]));
        }
        e.create(&spec, "")
            .await
            .unwrap_or_else(|x| panic!("{at}: {x}"));
        assert_eq!(e.list().await.unwrap().len(), 2, "{at}");

        let shop = model(e, "ud_shops").await;
        let shop = shop
            .insert(&row(json!({"name": "one"})), e.pool())
            .await
            .unwrap()
            .into_map();
        let sales = model(e, "ud_sales").await;
        let got = sales
            .insert(&row(json!({"shop": shop["id"]})), e.pool())
            .await
            .unwrap_or_else(|x| panic!("{at}: {x}"))
            .into_map();
        assert_eq!(got["small"], 3, "{at}");
        assert_eq!(got["mid"], -4, "{at}");
        assert_eq!(got["big"], 5_000_000_000_i64, "{at}");
        assert_eq!(got["f"], 1.5, "{at}");
        assert_eq!(got["yes"], true, "{at}");
        assert_eq!(got["kind"], "it's a \"new\" ü::one", "{at}");
        assert_eq!(got["note"], "-", "{at}");
        assert_eq!(got["price"], "9.50", "{at}");
        assert_eq!(got["day"], "2026-01-02", "{at}");
        assert!(
            got["made"].is_string()
                && got["fixed"]
                    .as_str()
                    .unwrap()
                    .starts_with("2026-01-02T03:04:05"),
            "{at}: {got:?}"
        );
        // The database keeps the rule, whoever writes.
        let below = row(json!({"shop": shop["id"], "mid": 1, "price": "-1"}));
        assert!(sales.insert(&below, e.pool()).await.is_err(), "{at}");
        let twice = sales
            .insert(&row(json!({"shop": shop["id"]})), e.pool())
            .await;
        assert!(twice.is_err(), "{at}");
        let lost = sales
            .insert(&row(json!({"shop": 99, "mid": 2})), e.pool())
            .await;
        assert!(lost.is_err(), "{at}");
        // The delete rule runs.
        let shops = model(e, "ud_shops").await;
        assert!(shops
            .delete(shop["id"].as_i64().unwrap(), e.pool())
            .await
            .unwrap());
        assert!(
            sales.objects().fetch(e.pool()).await.unwrap().is_empty(),
            "{at}"
        );
    }
}

/// "Saved" means the table exists: each refusal leaves neither row nor table.
#[tokio::test]
async fn a_refused_table_leaves_nothing() {
    let _g = live_lock().lock().await;
    for p in places("a_refused_table_leaves_nothing").await {
        let (e, at) = (&p.editor, p.label);
        let empty = DynModelSpec::new(id("ud_t"), Vec::new());
        assert!(refused!(e.create(&empty, "").await, InvalidSpec, at).contains("no columns"));
        let keyless = DynModelSpec::new(id("ud_t"), vec![col("a", DynType::I64)]);
        assert!(refused!(e.create(&keyless, "").await, InvalidSpec, at).contains("key"));
        refused!(e.create(&table("orders", vec![]), "").await, Prefix, at);
        refused!(e.create(&table("ud_", vec![]), "").await, Prefix, at);
        refused!(e.create(&table("ud_T", vec![]), "").await, InvalidSpec, at);
        let bad = [
            col("A", DynType::I64),
            col("password", DynType::String),
            text("x", 3).default("four"),
            col("x", DynType::Bool).default(1),
            col("x", DynType::Decimal),
            col("x", DynType::I64).auto(),
            col("x", DynType::I64).references(id("ud_none"), DynOnDelete::Cascade),
            col("x", DynType::I64).references(id("ud_t"), DynOnDelete::SetNull),
            text("x", 3).default("a\0b"),
        ];
        for bad in bad {
            let what = format!("{at}: {bad:?}");
            refused!(
                e.create(&table("ud_t", vec![bad]), "").await,
                InvalidSpec,
                what
            );
        }
        let desc = {
            let mut i = DynIndex::new(id("ud_t_i"), vec![id("id")]);
            i.columns[0].desc = true;
            i
        };
        for i in [desc, DynIndex::new(id("ud_t_i"), vec![id("nope")])] {
            refused!(
                e.create(&table("ud_t", vec![]).index(i), "").await,
                InvalidSpec,
                at
            );
        }
        assert!(e.list().await.unwrap().is_empty(), "{at}");
        assert!(!live(e, "ud_t").await, "{at}");
        // The database's own refusal, after the row was claimed.
        let q = |s: &str| p.ddl.dialect().quote_ident(s);
        let sql = format!("CREATE VIEW {} AS SELECT 1 AS {}", q("ud_v"), q("x"));
        raw(&sql, &p.ddl).await;
        let taken = e.create(&table("ud_v", vec![]), "").await;
        assert!(
            matches!(
                taken,
                Err(DynModelError::Ddl { .. } | DynModelError::Exists { .. })
            ),
            "{at}: {taken:?}"
        );
        assert!(e.list().await.unwrap().is_empty(), "{at}");
        // One table, and one that somebody else made.
        e.create(&table("ud_t", vec![]), "").await.unwrap();
        refused!(e.create(&table("ud_t", vec![]), "").await, Exists, at);
        let sql = format!(
            "CREATE TABLE {} ({} INTEGER PRIMARY KEY)",
            q("ud_u"),
            q("id")
        );
        raw(&sql, &p.ddl).await;
        refused!(e.create(&table("ud_u", vec![]), "").await, Exists, at);
        // What the other tables say no to, on databases that would not.
        let wrong = text("x", 9).references(id("ud_t"), DynOnDelete::Cascade);
        let why = refused!(
            e.create(&table("ud_w", vec![wrong]), "").await,
            InvalidSpec,
            at
        );
        assert!(why.contains("the type of the key"), "{at}: {why}");
        let named = DynIndex::new(id("ud_t"), vec![id("id")]);
        let why = e.create(&table("ud_w", vec![]).index(named), "").await;
        assert!(
            refused!(why, NameTaken, at).contains("is used by table ud_t"),
            "{at}"
        );
        assert_eq!(e.list().await.unwrap().len(), 1, "{at}");
    }
}

/// Each kind of change, with rows in the table, and its history.
#[tokio::test]
async fn a_table_changes_step_by_step() {
    let _g = live_lock().lock().await;
    for p in places("a_table_changes_step_by_step").await {
        let (e, at) = (&p.editor, p.label);
        let t = id("ud_t");
        let ok = |r: Result<DynTable, DynModelError>| r.unwrap_or_else(|x| panic!("{at}: {x:?}"));
        ok(e.create(&table("ud_p", vec![]), "").await);
        ok(e.create(
            &table(
                "ud_t",
                vec![text("name", 20), col("n", DynType::I32).nullable()],
            ),
            "",
        )
        .await);
        // A required column without a default: only while the table is empty.
        ok(e.add_column(&t, col("early", DynType::I64)).await);
        let m = model(e, "ud_t").await;
        m.insert(
            &row(json!({"name": "a", "early": 1, "n": 70_000})),
            e.pool(),
        )
        .await
        .unwrap();
        m.insert(&row(json!({"name": "b", "early": 2})), e.pool())
            .await
            .unwrap();
        let why = refused!(
            e.add_column(&t, col("late", DynType::I64)).await,
            InvalidSpec,
            at
        );
        assert!(why.contains("has rows"), "{why}");
        ok(e.add_column(&t, col("late", DynType::I64).default(7)).await);
        ok(e.add_column(
            &t,
            col("p", DynType::I64)
                .nullable()
                .references(id("ud_p"), DynOnDelete::Restrict),
        )
        .await);
        ok(e.add_column(&t, text("u", 10).nullable().unique()).await);

        // Wider needs no word, narrower does, and never past its rows.
        ok(
            e.change_column(&t, text("name", 60).default("x"), DataLoss::Refuse)
                .await,
        );
        ok(
            e.change_column(&t, col("n", DynType::I64).nullable(), DataLoss::Refuse)
                .await,
        );
        let small = col("n", DynType::I16).nullable();
        refused!(
            e.change_column(&t, small.clone(), DataLoss::Refuse).await,
            WouldLoseData,
            at
        );
        refused!(
            e.change_column(&t, small, DataLoss::Allow).await,
            InvalidSpec,
            at
        );
        ok(
            e.change_column(&t, col("n", DynType::I32).nullable(), DataLoss::Allow)
                .await,
        );
        refused!(
            e.change_column(&t, col("n", DynType::Bool).nullable(), DataLoss::Allow)
                .await,
            InvalidSpec,
            at
        );
        refused!(
            e.change_column(&t, col("n", DynType::I32), DataLoss::Refuse)
                .await,
            InvalidSpec,
            at
        );
        ok(
            e.change_column(&t, col("late", DynType::I64).nullable(), DataLoss::Refuse)
                .await,
        );
        ok(e.change_column(
            &t,
            col("late", DynType::I64).unique().nullable(),
            DataLoss::Refuse,
        )
        .await
        .or_else(|x| match x {
            // Two rows hold 7: refused, and nothing stays.
            DynModelError::Ddl { .. } => Ok(DynTable::blank("ud_t")),
            x => Err(x),
        }));
        assert!(e.get("ud_t").await.unwrap().pending.is_none(), "{at}");
        ok(
            e.change_column(&t, col("early", DynType::I64).unique(), DataLoss::Refuse)
                .await,
        );
        ok(
            e.change_column(&t, col("early", DynType::I64), DataLoss::Refuse)
                .await,
        );
        ok(e.change_column(
            &t,
            col("p", DynType::I64)
                .nullable()
                .references(id("ud_p"), DynOnDelete::SetNull),
            DataLoss::Refuse,
        )
        .await);

        ok(e.add_index(
            &t,
            DynIndex::new(id("ud_t_i"), vec![id("name"), id("early")]).unique(),
        )
        .await);
        refused!(
            e.drop_column(&t, &id("name"), DataLoss::Allow).await,
            StillUsed,
            at
        );
        ok(e.drop_index(&t, &id("ud_t_i")).await);
        refused!(
            e.drop_column(&t, &id("name"), DataLoss::Refuse).await,
            WouldLoseData,
            at
        );
        ok(e.drop_column(&t, &id("name"), DataLoss::Allow).await);
        ok(e.drop_column(&t, &id("p"), DataLoss::Allow).await);
        ok(e.drop_column(&t, &id("u"), DataLoss::Allow).await);
        refused!(
            e.drop_column(&t, &id("id"), DataLoss::Allow).await,
            InvalidSpec,
            at
        );

        // The same step again, on pooled connections that saw the column before.
        for _ in 0..4 {
            let again = col("again", DynType::I64).nullable();
            ok(e.add_column(&t, again).await);
            let m = model(e, "ud_t").await;
            let read = || async { m.objects().fetch(e.pool()).await.unwrap() };
            tokio::join!(read(), read(), read(), read(), read());
            ok(e.drop_column(&t, &id("again"), DataLoss::Allow).await);
        }

        let m = model(e, "ud_t").await;
        let rows = m
            .objects()
            .order_by_asc("id")
            .fetch(e.pool())
            .await
            .unwrap();
        assert_eq!(
            (rows[0].get("n"), rows[0].get("late")),
            (Some(&json!(70_000)), Some(&json!(7))),
            "{at}"
        );
        assert!(rows[0].get("name").is_none());

        let now = e.get("ud_t").await.unwrap();
        let history = e.history("ud_t", 100).await.unwrap();
        assert_eq!(i64::try_from(history.len()).unwrap(), now.version, "{at}");
        assert_eq!(history[0].after, Some(now.spec), "{at}");
        assert_eq!(
            history[0].steps,
            json!([DynStep::DropColumn(id("again"))]),
            "{at}"
        );
        assert_eq!(history.last().unwrap().before, None);

        // From an old copy of the spec: refused.
        let old = table("ud_t", vec![]);
        refused!(e.apply(&old, &old, DataLoss::Allow).await, Stale, at);
    }
}

/// Conditions follow a renamed column, relations a renamed table.
#[tokio::test]
async fn a_rename_reaches_every_use() {
    let _g = live_lock().lock().await;
    for p in places("a_rename_reaches_every_use").await {
        let (e, at) = (&p.editor, p.label);
        let ok = |r: Result<DynTable, DynModelError>| r.unwrap_or_else(|x| panic!("{at}: {x:?}"));
        let kind = e.target.kind();
        let mut spec = table("ud_a", vec![col("n", DynType::I64), text("s", 9).unique()])
            .check(DynCheck::new(
                id("ud_a_n"),
                c("n").compare(DynOp::Gt, DynExpr::value(0)),
            ))
            .index(DynIndex::new(id("ud_a_i"), vec![id("n")]));
        let only = DynIndex::new(id("ud_a_only"), vec![id("s")])
            .unique()
            .only(c("n").compare(DynOp::Lt, DynExpr::value(10)));
        if kind == DialectKind::Mysql {
            let refused = refused!(
                e.create(&spec.clone().index(only), "").await,
                InvalidSpec,
                at
            );
            assert!(refused.contains("condition"), "{refused}");
        } else {
            spec = spec.index(only);
        }
        ok(e.create(&spec, "").await);
        ok(e.create(
            &table(
                "ud_b",
                vec![col("a", DynType::I64).references(id("ud_a"), DynOnDelete::Cascade)],
            ),
            "",
        )
        .await);
        ok(e.rename_column(&id("ud_a"), &id("n"), &id("size")).await);
        ok(e.rename_table(&id("ud_a"), &id("ud_c")).await);
        let now = e.get("ud_c").await.unwrap();
        assert_eq!(now.version, 3, "{at}");
        let now = now.table_spec().unwrap();
        assert_eq!(now.uses_of_column("n"), Vec::<String>::new());
        assert!(now.uses_of_column("size").len() >= 2, "{at}");
        assert!(!live(e, "ud_a").await && live(e, "ud_c").await, "{at}");
        let b = e.get("ud_b").await.unwrap();
        assert_eq!(b.version, 2, "{at}");
        let to = b
            .table_spec()
            .unwrap()
            .column("a")
            .unwrap()
            .references
            .clone();
        assert_eq!(to.unwrap().table, id("ud_c"), "{at}");
        let m = model(e, "ud_c").await;
        assert!(
            m.insert(&row(json!({"size": -1, "s": "x"})), e.pool())
                .await
                .is_err(),
            "{at}"
        );
        m.insert(&row(json!({"size": 1, "s": "x"})), e.pool())
            .await
            .unwrap();
        // It still changes after both, and the old name is free.
        ok(e.change_column(&id("ud_c"), text("s", 9), DataLoss::Refuse)
            .await);
        ok(e.drop_index(&id("ud_c"), &id("ud_a_i")).await);
        let again = ok(e
            .create(&table("ud_a", vec![text("s", 9).unique()]), "")
            .await);
        assert!(again.version > 3, "{at}: {}", again.version);
        refused!(e.rename_table(&id("ud_c"), &id("ud_a")).await, Exists, at);
        // A name that hid a column hides it after a rename too.
        ok(e.add_column(&id("ud_a"), text("password", 9).nullable())
            .await);
        let hid = ok(e
            .rename_column(&id("ud_a"), &id("password"), &id("word"))
            .await);
        assert!(
            hid.table_spec().unwrap().column("word").unwrap().secret,
            "{at}"
        );
    }
}

/// Every kind of part a table can have, each with a made name but one.
fn with_parts(name: &str) -> DynModelSpec {
    let free = |_: &str| false;
    let spec = table(
        name,
        vec![
            col("n", DynType::I64).nullable(),
            text("s", 9).unique(),
            col("up", DynType::I64)
                .nullable()
                .references(id("ud_x"), DynOnDelete::Cascade),
            col("one", DynType::I64)
                .nullable()
                .unique()
                .references(id("ud_x"), DynOnDelete::Cascade),
        ],
    );
    let on = |s: &DynModelSpec, c: &str| DynIndex::on(s, vec![id(c)], &free);
    let index = on(&spec, "n");
    let link = on(&spec, "up");
    let spec = spec.index(index).index(link);
    let positive = c("n").compare(DynOp::Gt, DynExpr::value(0));
    let check = DynCheck::named(&spec, "is_positive", positive, &free);
    spec.check(check)
}

fn names_of(spec: &DynModelSpec) -> Vec<String> {
    spec.part_names().map(ToString::to_string).collect()
}

/// A new table may have the old name, and all the same parts.
#[tokio::test]
async fn made_names_follow_a_rename() {
    let _g = live_lock().lock().await;
    for p in places("made_names_follow_a_rename").await {
        let (e, at) = (&p.editor, p.label);
        let ok = |r: Result<DynTable, DynModelError>| r.unwrap_or_else(|x| panic!("{at}: {x:?}"));
        let (a, z) = (id("ud_a"), id("ud_z"));
        ok(e.create(&table("ud_x", vec![]), "").await);
        ok(e.create(&with_parts("ud_a"), "").await);
        // A developer's own name stays.
        let mine = DynIndex::new(id("ud_mine"), vec![id("s"), id("n")]);
        ok(e.add_index(&a, mine).await);
        let one = row(json!({"n": 1, "s": "x"}));
        model(e, "ud_a").await.insert(&one, e.pool()).await.unwrap();

        ok(e.rename_table(&a, &z).await);
        let named = names_of(&e.get("ud_z").await.unwrap().table_spec().unwrap());
        for name in ["ud_z_n_idx", "ud_z_up_idx", "ud_z_is_positive", "ud_mine"] {
            assert!(named.contains(&name.to_owned()), "{at}: {named:?}");
        }
        ok(e.create(&with_parts("ud_a"), "").await);

        ok(e.rename_column(&z, &id("n"), &id("size")).await);
        ok(e.rename_column(&z, &id("up"), &id("parent")).await);
        ok(e.rename_column(&z, &id("s"), &id("word")).await);
        ok(e.rename_column(&z, &id("one"), &id("only")).await);
        let now = e.get("ud_z").await.unwrap().table_spec().unwrap();
        let named = names_of(&now);
        for name in ["ud_z_size_idx", "ud_z_parent_idx", "ud_mine"] {
            assert!(named.contains(&name.to_owned()), "{at}: {named:?}");
        }
        // The old names of the columns are free for new ones.
        for mut c in with_parts("ud_z").columns.into_iter().skip(1) {
            c.nullable = true;
            ok(e.add_column(&z, c).await);
        }
        for c in ["n", "up"] {
            let index = DynIndex::on(&now, vec![id(c)], &|_| false);
            ok(e.add_index(&z, index).await);
        }

        // What the parts do is still done, and the row is there.
        let m = model(e, "ud_z").await;
        for bad in [
            json!({"size": -1, "word": "y"}),
            json!({"size": 1, "word": "x"}),
            json!({"size": 1, "word": "y", "parent": 99}),
            json!({"size": 1, "word": "y", "only": 99}),
        ] {
            assert!(
                m.insert(&row(bad.clone()), e.pool()).await.is_err(),
                "{at}: {bad}"
            );
        }
        assert_eq!(m.objects().count(e.pool()).await.unwrap(), 1, "{at}");
    }
}

/// A rule is told by its name and formula, but not one over a column the
/// reader may not see.
#[tokio::test]
async fn a_rule_over_a_hidden_column_is_not_told() {
    let pool = sqlite_file_pool().await;
    let p = own("sqlite", pool, Box::new(())).await;
    p.editor.create(&table("ud_x", vec![]), "").await.unwrap();
    p.editor.create(&with_parts("ud_a"), "").await.unwrap();
    let rules = async |opts| {
        let m = p.editor.model("ud_a", opts).await.unwrap();
        let all = m.links.rules.iter();
        all.map(|r| r.says.clone()).collect::<Vec<_>>()
    };
    let open = rules(ReflectOptions::default()).await;
    assert_eq!(open, ["\"Is positive\" (n > 0)"]);
    let hidden = rules(ReflectOptions::default().secret(&["n"])).await;
    assert!(hidden.is_empty(), "{hidden:?}");
}

/// The names go on, or come back, with the rename.
#[tokio::test]
async fn made_names_after_a_crash() {
    let _g = live_lock().lock().await;
    for p in places("made_names_after_a_crash").await {
        let (e, at) = (&p.editor, p.label);
        e.create(&table("ud_x", vec![]), "").await.unwrap();
        for (undo, ran) in [(false, false), (false, true), (true, false), (true, true)] {
            let at = format!("{at}, undo {undo}, ran {ran}");
            let (from, to) = (format!("ud_{undo}_{ran}"), format!("ud_to_{undo}_{ran}"));
            let old = with_parts(&from);
            e.create(&old, "").await.unwrap();
            let new = with_parts(&to);
            if ran {
                let q = |s: &str| p.ddl.dialect().quote_ident(s);
                let sql = format!("ALTER TABLE {} RENAME TO {}", q(&from), q(&to));
                raw(&sql, &p.ddl).await;
            }
            let mut steps = vec![DynStep::RenameTable { to: id(&to) }];
            for (was, is) in old.indexes.iter().zip(&new.indexes) {
                steps.push(DynStep::AddIndex(is.name.clone()));
                steps.push(DynStep::DropIndex(was.name.clone()));
            }
            for (was, is) in old.checks.iter().zip(&new.checks) {
                steps.push(DynStep::AddCheck(is.name.clone()));
                steps.push(DynStep::DropCheck(was.name.clone()));
            }
            crash(e, &from, Some(&old), Some(&new), steps).await;
            let done = match undo {
                true => e.undo(&id(&from)).await,
                false => e.resume(&id(&from)).await,
            };
            let done = done.unwrap_or_else(|x| panic!("{at}: {x}"));
            let want = if undo { &old } else { &new };
            assert_eq!(&done.table_spec().unwrap(), want, "{at}");
            // The other name has nothing left.
            let free = if undo { &to } else { &from };
            let made = e.create(&with_parts(free), "").await;
            made.unwrap_or_else(|x| panic!("{at}: {x}"));
        }
    }
}

/// Nothing in use goes, and a name that came back starts a new version.
#[tokio::test]
async fn a_used_table_is_not_dropped() {
    let _g = live_lock().lock().await;
    for p in places("a_used_table_is_not_dropped").await {
        let (e, at) = (&p.editor, p.label);
        let (a, b) = (id("ud_a"), id("ud_b"));
        e.create(&table("ud_a", vec![col("n", DynType::I64)]), "")
            .await
            .unwrap();
        e.create(&table("ud_b", vec![]), "").await.unwrap();
        e.create_link(&id("ud_ab"), &a, &b)
            .await
            .unwrap_or_else(|x| panic!("{at}: {x}"));
        let link = model(e, "ud_ab").await;
        assert!(link.field_named("a_id").is_ok() && link.field_named("b_id").is_ok());
        refused!(e.drop_table(&a, DataLoss::Refuse).await, WouldLoseData, at);
        let why = refused!(e.drop_table(&a, DataLoss::Allow).await, StillUsed, at);
        assert!(why.contains("ud_ab"), "{why}");
        e.drop_table(&id("ud_ab"), DataLoss::Allow).await.unwrap();
        let q = |s: &str| p.ddl.dialect().quote_ident(s);
        let sql = format!(
            "CREATE VIEW {} AS SELECT {} FROM {}",
            q("my_v"),
            q("n"),
            q("ud_a")
        );
        raw(&sql, &p.ddl).await;
        let why = refused!(e.drop_table(&a, DataLoss::Allow).await, StillUsed, at);
        assert!(why.contains("my_v"), "{why}");
        refused!(
            e.drop_column(&a, &id("n"), DataLoss::Allow).await,
            StillUsed,
            at
        );
        assert!(e.get("ud_a").await.unwrap().pending.is_none(), "{at}");
        // A table changed by hand is left alone.
        let sql = format!("ALTER TABLE {} ADD COLUMN {} INTEGER", q("ud_b"), q("hand"));
        raw(&sql, &p.ddl).await;
        refused!(
            e.add_column(&b, col("x", DynType::I64).nullable()).await,
            Drifted,
            at
        );
        let gone = e.drop_table(&b, DataLoss::Allow).await.unwrap();
        assert_eq!((gone.version, gone.state), (2, DynState::Dropped), "{at}");
        assert!(!live(e, "ud_b").await, "{at}");
        refused!(e.get("ud_b").await, NotFound, at);
        refused!(e.drop_table(&b, DataLoss::Allow).await, NotFound, at);
        let back = e.create(&table("ud_b", vec![]), "").await.unwrap();
        assert_eq!(back.version, 3, "{at}");
    }
}

/// Leave `name`'s row as a crash would: a change began, and did not end.
pub(super) async fn crash(
    e: &TableEditor,
    name: &str,
    old: Option<&DynModelSpec>,
    new: Option<&DynModelSpec>,
    steps: Vec<DynStep>,
) {
    let rows = DynTable::objects().where_(DynTable::name.eq(name.to_owned()));
    let mut row = rows.fetch(e.pool()).await.unwrap().remove(0);
    row.state = DynState::Pending;
    row.pending = Some(json!({"who": "x", "old": old, "new": new, "steps": steps}));
    row.save(e.pool()).await.unwrap();
}

/// A crash at each point: before the DDL, between two steps, after it.
#[tokio::test]
async fn a_half_done_change_is_finished_or_taken_back() {
    let _g = live_lock().lock().await;
    for p in places("a_half_done_change_is_finished_or_taken_back").await {
        let (e, at) = (&p.editor, p.label);
        let q = |s: &str| p.ddl.dialect().quote_ident(s);
        for (undo, ran) in [
            (false, 0),
            (false, 1),
            (false, 2),
            (true, 0),
            (true, 1),
            (true, 2),
        ] {
            let at = format!("{at}, undo {undo}, {ran} ran");
            // Its own name: a pooled SQLite connection remembers columns.
            let name = format!("ud_{undo}_{ran}");
            let (t, index) = (id(&name), format!("{name}_b"));
            let old = table(&name, vec![text("a", 9)]);
            let mut new = old.clone().index(DynIndex::new(id(&index), vec![id("b")]));
            new.columns.push(col("b", DynType::I64).nullable());
            e.create(&old, "").await.unwrap();
            if ran > 0 {
                let sql = format!("ALTER TABLE {} ADD COLUMN {} BIGINT", q(&name), q("b"));
                raw(&sql, &p.ddl).await;
            }
            if ran > 1 {
                let sql = format!("CREATE INDEX {} ON {} ({})", q(&index), q(&name), q("b"));
                raw(&sql, &p.ddl).await;
            }
            let steps = plan(&old, &new).unwrap().steps;
            crash(e, &name, Some(&old), Some(&new), steps).await;
            let more = e.add_column(&t, col("c", DynType::I64).nullable()).await;
            refused!(more, HalfDone, at);
            let served = e.model(&name, ReflectOptions::default()).await;
            refused!(served, HalfDone, at);
            #[cfg(feature = "tenancy")]
            {
                let specs = DynSpecs::new::<DynTable>("ud_").unwrap();
                let (spec, _) = specs.load(&name, e.pool()).await.unwrap().unwrap();
                assert_eq!(spec, old, "{at}: the old shape");
            }
            let done = if undo {
                e.undo(&t).await
            } else {
                e.resume(&t).await
            };
            let done = done.unwrap_or_else(|x| panic!("{at}: {x:?}"));
            let want = if undo { &old } else { &new };
            assert_eq!(&done.table_spec().unwrap(), want, "{at}");
            assert_eq!(done.state, DynState::Ready, "{at}");
            model(e, &name).await;
            refused!(e.resume(&t).await, InvalidSpec, at);
        }
        // Going on fails, and nothing ran: the table is ready as it was.
        let old = table("ud_same", vec![col("a", DynType::I64)]);
        e.create(&old, "").await.unwrap();
        let m = model(e, "ud_same").await;
        for _ in 0..2 {
            m.insert(&row(json!({"a": 1})), e.pool()).await.unwrap();
        }
        let mut new = old.clone();
        new.columns[1].unique = true;
        let steps = plan(&old, &new).unwrap().steps;
        crash(e, "ud_same", Some(&old), Some(&new), steps).await;
        refused!(e.resume(&id("ud_same")).await, Ddl, at);
        let kept = e.get("ud_same").await.unwrap();
        assert_eq!(kept.state, DynState::Ready, "{at}");
        assert_eq!(kept.table_spec().unwrap(), old, "{at}");
        // After a CREATE nobody recorded, after a DROP, and in the middle of a rename.
        let made = table("ud_made", vec![]);
        e.create(&made, "").await.unwrap();
        crash(e, "ud_made", None, Some(&made), vec![DynStep::CreateTable]).await;
        let gone = e.undo(&id("ud_made")).await.unwrap();
        assert!(
            gone.state == DynState::Dropped && !live(e, "ud_made").await,
            "{at}"
        );
        let old = table("ud_gone", vec![]);
        e.create(&old, "").await.unwrap();
        raw(&format!("DROP TABLE {}", q("ud_gone")), &p.ddl).await;
        crash(e, "ud_gone", Some(&old), None, vec![DynStep::DropTable]).await;
        let gone = e.resume(&id("ud_gone")).await.unwrap();
        assert_eq!(gone.state, DynState::Dropped, "{at}");
        for (undo, from, to) in [(true, "ud_x", "ud_x2"), (false, "ud_y", "ud_y2")] {
            let old = table(from, vec![text("a", 9)]);
            e.create(&old, "").await.unwrap();
            let sql = format!("ALTER TABLE {} RENAME TO {}", q(from), q(to));
            raw(&sql, &p.ddl).await;
            let mut new = old.clone();
            new.table = id(to);
            let step = vec![DynStep::RenameTable { to: id(to) }];
            crash(e, from, Some(&old), Some(&new), step).await;
            let done = if undo {
                e.undo(&id(from)).await
            } else {
                e.resume(&id(from)).await
            };
            let done = done.unwrap_or_else(|x| panic!("{at}: {x:?}"));
            assert_eq!(done.name, if undo { from } else { to }, "{at}");
            assert!(live(e, &done.name).await, "{at}");
            assert_eq!(live(e, from).await, undo, "{at}");
        }
    }
}

/// A column goes with its index and check in one change, and a trigger that
/// still reads a column loses nothing.
#[tokio::test]
async fn a_column_goes_with_what_reads_it() {
    let _g = live_lock().lock().await;
    for p in places("a_column_goes_with_what_reads_it").await {
        let (e, at) = (&p.editor, p.label);
        let old = table("ud_t", vec![col("a", DynType::I64), col("b", DynType::I64)])
            .index(DynIndex::new(id("ud_t_i"), vec![id("a"), id("b")]))
            .check(DynCheck::new(
                id("ud_t_c"),
                c("a").compare(DynOp::Lt, c("b")),
            ));
        e.create(&old, "").await.unwrap();
        let m = model(e, "ud_t").await;
        m.insert(&row(json!({"a": 1, "b": 2})), e.pool())
            .await
            .unwrap();
        assert!(
            m.insert(&row(json!({"a": 2, "b": 1})), e.pool())
                .await
                .is_err(),
            "{at}"
        );
        let new = table("ud_t", vec![col("a", DynType::I64)]);
        let done = e.apply(&old, &new, DataLoss::Allow).await;
        done.unwrap_or_else(|x| panic!("{at}: {x:?}"));
        let rows = model(e, "ud_t")
            .await
            .objects()
            .fetch(e.pool())
            .await
            .unwrap();
        assert_eq!(rows[0].get("a"), Some(&json!(1)), "{at}");
        if e.target.kind() == DialectKind::Sqlite {
            let sql = "CREATE TRIGGER ud_t_trg AFTER INSERT ON ud_t BEGIN \
                       UPDATE ud_t SET a = NEW.a + 1 WHERE id = NEW.id; END";
            raw(sql, &p.ddl).await;
            let gone = e.drop_column(&id("ud_t"), &id("a"), DataLoss::Allow).await;
            println!("{at}: {gone:?}");
            let spec = e.get("ud_t").await.unwrap();
            assert!(spec.pending.is_none(), "{at}: {spec:?}");
            let after = model(e, "ud_t").await;
            let kept = after.field_named("a").is_ok();
            assert_eq!(kept, gone.is_err(), "{at}: the row says what the table is");
        }
    }
}

/// Text in a default, a check and a partial index is data on every server.
#[tokio::test]
async fn text_in_a_rule_is_never_sql() {
    let _g = live_lock().lock().await;
    for p in places("text_in_a_rule_is_never_sql").await {
        let (e, at) = (&p.editor, p.label);
        let kind = e.target.kind();
        let nasty = [
            "'; DROP TABLE dyn_table; --",
            "a'b''c\"d`e",
            "ünï ☃ 中",
            "$1 ? :x now() ::int",
            "back\\slash \\' end\\",
        ];
        for (n, s) in nasty.iter().enumerate() {
            let name = format!("ud_t{n}");
            let is = c("s").compare(DynOp::Eq, DynExpr::value(*s));
            let mut spec = table(
                &name,
                vec![text("s", 60).default(*s), col("k", DynType::I64)],
            )
            .check(DynCheck::new(id(&format!("{name}_c")), is.clone()));
            if kind != DialectKind::Mysql {
                let i = DynIndex::new(id(&format!("{name}_i")), vec![id("k")]);
                spec = spec.index(i.unique().only(is));
            }
            let made = e.create(&spec, "").await;
            if kind == DialectKind::Mysql && s.contains('\\') {
                refused!(made, InvalidSpec, at);
                continue;
            }
            made.unwrap_or_else(|x| panic!("{at}: {s}: {x}"));
            let m = model(e, &name).await;
            let got = m.insert(&row(json!({"k": 1})), e.pool()).await.unwrap();
            assert_eq!(got.get("s").unwrap(), s, "{at}");
            let other = m
                .insert(&row(json!({"k": 2, "s": "other"})), e.pool())
                .await;
            assert!(other.is_err(), "{at}: the check holds");
            if kind != DialectKind::Mysql {
                let twice = m.insert(&row(json!({"k": 1})), e.pool()).await;
                assert!(twice.is_err(), "{at}: the index covers it");
            }
        }
    }
}

/// Two at once: one table, and one plain answer for the other.
#[tokio::test]
async fn two_creates_at_once_make_one_table() {
    let _g = live_lock().lock().await;
    for p in places("two_creates_at_once_make_one_table").await {
        let (e, at) = (&p.editor, p.label);
        let spec = table("ud_t", vec![text("a", 9)]);
        let (x, y) = tokio::join!(e.create(&spec, "x"), e.create(&spec, "y"));
        let lost = match (x, y) {
            (Ok(_), Err(e)) | (Err(e), Ok(_)) => e,
            other => panic!("{at}: {other:?}"),
        };
        assert!(
            matches!(
                lost,
                DynModelError::Exists { .. } | DynModelError::Busy { .. }
            ),
            "{at}: {lost:?}"
        );
        assert_eq!(e.get("ud_t").await.unwrap().version, 1, "{at}");
    }
}

/// A tenant's tables are its own; the same name in `public` is left alone.
#[tokio::test]
async fn tenants_do_not_meet() {
    let _g = live_lock().lock().await;
    for p in places("tenants_do_not_meet").await {
        let Some(b) = &p.other else { continue };
        let (a, at) = (&p.editor, p.label);
        a.create(&table("ud_t", vec![col("only_a", DynType::I64)]), "")
            .await
            .unwrap();
        refused!(b.get("ud_t").await, NotFound, at);
        assert!(!live(b, "ud_t").await, "{at}");
        b.create(&table("ud_t", vec![col("only_b", DynType::I64)]), "")
            .await
            .unwrap();
        b.drop_table(&id("ud_t"), DataLoss::Allow).await.unwrap();
        assert!(model(a, "ud_t").await.field_named("only_a").is_ok(), "{at}");
        assert!(
            TableEditor::new(&rules(), a.pool()).is_ok() == (p.label != "pg schema tenant"),
            "{at}"
        );
    }
}

/// A pooled statement prepared before a drop and add of one name reads the new type.
#[tokio::test]
async fn a_replaced_column_reads_as_its_new_type() {
    let _g = live_lock().lock().await;
    for p in places("a_replaced_column_reads_as_its_new_type").await {
        let (e, at) = (&p.editor, p.label);
        let t = id("ud_t");
        e.create(&table("ud_t", vec![col("x", DynType::I64).default(1)]), "")
            .await
            .unwrap();
        let m = model(e, "ud_t").await;
        m.insert(&Map::new(), e.pool()).await.unwrap();
        for _ in 0..20 {
            m.objects().fetch(e.pool()).await.unwrap();
        }
        e.drop_column(&t, &id("x"), DataLoss::Allow).await.unwrap();
        e.add_column(&t, text("x", 9).default("new")).await.unwrap();
        let m = model(e, "ud_t").await;
        assert_eq!(m.schema().field("x").unwrap().ty, FieldType::String);
        for _ in 0..20 {
            let rows = m
                .objects()
                .fetch(e.pool())
                .await
                .unwrap_or_else(|x| panic!("{at}: {x}"));
            assert_eq!(rows[0].get("x").unwrap(), "new", "{at}");
        }
    }
}

/// A row of a newer version is neither served nor changed, and limits hold.
#[tokio::test]
async fn an_unknown_format_is_left_alone() {
    let _g = live_lock().lock().await;
    for p in places("an_unknown_format_is_left_alone").await {
        let (e, at) = (&p.editor, p.label);
        let t = id("ud_t");
        e.create(&table("ud_t", vec![]), "").await.unwrap();
        for (kind, format) in [("table", 2), ("function", 1)] {
            let mut r = e.get("ud_t").await.unwrap();
            r.kind = kind.to_owned();
            r.format = format;
            r.save(e.pool()).await.unwrap();
            refused!(e.drop_table(&t, DataLoss::Allow).await, UnknownFormat, at);
            refused!(r.table_spec(), UnknownFormat, at);
            #[cfg(feature = "tenancy")]
            {
                let specs = DynSpecs::new::<DynTable>("ud_").unwrap();
                refused!(specs.load("ud_t", e.pool()).await, UnknownFormat, at);
            }
        }
        assert!(live(e, "ud_t").await, "{at}");
    }
}

#[tokio::test]
async fn limits_hold_and_a_drop_still_goes() {
    let pool = sqlite_file_pool().await;
    let p = own("sqlite", pool.clone(), Box::new(())).await;
    let on = |r: TableRules| TableEditor::new(&r, &pool).unwrap();
    p.editor.create(&table("ud_a", vec![]), "").await.unwrap();
    let e = on(rules().max_tables(1));
    refused!(e.create(&table("ud_b", vec![]), "").await, Limit, "tables");
    let e = on(rules().max_changes_per_day(1));
    refused!(e.create(&table("ud_b", vec![]), "").await, Limit, "changes");
    e.drop_table(&id("ud_a"), DataLoss::Allow).await.unwrap();
}

#[test]
fn a_prefix_must_be_the_runtime_tables_own() {
    for bad in [
        "",
        "_",
        "ud",
        "UD_",
        "u-d_",
        "dyn_",
        "a_very_long_prefix_of_names_",
    ] {
        assert!(TableRules::new(bad).is_err(), "{bad}");
    }
}

/// One reader for form and CSV text, for rows and for defaults.
#[tokio::test]
async fn text_becomes_a_typed_value() {
    let pool = sqlite_file_pool().await;
    let p = own("sqlite", pool.clone(), Box::new(())).await;
    let n = col("n", DynType::I32);
    assert_eq!(n.value_from_text("42").unwrap(), DynValue::Int(42));
    assert!(n.value_from_text("x").is_err());
    let price = col("price", DynType::Decimal).decimal(8, 2).nullable();
    let columns = vec![
        n,
        price,
        text("s", 5),
        col("yes", DynType::Bool),
        col("day", DynType::Date),
    ];
    p.editor.create(&table("ud_t", columns), "").await.unwrap();
    let m = model(&p.editor, "ud_t").await;
    let mut row = Map::new();
    let csv = [
        ("n", "7"),
        ("price", "1.50"),
        ("s", " a "),
        ("yes", "on"),
        ("day", "2026-01-02"),
    ];
    for (k, v) in csv {
        row.insert(k.to_owned(), m.value_from_text(k, v).unwrap());
    }
    let got = m.insert(&row, &pool).await.unwrap().into_map();
    assert_eq!(
        (&got["n"], &got["s"], &got["yes"]),
        (&json!(7), &json!(" a "), &json!(true))
    );
    assert_eq!(
        (&got["price"], &got["day"]),
        (&json!("1.50"), &json!("2026-01-02"))
    );
    assert_eq!(m.value_from_text("price", "").unwrap(), Value::Null);
    assert!(m.value_from_text("n", "3.5").is_err());
    assert!(
        m.value_from_text("s", "too long").is_err(),
        "also on SQLite, which keeps no length"
    );
}

/// `flush`, `dumpdata` and `loaddata` do not touch the register of tables.
#[tokio::test]
async fn manage_verbs_leave_the_register_alone() {
    let pool = sqlite_file_pool().await;
    let p = own("sqlite", pool.clone(), Box::new(())).await;
    p.editor.create(&table("ud_t", vec![]), "").await.unwrap();
    let run = async |args: &[&str]| {
        let args = args.iter().map(|a| (*a).to_owned());
        let mut out = Vec::new();
        let dir = std::path::Path::new("migrations");
        let done = rustango::manage::migrate::run_with_writer(&pool, dir, args, &mut out).await;
        (done, String::from_utf8(out).unwrap())
    };
    let (_, out) = run(&["flush", "--app", "dyn", "--yes"]).await;
    assert!(out.contains("no tables match"), "{out}");
    assert_eq!(p.editor.list().await.unwrap().len(), 1);
    let (done, out) = run(&["dumpdata", "--model", "dyn.DynTable"]).await;
    done.unwrap();
    assert_eq!(out.trim(), "[]");
}

pub(super) fn f(text: &str) -> DynExpr {
    DynExpr::parse(text).unwrap()
}

/// A sale with a price, a count and a time, and what is calculated from them.
fn calculated(formulas: &[(&str, &str)]) -> DynModelSpec {
    let plain = table(
        "ud_calc",
        vec![
            col("price", DynType::Decimal).decimal(10, 2),
            col("qty", DynType::I32),
            text("name", 20),
            text("note", 20).nullable(),
            col("weight", DynType::F64).default(0.5),
            col("sold_on", DynType::Date).nullable(),
            col("sold_at", DynType::DateTime).nullable(),
        ],
    );
    let add = |s: DynModelSpec, (name, formula): &(&str, &str)| s.calculated(id(name), f(formula));
    formulas.iter().try_fold(plain, add).unwrap()
}

/// Every function gives the same value on every server.
#[tokio::test]
async fn formulas_give_the_same_values_everywhere() {
    let _g = live_lock().lock().await;
    let formulas = [
        ("total", "price * qty", json!("59.97")),
        ("each_one", "price / qty", json!("6.6633333333")),
        ("short", "round(price / qty, 2)", json!("6.66")),
        ("by_zero", "price / (qty - 3)", Value::Null),
        ("taxed", "price * 1.075 + 1", json!("22.48925")),
        (
            "wide",
            "qty * 1000000000 * 1000",
            json!(3_000_000_000_000_i64),
        ),
        ("rest", "-qty % 2", json!(-1)),
        ("no_rest", "qty % (qty - 3)", Value::Null),
        ("heavy", "weight * qty", json!(1.5)),
        ("rounded", "round(weight + 0.123, 2)", json!(0.62)),
        ("size", "abs(-qty)", json!(3)),
        (
            "code",
            "concat(upper(trim(name)), '-', qty)",
            json!("ECLAIR É-3"),
        ),
        ("low", "lower(replace(name, 'É', 'é'))", json!(" eclair é ")),
        ("start", "substr(name, 7, 3)", json!("r É")),
        ("in_words", "concat(text(qty), ' x')", json!("3 x")),
        ("said", "coalesce(note, 'it''s none')", json!("it's none")),
        ("not_three", "nullif(qty, 3)", Value::Null),
        (
            "band",
            "if(price * qty > 100, 'big', price * qty >= 59.97, 'mid', 'small')",
            json!("mid"),
        ),
        (
            "late",
            "if(sold_on >= '2026-01-01' and note is null, true, false)",
            json!(true),
        ),
        ("y", "year(sold_at)", json!(2025)),
        ("q", "quarter(sold_at)", json!(4)),
        ("m", "month(sold_at)", json!(12)),
        ("w", "week(sold_on)", json!(1)),
        ("wd", "weekday(sold_at)", json!(3)),
        ("d", "day(sold_at)", json!(31)),
        ("h", "hour(sold_at)", json!(23)),
        ("mi", "minute(sold_at)", json!(30)),
        ("on_day", "date(sold_at)", json!("2025-12-31")),
        ("sow", "start_of_week(sold_at)", json!("2025-12-29")),
        ("som", "start_of_month(sold_on)", json!("2026-01-01")),
        ("soq", "start_of_quarter(sold_at)", json!("2025-10-01")),
        ("soy", "start_of_year(sold_on)", json!("2026-01-01")),
    ];
    let named: Vec<_> = formulas.iter().map(|(n, t, _)| (*n, *t)).collect();
    let spec = calculated(&named);
    for p in places("formulas_give_the_same_values_everywhere").await {
        let (e, at) = (&p.editor, p.label);
        let made = e.create(&spec, "").await;
        made.unwrap_or_else(|x| panic!("{at}: {x}"));
        let calc = model(e, "ud_calc").await;
        let sale = json!({
            "price": "19.99", "qty": 3, "name": " eclair É ", "sold_on": "2026-01-02",
            "sold_at": "2026-01-01T00:30:00+01:00",
        });
        let saved = calc.insert(&row(sale), e.pool()).await;
        let saved = saved.unwrap_or_else(|x| panic!("{at}: {x}")).into_map();
        for (name, formula, value) in &formulas {
            assert_eq!(&saved[*name], value, "{at}: {formula}");
        }
        let least = "59.97".parse::<rust_decimal::Decimal>().unwrap();
        let first = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let found = calc
            .objects()
            .filter("total__gte", least)
            .filter("som", first);
        assert_eq!(found.count(e.pool()).await.unwrap(), 1, "{at}");
        // As a float, 19.90 * 3 is a little less than 59.70.
        let sale = json!({"price": "19.90", "qty": 3, "name": "x", "sold_on": "2026-01-02",
            "sold_at": "2026-01-01T00:30:00Z"});
        calc.insert(&row(sale), e.pool()).await.unwrap();
        let exact = "59.70".parse::<rust_decimal::Decimal>().unwrap();
        let found = calc.objects().filter("total", exact);
        assert_eq!(found.count(e.pool()).await.unwrap(), 1, "{at}");
    }
}

/// A calculated column follows its row, is never written, and takes an index
/// and a check; its formula and what it reads can change.
#[tokio::test]
async fn a_calculated_column_lives_with_its_table() {
    let _g = live_lock().lock().await;
    for p in places("a_calculated_column_lives_with_its_table").await {
        let (e, at) = (&p.editor, p.label);
        let spec = calculated(&[("total", "price * qty"), ("code", "concat(name, '-', qty)")])
            .index(DynIndex::new(id("ud_calc_total"), vec![id("total")]))
            .index(DynIndex::new(id("ud_calc_code"), vec![id("code")]).unique())
            .check(DynCheck::new(
                id("ud_calc_max"),
                DynCondition::parse("total <= 1000 and price * qty >= 0").unwrap(),
            ));
        e.create(&spec, "")
            .await
            .unwrap_or_else(|x| panic!("{at}: {x}"));
        let calc = model(e, "ud_calc").await;
        let tea = json!({"price": "2.50", "qty": 4, "name": "tea"});
        let saved = calc
            .insert(&row(tea.clone()), e.pool())
            .await
            .unwrap()
            .into_map();
        assert_eq!(saved["total"], "10.00", "{at}");
        assert!(
            calc.insert(&row(tea), e.pool()).await.is_err(),
            "{at}: the unique code"
        );
        let dear = json!({"price": "500", "qty": 4, "name": "gold"});
        assert!(
            calc.insert(&row(dear), e.pool()).await.is_err(),
            "{at}: the check"
        );
        let key = saved["id"].as_i64().unwrap();
        let written = calc
            .update(key, &row(json!({"total": "1.00"})), e.pool())
            .await;
        refused!(written, UnknownField, at);
        calc.update(key, &row(json!({"qty": 6})), e.pool())
            .await
            .unwrap();
        let total = async |name: &str| {
            let calc = model(e, "ud_calc").await;
            calc.get(key, e.pool()).await.unwrap().unwrap().into_map()[name].clone()
        };
        assert_eq!(total("total").await, "15.00", "{at}");

        // A rename goes into the formula.
        let done = e
            .rename_column(&id("ud_calc"), &id("price"), &id("cost"))
            .await;
        let spec = done
            .unwrap_or_else(|x| panic!("{at}: {x}"))
            .table_spec()
            .unwrap();
        assert_eq!(
            spec.column("total").unwrap().generated,
            Some(f("cost * qty")),
            "{at}"
        );
        assert_eq!(total("total").await, "15.00", "{at}");

        // A new formula with the same type, over rows that are there.
        let mut new = spec.clone();
        new.columns.retain(|c| c.name.as_str() != "weight");
        let new = new
            .calculated(id("total"), f("round(cost * 5, 2)"))
            .unwrap();
        let done = e.apply(&spec, &new, DataLoss::Allow).await;
        done.unwrap_or_else(|x| panic!("{at}: {x}"));
        assert_eq!(total("total").await, "12.50", "{at}");

        // A type it reads changes: the caller says the new type first.
        let mut wider = new.clone();
        wider.columns[1].decimal = Some(crate::DynDecimal {
            digits: 12,
            places: 3,
        });
        let why = refused!(
            e.apply(&new, &wider, DataLoss::Refuse).await,
            InvalidSpec,
            at
        );
        assert!(why.contains("call `recalculate`"), "{at}: {why}");
        let wider = wider.recalculate().unwrap();
        let plan = crate::plan(&new, &wider).unwrap();
        assert!(plan.losing.is_empty(), "{at}: {:?}", plan.losing);
        let done = e.apply(&new, &wider, DataLoss::Refuse).await;
        done.unwrap_or_else(|x| panic!("{at}: {x}"));
        assert_eq!(total("total").await, "12.50", "{at}");
        let used = e
            .drop_column(&id("ud_calc"), &id("cost"), DataLoss::Allow)
            .await;
        let why = refused!(used, StillUsed, at);
        assert!(why.contains("calculated column total"), "{at}: {why}");

        // A new formula the rows do not fit leaves the old one, or a half-done
        // change that can go back.
        let same_type = f("concat(substr(name, 1, 1), if(qty > 99, substr(name, 1, 20), 'a'), 5)");
        let half = wider.clone().calculated(id("code"), same_type).unwrap();
        assert_eq!(half.column("code").unwrap().max_length, Some(41));
        let more = json!({"cost": "1", "qty": 2, "name": "tin"});
        model(e, "ud_calc")
            .await
            .insert(&row(more), e.pool())
            .await
            .unwrap();
        assert!(
            e.apply(&wider, &half, DataLoss::Allow).await.is_err(),
            "{at}: both `t`"
        );
        let now = e.get("ud_calc").await.unwrap();
        if now.state == DynState::Ready {
            assert_ne!(e.target.kind(), DialectKind::Mysql, "{at}");
        } else {
            assert_eq!(e.target.kind(), DialectKind::Mysql, "{at}");
            refused!(e.resume(&id("ud_calc")).await, HalfDone, at);
            e.undo(&id("ud_calc"))
                .await
                .unwrap_or_else(|x| panic!("{at}: {x}"));
        }
        assert_eq!(
            e.get("ud_calc").await.unwrap().table_spec().unwrap(),
            wider,
            "{at}"
        );
        assert_eq!(total("code").await, "tea-6", "{at}");
        // And both ways to say it at once.
        let set = e
            .set_formula(&id("ud_calc"), &id("code"), f("lower(name)"))
            .await;
        set.unwrap_or_else(|x| panic!("{at}: {x}"));
        assert_eq!(total("code").await, "tea", "{at}");
    }
}

/// A new formula and an index that fails: where each step stays, the table is
/// not served with the old spec over the new formula.
#[tokio::test]
async fn a_new_formula_is_not_forgotten_when_a_later_step_fails() {
    let _g = live_lock().lock().await;
    for p in places("a_new_formula_is_not_forgotten_when_a_later_step_fails").await {
        let (e, at) = (&p.editor, p.label);
        let t = id("ud_t");
        let old = table("ud_t", vec![col("a", DynType::I64)])
            .calculated(id("times"), f("a * 2"))
            .unwrap();
        e.create(&old, "").await.unwrap();
        let rows = [json!({"a": 21}), json!({"a": 21})].map(row);
        let served = model(e, "ud_t").await;
        served.insert_many(&rows, e.pool()).await.unwrap();
        let new = old.clone().calculated(id("times"), f("a * 3")).unwrap();
        let new = new.index(DynIndex::new(id("ud_t_a"), vec![id("a")]).unique());
        let failed = e.apply(&old, &new, DataLoss::Allow).await;
        if e.target.kind() == DialectKind::Mysql {
            refused!(failed, HalfDone, at);
            // It fails again, after steps of the first time.
            refused!(e.resume(&t).await, HalfDone, at);
            refused!(
                e.model("ud_t", ReflectOptions::default()).await,
                HalfDone,
                at
            );
            e.undo(&t).await.unwrap();
        } else {
            refused!(failed, Ddl, at);
        }
        let now = e.get("ud_t").await.unwrap().table_spec().unwrap();
        assert_eq!(now, old, "{at}");
        let rows = model(e, "ud_t").await.objects().fetch(e.pool()).await;
        assert_eq!(rows.unwrap()[0].get("times"), Some(&json!(42)), "{at}");
    }
}

/// MySQL drops a formula to rename a column it reads: a crash after each step
/// is finished or taken back.
#[tokio::test]
async fn a_rename_under_a_formula_goes_on_after_a_crash() {
    let _g = live_lock().lock().await;
    for p in places("a_rename_under_a_formula_goes_on_after_a_crash").await {
        let (e, at) = (&p.editor, p.label);
        // The others do it in one transaction.
        let points = if e.target.kind() == DialectKind::Mysql {
            3
        } else {
            1
        };
        for (undo, ran) in (0..points).flat_map(|n| [(false, n), (true, n)]) {
            let at = format!("{at}, undo {undo}, {ran} ran");
            let name = format!("ud_{undo}_{ran}");
            let index = id(&format!("{name}_i"));
            let old = table(&name, vec![col("a", DynType::I64)])
                .calculated(id("twice"), f("a * 2"))
                .unwrap()
                .index(DynIndex::new(index, vec![id("twice")]));
            e.create(&old, "").await.unwrap();
            let one = row(json!({"a": 21}));
            model(e, &name).await.insert(&one, e.pool()).await.unwrap();
            let q = |s: &str| p.ddl.dialect().quote_ident(s);
            if ran > 0 {
                let sql = format!("ALTER TABLE {} DROP COLUMN {}", q(&name), q("twice"));
                raw(&sql, &p.ddl).await;
            }
            if ran > 1 {
                let sql = format!("ALTER TABLE {} RENAME COLUMN a TO b", q(&name));
                raw(&sql, &p.ddl).await;
            }
            let mut new = old.clone();
            new.columns[1].name = id("b");
            let new = new.calculated(id("twice"), f("b * 2")).unwrap();
            let (from, to) = (id("a"), id("b"));
            let steps = vec![DynStep::RenameColumn { from, to }];
            crash(e, &name, Some(&old), Some(&new), steps).await;
            let done = match undo {
                true => e.undo(&id(&name)).await,
                false => e.resume(&id(&name)).await,
            };
            let done = done.unwrap_or_else(|x| panic!("{at}: {x}"));
            let want = if undo { &old } else { &new };
            assert_eq!(&done.table_spec().unwrap(), want, "{at}");
            let rows = model(e, &name)
                .await
                .objects()
                .fetch(e.pool())
                .await
                .unwrap();
            assert_eq!(rows[0].get("twice"), Some(&json!(42)), "{at}");
        }
    }
}

/// What a formula may not read, and what a calculated column may not be.
#[test]
fn a_calculated_column_has_rules() {
    let spec = calculated(&[("total", "price * qty")]);
    let refused = |s: &DynModelSpec, kind| match s.validate(kind) {
        Err(DynModelError::InvalidSpec { why, .. }) => why,
        other => panic!("{other:?}"),
    };
    let pg = DialectKind::Postgres;
    spec.validate(pg).unwrap();
    for (formula, why) in [
        ("total * 2", "`total` is another calculated column"),
        ("id * 2", "`id` is the key, which has no number yet"),
        ("concat(api_key, '')", "`api_key` is a secret column"),
    ] {
        let mut s = spec.clone();
        s.columns.push(text("api_key", 9).nullable());
        let s = s.calculated(id("more"), f(formula)).unwrap();
        assert!(
            refused(&s, pg).contains(why),
            "{formula}: {}",
            refused(&s, pg)
        );
    }
    let total = spec.columns.len() - 1;
    let with = |change: fn(&mut DynColumn)| {
        let mut s = spec.clone();
        change(&mut s.columns[total]);
        refused(&s, pg)
    };
    assert!(with(|c| c.unique = true).contains("unique index"));
    assert!(
        with(|c| c.default = Some(crate::DynDefault::Value(DynValue::Int(1))))
            .contains("no default")
    );
    assert!(with(|c| c.nullable = false).contains("must be nullable"));
    assert!(with(|c| c.secret = true).contains("no secret"));
    assert!(with(|c| c.ty = DynType::I64).contains("has digits"));
    assert!(with(|c| c.decimal.as_mut().unwrap().digits = 9).contains("call `recalculate`"));

    let shop = col("shop", DynType::I64).references(id("ud_s"), DynOnDelete::Cascade);
    let s = table("ud_x", vec![shop])
        .calculated(id("n"), f("shop + 1"))
        .unwrap();
    s.validate(pg).unwrap();
    assert!(refused(&s, DialectKind::Mysql).contains("a relation that a delete changes"));
    assert!(
        spec.clone().calculated(id("price"), f("qty")).is_err(),
        "a plain column"
    );
    let mut plain = spec.clone();
    plain.columns[total].generated = None;
    assert!(plan(&spec, &plain).is_err(), "not without a drop");
}

/// A new label is not lost when a change that began before it ends.
#[tokio::test]
async fn a_change_keeps_a_label_set_meanwhile() {
    let _g = live_lock().lock().await;
    for p in places("a_change_keeps_a_label_set_meanwhile").await {
        let (e, at) = (&p.editor, p.label);
        e.create(&table("ud_t", vec![]), "Old").await.unwrap();
        let mut during = e.get("ud_t").await.unwrap();
        e.set_label(&id("ud_t"), "New").await.unwrap();
        during.version += 1;
        change::store(&mut during, e.pool()).await.unwrap();
        let now = e.get("ud_t").await.unwrap();
        assert_eq!((now.label.as_str(), now.version), ("New", 2), "{at}");

        // A table made again takes the label it is given.
        e.drop_table(&id("ud_t"), DataLoss::Allow).await.unwrap();
        e.create(&table("ud_t", vec![]), "Again").await.unwrap();
        assert_eq!(e.get("ud_t").await.unwrap().label, "Again", "{at}");
    }
}

/// A table of a newer version still counts as one that uses this one.
#[tokio::test]
async fn an_unread_table_still_points_here() {
    let _g = live_lock().lock().await;
    for p in places("an_unread_table_still_points_here").await {
        let (e, at) = (&p.editor, p.label);
        let (shops, to) = (id("ud_shops"), id("ud_stores"));
        e.create(&table("ud_shops", vec![]), "").await.unwrap();
        let shop = col("shop", DynType::I64).references(shops.clone(), DynOnDelete::Cascade);
        e.create(&table("ud_t", vec![shop]), "").await.unwrap();
        let mut r = e.get("ud_t").await.unwrap();
        r.format = 2;
        r.save(e.pool()).await.unwrap();
        let said = refused!(e.rename_table(&shops, &to).await, StillUsed, at);
        assert!(said.contains("table ud_t"), "{at}: {said}");
        refused!(e.drop_table(&shops, DataLoss::Allow).await, StillUsed, at);
    }
}
