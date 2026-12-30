#![cfg(all(feature = "postgres", feature = "tenancy"))]
//! Schema tenants log in as their own roles: tenant SQL that names another
//! tenant's schema is refused, even after it resets the session role.
//!
//! Skipped silently when `DATABASE_URL` is unset.

#[path = "support/scratch_db.rs"]
mod scratch_db;

use rustango::auth::signed_cookie::SessionSecret;
use rustango::core::tenant::Org;
use rustango::core::Column as _;
use rustango::sql::sqlx;
use rustango::sql::PgPool;
use rustango::tenancy::{TenantPools, TenantPoolsConfig};
use scratch_db::ScratchDb;

/// The tenant's scoped pool as a `PgPool`, for raw `sqlx` calls.
trait ScopedPg {
    async fn scoped_pg(
        &self,
        org: &rustango::core::tenant::Org,
    ) -> Result<rustango::sql::PgPool, rustango::tenancy::TenancyError>;
}

impl ScopedPg for rustango::tenancy::TenantPools<rustango::sql::sqlx::Postgres> {
    async fn scoped_pg(
        &self,
        org: &rustango::core::tenant::Org,
    ) -> Result<rustango::sql::PgPool, rustango::tenancy::TenancyError> {
        let pool = self.scoped_pool(org).await?;
        Ok(pool.as_postgres().expect("a Postgres tenant").clone())
    }
}

struct Env {
    db: ScratchDb,
    raw: PgPool,
    dir: tempfile::TempDir,
}

impl Env {
    async fn boot(prefix: &str) -> Option<Self> {
        let admin = std::env::var("DATABASE_URL").ok()?;
        let db = ScratchDb::create(&admin, prefix).await;
        let raw = PgPool::connect(db.url()).await.expect("connect");
        Some(Self {
            db,
            raw,
            dir: tempfile::tempdir().expect("migrations dir"),
        })
    }

    fn pools(&self, roles: bool) -> TenantPools<sqlx::Postgres> {
        TenantPools::new(self.raw.clone())
            .config(TenantPoolsConfig::default().with_schema_tenant_roles(roles))
            .login_secrets(rustango::tenancy::logins::LoginDeriver::new(
                SessionSecret::from_bytes(vec![42; 32]),
                None,
            ))
    }

    async fn run(
        &self,
        pools: &TenantPools<sqlx::Postgres>,
        args: &[&str],
    ) -> Result<String, String> {
        let mut buf: Vec<u8> = Vec::new();
        let args = rustango::testkit::routed_args(args);
        rustango::tenancy::manage::run_with_writer(
            pools,
            self.db.url(),
            self.dir.path(),
            args,
            &mut buf,
        )
        .await
        .map_err(|e| e.to_string())?;
        Ok(String::from_utf8_lossy(&buf).into_owned())
    }

    async fn create_schema_tenant(&self, pools: &TenantPools<sqlx::Postgres>, slug: &str) -> Org {
        self.run(
            pools,
            &[
                "create-tenant",
                slug,
                "--mode",
                "schema",
                "--schema-name",
                slug,
            ],
        )
        .await
        .expect("create-tenant");
        Org::objects()
            .where_(Org::slug.eq(slug))
            .fetch_on(&self.raw)
            .await
            .unwrap()
            .remove(0)
    }

    async fn registry_user(&self) -> String {
        sqlx::query_scalar("SELECT current_user::text")
            .fetch_one(&self.raw)
            .await
            .unwrap()
    }

    async fn role_exists(&self, name: &str) -> bool {
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = $1)")
            .bind(name)
            .fetch_one(&self.raw)
            .await
            .unwrap()
    }
}

async fn current_user(c: &mut sqlx::PgConnection) -> String {
    sqlx::query_scalar("SELECT current_user::text")
        .fetch_one(c)
        .await
        .unwrap()
}

/// The SQLSTATE of `sql` on `c`; `None` when it ran.
async fn refusal(c: &mut sqlx::PgConnection, sql: &str) -> Option<String> {
    match rustango::testkit::sql::query(sql).execute(c).await {
        Ok(_) => None,
        Err(sqlx::Error::Database(d)) => d.code().map(|c| c.into_owned()),
        Err(e) => panic!("{sql}: {e}"),
    }
}

