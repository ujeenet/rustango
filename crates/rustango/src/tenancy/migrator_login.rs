//! Postgres database mode with a separate migrator login: the migrator owns
//! the tenant's objects and the tenant login keeps rows only (8.1).

use crate::sql::logins::{Grantee, Held, LoginEmitter as _};
use crate::sql::sqlx::{self, postgres::PgPool};
use crate::sql::Dialect as _;

use super::error::TenancyError;

const TABLE_RIGHTS: &str = "SELECT, INSERT, UPDATE, DELETE";
const SEQUENCE_RIGHTS: &str = "USAGE, SELECT, UPDATE";

fn q(ident: &str) -> String {
    crate::sql::Postgres.quote_ident(ident)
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
    let account = crate::sql::ServerAccount {
        user: login.to_owned(),
        host: None,
    };
    for h in writable(&mut conn, Grantee::Account(&account)).await? {
        if h.kind == "schema" {
            stmts.push(format!("REVOKE CREATE ON SCHEMA {} FROM {l}", q(&h.object)));
        }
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
    use crate::migrate::v2::ledger::Ledger;
    let (project, system) = (Ledger::default_names(), Ledger::system());
    Ledger::pg_lock_down(&[&project, &system], &mut conn, None, login)
        .await
        .map_err(TenancyError::Migrate)?;
    let public = writable(&mut conn, Grantee::Public).await?;
    let own = writable(&mut conn, Grantee::Account(&account)).await?;
    let pg = crate::sql::Postgres;
    let who = format!("tenant role `{login}`");
    super::logins::can_create(&pg, &pg.caps(&[]), &who, &public, &own, Some(&account))
        .map_err(Into::into)
}

/// Where `who` may create objects in the current database.
async fn writable(
    conn: &mut sqlx::PgConnection,
    who: Grantee<'_>,
) -> Result<Vec<Held>, TenancyError> {
    let Some(stmt) = crate::sql::Postgres.writable_by_sql(who) else {
        return Ok(Vec::new());
    };
    let rows: Vec<(String, String, String)> =
        crate::sql::raw_query_on(&stmt.sql, stmt.params().to_vec(), conn).await?;
    Ok(rows.into_iter().map(Held::from).collect())
}
