//! Schema tenants log in as a role of their own, with rights on their schema
//! only. `search_path` alone kept nothing out: SQL naming another tenant's
//! schema ran as the shared registry login. A role switched to with `SET ROLE`
//! can be switched back from tenant SQL, so each tenant gets a LOGIN role.
//!
//! The role's password is an HMAC of its name under [`ROLE_SECRET_ENV`], so
//! every process derives the same one and nothing is stored.
//!
//! A tenant role creates nothing: no trigger, function, table or temp object
//! the registry login could later run or resolve.

use crate::auth::signed_cookie::{SessionSecret, SessionSecretError};
use crate::sql::server::{Login, LoginName, LoginPassword, SiblingRights};
use crate::sql::sqlx::{self, postgres::PgConnectOptions, postgres::PgPool};
use crate::sql::Dialect as _;

use super::error::TenancyError;

/// Env var holding the base64 key (32+ bytes) tenant role passwords derive from.
/// Required on the prod tier; dev keeps one in `./var/.rustango_tenant_role.key`.
pub const ROLE_SECRET_ENV: &str = "RUSTANGO_TENANT_ROLE_SECRET";

/// The secret [`ROLE_SECRET_ENV`] held before a rotation. Pools still log in
/// with it until `ensure-tenant-roles` moves the roles to the new one.
pub const ROLE_SECRET_PREVIOUS_ENV: &str = "RUSTANGO_TENANT_ROLE_SECRET_PREVIOUS";

const ROLE_KEY_PATH: &str = "./var/.rustango_tenant_role.key";
const PASSWORD_TAG: &[u8] = b"rustango.tenant-role.v1";
const HINT: &str = "generate one with: openssl rand -base64 32";

/// The role passwords' secret, and the one before a rotation.
#[derive(Clone)]
pub(crate) struct RoleSecrets {
    pub(crate) current: SessionSecret,
    pub(crate) previous: Option<SessionSecret>,
}

fn parse_secret(var: &str, raw: &str) -> Result<SessionSecret, String> {
    SessionSecret::from_b64(raw).map_err(|e| {
        let why = match e {
            SessionSecretError::BadBase64 { cause } => format!("not valid base64 ({cause})"),
            SessionSecretError::TooShort { actual } => {
                format!("{actual} bytes once decoded; it needs 32")
            }
            _ => "unusable".to_owned(),
        };
        format!("{var} is {why}; {HINT}")
    })
}

/// [`ROLE_SECRET_ENV`], else the dev key file; plus [`ROLE_SECRET_PREVIOUS_ENV`].
pub(crate) fn load_secret() -> Result<RoleSecrets, String> {
    let current = match std::env::var(ROLE_SECRET_ENV) {
        Ok(raw) => parse_secret(ROLE_SECRET_ENV, &raw)?,
        Err(_) if crate::env::is_prod_tier(&crate::env::tier_from_env()) => {
            return Err(format!(
                "{ROLE_SECRET_ENV} is not set: schema tenants log in as roles whose passwords \
                 derive from it ({HINT}), or turn off TenantPoolsConfig::schema_tenant_roles"
            ))
        }
        Err(_) => crate::private_file::load_or_create_key_file(
            std::path::Path::new(ROLE_KEY_PATH),
            "tenant role secret",
            ROLE_SECRET_ENV,
        )
        .map(SessionSecret::from_bytes)
        .map_err(|e| {
            format!("could not keep the dev tenant role secret at {ROLE_KEY_PATH}: {e}")
        })?,
    };
    let previous = match std::env::var(ROLE_SECRET_PREVIOUS_ENV) {
        Ok(raw) => Some(parse_secret(ROLE_SECRET_PREVIOUS_ENV, &raw)?),
        Err(_) => None,
    };
    Ok(RoleSecrets { current, previous })
}

/// The role of the tenant whose schema is `schema` in `database`. Role names
/// are global to the server, so the database is part of the name.
pub(crate) fn role_name(database: &str, schema: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(format!("{database}\0{schema}").as_bytes());
    format!("rgo_t_{}", &crate::hex::hex_encode(&digest)[..24])
}

