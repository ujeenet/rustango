//! Pool pairs that must never see each other's tables: two tenants on
//! every tenancy arm, plus two untagged pools (two SQLite files; two PG
//! schemas of one database, picked by `search_path`).

use std::any::Any;

use rustango::sql::Pool;

/// Two pools on one backend; `_keep` drops their databases.
pub(crate) struct Pair {
    pub(crate) label: &'static str,
    pub(crate) a: Pool,
    pub(crate) b: Pool,
    /// Pools for DDL on `a` and `b`: a schema tenant's role cannot create.
    pub(crate) ddl: [Pool; 2],
    _keep: Box<dyn Any + Send>,
}

/// Every pair this build can make here; arms without a server skip.
pub(crate) async fn pairs(test: &str) -> Vec<Pair> {
    // Nothing is pushed on a MySQL-only build.
    #[allow(unused_mut)]
    let mut out = Vec::new();
    #[cfg(feature = "sqlite")]
    out.push(untagged_sqlite().await);
    #[cfg(feature = "postgres")]
    out.extend(untagged_pg_schemas(test).await);
    #[cfg(feature = "tenancy")]
    tenants(test, &mut out).await;
    let _ = test;
    out
}

#[cfg(feature = "sqlite")]
async fn untagged_sqlite() -> Pair {
    let (a, b) = (
        rustango::testkit::matrix::sqlite_file_pool().await,
        rustango::testkit::matrix::sqlite_file_pool().await,
    );
    Pair {
        label: "sqlite untagged",
        ddl: [a.clone(), b.clone()],
        a,
        b,
        _keep: Box::new(()),
    }
}

#[cfg(feature = "postgres")]
async fn untagged_pg_schemas(test: &str) -> Option<Pair> {
    let admin = rustango::testkit::matrix::Backend::Postgres.admin_url(test)?;
    let db = rustango::testkit::matrix::ScratchDb::create(&admin, "rgo_dyn_fx").await;
    let setup = Pool::connect(db.url()).await.expect("connect scratch db");
    for s in ["fx_a", "fx_b"] {
        rustango::sql::raw_execute_pool(&format!("CREATE SCHEMA {s}"), Vec::new(), &setup)
            .await
            .expect("create schema");
    }
    setup.close().await;
    // `search_path` rides in the URL, so the shared constructor builds the pool.
    let on = |schema: &str| {
        let sep = if db.url().contains('?') { '&' } else { '?' };
        format!("{}{sep}options=-c%20search_path%3D{schema}", db.url())
    };
    let a = Pool::connect(&on("fx_a")).await.expect("connect fx_a");
    let b = Pool::connect(&on("fx_b")).await.expect("connect fx_b");
    Some(Pair {
        label: "pg untagged schemas",
        ddl: [a.clone(), b.clone()],
        a,
        b,
        _keep: Box::new(db),
    })
}

#[cfg(feature = "tenancy")]
async fn tenants(test: &str, out: &mut Vec<Pair>) {
    use rustango::testkit::two_tenants::{Side, TwoTenants};

    async fn pair<DB: rustango::tenancy::TenantDb>(
        label: &'static str,
        tt: TwoTenants<DB>,
    ) -> Pair {
        let a = tt.pool(Side::A).await.expect("tenant a pool");
        let b = tt.pool(Side::B).await.expect("tenant b pool");
        let ddl = |s| tt.pools().ddl_pool(tt.org(s));
        let ddl = [
            ddl(Side::A).await.expect("ddl a"),
            ddl(Side::B).await.expect("ddl b"),
        ];
        Pair {
            label,
            a,
            b,
            ddl,
            _keep: Box::new(tt),
        }
    }

    #[cfg(feature = "sqlite")]
    if let Some(tt) = TwoTenants::<rustango::sql::sqlx::Sqlite>::database(test)
        .await
        .expect("sqlite tenants")
    {
        out.push(pair("sqlite tenants", tt).await);
    }
    #[cfg(feature = "mysql")]
    if let Some(tt) = TwoTenants::<rustango::sql::sqlx::MySql>::database(test)
        .await
        .expect("mysql tenants")
    {
        out.push(pair("mysql tenants", tt).await);
    }
    #[cfg(feature = "postgres")]
    {
        if let Some(tt) = TwoTenants::<rustango::sql::sqlx::Postgres>::database(test)
            .await
            .expect("pg db tenants")
        {
            out.push(pair("pg database tenants", tt).await);
        }
        if let Some(tt) = TwoTenants::<rustango::sql::sqlx::Postgres>::schema(test)
            .await
            .expect("pg schema tenants")
        {
            out.push(pair("pg schema tenants", tt).await);
        }
        if let Some(tt) = TwoTenants::<rustango::sql::sqlx::Postgres>::schema_without_roles(test)
            .await
            .expect("pg schema tenants without roles")
        {
            out.push(pair("pg schema tenants, no login roles", tt).await);
        }
    }
}

/// The fixture's premise: one table name, two shapes, never crossed.
#[tokio::test]
async fn pairs_keep_one_table_name_apart() {
    use rustango::__dynmodels::TablePlace;
    let _g = rustango::testkit::matrix::live_lock().lock().await;
    for p in pairs("pairs_keep_one_table_name_apart").await {
        for (pool, col) in [(&p.ddl[0], "only_a"), (&p.ddl[1], "only_b")] {
            let q = |s: &str| pool.dialect().quote_ident(s);
            let sql = format!(
                "CREATE TABLE {} ({} INTEGER PRIMARY KEY, {} INTEGER)",
                q("dyn_fx"),
                q("id"),
                q(col)
            );
            rustango::sql::raw_execute_pool(&sql, Vec::new(), pool)
                .await
                .unwrap_or_else(|e| panic!("{}: {e}", p.label));
        }
        for (pool, col) in [(&p.a, "only_a"), (&p.b, "only_b")] {
            let place = TablePlace::of("dyn_fx", None, pool).unwrap();
            let t = place.read().await.unwrap().unwrap();
            let names: Vec<&str> = t.columns.iter().map(|c| c.name.as_str()).collect();
            assert_eq!(names, ["id", col], "{}", p.label);
        }
        for pool in &p.ddl {
            rustango::testkit::matrix::drop_table(pool, "dyn_fx").await;
        }
    }
}
