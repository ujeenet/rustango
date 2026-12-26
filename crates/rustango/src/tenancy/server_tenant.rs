//! A tenant whose database rustango made on a saved server, known by its
//! [`TenantDatabase`] record. Only such a database is dropped by a purge,
//! and only while the tenant's URL still names it.

use std::time::Duration;

use super::db_server::{self, DbServer, DbServerError, TenantDatabase};
use super::error::TenancyError;
use super::server_admin::ServerAdmin;
use crate::core::tenant::Org;
use crate::sql::{DatabaseName, LoginName};

/// How long a saved server's admin login gets to connect.
const ADMIN_TIMEOUT: Duration = Duration::from_secs(10);

/// A tenant database rustango made, still named by the tenant's URL.
/// Built only by [`ServerTenant::of`], which checks that, and by
/// [`ServerTenant::forgotten`], whose database is gone.
pub(crate) struct ServerTenant {
    pub(crate) record: TenantDatabase,
    pub(crate) server: DbServer,
    pub(crate) database: DatabaseName,
}

impl ServerTenant {
    /// The record of `org`'s database, checked against its resolved `url`.
    /// `Ok(None)` when rustango did not make it. A record the URL no
    /// longer names (after `edit-tenant` or `migrate-tenant-storage`) is
    /// refused: dropping it, or keeping it, could hit the wrong database.
    pub(crate) async fn of(
        registry: &crate::sql::Pool,
        org: &Org,
        url: &str,
    ) -> Result<Option<Self>, TenancyError> {
        let Some(record) = TenantDatabase::of_org(registry, org).await? else {
            return Ok(None);
        };
        let tenant = Self::recorded(registry, org, record).await?;
        if let Err(why) = tenant.server.names_record(url, &tenant.record) {
            return Err(TenancyError::Validation(format!(
                "tenant `{}`'s database URL no longer names the database rustango made \
                 (`{}` on server `{}`): {why}. It was edited or moved, so nothing is dropped \
                 or changed. Put the URL back, or drop that database by hand and delete its \
                 rustango_tenant_databases row",
                org.slug, tenant.record.database_name, tenant.server.name
            )));
        }
        Ok(Some(tenant))
    }

    /// The record of a tenant whose create failed after its database was
    /// dropped: inactive, no URL, and only the login left. `Ok(None)` for
    /// any other tenant.
    pub(crate) async fn forgotten(
        registry: &crate::sql::Pool,
        org: &Org,
    ) -> Result<Option<Self>, TenancyError> {
        if org.active || org.database_url.is_some() {
            return Ok(None);
        }
        match TenantDatabase::of_org(registry, org).await? {
            Some(record) if record.created => Self::recorded(registry, org, record).await.map(Some),
            _ => Ok(None),
        }
    }

    async fn recorded(
        registry: &crate::sql::Pool,
        org: &Org,
        record: TenantDatabase,
    ) -> Result<Self, TenancyError> {
        let server = db_server::get(registry, &record.server_name)
            .await
            .map_err(|e| match e {
                DbServerError::NotFound(name) => TenancyError::Validation(format!(
                    "tenant `{}`'s database was made on database server `{name}`, which is no \
                     longer saved; save it again to reach that database",
                    org.slug
                )),
                other => other.into(),
            })?;
        let bad = |e: crate::sql::InvalidName| TenancyError::Validation(e.to_string());
        let database = DatabaseName::new(record.database_name.clone()).map_err(bad)?;
        record.login()?;
        Ok(Self {
            record,
            server,
            database,
        })
    }

    pub(crate) async fn connect(&self) -> Result<ServerAdmin, TenancyError> {
        Ok(self.server.connect(ADMIN_TIMEOUT).await?)
    }
}

/// Why a PG 16+ admin may not touch a login another admin made.
pub(crate) fn admin_option_refusal(login: &LoginName, server: &str) -> TenancyError {
    TenancyError::Validation(format!(
        "the admin login of server `{server}` may not alter or drop login `{login}`: on \
         PostgreSQL 16+ that needs ADMIN OPTION on the role, which only the admin that \
         created it holds. As a superuser or that admin, run \
         `GRANT \"{login}\" TO <admin> WITH ADMIN OPTION`, then try again"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_admin_option_refusal_says_what_to_grant() {
        let msg = admin_option_refusal(&LoginName::new("acme").unwrap(), "main").to_string();
        assert!(
            msg.contains("ADMIN OPTION") && msg.contains("GRANT \"acme\""),
            "{msg}"
        );
    }
}
