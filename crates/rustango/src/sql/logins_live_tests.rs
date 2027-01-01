//! Every emitter's SQL, run on a live server: the syntax is proven, not
//! only the text. Each run gets its own database and login.

use super::*;
use crate::sql;
use crate::sql::server::{LoginName, ServerHost, SiblingName};
use crate::sql::{raw_execute_pool, raw_query_pool, DialectKind, Pool};
use crate::testkit::secrets;
use std::slice;
use std::sync::atomic::AtomicU32;

type Row3 = (String, String, String);

struct Server {
    admin: Pool,
    admin_url: String,
    caps: ServerCaps,
}

impl Server {
    async fn connect(admin_url: String) -> Self {
        let admin = Pool::connect(&admin_url).await.expect("admin");
        let caps = ServerCaps::read(&admin)
            .await
            .unwrap()
            .expect("a server backend");
        Self {
            admin,
            admin_url,
            caps,
        }
    }

    fn e(&self) -> &dyn LoginEmitter {
        self.admin.dialect().logins().unwrap()
    }

    fn url_of(&self, db: &str) -> String {
        let (base, _) = self.admin_url.rsplit_once('/').unwrap();
        format!("{base}/{db}")
    }

    async fn exec(&self, pool: &Pool, sql: &str) {
        raw_execute_pool(sql, Vec::new(), pool)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }

    /// Runs `stmts` where each says: the admin pool or `inside`.
    async fn run_at(&self, inside: &Pool, db: &str, stmts: &[AdminStmt]) {
        for s in stmts {
            match &s.at {
                At::Server => self.exec(&self.admin, &s.sql).await,
                At::Database(d) => {
                    assert_eq!(d.as_str(), db, "{}", s.sql);
                    self.exec(inside, &s.sql).await;
                }
            }
        }
    }

    async fn rows(&self, pool: &Pool, stmt: &CompiledStatement) -> Vec<Row3> {
        raw_query_pool(&stmt.sql, stmt.params().to_vec(), pool)
            .await
            .unwrap_or_else(|e| panic!("{}: {e}", stmt.sql))
    }

    async fn count(&self, stmt: &CompiledStatement) -> i64 {
        let rows: Vec<(i64,)> = raw_query_pool(&stmt.sql, stmt.params().to_vec(), &self.admin)
            .await
            .unwrap_or_else(|e| panic!("{}: {e}", stmt.sql));
        rows[0].0
    }
}

fn unique(prefix: &str) -> String {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{prefix}-{}-{n}", std::process::id())
}