/// A tenant's login. `Debug` never shows the password.
#[derive(Clone, Debug)]
pub(crate) struct TenantRole {
    pub(crate) name: String,
    login: Login,
    password: LoginPassword,
}

impl TenantRole {
    pub(crate) fn derive(secret: &SessionSecret, database: &str, schema: &str) -> Self {
        use base64::Engine as _;
        let name = role_name(database, schema);
        let mac = crate::auth::signed_cookie::sign_tagged(secret, PASSWORD_TAG, name.as_bytes());
        let password = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(mac);
        Self {
            login: Login::new(LoginName::new(&name).expect("`rgo_t_<hex>` is a valid login")),
            password: LoginPassword::new(password).expect("43 base64 characters"),
            name,
        }
    }

    /// `base` (the registry's options) logging in as this role.
    pub(crate) fn login(&self, base: PgConnectOptions) -> PgConnectOptions {
        base.username(&self.name).password(self.password.expose())
    }
}

/// What the running login must do before `role` may use `schema`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RoleSetup {
    /// The role is missing or lacks the schema: [`ensure`].
    Ensure,
    /// Tables this login makes would not reach the role: [`cover`].
    Cover,
    Ready,
}

/// Read in one query, as it runs on every scoped pool build.
pub(crate) async fn setup_needed(
    registry: &PgPool,
    role: &TenantRole,
    schema: &str,
) -> Result<RoleSetup, TenancyError> {
    let state: i32 = sqlx::query_scalar(
        "SELECT CASE \
           WHEN NOT EXISTS (SELECT 1 FROM pg_catalog.pg_roles WHERE rolname = $1) THEN 0 \
           WHEN NOT has_schema_privilege($1, $2, 'USAGE') THEN 0 \
           WHEN EXISTS (SELECT 1 FROM pg_catalog.pg_default_acl d \
             JOIN pg_catalog.pg_namespace n ON n.oid = d.defaclnamespace \
             CROSS JOIN LATERAL aclexplode(d.defaclacl) a \
             JOIN pg_catalog.pg_roles g ON g.oid = a.grantee \
             JOIN pg_catalog.pg_roles me ON me.oid = d.defaclrole \
             WHERE me.rolname = current_user AND n.nspname = $2 \
               AND d.defaclobjtype = 'r' AND g.rolname = $1) THEN 2 \
           ELSE 1 END",
    )
    .bind(&role.name)
    .bind(schema)
    .fetch_one(registry)
    .await?;
    Ok(match state {
        0 => RoleSetup::Ensure,
        1 => RoleSetup::Cover,
        _ => RoleSetup::Ready,
    })
}

/// `true` for a wrong password, as after a secret rotation. Not `28000`:
/// that is `pg_hba.conf`, which no password fixes.
pub(crate) fn is_bad_password(e: &sqlx::Error) -> bool {
    matches!(e, sqlx::Error::Database(d) if d.code().as_deref() == Some("28P01"))
}

/// The tenant role's login error, with the fix for a `pg_hba.conf` refusal.
pub(crate) fn login_error(role: &TenantRole, e: sqlx::Error) -> TenancyError {
    match &e {
        sqlx::Error::Database(d) if d.code().as_deref() == Some("28000") => {
            TenancyError::Validation(format!(
                "tenant role `{}` may not log in: {} — let the `rgo_t_*` roles through \
                 pg_hba.conf like the registry login",
                role.name,
                d.message()
            ))
        }
        _ if is_bad_password(&e) => TenancyError::Validation(format!(
            "tenant role `{}` refused its password: run `ensure-tenant-roles` after \
             changing {ROLE_SECRET_ENV}, and keep the old value in \
             {ROLE_SECRET_PREVIOUS_ENV} until it has run",
            role.name
        )),
        _ => e.into(),
    }
}

fn q(ident: &str) -> String {
    crate::sql::Postgres.quote_ident(ident)
}

