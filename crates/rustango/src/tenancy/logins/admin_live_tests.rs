//! `LoginAdmin` on live PG and MySQL servers. Each run gets its own
//! databases and login; a guard drops them even when an assert fails.

use std::time::Duration;

use super::*;
use crate::auth::signed_cookie::SessionSecret;
use crate::sql::server::{ServerHost, SiblingName};
use crate::sql::{DialectKind, LoginPassword};
use crate::tenancy::logins::{GrantPlan, LoginDeriver, LoginGeneration, Migrates, OwnSibling};

const T: Duration = Duration::from_secs(30);

/// The secret a [`Run`]'s login derives from.
pub(crate) const RUN_SECRET: [u8; 32] = [9; 32];

/// Drops the run's databases and login on drop, from its own runtime, so a
/// failed assert leaves nothing on the server.
struct Cleanup {
    admin_url: String,
    databases: Vec<String>,
    /// `(database, schema)` of a schema-mode run.
    schema: Option<(String, String)>,
    login: Login,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        let (url, dbs, schema, login) = (
            self.admin_url.clone(),
            std::mem::take(&mut self.databases),
            self.schema.take(),
            self.login.clone(),
        );
        let _ = std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let Ok(admin) = Pool::connect_admin(&url, None, T).await else {
                    return;
                };
                let d = admin.dialect();
                let force = if d.kind() == DialectKind::Postgres {
                    " WITH (FORCE)"
                } else {
                    ""
                };
                for db in dbs {
                    let sql = format!("DROP DATABASE IF EXISTS {}{force}", d.quote_ident(&db));
                    let _ = raw_execute_pool(&sql, Vec::new(), &admin).await;
                }
                if let Some((db, schema)) = schema {
                    if let Ok(inside) = Pool::connect_admin(&url, Some(&db), T).await {
                        let sql =
                            format!("DROP SCHEMA IF EXISTS {} CASCADE", d.quote_ident(&schema));
                        let _ = raw_execute_pool(&sql, Vec::new(), &inside).await;
                        if let Some(sql) = d.logins().and_then(|e| e.drop_owned_sql(&login)) {
                            let _ = raw_execute_pool(&sql, Vec::new(), &inside).await;
                        }
                        inside.close().await;
                    }
                }
                if let Some(e) = d.logins() {
                    // Postgres: a role with grants left elsewhere needs DROP OWNED first.
                    if let Some(sql) = e.drop_owned_sql(&login) {
                        let _ = raw_execute_pool(&sql, Vec::new(), &admin).await;
                    }
                    let _ = raw_execute_pool(&e.drop_login_sql(&login), Vec::new(), &admin).await;
                }
                admin.close().await;
            });
        })
        .join();
    }
}

fn unique(prefix: &str) -> String {
    static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{prefix}-{}-{n}", std::process::id())
}

pub(crate) struct Run {
    admin_url: String,
    pub(crate) raw: Pool,
    kind: DialectKind,
    db: String,
    pub(crate) other: String,
    pub(crate) login: TenantLogin,
    pub(crate) plan: GrantPlan,
    /// The admin URL inside the run's database.
    pub(crate) url: TenantUrl,
    _cleanup: Cleanup,
}

impl Run {
    pub(crate) async fn new(var: &str, backend: &str) -> Option<Self> {
        let admin_url = crate::testkit::matrix::live_url(var, backend)?;
        let raw = Pool::connect_admin(&admin_url, None, T)
            .await
            .expect("admin");
        let kind = raw.dialect().kind();
        let db = unique("rgo-la");
        let other = format!("{db}-b");
        let sibling = format!("{}_dw", db.replace('-', "_"));
        let deriver = LoginDeriver::new(SessionSecret::from_bytes(RUN_SECRET.to_vec()), None);
        let admin = TenantUrl::new(admin_url.clone()).expect("admin URL");
        let server: ServerHost = admin.server().expect("host");
        let scope = LoginScope::database(server, DbIdent::new(&db, kind).unwrap());
        let login = deriver.login_for(&scope, LoginGeneration::ZERO);
        let cleanup = Cleanup {
            admin_url: admin_url.clone(),
            databases: vec![db.clone(), other.clone(), sibling.clone()],
            schema: None,
            login: login.login().clone(),
        };
        let q = |n: &str| raw.dialect().quote_ident(n);
        for name in [&db, &other] {
            raw_execute_pool(&format!("CREATE DATABASE {}", q(name)), Vec::new(), &raw)
                .await
                .unwrap();
        }
        let auth = TenantAuth::Derived(scope);
        let own = if kind == DialectKind::Mysql {
            vec![OwnSibling::claimed(SiblingName::new(&sibling).unwrap())]
        } else {
            Vec::new()
        };
        let plan = GrantPlan::for_tenant(&auth, &own, &[], Migrates::TenantLogin).unwrap();
        let url = admin.with_database(&db);
        Some(Self {
            admin_url,
            raw,
            kind,
            db,
            other,
            login,
            plan,
            url,
            _cleanup: cleanup,
        })
    }