/// The whole lifecycle on one server: create, set up, grant, read the
/// catalogs, revoke, drop.
async fn exercise(var: &str, backend: &str) {
    let Some(url) = crate::testkit::matrix::live_url(var, backend) else {
        return;
    };
    let s = Server::connect(url).await;
    let e = s.e();
    let pg = s.admin.dialect().kind() == DialectKind::Postgres;
    let name = unique("rgo-lgn");
    let login = Login::new(LoginName::new(name.clone()).unwrap());
    let account = login.account();
    let q = |n: &str| s.admin.dialect().quote_ident(n);

    // A fresh database, and on MySQL a sibling database beside it.
    let db = DbIdent::new(&name, s.admin.dialect().kind()).unwrap();
    let sib = format!("{}_dw", name.replace('-', "_"));
    s.exec(&s.admin, &e.drop_login_sql(&login)).await;
    s.exec(&s.admin, &format!("CREATE DATABASE {}", q(&name)))
        .await;
    if !pg {
        s.exec(&s.admin, &format!("CREATE DATABASE {}", q(&sib)))
            .await;
    }
    let inside = Pool::connect(&s.url_of(&name)).await.expect("tenant db");
    s.exec(&inside, "CREATE TABLE t (id INT PRIMARY KEY)").await;
    if pg {
        s.exec(&inside, &format!("CREATE SCHEMA {}", q(&sib))).await;
        s.exec(
            &inside,
            "CREATE FUNCTION f() RETURNS int LANGUAGE sql SECURITY DEFINER AS 'SELECT 1'",
        )
        .await;
    }

    // ---- lifecycle ----
    assert_eq!(s.count(&e.login_exists_sql(&login)).await, 0);
    let pw = LoginPassword::new(secrets::password("first")).unwrap();
    s.exec(&s.admin, &e.ensure_login_sql(&login, &pw)).await;
    assert_eq!(s.count(&e.login_exists_sql(&login)).await, 1);
    if !pg {
        // `IF NOT EXISTS`: a second ensure is a no-op.
        s.exec(&s.admin, &e.ensure_login_sql(&login, &pw)).await;
    }
    let pw2 = LoginPassword::new(secrets::password("second")).unwrap();
    s.exec(
        &s.admin,
        &e.alter_login_password_sql(&s.caps, &login, &pw2, true),
    )
    .await;
    if let Some(sql) = e.discard_old_password_sql(&s.caps, &login) {
        s.exec(&s.admin, &sql).await;
    }
    for sql in e.login_options_sql(&s.caps, &login) {
        s.exec(&s.admin, &sql).await;
    }
    if let Some(rights) = e.tenant_rights_sql(&DatabaseName::new(&name).unwrap(), &login) {
        let rows: Vec<(Option<bool>, Option<bool>, Option<bool>)> =
            raw_query_pool(&rights.sql, rights.params().to_vec(), &s.admin)
                .await
                .unwrap();
        assert_eq!(rows.len(), 1);
    }
    // A session lock: taken and released on one connection.
    {
        let mut pinned = s.admin.acquire().await.unwrap();
        pinned.close_on_drop();
        let lock = e.login_lock_sql(&login);
        let taken: Vec<(Option<String>,)> =
            sql::raw_query_on(&lock.sql, lock.params().to_vec(), &mut pinned)
                .await
                .unwrap();
        let taken = taken[0].0.as_deref();
        assert!(
            matches!(taken, Some("1" | "true")),
            "lock not taken: {taken:?}"
        );
        let unlock = e.login_unlock_sql(&login);
        let freed: Vec<(Option<String>,)> =
            sql::raw_query_on(&unlock.sql, unlock.params().to_vec(), &mut pinned)
                .await
                .unwrap();
        let freed = freed[0].0.as_deref();
        assert!(matches!(freed, Some("1" | "true")), "{freed:?}");
    }

    // ---- grants ----
    let scope = LoginScope::database(ServerHost::new("h", 1).unwrap(), db.clone());
    let own = GrantTarget::Own(scope);
    let home = if pg {
        At::Database(db.clone())
    } else {
        At::Server
    };
    let sibling = GrantTarget::Sibling {
        name: SiblingName::new(&sib).unwrap(),
        home,
    };
    for rights in [Rights::Rows, Rights::Migrate] {
        let stmts = e
            .grant_sql(&s.caps, &Grant::new(own.clone(), rights), &account)
            .unwrap();
        s.run_at(&inside, &name, &stmts).await;
    }
    let stmts = e
        .grant_sql(
            &s.caps,
            &Grant::new(sibling.clone(), Rights::Read),
            &account,
        )
        .unwrap();
    s.run_at(&inside, &name, &stmts).await;
    for on in [&own, &sibling] {
        let q = e.grants_on_sql(&s.caps, on).unwrap();
        let pool = if q.at == At::Server {
            &s.admin
        } else {
            &inside
        };
        let rows: Vec<(String, String, String, String)> =
            raw_query_pool(&q.stmt.sql, q.stmt.params().to_vec(), pool)
                .await
                .unwrap_or_else(|err| panic!("{}: {err}", q.stmt.sql));
        assert!(
            rows.iter()
                .any(|(g, ..)| e.account_of(g).is_some_and(|a| a.user == name)),
            "{on:?}: {rows:?}"
        );
    }
    let tables = [q("t")];
    for sql in e.table_grant_sql(&["SELECT", "INSERT"], &tables, &account) {
        s.exec(&inside, &sql).await;
    }

    // ---- catalog ----
    let held = s.rows(&inside, &e.held_grants_sql(&s.caps, &login)).await;
    // `check` matches rows to these rules: the spelling must be the stored one.
    let held_rows: Vec<Held> = held.iter().cloned().map(Held::from).collect();
    for grant in [
        Grant::new(own.clone(), Rights::Migrate),
        Grant::new(sibling.clone(), Rights::Read),
    ] {
        for rule in e
            .planned(&s.caps, &grant)
            .allowed
            .iter()
            .filter(|a| a.required)
        {
            assert!(
                held_rows.iter().any(|h| rule.covers(h)),
                "{rule:?} not in {held:?}"
            );
        }
    }
    assert!(held.iter().any(|(k, _, _)| k == "database"), "{held:?}");
    assert!(
        held.iter()
            .any(|(k, o, _)| k == "table" && o.ends_with(".t")),
        "{held:?}"
    );
    let reach = s
        .rows(&inside, &e.effective_reach_sql(&s.caps, &login))
        .await;
    assert!(reach.iter().any(|(_, o, _)| *o == name), "{reach:?}");

    // ---- ownership ----
    if !pg {
        // A view defined by the login: DROP USER would only warn.
        s.exec(
            &inside,
            &format!(
                "CREATE DEFINER = {} SQL SECURITY DEFINER VIEW v AS SELECT id FROM t",
                s.admin.dialect().quote_ident(&name) + "@`%`"
            ),
        )
        .await;
    }
    let of = |logins: &[Login]| e.foreign_definers_sql(&db, logins);
    let foreign_to_none = of(&[]);
    let pool = if foreign_to_none.at == At::Server {
        &s.admin
    } else {
        &inside
    };
    let all = s.rows(pool, &foreign_to_none.stmt).await;
    assert!(!all.is_empty(), "a definer the test made");
    let others = s.rows(pool, &of(slice::from_ref(&login)).stmt).await;
    assert!(others.len() < all.len() || pg, "{others:?} vs {all:?}");
    let defines = s.rows(&s.admin, &e.definers_of_sql(&login)).await;
    assert!(
        !defines.is_empty(),
        "the login holds grants or defines a view"
    );
    if let Some(owners) = e.foreign_owners_sql(slice::from_ref(&login)) {
        let rows = s.rows(&inside, &owners).await;
        assert!(rows.iter().any(|(_, o, _)| o == "public.t"), "{rows:?}");
    }

    if pg {
        // The current database is marked, so `drop` runs `DROP OWNED` there once.
        let here = s.rows(&inside, &e.definers_of_sql(&login)).await;
        assert!(
            here.iter()
                .any(|(k, o, x)| k == "database" && *o == name && x == "here"),
            "{here:?}"
        );
        let owned = e.owned_by_sql(&login).unwrap();
        assert!(s.rows(&inside, &owned).await.is_empty(), "the admin made t");
        let writable = e.writable_by_sql(Grantee::Account(&account)).unwrap();
        let rows = s.rows(&inside, &writable).await;
        assert!(
            rows.iter().any(|(k, ..)| k == "database"),
            "Migrate holds TEMP: {rows:?}"
        );
        assert!(e.writable_by_sql(Grantee::Public).is_some());
    }
    // One held row taken back by its own revoke: the syntax runs.
    let insert = held_rows
        .iter()
        .find(|h| h.kind == "table" && h.object.ends_with(".t") && h.privilege == "INSERT")
        .expect("INSERT on t");
    for sql in e.revoke_held_sql(&s.caps, insert, Grantee::Account(&account)) {
        s.exec(&inside, &sql).await;
    }
    let after = s.rows(&inside, &e.held_grants_sql(&s.caps, &login)).await;
    assert!(
        !after
            .iter()
            .any(|(k, o, p)| k == "table" && o.ends_with(".t") && p == "INSERT"),
        "{after:?}"
    );

    // ---- take it all back ----
    for sql in e.table_revoke_sql(&[], &tables, &account) {
        s.exec(&inside, &sql).await;
    }
    for on in [&sibling, &own] {
        let stmts = e.revoke_sql(&s.caps, on, &account).unwrap();
        s.run_at(&inside, &name, &stmts).await;
    }
    if let Some(sql) = e.drop_owned_sql(&login) {
        s.exec(&inside, &sql).await;
    }
    if !pg {
        s.exec(&inside, "DROP VIEW v").await;
    }
    inside.close().await;
    let force = if pg { " WITH (FORCE)" } else { "" };
    s.exec(&s.admin, &format!("DROP DATABASE {}{force}", q(&name)))
        .await;
    if !pg {
        s.exec(&s.admin, &format!("DROP DATABASE {}", q(&sib)))
            .await;
    }
    s.exec(&s.admin, &e.drop_login_sql(&login)).await;
    assert_eq!(s.count(&e.login_exists_sql(&login)).await, 0);
    s.admin.close().await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_runs_every_emitter() {
    exercise("DATABASE_URL", "postgres").await;
}

#[cfg(feature = "mysql")]
#[tokio::test]
async fn mysql_runs_every_emitter() {
    exercise("MYSQL_TEST_URL", "mysql").await;
}