/// Create `role`, or reset its password to the current secret, and grant it
/// rows in its schema (now and later) and the extension schemas on its path.
/// Run by the registry login, which needs `CREATEROLE`.
pub(crate) async fn ensure(
    registry: &PgPool,
    role: &TenantRole,
    schema: &str,
    extension_schemas: &[String],
) -> Result<(), TenancyError> {
    let pg = crate::sql::Postgres;
    let (r, s) = (q(&role.name), q(schema));
    let siblings = granted_siblings(registry, schema).await?;
    // Role DDL runs on a registry connection of its own.
    let mut tx = registry.begin().await?;
    lock_role(&mut tx, &role.name).await?;
    let exists: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_roles WHERE rolname = $1)")
            .bind(&role.name)
            .fetch_one(&mut *tx)
            .await?;
    // The emitters send a SCRAM verifier, so the server never sees the password.
    let login = if exists {
        vec![pg
            .alter_login_password_sql(&role.login, &role.password, false)
            .expect("Postgres alters logins")]
    } else {
        vec![
            pg.create_login_sql(&role.login, &role.password)
                .expect("Postgres creates logins"),
            format!("ALTER ROLE {r} NOINHERIT"),
        ]
    };
    // First: the USAGE checks below need the role.
    for sql in &login {
        run(&mut tx, sql, schema).await?;
    }
    let mut stmts = vec![format!("GRANT USAGE ON SCHEMA {s} TO {r}")];
    stmts.extend(own_object_grants(&mut *tx, schema, &role.name, Scope::Tenant).await?);
    for (sib, rights) in &siblings {
        stmts.extend(sibling_grants(&mut *tx, sib, &role.name, *rights).await?);
    }
    for ext in extension_schemas {
        let usable: bool = sqlx::query_scalar("SELECT has_schema_privilege($1, $2, 'USAGE')")
            .bind(&role.name)
            .bind(ext)
            .fetch_one(&mut *tx)
            .await?;
        if !usable {
            stmts.push(format!("GRANT USAGE ON SCHEMA {} TO {r}", q(ext)));
        }
    }
    for sql in &stmts {
        run(&mut tx, sql, schema).await?;
    }
    // The grants above took in the ledgers too: the tenant reads them only.
    lock_ledgers(&mut tx, Some(schema), &role.name).await?;
    revoke_public_writes(&mut tx).await?;
    refuse_writable(&mut *tx, &role.name, "then `ensure-tenant-roles`").await?;
    tx.commit().await?;
    Ok(())
}

/// The engine's ledgers (project and system) stay read-only to `role` (8.1).
async fn lock_ledgers(
    conn: &mut sqlx::PgConnection,
    schema: Option<&str>,
    role: &str,
) -> Result<(), TenancyError> {
    use crate::migrate::v2::ledger::Ledger;
    let (project, system) = (Ledger::default_names(), Ledger::system());
    Ledger::pg_lock_down(&[&project, &system], conn, schema, role)
        .await
        .map_err(TenancyError::Migrate)
}

/// Let `role` use what the running login made in `schema` and its sibling
/// schemas, and makes there later. For a second DDL login beside the one
/// that ran [`ensure`] (the app beside a migrator): default privileges hold
/// per creating login. Needs no CREATEROLE.
pub(crate) async fn cover(
    registry: &PgPool,
    role: &TenantRole,
    schema: &str,
) -> Result<(), TenancyError> {
    let siblings = granted_siblings(registry, schema).await?;
    let mut tx = registry.begin().await?;
    lock_role(&mut tx, &role.name).await?;
    let mut stmts = own_object_grants(&mut *tx, schema, &role.name, Scope::Tenant).await?;
    for (sib, rights) in &siblings {
        stmts.extend(own_object_grants(&mut *tx, sib, &role.name, Scope::Sibling(*rights)).await?);
    }
    for sql in &stmts {
        run(&mut tx, sql, schema).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Each sibling schema `[tenancy.schema_aliases]` gives the tenant that
/// exists, shared ones read-only, per-tenant ones once the registry holds
/// their claim; one not made or claimed yet gets its grants from the run
/// that claims and makes it.
async fn granted_siblings(
    registry: &PgPool,
    schema: &str,
) -> Result<Vec<(String, SiblingRights)>, TenancyError> {
    let shared: Vec<String> = crate::sql::schema_alias::schema_alias_rule()
        .map(|r| r.shared().map(|s| s.as_str().to_owned()).collect())
        .unwrap_or_default();
    let names = crate::sql::schema_alias::names_cached(schema);
    let siblings = names.siblings();
    // Only per-tenant siblings have claims: a registry not yet migrated to
    // the claims table still serves tenants the rule gives none.
    let claimed = if siblings.iter().any(|sib| !shared.iter().any(|s| s == sib)) {
        super::siblings::claimed_by_schema(&crate::sql::Pool::from(registry.clone()), schema)
            .await?
    } else {
        Vec::new()
    };
    let mut out = Vec::new();
    for sib in siblings {
        let rights = if shared.iter().any(|s| s == sib) {
            SiblingRights::Read
        } else if claimed.iter().any(|c| c == sib) {
            SiblingRights::Rows
        } else {
            continue;
        };
        let made: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_namespace WHERE nspname = $1)",
        )
        .bind(sib)
        .fetch_one(registry)
        .await?;
        if made {
            out.push((sib.to_owned(), rights));
        }
    }
    Ok(out)
}