    pub(crate) async fn admin(&self) -> LoginAdmin {
        let admin = ServerAdmin::connect(&self.admin_url, T)
            .await
            .expect("admin");
        LoginAdmin::new("acme", admin).expect("a server")
    }

    async fn exec(&self, pool: &Pool, sql: &str) {
        raw_execute_pool(sql, Vec::new(), pool)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }

    /// A pool as the tenant login, inside its database.
    async fn as_tenant(&self, password: &LoginPassword) -> Result<Pool, String> {
        let url = self
            .url
            .with_userinfo(self.login.name(), Some(password.expose()));
        Pool::connect_diagnosed(url.expose(), T)
            .await
            .map_err(|d| format!("{:?}", d.fault))
    }

    fn grantee(&self) -> String {
        let d = self.raw.dialect();
        let name = d.quote_ident(self.login.name());
        if self.kind == DialectKind::Mysql {
            format!("{name}@'%'")
        } else {
            name
        }
    }
}

/// Create, re-run, repair the password, revoke a fleet extra, refuse a
/// foreign extra, rotate, then drop.
async fn lifecycle(var: &str, backend: &str) {
    let Some(r) = Run::new(var, backend).await else {
        return;
    };
    let a = r.admin().await;
    let none = &Fleet::new(&r.plan, []);

    let first = a
        .ensure(&r.login, &r.plan, Grantor::Admin, ProbeAt::Url(&r.url), none)
        .await
        .expect("ensure");
    assert!(first.created && !first.password_reset, "{first:?}");
    let again = a
        .ensure(&r.login, &r.plan, Grantor::Admin, ProbeAt::Url(&r.url), none)
        .await
        .expect("ensure again");
    assert!(!again.created && !again.password_reset, "{again:?}");
    let tenant = r
        .as_tenant(r.login.current())
        .await
        .expect("tenant logs in");
    r.exec(&tenant, "CREATE TABLE t (id INT PRIMARY KEY)").await;
    tenant.close().await;

    // A password changed by hand is put back.
    let alter = format!(
        "ALTER {} {} {}",
        if r.kind == DialectKind::Mysql {
            "USER"
        } else {
            "ROLE"
        },
        r.grantee(),
        if r.kind == DialectKind::Mysql {
            "IDENTIFIED BY 'other-pass'"
        } else {
            "PASSWORD 'other-pass'"
        }
    );
    r.exec(&r.raw, &alter).await;
    let repaired = a
        .ensure(&r.login, &r.plan, Grantor::Admin, ProbeAt::Url(&r.url), none)
        .await
        .expect("repair");
    assert!(repaired.password_reset, "{repaired:?}");

    // An extra grant on another rustango target is revoked; on anything
    // else it refuses with the fix.
    let other_db = DbIdent::new(&r.other, r.kind).unwrap();
    let other_scope = LoginScope::database(ServerHost::new("x", 1).unwrap(), other_db.clone());
    let other = GrantTarget::Own(other_scope);
    let on_other = if r.kind == DialectKind::Mysql {
        format!(
            "GRANT SELECT ON {}.* TO {}",
            r.raw.dialect().quote_ident(&r.other),
            r.grantee()
        )
    } else {
        format!(
            "GRANT CONNECT ON DATABASE {} TO {}",
            r.raw.dialect().quote_ident(&r.other),
            r.grantee()
        )
    };
    r.exec(&r.raw, &on_other).await;
    let refused = a
        .ensure(&r.login, &r.plan, Grantor::Admin, ProbeAt::Url(&r.url), none)
        .await;
    assert!(
        matches!(refused, Err(LoginError::ExtraRights { .. })),
        "{refused:?}"
    );
    let fixed = a
        .ensure(
            &r.login,
            &r.plan,
            Grantor::Admin,
            ProbeAt::Url(&r.url),
            &Fleet::new(&r.plan, [other.clone()]),
        )
        .await
        .expect("revoked as a fleet target");
    assert!(!fixed.revoked.is_empty(), "{fixed:?}");

    // The owner's pool makes the in-database grants just as well.
    let inside = Pool::connect_admin(&r.admin_url, Some(&r.db), T)
        .await
        .unwrap();
    a.ensure(&r.login, &r.plan, Grantor::Owner(&inside), ProbeAt::Url(&r.url), none)
        .await
        .expect("ensure through the owner");
    inside.close().await;

    // A purged target keeps no grant for a later claimant.
    let revoked = a.revoke_target(&other).await.expect("revoke a target");
    assert!(revoked.accounts.is_empty(), "already revoked: {revoked:?}");
    r.exec(&r.raw, &on_other).await;
    let revoked = a.revoke_target(&other).await.expect("revoke a target");
    assert!(
        revoked
            .accounts
            .iter()
            .any(|a| a.starts_with(r.login.name())),
        "{revoked:?}"
    );

    // Rotation keeps the old password only where the server can.
    let rotated = a.rotate(&r.login).await.expect("rotate");
    let expected = if a.caps.dual_passwords {
        Rotated::Retained
    } else {
        Rotated::Replaced
    };
    assert_eq!(rotated, expected);
    let discarded = a.discard_old(r.login.login()).await.expect("discard");
    assert_eq!(discarded == Discarded::Done, rotated == Rotated::Retained);

    let own = OwnLogin::of(&TenantAuth::Registry, |_| unreachable!());
    assert!(own.is_none());
    let own = OwnLogin(r.login.login().clone());
    if r.kind == DialectKind::Postgres {
        // It owns `t`: kept unless the data goes too.
        let kept = a.drop(&own, DropData::Keep).await;
        assert!(matches!(kept, Err(LoginError::OwnsData { .. })), "{kept:?}");
    }
    a.drop(&own, DropData::Purge).await.expect("drop");
    let gone: Vec<(i64,)> = raw_query_pool(
        &a.emitter.login_exists_sql(r.login.login()).sql,
        a.emitter
            .login_exists_sql(r.login.login())
            .params()
            .to_vec(),
        &r.raw,
    )
    .await
    .unwrap();
    assert_eq!(gone[0].0, 0);
    a.close().await;
    r.raw.close().await;
}

