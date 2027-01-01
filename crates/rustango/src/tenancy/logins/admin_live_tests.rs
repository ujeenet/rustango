//! `LoginAdmin` on live PG and MySQL servers. Each run gets its own
//! databases and login; a guard drops them even when an assert fails.

use crate::sql;
use crate::testkit::matrix;
use std::sync::atomic::AtomicU32;
use std::time::Duration;

use super::*;
use crate::auth::signed_cookie::SessionSecret;
use crate::sql::server::{LoginName, ServerHost, SiblingName};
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
    static SEQ: AtomicU32 = AtomicU32::new(0);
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
        let admin_url = matrix::live_url(var, backend)?;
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
        // Unprepared: MySQL refuses CREATE PROCEDURE/EVENT/TRIGGER prepared.
        let mut conn = pool.acquire().await.expect("acquire");
        conn.execute_unprepared(sql)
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
        .ensure(
            &r.login,
            &r.plan,
            Grantor::Admin,
            ProbeAt::Url(&r.url),
            none,
        )
        .await
        .expect("ensure");
    assert!(first.created && !first.password_reset, "{first:?}");
    let again = a
        .ensure(
            &r.login,
            &r.plan,
            Grantor::Admin,
            ProbeAt::Url(&r.url),
            none,
        )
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
        .ensure(
            &r.login,
            &r.plan,
            Grantor::Admin,
            ProbeAt::Url(&r.url),
            none,
        )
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
        .ensure(
            &r.login,
            &r.plan,
            Grantor::Admin,
            ProbeAt::Url(&r.url),
            none,
        )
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
    a.ensure(
        &r.login,
        &r.plan,
        Grantor::Owner(&inside),
        ProbeAt::Url(&r.url),
        none,
    )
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
        // What it owns may serve another app, so it is not turned off.
        let kept = a.retire(&own).await;
        assert!(
            matches!(&kept, Err(LoginError::Kept { off: false, source, .. })
                if matches!(**source, LoginError::OwnsData { .. })),
            "{kept:?}"
        );
        a.check(&r.login, &r.plan, ProbeAt::Url(&r.url))
            .await
            .expect("a login that owns data was turned off");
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

/// A rotation run twice, or after the secret was put back and set again,
/// keeps both passwords working until the old one is discarded.
async fn rotating_again_keeps_the_old_password(var: &str, backend: &str) {
    let Some(r) = Run::new(var, backend).await else {
        return;
    };
    let a = r.admin().await;
    let fleet = Fleet::new(&r.plan, []);
    let at = ProbeAt::Url(&r.url);
    a.ensure(&r.login, &r.plan, Grantor::Admin, at, &fleet)
        .await
        .expect("ensure");
    let next = LoginDeriver::new(SessionSecret::from_bytes(vec![10; 32]), None)
        .login_for(r.plan.scope(), LoginGeneration::ZERO);
    let works = async |login: &TenantLogin| match r.as_tenant(login.current()).await {
        Ok(pool) => {
            pool.close().await;
            true
        }
        Err(_) => false,
    };
    let two = a.caps.dual_passwords;
    for (old, new) in [
        (&r.login, &next),
        (&r.login, &next),
        (&next, &r.login),
        (&r.login, &next),
    ] {
        let done = a.rotate_from(Some(old), new, at).await.expect("rotate");
        assert_eq!(done == Rotated::Retained, two);
        assert!(works(new).await, "the new password");
        assert_eq!(works(old).await, two, "the old password");
    }
    a.discard_old(next.login()).await.expect("discard");
    assert!(works(&next).await, "the main password was discarded");
    assert!(!works(&r.login).await, "the old password outlived discard");
    a.close().await;
    r.raw.close().await;
}