/// One process at a time per role, so two first logins don't race.
async fn lock_role(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    role: &str,
) -> Result<(), TenancyError> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(format!("rustango.tenant-role:{role}"))
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// What a role gets in one schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scope {
    /// Its own schema: rows, sequences, routines and types.
    Tenant,
    /// A sibling: rows and sequences, or `SELECT` only when shared.
    Sibling(SiblingRights),
}

/// `role`'s rights on the objects in `schema` the running login owns or
/// holds with grant option, and on what it makes there later. Not `ON ALL
/// TABLES`: a table another login made fails that with `42501`; that login
/// grants its own. Never the ledgers, which [`lock_ledgers`] keeps read-only.
async fn own_object_grants(
    conn: &mut sqlx::PgConnection,
    schema: &str,
    role: &str,
    scope: Scope,
) -> Result<Vec<String>, TenancyError> {
    use crate::migrate::v2::ledger::Ledger;
    let read_only = scope == Scope::Sibling(SiblingRights::Read);
    let ledgers: Vec<String> = [Ledger::default_names(), Ledger::system()]
        .into_iter()
        .flat_map(|l| [l.table, l.events, l.progress, l.undo])
        .collect();
    let table_check = if read_only {
        "SELECT WITH GRANT OPTION"
    } else {
        "SELECT WITH GRANT OPTION, INSERT WITH GRANT OPTION, UPDATE WITH GRANT OPTION, \
         DELETE WITH GRANT OPTION"
    };
    let relations: Vec<(String, bool)> = sqlx::query_as(
        "SELECT c.relname::text, c.relkind = 'S' FROM pg_catalog.pg_class c \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = $1 AND c.relkind IN ('r', 'p', 'v', 'm', 'f', 'S') \
           AND NOT c.relname::text = ANY($2) \
           AND CASE WHEN c.relkind = 'S' THEN NOT $4 AND has_sequence_privilege(c.oid, \
                 'USAGE WITH GRANT OPTION, SELECT WITH GRANT OPTION, UPDATE WITH GRANT OPTION') \
               ELSE has_table_privilege(c.oid, $3) END \
         ORDER BY 1",
    )
    .bind(schema)
    .bind(&ledgers)
    .bind(table_check)
    .bind(read_only)
    .fetch_all(&mut *conn)
    .await?;
    // `regprocedure` prints a name and argument types that read back the same.
    let routines: Vec<String> = if scope == Scope::Tenant {
        sqlx::query_scalar(
            "SELECT p.oid::regprocedure::text FROM pg_catalog.pg_proc p \
             JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace \
             WHERE n.nspname = $1 AND p.prokind <> 'p' \
               AND has_function_privilege(p.oid, 'EXECUTE WITH GRANT OPTION') \
             ORDER BY 1",
        )
        .bind(schema)
        .fetch_all(&mut *conn)
        .await?
    } else {
        Vec::new()
    };
    let (s, r) = (q(schema), q(role));
    let named = |sequences: bool| -> Vec<String> {
        relations
            .iter()
            .filter(|(_, seq)| *seq == sequences)
            .map(|(name, _)| format!("{s}.{}", q(name)))
            .collect()
    };
    let (tables, sequences) = (named(false), named(true));
    // Rows only: TRIGGER, TRUNCATE or REFERENCES would let tenant SQL act
    // when the registry login writes these tables.
    let rights = if read_only { "SELECT" } else { TABLE_RIGHTS };
    let mut stmts = Vec::new();
    if !tables.is_empty() {
        stmts.push(format!(
            "GRANT {rights} ON TABLE {} TO {r}",
            tables.join(", ")
        ));
    }
    if !sequences.is_empty() {
        stmts.push(format!(
            "GRANT {SEQUENCE_RIGHTS} ON SEQUENCE {} TO {r}",
            sequences.join(", ")
        ));
    }
    if !routines.is_empty() {
        stmts.push(format!(
            "GRANT EXECUTE ON ROUTINE {} TO {r}",
            routines.join(", ")
        ));
    }
    let later = default_privileges(&s, &r);
    match scope {
        Scope::Tenant => stmts.extend(later),
        Scope::Sibling(SiblingRights::Read) => {}
        // Tables and sequences only, as a sibling holds no code.
        Scope::Sibling(_) => stmts.extend(later.into_iter().take(2)),
    }
    Ok(stmts)
}