/// The lock lives on the pinned connection that took it, until unlock.
async fn the_lock_is_pinned(var: &str, backend: &str) {
    let Some(r) = Run::new(var, backend).await else {
        return;
    };
    let a = r.admin().await;
    let mut locked = a.lock(r.login.login()).await.expect("lock");
    let holder: Vec<(String,)> = if r.kind == DialectKind::Mysql {
        raw_query_on(
            "SELECT CAST(CONNECTION_ID() AS CHAR)",
            Vec::new(),
            &mut locked.conn,
        )
        .await
        .unwrap()
    } else {
        raw_query_on(
            "SELECT pg_backend_pid()::text",
            Vec::new(),
            &mut locked.conn,
        )
        .await
        .unwrap()
    };
    let key = format!("rgo_login:{}", r.login.name());
    let seen: Vec<(Option<String>,)> = if r.kind == DialectKind::Mysql {
        raw_query_pool(
            "SELECT CAST(IS_USED_LOCK(?) AS CHAR)",
            vec![key.clone().into()],
            &r.raw,
        )
        .await
        .unwrap()
    } else {
        raw_query_pool(
            "SELECT pid::text FROM pg_locks WHERE locktype = 'advisory' AND granted \
             AND objid = (hashtext($1)::bigint & 4294967295)::oid",
            vec![format!("rustango.tenant-role:{}", r.login.name()).into()],
            &r.raw,
        )
        .await
        .unwrap()
    };
    assert_eq!(
        seen.first().and_then(|s| s.0.clone()),
        Some(holder[0].0.clone())
    );
    locked.unlock().await.expect("unlock");
    let free: Vec<(Option<String>,)> = if r.kind == DialectKind::Mysql {
        raw_query_pool(
            "SELECT CAST(IS_USED_LOCK(?) AS CHAR)",
            vec![key.into()],
            &r.raw,
        )
        .await
        .unwrap()
    } else {
        raw_query_pool(
            "SELECT pid::text FROM pg_locks WHERE locktype = 'advisory' AND granted \
             AND objid = (hashtext($1)::bigint & 4294967295)::oid",
            vec![format!("rustango.tenant-role:{}", r.login.name()).into()],
            &r.raw,
        )
        .await
        .unwrap()
    };
    assert!(free.first().and_then(|s| s.0.clone()).is_none(), "{free:?}");
    a.close().await;
    r.raw.close().await;
}