/// `ensure` under a new secret keeps the previous password working while
/// servers still use it, as `rotate` does.
async fn ensure_keeps_the_previous_password(var: &str, backend: &str) {
    let Some(r) = Run::new(var, backend).await else {
        return;
    };
    let a = r.admin().await;
    let fleet = Fleet::new(&r.plan, []);
    let at = ProbeAt::Url(&r.url);
    a.ensure(&r.login, &r.plan, Grantor::Admin, at, &fleet)
        .await
        .expect("ensure");
    let secret = |b: u8| SessionSecret::from_bytes(vec![b; 32]);
    let old = SessionSecret::from_bytes(RUN_SECRET.to_vec());
    let next =
        LoginDeriver::new(secret(10), Some(old)).login_for(r.plan.scope(), LoginGeneration::ZERO);
    a.ensure(&next, &r.plan, Grantor::Admin, at, &fleet)
        .await
        .expect("ensure under the new secret");
    let works = async |login: &TenantLogin| match r.as_tenant(login.current()).await {
        Ok(pool) => {
            pool.close().await;
            true
        }
        Err(_) => false,
    };
    assert!(works(&next).await, "the new password");
    assert_eq!(works(&r.login).await, a.caps.dual_passwords, "the old one");
    // A password the server never told us is replaced for good.
    let unknown = LoginDeriver::new(secret(12), Some(secret(11)))
        .login_for(r.plan.scope(), LoginGeneration::ZERO);
    a.ensure(&unknown, &r.plan, Grantor::Admin, at, &fleet)
        .await
        .expect("ensure over an unknown password");
    assert!(!works(&next).await, "an unknown password was kept");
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
    if r.kind == DialectKind::Postgres {
        // The server drops this session about a minute after a silent client.
        let idle: Vec<(String,)> =
            raw_query_on("SHOW tcp_keepalives_idle", Vec::new(), &mut locked.conn)
                .await
                .unwrap();
        assert_eq!(idle[0].0, "30");
    }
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
    let Some(admin_url) = matrix::live_url(var, backend) else {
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
    let me = LoginName::new("rgo-registry").unwrap();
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
        .ensure(
            &login,
            &plan,
            Grantor::Admin,
            ProbeAt::Url(&url),
            &Fleet::new(&plan, []),
        )
        .await
        .expect("ensure");
    assert!(ensured.created, "{ensured:?}");
    assert!(ensured.report.extra.is_empty(), "{ensured:?}");
    // The registry's own login is never dropped through it (a reserved
    // name such as `postgres` cannot even be named as a tenant login).
    let me = a.me().await.expect("me");
    if let Ok(name) = LoginName::new(me.user) {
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
    let Some(admin_url) = matrix::live_url(var, backend) else {
        return;
    };
    let server = Pool::connect(&admin_url).await.expect("server");
    if server.dialect().kind() != DialectKind::Postgres {
        server.close().await;
        return;
    }
    let tag = unique("rgo_la_cr").replace('-', "_");
    let (reg, other, schema) = (
        format!("{tag}_reg"),
        format!("{tag}_oth"),
        format!("{tag}_s"),
    );
    // Its own registry database, hardened as `ensure` asks: a CREATEROLE
    // registry cannot take TEMPORARY from PUBLIC on a database it does not own.
    let db = format!("{tag}_db");
    let role = |name: &str| Login::new(LoginName::new(name).unwrap());
    let _reg_cleanup = Cleanup {
        admin_url: admin_url.clone(),
        databases: vec![db.clone()],
        schema: None,
        login: role(&reg),
    };
    let q = |n: &str| server.dialect().quote_ident(n);
    for sql in [
        format!("CREATE DATABASE {}", q(&db)),
        format!("REVOKE TEMPORARY ON DATABASE {} FROM PUBLIC", q(&db)),
    ] {
        raw_execute_pool(&sql, Vec::new(), &server).await.unwrap();
    }
    server.close().await;
    let root = Pool::connect_admin(&admin_url, Some(&db), T)
        .await
        .expect("registry");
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
    let pw = crate::testkit::secrets::password("registry");
    for sql in [
        format!("CREATE ROLE {} LOGIN CREATEROLE PASSWORD '{pw}'", q(&reg)),
        format!("CREATE ROLE {}", q(&other)),
        format!("GRANT CREATE ON DATABASE {} TO {}", q(&db), q(&reg)),
        // PG 14's default, on every version: only the owner may take it back.
        "GRANT CREATE ON SCHEMA public TO PUBLIC".to_owned(),
    ] {
        raw_execute_pool(&sql, Vec::new(), &root).await.unwrap();
    }
    // One connection: every step runs on the one the lock pins.
    let registry = root.connect_as(&reg, &pw, T).await.expect("as registry");
    for sql in [
        format!("CREATE SCHEMA {}", q(&schema)),
        format!("CREATE TABLE {}.posts (id INT)", q(&schema)),
        format!(
            "GRANT USAGE, CREATE ON SCHEMA {} TO {}",
            q(&schema),
            q(&other)
        ),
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
        sql::raw_execute_on(&sql, Vec::new(), &mut conn)
            .await
            .unwrap();
    }
    drop(conn);
    let plan = GrantPlan::for_tenant(
        &TenantAuth::Schema(scope.clone()),
        &[],
        &[],
        Migrates::Registry,
    )
    .unwrap();
    let a = LoginAdmin::over("acme", &registry).await.expect("over");
    let fleet = Fleet::new(&plan, []);
    let ensure = || {
        a.ensure(
            &login,
            &plan,
            Grantor::Admin,
            ProbeAt::Beside(&registry),
            &fleet,
        )
    };
    let refused = ensure().await;
    let Err(LoginError::CanCreate { fix_sql, .. }) = refused else {
        panic!("PUBLIC's CREATE on public: {refused:?}");
    };
    assert_eq!(fix_sql, [r#"REVOKE CREATE ON SCHEMA "public" FROM PUBLIC"#]);
    for sql in &fix_sql {
        raw_execute_pool(sql, Vec::new(), &root).await.unwrap();
    }
    ensure()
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
    let refused: Result<Vec<(i64,)>, _> =
        raw_query_pool(&read("theirs"), Vec::new(), &tenant).await;
    assert!(refused.is_err(), "another login's table without its grant");
    tenant.close().await;
    // A type under the registry's default privileges is taken back too; what
    // `other` granted only it can, so the drop names those revokes.
    let mood = format!("CREATE TYPE {}.mood AS ENUM ('ok')", q(&schema));
    raw_execute_pool(&mood, Vec::new(), &registry)
        .await
        .unwrap();
    let as_other = |stmts: Vec<String>| {
        let (root, other) = (&root, q(&other));
        async move {
            let mut conn = root.acquire().await.unwrap();
            for sql in std::iter::once(format!("SET ROLE {other}"))
                .chain(stmts)
                .chain(["RESET ROLE".to_owned()])
            {
                sql::raw_execute_on(&sql, Vec::new(), &mut conn)
                    .await
                    .unwrap_or_else(|e| panic!("{sql}: {e}"));
            }
        }
    };
    let (s, t) = (q(&schema), q(login.name()));
    as_other(vec![
        format!("GRANT SELECT ON {s}.theirs TO {t}"),
        format!("ALTER DEFAULT PRIVILEGES IN SCHEMA {s} GRANT SELECT ON TABLES TO {t}"),
    ])
    .await;
    let own = OwnLogin(login.login().clone());
    let Err(LoginError::Kept {
        off: true, source, ..
    }) = a.retire(&own).await
    else {
        panic!("a role other logins granted to was dropped");
    };
    let LoginError::GrantedByOthers { grants, .. } = *source else {
        panic!("{source}");
    };
    // Kept, but its password opens nothing any more.
    let refused = registry
        .connect_as(login.name(), login.current().expose(), T)
        .await;
    assert!(refused.is_err(), "a kept role still logs in");
    let o = q(&other);
    let as_grantor = |sql: String| format!("SET ROLE {o}; {sql}; RESET ROLE;");
    assert_eq!(
        grants.iter().map(|g| g.sql.clone()).collect::<Vec<_>>(),
        [
            as_grantor(format!(
                "ALTER DEFAULT PRIVILEGES FOR ROLE {o} IN SCHEMA {s} REVOKE SELECT ON TABLES FROM {t}"
            )),
            as_grantor(format!(r#"REVOKE SELECT ON TABLE {s}."theirs" FROM {t}"#)),
        ]
    );
    assert!(grants.iter().all(|g| g.grantor == other), "{grants:?}");
    // A tenant that takes the schema again gets its login back.
    ensure().await.expect("ensure turns the login on again");
    registry
        .connect_as(login.name(), login.current().expose(), T)
        .await
        .expect("the login is on again")
        .close()
        .await;
    // Pasted as they are, by a superuser in the database each one names.
    let here: Vec<(String,)> = raw_query_pool("SELECT current_database()::text", Vec::new(), &root)
        .await
        .unwrap();
    for g in &grants {
        assert_eq!(g.database, here[0].0);
        // One statement a time, on one session: the pool's `execute` prepares.
        let mut conn = root.acquire().await.unwrap();
        for sql in g.sql.split_terminator(';') {
            sql::raw_execute_on(sql.trim(), Vec::new(), &mut conn)
                .await
                .unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
    }
    a.drop(&own, DropData::Keep)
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

/// `check` reads the plan and logs in; a login that migrates must also
/// create and drop a table, which a revoked CREATE fails.
async fn check_probes_create(var: &str, backend: &str) {
    let Some(r) = Run::new(var, backend).await else {
        return;
    };
    let a = r.admin().await;
    let none = &Fleet::new(&r.plan, []);
    a.ensure(
        &r.login,
        &r.plan,
        Grantor::Admin,
        ProbeAt::Url(&r.url),
        none,
    )
    .await
    .expect("ensure");
    let report = a
        .check(&r.login, &r.plan, ProbeAt::Url(&r.url))
        .await
        .expect("check");
    // `reach` also lists other databases open to PUBLIC on a shared server.
    assert!(
        report.extra.is_empty() && report.missing.is_empty(),
        "{report:?}"
    );
    let revoke = if r.kind == DialectKind::Mysql {
        format!(
            "REVOKE CREATE ON {}.* FROM {}",
            r.raw.dialect().quote_ident(&r.db.replace('_', "\\_")),
            r.grantee()
        )
    } else {
        // PG 14 and older also grant it to PUBLIC, which the login inherits.
        format!(
            "REVOKE CREATE ON SCHEMA public FROM {}, PUBLIC",
            r.grantee()
        )
    };
    let inside = Pool::connect_admin(&r.admin_url, Some(&r.db), T)
        .await
        .unwrap();
    r.exec(
        if r.kind == DialectKind::Mysql {
            &r.raw
        } else {
            &inside
        },
        &revoke,
    )
    .await;
    inside.close().await;
    let report = a
        .check(&r.login, &r.plan, ProbeAt::Url(&r.url))
        .await
        .expect("check");
    assert!(
        report
            .missing
            .iter()
            .any(|m| m == &format!("CREATE in {}", r.db)),
        "{report:?}"
    );
    a.close().await;
    r.raw.close().await;
}

/// MySQL: objects that run as another login are recreated on a session of
/// the tenant login, which becomes their definer; triggers and functions
/// are refused first while binary logging does not trust their creator.
async fn definers_are_rebuilt_as_the_tenant(var: &str, backend: &str) {
    let Some(r) = Run::new(var, backend).await else {
        return;
    };
    if r.kind != DialectKind::Mysql {
        return;
    }
    // The previous login defined them, as an adopted tenant's did. An admin
    // definer holds SYSTEM_USER, which no tenant login may drop.
    let old = format!("{}_old", r.db.replace('-', "_"));
    let _old_cleanup = Cleanup {
        admin_url: r.admin_url.clone(),
        databases: Vec::new(),
        schema: None,
        login: Login::new(LoginName::new(&old).unwrap()),
    };
    let d = r.raw.dialect();
    for sql in [
        format!(
            "CREATE USER {}@'%' IDENTIFIED BY 'old-pw-1'",
            d.quote_ident(&old)
        ),
        format!(
            "GRANT ALL ON {}.* TO {}@'%'",
            d.quote_ident(&r.db),
            d.quote_ident(&old)
        ),
    ] {
        r.exec(&r.raw, &sql).await;
    }
    let as_old = Pool::connect(r.url.with_userinfo(&old, Some("old-pw-1")).expose())
        .await
        .expect("old login");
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
    for sql in [
        "CREATE TABLE t (id INT PRIMARY KEY)",
        "INSERT INTO t VALUES (1)",
        "CREATE DEFINER = CURRENT_USER SQL SECURITY DEFINER VIEW v AS SELECT id FROM t",
        "CREATE DEFINER = CURRENT_USER PROCEDURE p() SELECT count(*) FROM t",
        "CREATE DEFINER = CURRENT_USER EVENT e ON SCHEDULE EVERY 1 DAY DISABLE DO DELETE FROM t",
    ] {
        r.exec(&as_old, sql).await;
    }
    let db = DbIdent::new(&r.db, r.kind).unwrap();
    let keep = [r.login.login().clone()];
    let plan = a.definer_plan(&db, &keep).await.expect("plan");
    let mut names: Vec<&str> = plan.iter().map(|d| d.name.as_str()).collect();
    names.sort_unstable();
    assert_eq!(names, ["e", "p", "v"]);
    assert!(
        plan.iter().all(|d| d.rebuild.original.contains("DEFINER")),
        "the record keeps the original: {plan:?}"
    );
    // One connection, so a session the rebuild changed would come back here.
    let session = inside
        .connect_as(r.login.name(), r.login.current().expose(), T)
        .await
        .expect("tenant");
    let vars = || async {
        raw_query_pool::<(String, String)>(
            "SELECT CAST(@@session.time_zone AS CHAR), CAST(@@session.sql_mode AS CHAR)",
            Vec::new(),
            &session,
        )
        .await
        .unwrap()
    };
    let before = vars().await;
    a.rebuild_definers(&session, &db, &keep, &plan)
        .await
        .expect("rebuild");
    assert_eq!(
        vars().await,
        before,
        "the rebuild left its session in the pool"
    );
    assert!(a.definer_plan(&db, &keep).await.unwrap().is_empty());
    let definers: Vec<(String,)> = raw_query_pool(
        "SELECT CAST(DEFINER AS CHAR) FROM information_schema.VIEWS WHERE TABLE_SCHEMA = ? \
         UNION ALL SELECT CAST(DEFINER AS CHAR) FROM information_schema.ROUTINES \
           WHERE ROUTINE_SCHEMA = ? \
         UNION ALL SELECT CAST(DEFINER AS CHAR) FROM information_schema.EVENTS \
           WHERE EVENT_SCHEMA = ?",
        vec![
            r.db.clone().into(),
            r.db.clone().into(),
            r.db.clone().into(),
        ],
        &r.raw,
    )
    .await
    .unwrap();
    let mine = format!("{}@%", r.login.name());
    assert_eq!(definers.len(), 3);
    assert!(definers.iter().all(|(d,)| *d == mine), "{definers:?}");
    let seen: Vec<(i64,)> = raw_query_pool("SELECT count(*) FROM v", Vec::new(), &session)
        .await
        .expect("the view runs as the tenant");
    assert_eq!(seen[0].0, 1);

    // Untrusted binary logging lets only the admin create a trigger.
    let untrusted = a.caps.log_bin && !a.caps.log_bin_trust_function_creators;
    r.exec(
        if untrusted { &inside } else { &as_old },
        "CREATE DEFINER = CURRENT_USER TRIGGER tr BEFORE INSERT ON t FOR EACH ROW SET NEW.id = NEW.id",
    )
    .await;
    let with_trigger = a.definer_plan(&db, &keep).await;
    if untrusted {
        assert!(
            matches!(with_trigger, Err(LoginError::UntrustedFunctionCreators)),
            "{with_trigger:?}"
        );
    } else {
        let plan = with_trigger.expect("plan");
        assert!(plan[0]
            .rebuild
            .stmts
            .iter()
            .any(|s| s.starts_with("LOCK TABLES")));
        a.rebuild_definers(&session, &db, &keep, &plan)
            .await
            .expect("trigger rebuilt");
        assert_eq!(vars().await, before, "the trigger rebuild left its session");
    }
    session.close().await;
    as_old.close().await;
    inside.close().await;
    a.close().await;
    r.raw.close().await;
}

/// Postgres: what the old login owns in the tenant database, and the
/// database itself, move after the switch; the admin keeps no membership.
async fn reown_hands_objects_over(var: &str, backend: &str) {
    let Some(r) = Run::new(var, backend).await else {
        return;
    };
    if r.kind != DialectKind::Postgres {
        return;
    }
    let old = format!("{}_old", r.db.replace('-', "_"));
    let _old_cleanup = Cleanup {
        admin_url: r.admin_url.clone(),
        databases: Vec::new(),
        schema: None,
        login: Login::new(LoginName::new(&old).unwrap()),
    };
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
    let q = |n: &str| r.raw.dialect().quote_ident(n);
    r.exec(&r.raw, &format!("CREATE ROLE {}", q(&old))).await;
    let inside = Pool::connect_admin(&r.admin_url, Some(&r.db), T)
        .await
        .unwrap();
    let mut conn = inside.acquire().await.unwrap();
    for sql in [
        format!("GRANT ALL ON SCHEMA public TO {}", q(&old)),
        format!("SET ROLE {}", q(&old)),
        "CREATE TABLE t (id serial PRIMARY KEY)".to_owned(),
        "CREATE VIEW v AS SELECT id FROM t".to_owned(),
        "CREATE SEQUENCE s".to_owned(),
        "RESET ROLE".to_owned(),
        format!("ALTER DATABASE {} OWNER TO {}", q(&r.db), q(&old)),
    ] {
        sql::raw_execute_on(&sql, Vec::new(), &mut conn)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    drop(conn);
    let old_login = Login::new(LoginName::new(&old).unwrap());
    let db = DbIdent::new(&r.db, r.kind).unwrap();
    let moved = a
        .reown(&db, &old_login, r.login.login())
        .await
        .expect("reown");
    for what in ["table public.t", "view public.v", "sequence public.s"] {
        assert!(moved.iter().any(|m| m == what), "{what}: {moved:?}");
    }
    assert!(
        moved.iter().any(|m| m.starts_with("database ")),
        "{moved:?}"
    );
    let owners: Vec<(String,)> = raw_query_pool(
        "SELECT DISTINCT pg_get_userbyid(relowner)::text FROM pg_class c \
         JOIN pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = 'public'",
        Vec::new(),
        &inside,
    )
    .await
    .unwrap();
    assert_eq!(owners, [(r.login.name().to_owned(),)]);
    let held = a
        .emitter
        .act_for_sql(&a.caps, &old_login, true)
        .unwrap()
        .held;
    let held: Vec<(String,)> = raw_query_pool(&held.sql, held.params().to_vec(), &r.raw)
        .await
        .unwrap();
    // The live admin is a superuser: it always may, and was granted nothing.
    assert_eq!(held[0].0, "yes");
    // So the old role's cleanup finds nothing left in the database.
    r.exec(
        &inside,
        &format!("REVOKE ALL ON SCHEMA public FROM {}", q(&old)),
    )
    .await;
    inside.close().await;
    a.close().await;
    r.raw.close().await;
}

/// PG 16+: an admin that did not make the old role may not act for it,
/// and is told what a superuser grants.
async fn a_role_the_admin_may_not_act_for(var: &str, backend: &str) {
    let Some(admin_url) = matrix::live_url(var, backend) else {
        return;
    };
    let root = Pool::connect(&admin_url).await.expect("root");
    let version: Vec<(i32,)> = match root.dialect().kind() {
        DialectKind::Postgres => raw_query_pool(
            "SELECT current_setting('server_version_num')::int",
            Vec::new(),
            &root,
        )
        .await
        .unwrap(),
        _ => Vec::new(),
    };
    if version.first().is_none_or(|(v,)| *v < 160_000) {
        root.close().await;
        return;
    }
    let tag = unique("rgo_la_act").replace('-', "_");
    let (adm, old) = (format!("{tag}_adm"), format!("{tag}_old"));
    let role = |name: &str| Login::new(LoginName::new(name).unwrap());
    let _cleanup = [&adm, &old].map(|n| Cleanup {
        admin_url: admin_url.clone(),
        databases: Vec::new(),
        schema: None,
        login: role(n),
    });
    let q = |n: &str| root.dialect().quote_ident(n);
    for sql in [
        format!("CREATE ROLE {} LOGIN CREATEROLE PASSWORD 'pw'", q(&adm)),
        format!("CREATE ROLE {}", q(&old)),
    ] {
        raw_execute_pool(&sql, Vec::new(), &root).await.unwrap();
    }
    let as_adm = TenantUrl::new(admin_url.clone())
        .unwrap()
        .with_userinfo(&adm, Some("pw"));
    let admin = ServerAdmin::connect(as_adm.expose(), T).await.expect("adm");
    let a = LoginAdmin::new("acme", admin).expect("a server");
    let refused = a.act_for(&role(&old), true).await;
    assert!(
        matches!(&refused, Err(LoginError::CannotSetRole { role }) if role.as_str() == old),
        "{refused:?}"
    );
    let text = refused.unwrap_err().to_string();
    assert!(text.contains("WITH INHERIT TRUE, SET TRUE"), "{text}");
    a.close().await;
    root.close().await;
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

/// A second login on the run's database, with `ALL` on it on MySQL; on
/// Postgres it reaches the database through PUBLIC only.
async fn old_login(r: &Run, tag: &str) -> (Login, Cleanup, String) {
    let name = format!("{}_{tag}", r.db.replace('-', "_"));
    let login = Login::new(LoginName::new(&name).unwrap());
    let cleanup = Cleanup {
        admin_url: r.admin_url.clone(),
        databases: Vec::new(),
        schema: None,
        login: login.clone(),
    };
    let d = r.raw.dialect();
    let sqls = if r.kind == DialectKind::Mysql {
        vec![
            format!(
                "CREATE USER {}@'%' IDENTIFIED BY 'old-pw-1'",
                d.quote_ident(&name)
            ),
            format!(
                "GRANT ALL ON {}.* TO {}@'%'",
                d.quote_ident(&r.db),
                d.quote_ident(&name)
            ),
        ]
    } else {
        vec![format!(
            "CREATE ROLE {} LOGIN PASSWORD 'old-pw-1'",
            d.quote_ident(&name)
        )]
    };
    for sql in sqls {
        r.exec(&r.raw, &sql).await;
    }
    let url = r
        .url
        .with_userinfo(&name, Some("old-pw-1"))
        .expose()
        .to_owned();
    (login, cleanup, url)
}

async fn logs_in(url: &str) -> bool {
    match Pool::connect(url).await {
        Ok(p) => {
            // Run, not decoded: `SELECT 1` is INT4 on Postgres.
            let ok = raw_execute_pool("SELECT 1", Vec::new(), &p).await.is_ok();
            p.close().await;
            ok
        }
        Err(_) => false,
    }
}

/// The old login keeps its way in while the new one is made: ensure takes
/// CONNECT from PUBLIC, so the old login holds its own until the hand-over
/// takes it back.
async fn ensure_beside_keeps_the_old_login_connected(var: &str, backend: &str) {
    let Some(r) = Run::new(var, backend).await else {
        return;
    };
    let (old, _old_cleanup, old_url) = old_login(&r, "kc").await;
    assert!(logs_in(&old_url).await, "the old login starts connected");
    let a = r.admin().await;
    let db = DbIdent::new(&r.db, r.kind).unwrap();
    a.ensure_beside(
        &r.login,
        &r.plan,
        &r.url,
        &Fleet::new(&r.plan, []),
        Some((&old, &db)),
    )
    .await
    .expect("ensure beside");
    assert!(
        logs_in(&old_url).await,
        "the old login was cut off before the switch"
    );
    a.revoke_own(&old, &r.plan).await.expect("hand over");
    assert!(!logs_in(&old_url).await, "the old login keeps its way in");
    a.close().await;
    r.raw.close().await;
}

/// MySQL: a rebuild whose CREATE fails after its DROP puts the object
/// back as it was, at once; a later run puts back what is still missing.
async fn a_failed_rebuild_puts_the_object_back(var: &str, backend: &str) {
    let Some(r) = Run::new(var, backend).await else {
        return;
    };
    if r.kind != DialectKind::Mysql {
        return;
    }
    let (old, _old_cleanup, old_url) = old_login(&r, "rb").await;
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
    let as_old = Pool::connect(&old_url).await.expect("old login");
    for sql in [
        "CREATE TABLE t (id INT PRIMARY KEY)",
        "CREATE DEFINER = CURRENT_USER PROCEDURE p() SELECT count(*) FROM t",
    ] {
        r.exec(&as_old, sql).await;
    }
    as_old.close().await;
    let db = DbIdent::new(&r.db, r.kind).unwrap();
    let keep = [r.login.login().clone()];
    let plan = a.definer_plan(&db, &keep).await.expect("plan");
    assert_eq!(plan.len(), 1, "{plan:?}");
    // DROP PROCEDURE needs ALTER ROUTINE, CREATE PROCEDURE needs CREATE ROUTINE.
    let revoke = format!(
        "REVOKE CREATE ROUTINE ON {}.* FROM {}",
        r.raw.dialect().quote_ident(&r.db.replace('_', "\\_")),
        r.grantee()
    );
    r.exec(&r.raw, &revoke).await;
    let session = r.as_tenant(r.login.current()).await.expect("tenant");
    let failed = a.rebuild_definers(&session, &db, &keep, &plan).await;
    session.close().await;
    assert!(
        matches!(&failed, Err(LoginError::DefinerRebuild { object, .. }) if object == "p"),
        "{failed:?}"
    );
    let definer = |pool: &Pool| {
        let (db, pool) = (r.db.clone(), pool.clone());
        async move {
            raw_query_pool::<(String,)>(
                "SELECT CAST(DEFINER AS CHAR) FROM information_schema.ROUTINES \
                 WHERE ROUTINE_SCHEMA = ? AND ROUTINE_NAME = 'p'",
                vec![db.into()],
                &pool,
            )
            .await
            .unwrap()
        }
    };
    assert_eq!(
        definer(&r.raw).await,
        [(format!("{}@%", old.name()),)],
        "the procedure was lost"
    );
    // A run that stopped before putting it back: the next one does.
    let inside = Pool::connect_admin(&r.admin_url, Some(&r.db), T)
        .await
        .unwrap();
    r.exec(&inside, "DROP PROCEDURE p").await;
    inside.close().await;
    let saved = [SavedDefiner::from(&plan[0])];
    assert_eq!(a.restore_missing(&db, &saved).await.unwrap(), ["p"]);
    assert!(a.restore_missing(&db, &saved).await.unwrap().is_empty());
    assert_eq!(definer(&r.raw).await.len(), 1);
    a.close().await;
    r.raw.close().await;
}

/// MySQL: a rebuilt trigger keeps its place among the table's others.
async fn trigger_order_survives_a_rebuild(var: &str, backend: &str) {
    let Some(r) = Run::new(var, backend).await else {
        return;
    };
    if r.kind != DialectKind::Mysql {
        return;
    }
    let a = r.admin().await;
    let inside = Pool::connect_admin(&r.admin_url, Some(&r.db), T)
        .await
        .unwrap();
    for sql in [
        "CREATE TABLE t (id INT PRIMARY KEY, n INT)",
        "CREATE TRIGGER a1 BEFORE INSERT ON t FOR EACH ROW SET NEW.n = 1",
        "CREATE TRIGGER a2 BEFORE INSERT ON t FOR EACH ROW SET NEW.n = NEW.n * 10",
    ] {
        r.exec(&inside, sql).await;
    }
    let db = DbIdent::new(&r.db, r.kind).unwrap();
    let source = a
        .emitter
        .definer_source_sql(&db, Defined::Trigger, "a1")
        .unwrap();
    let rows: Vec<Six> = raw_query_pool(&source.stmt.sql, source.stmt.params().to_vec(), &r.raw)
        .await
        .unwrap();
    let (c0, c1, c2, c3, c4, c5) = rows.into_iter().next().unwrap();
    let rebuild = a
        .emitter
        .rebuild_definer_sql(Defined::Trigger, "a1", &[c0, c1, c2, c3, c4, c5])
        .unwrap();
    let mut conn = inside.acquire().await.unwrap();
    for sql in &rebuild.stmts {
        conn.execute_unprepared(sql)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    drop(conn);
    let order: Vec<(String, i64)> = raw_query_pool(
        "SELECT CAST(TRIGGER_NAME AS CHAR), CAST(ACTION_ORDER AS SIGNED) \
         FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = ? ORDER BY ACTION_ORDER",
        vec![r.db.clone().into()],
        &r.raw,
    )
    .await
    .unwrap();
    assert_eq!(order, [("a1".to_owned(), 1), ("a2".to_owned(), 2)]);
    r.exec(&inside, "INSERT INTO t (id) VALUES (1)").await;
    let n: Vec<(i64,)> = raw_query_pool("SELECT CAST(n AS SIGNED) FROM t", Vec::new(), &inside)
        .await
        .unwrap();
    assert_eq!(n[0].0, 10);
    inside.close().await;
    a.close().await;
    r.raw.close().await;
}

per_backend!(
    lifecycle,
    rotating_again_keeps_the_old_password,
    ensure_keeps_the_previous_password,
    the_lock_is_pinned,
    a_dropped_lock_is_freed,
    a_definer_blocks_the_drop,
    schema_mode_over_ensure_drop,
    schema_mode_as_a_createrole_registry,
    over_leaves_the_pool_open,
    check_probes_create,
    definers_are_rebuilt_as_the_tenant,
    reown_hands_objects_over,
    a_role_the_admin_may_not_act_for,
    ensure_beside_keeps_the_old_login_connected,
    a_failed_rebuild_puts_the_object_back,
    trigger_order_survives_a_rebuild,
);