/// Rows in tables, sequences, functions and types the running login makes
/// later in schema `s`, for `to` (both quoted).
fn default_privileges(s: &str, to: &str) -> [String; 4] {
    [
        format!("ALTER DEFAULT PRIVILEGES IN SCHEMA {s} GRANT {TABLE_RIGHTS} ON TABLES TO {to}"),
        format!(
            "ALTER DEFAULT PRIVILEGES IN SCHEMA {s} GRANT {SEQUENCE_RIGHTS} ON SEQUENCES TO {to}"
        ),
        format!("ALTER DEFAULT PRIVILEGES IN SCHEMA {s} GRANT EXECUTE ON FUNCTIONS TO {to}"),
        format!("ALTER DEFAULT PRIVILEGES IN SCHEMA {s} GRANT USAGE ON TYPES TO {to}"),
    ]
}

/// Database mode with a separate migrator login (this pool's): the schema
/// mode model. The migrator owns every object (taking over what `login`
/// made), `login` keeps rows only, now and for what the migrator creates
/// later, and it can create nothing the migrator would run.
pub(crate) async fn secure_database_login(pool: &PgPool, login: &str) -> Result<(), TenancyError> {
    let mut conn = pool.acquire().await?;
    // Taking a database over needs superuser or CREATEDB; say so before trying.
    let (db, owner, can_take): (String, String, bool) = sqlx::query_as(
        "SELECT d.datname::text, pg_catalog.pg_get_userbyid(d.datdba)::text, \
                (r.rolsuper OR r.rolcreatedb) \
         FROM pg_catalog.pg_database d, pg_catalog.pg_roles r \
         WHERE d.datname = current_database() AND r.rolname = current_user",
    )
    .fetch_one(&mut *conn)
    .await?;
    if owner == login && !can_take {
        return Err(TenancyError::Validation(format!(
            "tenant login `{login}` owns its database `{db}`, which the migrator cannot take \
             over: make the migrator own it (`ALTER DATABASE {} OWNER TO <migrator>` as a \
             superuser) or run the fleet as a superuser",
            q(&db)
        )));
    }
    let owns: Option<bool> = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_class WHERE relowner = r.oid \
                 UNION ALL SELECT 1 FROM pg_catalog.pg_proc WHERE proowner = r.oid \
                 UNION ALL SELECT 1 FROM pg_catalog.pg_type WHERE typowner = r.oid \
                 UNION ALL SELECT 1 FROM pg_catalog.pg_namespace WHERE nspowner = r.oid \
                 UNION ALL SELECT 1 FROM pg_catalog.pg_database \
                           WHERE datdba = r.oid AND datname = current_database()) \
         FROM pg_catalog.pg_roles r WHERE r.rolname = $1",
    )
    .bind(login)
    .fetch_optional(&mut *conn)
    .await?;
    let l = q(login);
    if owns == Some(true) {
        let sql = format!("REASSIGN OWNED BY {l} TO CURRENT_USER");
        if let Err(e) = crate::sql::audited::query(sql.clone())
            .execute(&mut *conn)
            .await
        {
            return Err(TenancyError::Validation(format!(
                "tenant login `{login}` owns objects in its database, which the migrator must \
                 own before it runs anything there: grant it the login's rights (`GRANT {l} TO \
                 <migrator>`) or run `{sql}` as a superuser, then migrate again ({e})"
            )));
        }
    }
    let d = q(&db);
    let mut stmts = vec![
        format!("REVOKE CREATE, TEMPORARY ON DATABASE {d} FROM {l}"),
        format!("GRANT CONNECT ON DATABASE {d} TO {l}"),
    ];
    for s in creatable_schemas(&mut conn, login).await? {
        stmts.push(format!("REVOKE CREATE ON SCHEMA {} FROM {l}", q(&s)));
    }
    let used: Vec<String> = sqlx::query_scalar(
        "SELECT nspname::text FROM pg_catalog.pg_namespace \
         WHERE nspname IN ('public', 'extensions') ORDER BY 1",
    )
    .fetch_all(&mut *conn)
    .await?;
    for s in used.iter().map(|s| q(s)) {
        stmts.push(format!("GRANT USAGE ON SCHEMA {s} TO {l}"));
    }
    if used.iter().any(|s| s == "public") {
        stmts.extend([
            format!("GRANT {TABLE_RIGHTS} ON ALL TABLES IN SCHEMA public TO {l}"),
            format!("GRANT {SEQUENCE_RIGHTS} ON ALL SEQUENCES IN SCHEMA public TO {l}"),
            format!("GRANT EXECUTE ON ALL FUNCTIONS IN SCHEMA public TO {l}"),
        ]);
        stmts.extend(default_privileges("public", &l));
    }
    for sql in &stmts {
        crate::sql::audited::query(sql.to_owned())
            .execute(&mut *conn)
            .await?;
    }
    lock_ledgers(&mut conn, None, login).await?;
    refuse_writable(&mut conn, login, "then migrate again").await
}