/// MySQL: a login that still defines a view is not dropped (DROP USER
/// would only warn, 4005, and orphan the view).
async fn a_definer_blocks_the_drop(var: &str, backend: &str) {
    let Some(r) = Run::new(var, backend).await else {
        return;
    };
    if r.kind != DialectKind::Mysql {
        return;
    }
    let a = r.admin().await;
    a.ensure(
        &r.login,
        &r.plan,
        Grantor::Admin,
        ProbeAt::Url(&r.url),
        &Fleet::new(&r.plan, []),
    )
    .await
    .expect("ensure");
    let inside = Pool::connect_admin(&r.admin_url, Some(&r.db), T)
        .await
        .unwrap();
    r.exec(&inside, "CREATE TABLE t (id INT PRIMARY KEY)").await;
    r.exec(
        &inside,
        &format!(
            "CREATE DEFINER = {} SQL SECURITY DEFINER VIEW v AS SELECT id FROM t",
            r.grantee()
        ),
    )
    .await;
    let own = OwnLogin(r.login.login().clone());
    let refused = a.drop(&own, DropData::Keep).await;
    assert!(
        matches!(refused, Err(LoginError::DefinerRemains { .. })),
        "{refused:?}"
    );
    r.exec(&inside, "DROP VIEW v").await;
    inside.close().await;
    a.drop(&own, DropData::Keep)
        .await
        .expect("drop once nothing is defined");
    a.close().await;
    r.raw.close().await;
}

/// Dropping a held lock without `unlock` frees it: its connection closes.
async fn a_dropped_lock_is_freed(var: &str, backend: &str) {
    let Some(r) = Run::new(var, backend).await else {
        return;
    };
    let a = r.admin().await;
    let held = a.lock(r.login.login()).await.expect("lock");
    drop(held);
    let again = tokio::time::timeout(LOCK_WAIT, a.lock(r.login.login()))
        .await
        .expect("within the wait")
        .expect("lock again");
    again.unlock().await.expect("unlock");
    a.close().await;
    r.raw.close().await;
}