/// An injected role reset is still the tenant: another tenant's schema and
/// the registry stay closed on both the queries pool and held connections.
#[tokio::test]
async fn tenant_sql_cannot_read_another_tenants_schema() {
    let Some(env) = Env::boot("rgo_roles_iso").await else {
        return;
    };
    let pools = env.pools(true);
    env.run(&pools, &["migrate-registry"])
        .await
        .expect("registry");
    let alpha = env.create_schema_tenant(&pools, "alpha").await;
    let beta = env.create_schema_tenant(&pools, "beta").await;
    // Made after provisioning: default privileges give it to beta's role.
    sqlx::query("CREATE TABLE beta.notes (x int)")
        .execute(&env.raw)
        .await
        .unwrap();
    sqlx::query("INSERT INTO beta.notes VALUES (42)")
        .execute(&env.raw)
        .await
        .unwrap();
    let registry = env.registry_user().await;

    let scoped = pools.scoped_pg(&alpha).await.expect("alpha pool");
    let mut c = scoped.acquire().await.unwrap();
    let role = current_user(&mut c).await;
    assert!(role.starts_with("rgo_t_"), "alpha runs as {role}");
    assert_eq!(
        refusal(&mut c, "SELECT count(*) FROM rustango_users").await,
        None
    );
    assert_eq!(
        refusal(&mut c, "SELECT set_config('role', 'none', false)").await,
        None
    );
    assert_eq!(
        current_user(&mut c).await,
        role,
        "the reset left the tenant role"
    );
    assert_eq!(
        refusal(&mut c, "SELECT * FROM beta.notes").await.as_deref(),
        Some("42501")
    );
    assert_eq!(
        refusal(&mut c, "SELECT * FROM public.rustango_orgs")
            .await
            .as_deref(),
        Some("42501")
    );
    let set = format!("SET ROLE \"{registry}\"");
    assert_eq!(refusal(&mut c, &set).await.as_deref(), Some("42501"));
    drop(c);

    let mut held = pools.acquire(&alpha).await.expect("held");
    assert_eq!(current_user(&mut held).await, role);
    assert_eq!(
        refusal(&mut held, "SELECT * FROM beta.notes")
            .await
            .as_deref(),
        Some("42501")
    );
    drop(held);

    // Uncached, every request would open a new login: boot refuses it.
    let uncached = TenantPools::new(env.raw.clone())
        .config(TenantPoolsConfig::default().with_max_cached_scoped_pools(0))
        .login_secrets(rustango::tenancy::logins::LoginDeriver::new(
            SessionSecret::from_bytes(vec![42; 32]),
            None,
        ));
    let err = env
        .run(&uncached, &["list-tenants"])
        .await
        .expect_err("cap 0 with roles");
    assert!(err.contains("max_cached_scoped_pools"), "{err}");

    let beta_pool = pools.scoped_pg(&beta).await.expect("beta pool");
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM notes")
        .fetch_one(&beta_pool)
        .await
        .expect("beta reads its own table");
    assert_eq!(n, 1);

    for slug in ["alpha", "beta"] {
        env.run(&pools, &["purge-tenant", slug, "--confirm", slug])
            .await
            .expect("purge");
    }
    assert!(!env.role_exists(&role).await, "purge left alpha's role");
}