/// What `role` gets in sibling schema `schema`: `USAGE`, then rows (or
/// `SELECT` in a shared one) on what the running login may grant there,
/// now and, for rows, in tables it makes later.
pub(crate) async fn sibling_grants(
    conn: &mut sqlx::PgConnection,
    schema: &str,
    role: &str,
    rights: SiblingRights,
) -> Result<Vec<String>, TenancyError> {
    let mut stmts = vec![format!(
        "GRANT USAGE ON SCHEMA {} TO {}",
        q(schema),
        q(role)
    )];
    stmts.extend(own_object_grants(conn, schema, role, Scope::Sibling(rights)).await?);
    Ok(stmts)
}

const TABLE_RIGHTS: &str = "SELECT, INSERT, UPDATE, DELETE";
const SEQUENCE_RIGHTS: &str = "USAGE, SELECT, UPDATE";

/// Take TEMP and schema CREATE from PUBLIC, where the registry login may.
/// Elsewhere Postgres only warns; [`refuse_writable`] then names the fix.
pub(crate) async fn revoke_public_writes(
    conn: &mut sqlx::PgConnection,
) -> Result<(), TenancyError> {
    let (database, temp): (String, bool) = sqlx::query_as(
        "SELECT current_database()::text, \
         has_database_privilege('public', current_database(), 'TEMP')",
    )
    .fetch_one(&mut *conn)
    .await?;
    if temp {
        let sql = format!("REVOKE TEMPORARY ON DATABASE {} FROM PUBLIC", q(&database));
        crate::sql::audited::query(sql).execute(&mut *conn).await?;
    }
    for schema in creatable_schemas(&mut *conn, "public").await? {
        let sql = format!("REVOKE CREATE ON SCHEMA {} FROM PUBLIC", q(&schema));
        crate::sql::audited::query(sql).execute(&mut *conn).await?;
    }
    Ok(())
}