/// Postgres schema mode: over the registry's pool, ensure and drop a
/// schema tenant's login.
async fn schema_mode_over_ensure_drop(var: &str, backend: &str) {
    let Some(admin_url) = crate::testkit::matrix::live_url(var, backend) else {
        return;
    };
    let registry = Pool::connect(&admin_url).await.expect("registry");
    if registry.dialect().kind() != DialectKind::Postgres {
        registry.close().await;
        return;
    }
    let db: Vec<(String,)> =
        raw_query_pool("SELECT current_database()::text", Vec::new(), &registry)
            .await
            .unwrap();
    let db = db[0].0.clone();
    let schema = unique("rgo_la_s").replace('-', "_");
    let scope = LoginScope::schema(&db, &schema).unwrap();
    let deriver = LoginDeriver::new(SessionSecret::from_bytes(vec![9; 32]), None);
    let login = deriver.login_for(&scope, LoginGeneration::ZERO);
    let _cleanup = Cleanup {
        admin_url: admin_url.clone(),
        databases: Vec::new(),
        schema: Some((db.clone(), schema.clone())),
        login: login.login().clone(),
    };
    let q = registry.dialect().quote_ident(&schema);
    raw_execute_pool(&format!("CREATE SCHEMA {q}"), Vec::new(), &registry)
        .await
        .unwrap();
    raw_execute_pool(
        &format!("CREATE TABLE {q}.posts (id INT PRIMARY KEY)"),
        Vec::new(),
        &registry,
    )
    .await
    .unwrap();
    let me = crate::sql::server::LoginName::new("rgo-registry").unwrap();
    let plan = GrantPlan::for_tenant(
        &TenantAuth::Schema(scope),
        &[],
        &[],
        Migrates::Migrator(Login::new(me)),
    )
    .unwrap();
    let url = TenantUrl::new(admin_url).expect("URL");
    let a = LoginAdmin::over("acme", &registry).await.expect("over");
    let ensured = a
        .ensure(&login, &plan, Grantor::Admin, ProbeAt::Url(&url), &Fleet::new(&plan, []))
        .await
        .expect("ensure");
    assert!(ensured.created, "{ensured:?}");
    assert!(ensured.report.extra.is_empty(), "{ensured:?}");
    // The registry's own login is never dropped through it (a reserved
    // name such as `postgres` cannot even be named as a tenant login).
    let me = a.me().await.expect("me");
    if let Ok(name) = crate::sql::server::LoginName::new(me.user) {
        let refused = a.drop(&OwnLogin(Login::new(name)), DropData::Purge).await;
        assert!(
            matches!(refused, Err(LoginError::Protected { .. })),
            "{refused:?}"
        );
    }
    let own = OwnLogin(login.login().clone());
    a.drop(&own, DropData::Keep).await.expect("drop");
    let gone: Vec<(i64,)> = raw_query_pool(
        &a.emitter.login_exists_sql(login.login()).sql,
        a.emitter.login_exists_sql(login.login()).params().to_vec(),
        &registry,
    )
    .await
    .unwrap();
    assert_eq!(gone[0].0, 0);
    a.close().await;
    registry.close().await;
}