/// A tenant from before roles gets one on its first login or from the
/// backfill verb; with roles off it keeps the registry login.
#[tokio::test]
async fn tenants_from_before_roles_get_them() {
    let Some(env) = Env::boot("rgo_roles_backfill").await else {
        return;
    };
    let off = env.pools(false);
    env.run(&off, &["migrate-registry"])
        .await
        .expect("registry");
    let gamma = env.create_schema_tenant(&off, "gamma").await;
    let delta = env.create_schema_tenant(&off, "delta").await;
    let registry = env.registry_user().await;
    let mut c = off
        .scoped_pg(&gamma)
        .await
        .unwrap()
        .acquire()
        .await
        .unwrap();
    assert_eq!(
        current_user(&mut c).await,
        registry,
        "roles off share the login"
    );
    drop(c);

    let on = env.pools(true);
    let out = env
        .run(&on, &["ensure-tenant-roles"])
        .await
        .expect("backfill");
    assert!(
        out.contains("gamma") && out.contains("2 schema tenant"),
        "{out}"
    );
    let mut c = on.scoped_pg(&gamma).await.unwrap().acquire().await.unwrap();
    let role = current_user(&mut c).await;
    assert!(role.starts_with("rgo_t_"), "{role}");
    assert_eq!(
        refusal(&mut c, "SELECT count(*) FROM rustango_users").await,
        None
    );
    drop(c);

    // No backfill: the first login sets the role up.
    let fresh = env.pools(true);
    let delta_role = {
        let mut c = fresh
            .scoped_pg(&delta)
            .await
            .expect("first login")
            .acquire()
            .await
            .unwrap();
        current_user(&mut c).await
    };
    assert!(env.role_exists(&delta_role).await);
    // A schema recreated by hand loses its grants; the next pool restores them.
    for sql in [
        "DROP SCHEMA delta CASCADE",
        "CREATE SCHEMA delta",
        "CREATE TABLE delta.t (x int)",
    ] {
        sqlx::query(sql).execute(&env.raw).await.unwrap();
    }
    let again = env.pools(true);
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM t")
        .fetch_one(&again.scoped_pg(&delta).await.expect("recreated schema"))
        .await
        .expect("grants on the recreated schema");
    assert_eq!(n, 0);
    // A new secret alone is refused, never reset: two secrets would undo
    // each other. With the old one as previous, pools log in on either.
    let secret = |b: u8| SessionSecret::from_bytes(vec![b; 32]);
    let new_only = TenantPools::new(env.raw.clone()).login_secrets(
        rustango::tenancy::logins::LoginDeriver::new(secret(7), None),
    );
    let err = new_only
        .scoped_pg(&delta)
        .await
        .expect_err("new secret alone");
    assert!(err.to_string().contains("ensure-tenant-roles"), "{err}");
    let rotating = TenantPools::new(env.raw.clone()).login_secrets(
        rustango::tenancy::logins::LoginDeriver::new(secret(7), Some(secret(42))),
    );
    rotating.scoped_pg(&delta).await.expect("previous secret");
    env.pools(true)
        .scoped_pg(&delta)
        .await
        .expect("old process still logs in");
    env.run(&rotating, &["ensure-tenant-roles"])
        .await
        .expect("move to the new secret");
    TenantPools::new(env.raw.clone())
        .login_secrets(rustango::tenancy::logins::LoginDeriver::new(
            secret(7),
            None,
        ))
        .scoped_pg(&delta)
        .await
        .expect("new secret after ensure-tenant-roles");

    for slug in ["gamma", "delta"] {
        env.run(&on, &["purge-tenant", slug, "--confirm", slug])
            .await
            .expect("purge");
    }
    assert!(!env.role_exists(&role).await && !env.role_exists(&delta_role).await);
}

/// A tenant whose role was never made does not stop the one after it.
#[tokio::test]
async fn a_rotation_goes_on_past_a_tenant_without_a_role() {
    let Some(env) = Env::boot("rgo_roles_sweep").await else {
        return;
    };
    let (off, on) = (env.pools(false), env.pools(true));
    env.run(&off, &["migrate-registry"])
        .await
        .expect("registry");
    env.create_schema_tenant(&off, "sweepa").await;
    env.create_schema_tenant(&off, "sweepb").await;
    env.run(&on, &["ensure-tenant-roles", "--tenant", "sweepb"])
        .await
        .expect("a role for one");

    let mut out: Vec<u8> = Vec::new();
    let args = ["ensure-tenant-roles", "--rotate"].map(str::to_owned);
    let e = rustango::tenancy::manage::run_with_writer(
        &on,
        env.db.url(),
        env.dir.path(),
        args,
        &mut out,
    )
    .await
    .expect_err("sweepa has no role");
    let out = String::from_utf8_lossy(&out);
    assert!(e.to_string().contains("failed for: sweepa"), "{e}: {out}");
    assert!(out.contains("  sweepa: failed: "), "{out}");
    assert!(out.contains("  sweepb: new password set"), "{out}");

    for slug in ["sweepa", "sweepb"] {
        env.run(&on, &["purge-tenant", slug, "--confirm", slug])
            .await
            .expect("purge");
    }
}