/// [`revoke_public_writes`] outside a transaction, where a replica booting
/// beside this one may revoke the same grant: its "tuple concurrently
/// updated" means it went first, so read the grants again and finish.
pub(crate) async fn revoke_public_writes_beside_others(
    conn: &mut sqlx::PgConnection,
) -> Result<(), TenancyError> {
    for _ in 0..3 {
        match revoke_public_writes(&mut *conn).await {
            Err(TenancyError::Driver(sqlx::Error::Database(e)))
                if e.code().as_deref() == Some("XX000")
                    && e.message().contains("tuple concurrently updated") => {}
            other => return other,
        }
    }
    revoke_public_writes(conn).await
}

/// Schemas `grantee` (a role, or `public` for PUBLIC) may create objects in.
async fn creatable_schemas(
    conn: &mut sqlx::PgConnection,
    grantee: &str,
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT nspname::text FROM pg_catalog.pg_namespace \
         WHERE has_schema_privilege($1, oid, 'CREATE') ORDER BY 1",
    )
    .bind(grantee)
    .fetch_all(conn)
    .await
}

/// Refuse when `grantee` (a role, or `public`) can create temp objects or
/// objects in any schema: tenant SQL could plant code the registry login runs.
pub(crate) async fn refuse_writable(
    conn: &mut sqlx::PgConnection,
    grantee: &str,
    then: &str,
) -> Result<(), TenancyError> {
    let (database, temp): (String, bool) = sqlx::query_as(
        "SELECT current_database()::text, has_database_privilege($1, current_database(), 'TEMP')",
    )
    .bind(grantee)
    .fetch_one(&mut *conn)
    .await?;
    let schemas = creatable_schemas(conn, grantee).await?;
    if !temp && schemas.is_empty() {
        return Ok(());
    }
    let mut fix = Vec::new();
    if temp {
        fix.push(format!(
            "REVOKE TEMPORARY ON DATABASE {} FROM PUBLIC",
            q(&database)
        ));
    }
    for s in &schemas {
        fix.push(format!("REVOKE CREATE ON SCHEMA {} FROM PUBLIC", q(s)));
    }
    let who = if grantee == "public" {
        "every role".to_owned()
    } else {
        format!("tenant role `{grantee}`")
    };
    Err(TenancyError::Validation(format!(
        "{who} can create objects in this database, so tenant SQL could plant code \
         the migrating login runs; as the owner run: {}; {then}",
        fix.join("; ")
    )))
}

/// One setup statement. Never echoed: the login one carries the verifier.
async fn run(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    sql: &str,
    schema: &str,
) -> Result<(), TenancyError> {
    match crate::sql::audited::query(sql.to_owned())
        .execute(&mut **tx)
        .await
    {
        Ok(_) => Ok(()),
        Err(sqlx::Error::Database(d)) if crate::sql::is_permission_denied(d.as_ref()) => {
            Err(TenancyError::Validation(format!(
                "could not set up the login role of schema `{schema}`: {} — the registry \
                 login needs CREATEROLE and must own the tenant schema",
                d.message()
            )))
        }
        Err(e) => Err(e.into()),
    }
}