/// Schema mode under a CREATEROLE registry that is no superuser: `ensure`
/// skips a table another login made (that login grants its own), and a
/// kept drop revokes instead of `DROP OWNED`, which needs the role's rights.
async fn schema_mode_as_a_createrole_registry(var: &str, backend: &str) {
    let Some(admin_url) = crate::testkit::matrix::live_url(var, backend) else {
        return;
    };
    let root = Pool::connect(&admin_url).await.expect("registry");
    if root.dialect().kind() != DialectKind::Postgres {
        root.close().await;
        return;
    }
    let db: Vec<(String,)> = raw_query_pool("SELECT current_database()::text", Vec::new(), &root)
        .await
        .unwrap();
    let db = db[0].0.clone();
    let tag = unique("rgo_la_cr").replace('-', "_");
    let (reg, other, schema) = (format!("{tag}_reg"), format!("{tag}_oth"), format!("{tag}_s"));
    let role = |name: &str| Login::new(crate::sql::server::LoginName::new(name).unwrap());
    let _reg_cleanup = Cleanup {
        admin_url: admin_url.clone(),
        databases: Vec::new(),
        schema: None,
        login: role(&reg),
    };
    let _other_cleanup = Cleanup {
        admin_url: admin_url.clone(),
        databases: Vec::new(),
        schema: None,
        login: role(&other),
    };
    let scope = LoginScope::schema(&db, &schema).unwrap();
    let deriver = LoginDeriver::new(SessionSecret::from_bytes(vec![9; 32]), None);
    let login = deriver.login_for(&scope, LoginGeneration::ZERO);
    let _cleanup = Cleanup {
        admin_url: admin_url.clone(),
        databases: Vec::new(),
        schema: Some((db.clone(), schema.clone())),
        login: login.login().clone(),
    };
    let q = |n: &str| root.dialect().quote_ident(n);
    for sql in [
        format!("CREATE ROLE {} LOGIN CREATEROLE PASSWORD 'pw'", q(&reg)),
        format!("CREATE ROLE {}", q(&other)),
        format!("GRANT CREATE ON DATABASE {} TO {}", q(&db), q(&reg)),
    ] {
        raw_execute_pool(&sql, Vec::new(), &root).await.unwrap();
    }
    // One connection: every step runs on the one the lock pins.
    let registry = root.connect_as(&reg, "pw", T).await.expect("as registry");
    for sql in [
        format!("CREATE SCHEMA {}", q(&schema)),
        format!("CREATE TABLE {}.posts (id INT)", q(&schema)),
        format!("GRANT USAGE, CREATE ON SCHEMA {} TO {}", q(&schema), q(&other)),
    ] {
        raw_execute_pool(&sql, Vec::new(), &registry).await.unwrap();
    }
    // One connection: SET ROLE holds per session.
    let mut conn = root.acquire().await.unwrap();
    for sql in [
        format!("SET ROLE {}", q(&other)),
        format!("CREATE TABLE {}.theirs (id INT)", q(&schema)),
        "RESET ROLE".to_owned(),
    ] {
        crate::sql::raw_execute_on(&sql, Vec::new(), &mut conn)
            .await
            .unwrap();
    }
    drop(conn);
    let plan = GrantPlan::for_tenant(&TenantAuth::Schema(scope.clone()), &[], &[], Migrates::Registry)
        .unwrap();
    let a = LoginAdmin::over("acme", &registry).await.expect("over");
    a.ensure(
        &login,
        &plan,
        Grantor::Admin,
        ProbeAt::Beside(&registry),
        &Fleet::new(&plan, []),
    )
    .await
    .expect("ensure beside a table it may not grant");
    assert_eq!(
        readiness(&registry, login.login(), &scope).await.unwrap(),
        Readiness::Ready
    );
    let tenant = registry
        .connect_as(login.name(), login.current().expose(), T)
        .await
        .expect("tenant logs in");
    let read = |t: &str| format!("SELECT count(*) FROM {}.{t}", q(&schema));
    let ok: Result<Vec<(i64,)>, _> = raw_query_pool(&read("posts"), Vec::new(), &tenant).await;
    assert!(ok.is_ok(), "{ok:?}");
    let refused: Result<Vec<(i64,)>, _> = raw_query_pool(&read("theirs"), Vec::new(), &tenant).await;
    assert!(refused.is_err(), "another login's table without its grant");
    tenant.close().await;
    a.drop(&OwnLogin(login.login().clone()), DropData::Keep)
        .await
        .expect("a kept drop needs no membership in the role");
    let gone: Vec<(i64,)> = raw_query_pool(
        &a.emitter.login_exists_sql(login.login()).sql,
        a.emitter.login_exists_sql(login.login()).params().to_vec(),
        &root,
    )
    .await
    .unwrap();
    assert_eq!(gone[0].0, 0);
    // Gone already: a second drop touches nothing.
    a.drop(&OwnLogin(login.login().clone()), DropData::Keep)
        .await
        .expect("no login to drop");
    a.close().await;
    registry.close().await;
    root.close().await;
}

/// `over` borrows the pool: closing the service leaves it open. Only
/// Postgres schema tenants use it.
async fn over_leaves_the_pool_open(var: &str, backend: &str) {
    let Some(r) = Run::new(var, backend).await else {
        return;
    };
    if r.kind == DialectKind::Mysql {
        let refused = LoginAdmin::over("acme", &r.raw).await;
        assert!(
            matches!(refused, Err(LoginError::BorrowedAdmin)),
            "{:?}",
            refused.err()
        );
        r.raw.close().await;
        return;
    }
    let a = LoginAdmin::over("acme", &r.raw).await.expect("over");
    a.close().await;
    let one: Vec<(i64,)> =
        raw_query_pool("SELECT COUNT(*) FROM (SELECT 1 AS x) t", Vec::new(), &r.raw)
            .await
            .expect("the borrowed pool still works");
    assert_eq!(one[0].0, 1);
    r.raw.close().await;
}

macro_rules! per_backend {
    ($($name:ident),* $(,)?) => {
        $(
            mod $name {
                #[cfg(feature = "postgres")]
                #[tokio::test]
                async fn postgres() {
                    super::$name("DATABASE_URL", "postgres").await;
                }

                #[cfg(feature = "mysql")]
                #[tokio::test]
                async fn mysql() {
                    super::$name("MYSQL_TEST_URL", "mysql").await;
                }
            }
        )*
    };
}

per_backend!(
    lifecycle,
    the_lock_is_pinned,
    a_dropped_lock_is_freed,
    a_definer_blocks_the_drop,
    schema_mode_over_ensure_drop,
    schema_mode_as_a_createrole_registry,
    over_leaves_the_pool_open,
);