/// With schema tenants, a registry login that cannot create roles is refused
/// at boot, with the fix in the message.
#[tokio::test]
async fn a_registry_login_without_createrole_is_refused() {
    let Some(env) = Env::boot("rgo_roles_nocr").await else {
        return;
    };
    let off = env.pools(false);
    env.run(&off, &["migrate-registry"])
        .await
        .expect("registry");
    env.create_schema_tenant(&off, "eps").await;
    let login = format!("rgo_nocr_{}", std::process::id());
    for sql in [
        format!("DROP ROLE IF EXISTS {login}"),
        format!("CREATE ROLE {login} LOGIN PASSWORD 'pw' NOCREATEROLE"),
        format!("GRANT SELECT ON ALL TABLES IN SCHEMA public TO {login}"),
    ] {
        rustango::testkit::sql::query(&sql)
            .execute(&env.raw)
            .await
            .unwrap();
    }
    let opts: sqlx::postgres::PgConnectOptions = env.db.url().parse().unwrap();
    let weak = PgPool::connect_with(opts.username(&login).password("pw"))
        .await
        .unwrap();
    let pools = TenantPools::new(weak.clone()).login_secrets(
        rustango::tenancy::logins::LoginDeriver::new(SessionSecret::from_bytes(vec![42; 32]), None),
    );
    let err = env
        .run(&pools, &["list-tenants"])
        .await
        .expect_err("no CREATEROLE");
    assert!(err.contains("CREATEROLE"), "{err}");
    let off_weak = TenantPools::new(weak.clone())
        .config(TenantPoolsConfig::default().with_schema_tenant_roles(false));
    env.run(&off_weak, &["list-tenants"])
        .await
        .expect("roles off");
    // Roles off and no role to drop: purge needs no CREATEROLE.
    for sql in [
        format!("GRANT ALL ON ALL TABLES IN SCHEMA public TO {login}"),
        format!("GRANT ALL ON ALL SEQUENCES IN SCHEMA public TO {login}"),
        format!("ALTER SCHEMA eps OWNER TO {login}"),
    ] {
        rustango::testkit::sql::query(&sql)
            .execute(&env.raw)
            .await
            .unwrap();
    }
    env.run(&off_weak, &["purge-tenant", "eps", "--confirm", "eps"])
        .await
        .expect("purge without CREATEROLE");
    let left = Org::objects()
        .where_(Org::slug.eq("eps"))
        .fetch_on(&env.raw)
        .await
        .unwrap();
    assert!(left.is_empty(), "the org row stayed");
    weak.close().await;
    for sql in [
        format!("DROP OWNED BY {login}"),
        format!("DROP ROLE {login}"),
    ] {
        rustango::testkit::sql::query(&sql)
            .execute(&env.raw)
            .await
            .unwrap();
    }
}

/// The SQLSTATE of each statement on a fresh tenant connection.
async fn refusals(pool: &PgPool, stmts: &[&str]) -> Vec<Option<String>> {
    let mut out = Vec::new();
    for sql in stmts {
        let mut c = pool.acquire().await.unwrap();
        out.push(refusal(&mut c, sql).await);
    }
    out
}

/// A tenant role creates nothing the registry login could later run: no
/// trigger, no function in `public` (PUBLIC's CREATE there on Postgres 14),
/// no temp object, no table; nor may it truncate. Boot takes a PUBLIC
/// CREATE granted again later.
#[tokio::test]
async fn a_tenant_role_creates_nothing() {
    let Some(env) = Env::boot("rgo_roles_plant").await else {
        return;
    };
    let pools = env.pools(true);
    env.run(&pools, &["migrate-registry"])
        .await
        .expect("registry");
    let theta = env.create_schema_tenant(&pools, "theta").await;
    sqlx::query("CREATE TABLE theta.notes (x int)")
        .execute(&env.raw)
        .await
        .unwrap();
    let scoped = pools.scoped_pg(&theta).await.expect("theta pool");
    let got = refusals(
        &scoped,
        &[
            "CREATE TRIGGER plant BEFORE UPDATE ON notes FOR EACH ROW \
             EXECUTE FUNCTION suppress_redundant_updates_trigger()",
            "CREATE FUNCTION public.plant() RETURNS int LANGUAGE sql AS 'SELECT 1'",
            "CREATE TEMP TABLE plant (x int)",
            "CREATE TABLE plant (x int)",
            "TRUNCATE notes",
        ],
    )
    .await;
    assert_eq!(got, vec![Some("42501".to_owned()); 5], "{got:?}");
    assert_eq!(
        refusals(&scoped, &["INSERT INTO notes VALUES (1)"]).await,
        [None]
    );

    sqlx::query("GRANT CREATE ON SCHEMA public TO PUBLIC")
        .execute(&env.raw)
        .await
        .unwrap();
    env.run(&pools, &["list-tenants"]).await.expect("boot");
    let open: bool =
        sqlx::query_scalar("SELECT has_schema_privilege('public', 'public', 'CREATE')")
            .fetch_one(&env.raw)
            .await
            .unwrap();
    assert!(!open, "boot left PUBLIC's CREATE on public");
    env.run(&pools, &["purge-tenant", "theta", "--confirm", "theta"])
        .await
        .expect("purge");
}

