//! The sibling databases (Postgres: schemas) `[tenancy.schema_aliases]`
//! gives a tenant: found for purge, checked, and dropped.

use sqlx::Database;

use crate::sql::FetcherPool as _;

use super::error::TenancyError;
use super::org::{BackendKind, Org, StorageMode};
use super::pools::TenantPools;

/// The database (schema mode: schema) name the rule reads for `org`.
pub(crate) async fn tenant_name<DB: Database>(
    pools: &TenantPools<DB>,
    org: &Org,
) -> Result<Option<String>, TenancyError> {
    if org.storage_mode == StorageMode::Schema {
        return Ok(Some(org.effective_schema().to_owned()));
    }
    let url = pools.resolved_database_url(org).await?;
    Ok(database_of_url(&url))
}

/// The database a MySQL or Postgres URL names.
pub(crate) fn database_of_url(url: &str) -> Option<String> {
    let rest = url.split_once("://")?.1;
    let path = rest.split_once('/')?.1;
    let name = path.split(['?', '#']).next()?;
    let name = percent_decode(name);
    (!name.is_empty()).then_some(name)
}

fn percent_decode(s: &str) -> String {
    let hex = |b: u8| (b as char).to_digit(16);
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if let (Some(h), Some(l)) = (
                bytes.get(i + 1).copied().and_then(hex),
                bytes.get(i + 2).copied().and_then(hex),
            ) {
                out.push(u8::try_from(h * 16 + l).unwrap_or(b'?'));
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The siblings `org` has under the installed rule, checked for a drop:
/// each is a name the rule renders for `org` only, never its own
/// database, the registry's, or another tenant's (its own or a sibling).
///
/// # Errors
/// A sibling another tenant or the registry also has; a sibling the
/// pattern itself matches (a tenant database).
pub(crate) async fn droppable<DB: Database>(
    pools: &TenantPools<DB>,
    registry: &crate::sql::Pool,
    org: &Org,
) -> Result<Vec<String>, TenancyError>
where
    crate::sql::Pool: From<sqlx::Pool<DB>>,
{
    let Some(rule) = crate::sql::schema_alias_rule() else {
        return Ok(Vec::new());
    };
    let Some(own) = tenant_name(pools, org).await? else {
        return Ok(Vec::new());
    };
    let names = rule.resolve(&own);
    if !names.is_mapped() {
        return Ok(Vec::new());
    }
    let siblings: Vec<String> = names.siblings().into_iter().map(str::to_owned).collect();
    if siblings.is_empty() {
        return Ok(siblings);
    }
    let refuse = |why: String| {
        Err(TenancyError::Validation(format!(
            "refusing to drop this tenant's sibling databases — {why}"
        )))
    };
    if let Some(registry_name) = crate::sql::schema_alias::pool_target_name(registry) {
        if siblings.contains(&registry_name) {
            return refuse(format!("`{registry_name}` is the registry's"));
        }
    }
    for s in &siblings {
        if rule.matches(s) {
            return refuse(format!("`{s}` matches the tenant pattern itself"));
        }
    }
    let id = org.id.get().copied();
    let others: Vec<Org> = Org::objects().fetch(registry).await?;
    for other in others.iter().filter(|o| o.id.get().copied() != id) {
        let Ok(Some(name)) = tenant_name(pools, other).await else {
            // Unresolvable: it cannot be ruled out.
            if other.storage_mode == StorageMode::Database {
                return refuse(format!(
                    "cannot resolve tenant `{}`'s database to rule out a shared sibling",
                    other.slug
                ));
            }
            continue;
        };
        let theirs = rule.resolve(&name);
        let mut taken: Vec<&str> = theirs.siblings();
        taken.push(name.as_str());
        if let Some(s) = siblings.iter().find(|s| taken.contains(&s.as_str())) {
            return refuse(format!("tenant `{}` uses `{s}` too", other.slug));
        }
    }
    Ok(siblings)
}

/// `DROP DATABASE IF EXISTS` (MySQL) or `DROP SCHEMA IF EXISTS … CASCADE`
/// (Postgres) for each of `siblings`, on `pool`.
pub(crate) async fn drop_all(
    pool: &crate::sql::Pool,
    siblings: &[String],
) -> Result<(), TenancyError> {
    #[cfg(feature = "mysql")]
    if let Some(my) = pool.as_mysql() {
        return drop_mysql(my, siblings).await;
    }
    let d = pool.dialect();
    for s in siblings {
        crate::sql::schema_alias::check_identifier(s, "sibling database")
            .map_err(|e| TenancyError::Validation(e.to_string()))?;
        let sql = match d.kind() {
            crate::sql::DialectKind::Mysql => {
                format!("DROP DATABASE IF EXISTS {}", d.quote_ident(s))
            }
            crate::sql::DialectKind::Postgres => {
                format!("DROP SCHEMA IF EXISTS {} CASCADE", d.quote_ident(s))
            }
            crate::sql::DialectKind::Sqlite => {
                return Err(TenancyError::Validation(
                    "SQLite has no sibling databases".to_owned(),
                ))
            }
        };
        crate::sql::raw_execute_pool(pool, &sql, Vec::new()).await?;
        tracing::info!(target: "rustango::tenancy", sibling = %s, "dropped sibling");
    }
    Ok(())
}

/// MySQL: FKs between the tenant database and its siblings point both
/// ways, so drop on one connection with FK checks off. The connection
/// is closed afterwards, never returned to the pool with checks off.
#[cfg(feature = "mysql")]
async fn drop_mysql(pool: &sqlx::MySqlPool, siblings: &[String]) -> Result<(), TenancyError> {
    use sqlx::Connection as _;
    for s in siblings {
        crate::sql::schema_alias::check_identifier(s, "sibling database")
            .map_err(|e| TenancyError::Validation(e.to_string()))?;
    }
    let mut conn = pool.acquire().await?.detach();
    let r = async {
        sqlx::query("SET FOREIGN_KEY_CHECKS = 0")
            .execute(&mut conn)
            .await?;
        for s in siblings {
            let sql = format!("DROP DATABASE IF EXISTS `{s}`");
            sqlx::query(&sql).execute(&mut conn).await?;
            tracing::info!(target: "rustango::tenancy", sibling = %s, "dropped sibling");
        }
        Ok::<(), sqlx::Error>(())
    }
    .await;
    let _ = conn.close().await;
    r.map_err(Into::into)
}

/// A one-connection pool on `url`, to drop a brought MySQL tenant's
/// siblings with its own login.
#[cfg(feature = "mysql")]
pub(crate) async fn connect_mysql(url: &str) -> Result<crate::sql::Pool, TenancyError> {
    let pool = sqlx::mysql::MySqlPoolOptions::new()
        .max_connections(1)
        .connect(url)
        .await?;
    Ok(pool.into())
}

/// Whether `org`'s backend keeps siblings apart from its database: MySQL
/// always; Postgres only in schema mode (in database mode they are
/// schemas inside the database a purge drops).
pub(crate) fn separate(org: &Org) -> bool {
    match org.backend_kind {
        BackendKind::MySql => true,
        BackendKind::Postgres => org.storage_mode == StorageMode::Schema,
        BackendKind::Sqlite => false,
    }
}

#[cfg(test)]
mod tests {
    use super::database_of_url;

    #[test]
    fn database_of_url_reads_the_path() {
        assert_eq!(
            database_of_url("mysql://u:p@h:3306/deep_ab_web?ssl-mode=disabled").as_deref(),
            Some("deep_ab_web")
        );
        assert_eq!(
            database_of_url("postgres://h/app%5Fdb").as_deref(),
            Some("app_db")
        );
        assert_eq!(database_of_url("mysql://h:3306/"), None);
        assert_eq!(database_of_url("mysql://h:3306"), None);
    }
}