/// Drop the role, first revoking what it holds in schemas that outlive it,
/// such as the copy a storage move leaves behind.
pub(crate) async fn drop_role(registry: &PgPool, name: &str) -> Result<(), TenancyError> {
    // PG checks CREATEROLE before IF EXISTS: with no role, touch nothing.
    let exists: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_roles WHERE rolname = $1)")
            .bind(name)
            .fetch_one(registry)
            .await?;
    if !exists {
        return Ok(());
    }
    let held: Vec<String> = sqlx::query_scalar(
        "SELECT n.nspname::text FROM pg_catalog.pg_namespace n \
         CROSS JOIN LATERAL aclexplode(n.nspacl) a \
         JOIN pg_catalog.pg_roles r ON r.oid = a.grantee WHERE r.rolname = $1",
    )
    .bind(name)
    .fetch_all(registry)
    .await?;
    let r = q(name);
    for schema in held {
        let s = q(&schema);
        for sql in [
            format!("REVOKE ALL ON ALL TABLES IN SCHEMA {s} FROM {r}"),
            format!("REVOKE ALL ON ALL SEQUENCES IN SCHEMA {s} FROM {r}"),
            format!("REVOKE ALL ON ALL FUNCTIONS IN SCHEMA {s} FROM {r}"),
            format!("ALTER DEFAULT PRIVILEGES IN SCHEMA {s} REVOKE ALL ON TABLES FROM {r}"),
            format!("ALTER DEFAULT PRIVILEGES IN SCHEMA {s} REVOKE ALL ON SEQUENCES FROM {r}"),
            format!("ALTER DEFAULT PRIVILEGES IN SCHEMA {s} REVOKE ALL ON FUNCTIONS FROM {r}"),
            format!("ALTER DEFAULT PRIVILEGES IN SCHEMA {s} REVOKE ALL ON TYPES FROM {r}"),
            format!("REVOKE ALL ON SCHEMA {s} FROM {r}"),
        ] {
            crate::sql::audited::query(sql).execute(registry).await?;
        }
    }
    crate::sql::audited::query(format!("DROP ROLE IF EXISTS {}", q(name)))
        .execute(registry)
        .await?;
    Ok(())
}

/// Refuse a registry login that cannot create the tenant roles.
pub(crate) async fn check_can_create_roles(registry: &PgPool) -> Result<(), TenancyError> {
    let sql = crate::sql::Postgres
        .login_privileges_sql()
        .expect("Postgres reads login privileges");
    let (superuser, _createdb, createrole): (bool, bool, bool) =
        sqlx::query_as(sql).fetch_one(registry).await?;
    if superuser || createrole {
        return Ok(());
    }
    Err(TenancyError::Validation(
        "schema tenants log in as their own roles, and the registry login cannot create \
         them: run `ALTER ROLE <registry login> CREATEROLE`, or turn off \
         TenantPoolsConfig::schema_tenant_roles"
            .into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_differ_by_database_and_never_show_the_password() {
        let secret = SessionSecret::from_bytes(vec![7; 32]);
        let a = TenantRole::derive(&secret, "app", "acme");
        assert_eq!(a.name, TenantRole::derive(&secret, "app", "acme").name);
        assert_ne!(a.name, role_name("other", "acme"));
        assert_ne!(a.name, "acme");
        assert!(a.name.len() <= 63);
        assert!(!format!("{a:?}").contains(a.password.expose()));
        let other = TenantRole::derive(&SessionSecret::from_bytes(vec![8; 32]), "app", "acme");
        assert_eq!(a.name, other.name);
        assert_ne!(a.password, other.password);
    }

    #[derive(Debug)]
    struct Refused(&'static str);
    impl std::fmt::Display for Refused {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("refused")
        }
    }
    impl std::error::Error for Refused {}
    impl sqlx::error::DatabaseError for Refused {
        fn message(&self) -> &str {
            "refused"
        }
        fn code(&self) -> Option<std::borrow::Cow<'_, str>> {
            Some(self.0.into())
        }
        fn as_error(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
            self
        }
        fn as_error_mut(&mut self) -> &mut (dyn std::error::Error + Send + Sync + 'static) {
            self
        }
        fn into_error(self: Box<Self>) -> Box<dyn std::error::Error + Send + Sync + 'static> {
            self
        }
        fn kind(&self) -> sqlx::error::ErrorKind {
            sqlx::error::ErrorKind::Other
        }
    }

    /// Only a wrong password is one a new password fixes; `pg_hba.conf` is not.
    #[test]
    fn only_28p01_is_a_bad_password() {
        let err = |code| sqlx::Error::Database(Box::new(Refused(code)));
        assert!(is_bad_password(&err("28P01")));
        assert!(!is_bad_password(&err("28000")));
        let role = TenantRole::derive(&SessionSecret::from_bytes(vec![7; 32]), "app", "acme");
        assert!(login_error(&role, err("28000"))
            .to_string()
            .contains("pg_hba.conf"));
    }
}