/// Provisioning sets the role up before any pool opens, and `migrate-tenants`
/// grants a table some other role made while the tenant role kept its USAGE.
#[tokio::test]
async fn provisioning_and_migrations_set_up_the_role() {
    let Some(env) = Env::boot("rgo_roles_grants").await else {
        return;
    };
    let pools = env.pools(true);
    env.run(&pools, &["migrate-registry"])
        .await
        .expect("registry");
    env.run(
        &pools,
        &[
            "create-tenant",
            "iota",
            "--mode",
            "schema",
            "--schema-name",
            "iota",
            "--no-migrate",
        ],
    )
    .await
    .expect("create-tenant");
    let roles: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_roles WHERE rolname LIKE 'rgo\\_t\\_%' \
         AND has_schema_privilege(rolname, 'iota', 'USAGE')",
    )
    .fetch_one(&env.raw)
    .await
    .unwrap();
    assert_eq!(roles, 1, "provisioning made no role");

    let kappa = env.create_schema_tenant(&pools, "kappa").await;
    let tenant = pools.scoped_pg(&kappa).await.expect("kappa pool");
    let other = format!("rgo_other_{}", std::process::id());
    let mut c = env.raw.acquire().await.unwrap();
    for sql in [
        format!("DROP ROLE IF EXISTS {other}"),
        format!("CREATE ROLE {other}"),
        format!("GRANT USAGE, CREATE ON SCHEMA kappa TO {other}"),
        format!("SET ROLE {other}"),
        "CREATE TABLE kappa.made_outside (x int)".to_owned(),
        "RESET ROLE".to_owned(),
    ] {
        rustango::testkit::sql::query(&sql)
            .execute(&mut *c)
            .await
            .unwrap();
    }
    drop(c);
    let read = "SELECT count(*) FROM made_outside";
    assert_eq!(refusals(&tenant, &[read]).await, [Some("42501".to_owned())]);
    env.run(&pools, &["migrate-tenants"])
        .await
        .expect("migrate");
    assert_eq!(refusals(&tenant, &[read]).await, [None]);

    for slug in ["iota", "kappa"] {
        env.run(&pools, &["purge-tenant", slug, "--confirm", slug])
            .await
            .expect("purge");
    }
    rustango::testkit::sql::query(&format!("DROP ROLE {other}"))
        .execute(&env.raw)
        .await
        .unwrap();
}

/// A tenant's `login_generation` reaches its schema role: after a bump and
/// `ensure-tenant-roles`, the role takes that generation's password only.
#[tokio::test]
async fn a_generation_bump_moves_the_schema_role_password() {
    use rustango::tenancy::logins::{LoginDeriver, LoginGeneration, LoginScope};
    let Some(env) = Env::boot("rgo_roles_gen").await else {
        return;
    };
    let pools = env.pools(true);
    env.run(&pools, &["migrate-registry"])
        .await
        .expect("registry");
    env.create_schema_tenant(&pools, "eps").await;
    sqlx::query("UPDATE rustango_orgs SET login_generation = 1 WHERE slug = 'eps'")
        .execute(&env.raw)
        .await
        .unwrap();
    env.run(&env.pools(true), &["ensure-tenant-roles"])
        .await
        .expect("ensure-tenant-roles");
    let db: String = sqlx::query_scalar("SELECT current_database()::text")
        .fetch_one(&env.raw)
        .await
        .unwrap();
    let deriver = LoginDeriver::new(SessionSecret::from_bytes(vec![42; 32]), None);
    let scope = LoginScope::schema(&db, "eps").unwrap();
    let base: sqlx::postgres::PgConnectOptions = env.db.url().parse().unwrap();
    let connects = |g: LoginGeneration| {
        let login = deriver.login_for(&scope, g);
        let opts = base
            .clone()
            .username(login.login().name().as_str())
            .password(login.current().expose());
        async move { rustango::sql::PgPool::connect_with(opts).await.is_ok() }
    };
    assert!(
        connects(LoginGeneration::new(1).unwrap()).await,
        "generation 1"
    );
    assert!(
        !connects(LoginGeneration::ZERO).await,
        "generation 0 still works"
    );
    let org = Org::objects()
        .where_(Org::slug.eq("eps"))
        .fetch_on(&env.raw)
        .await
        .unwrap()
        .remove(0);
    env.pools(true)
        .scoped_pg(&org)
        .await
        .expect("pools derive the stored generation");
}

/// A role set up before the login service may hold grants on another
/// tenant's schema. Once its own schema needs setting up again, the next
/// pool takes those back and serves; a grant on anything else is refused.
#[tokio::test]
async fn an_upgraded_role_loses_grants_on_other_tenants() {
    let Some(env) = Env::boot("rgo_roles_upgrade").await else {
        return;
    };
    let pools = env.pools(true);
    env.run(&pools, &["migrate-registry"])
        .await
        .expect("registry");
    let alpha = env.create_schema_tenant(&pools, "alpha").await;
    env.create_schema_tenant(&pools, "beta").await;
    sqlx::query("CREATE TABLE beta.notes (x int)")
        .execute(&env.raw)
        .await
        .unwrap();
    let role = {
        let mut c = pools
            .scoped_pg(&alpha)
            .await
            .unwrap()
            .acquire()
            .await
            .unwrap();
        current_user(&mut c).await
    };
    // Rights on beta, as the old set-up could leave them; alpha recreated since.
    for sql in [
        format!("GRANT USAGE ON SCHEMA beta TO \"{role}\""),
        format!("GRANT SELECT ON beta.notes TO \"{role}\""),
        format!("REVOKE USAGE ON SCHEMA alpha FROM \"{role}\""),
    ] {
        rustango::testkit::sql::query(&sql)
            .execute(&env.raw)
            .await
            .unwrap();
    }
    let scoped = env
        .pools(true)
        .scoped_pg(&alpha)
        .await
        .expect("an old grant on another tenant is no outage");
    let mut c = scoped.acquire().await.unwrap();
    assert_eq!(
        refusal(&mut c, "SELECT count(*) FROM rustango_users").await,
        None
    );
    assert_eq!(
        refusal(&mut c, "SELECT * FROM beta.notes").await.as_deref(),
        Some("42501")
    );
    drop(c);
    let kept: (bool, bool) = sqlx::query_as(
        "SELECT has_schema_privilege($1, 'beta', 'USAGE'), \
                has_table_privilege($1, 'beta.notes', 'SELECT')",
    )
    .bind(&role)
    .fetch_one(&env.raw)
    .await
    .unwrap();
    assert_eq!(kept, (false, false), "the grants on beta stayed");

    // Outside the fleet: refused, with the revoke that fixes it.
    for sql in [
        format!("GRANT SELECT ON public.rustango_orgs TO \"{role}\""),
        format!("REVOKE USAGE ON SCHEMA alpha FROM \"{role}\""),
    ] {
        rustango::testkit::sql::query(&sql)
            .execute(&env.raw)
            .await
            .unwrap();
    }
    let err = env
        .pools(true)
        .scoped_pg(&alpha)
        .await
        .expect_err("a grant outside the fleet");
    let err = err.to_string();
    assert!(
        err.contains("beyond its plan") && err.contains("REVOKE"),
        "{err}"
    );

    for slug in ["alpha", "beta"] {
        env.run(&pools, &["purge-tenant", slug, "--confirm", slug])
            .await
            .expect("purge");
    }
}
