//! The databases an app's setup hook made for a tenant, in a purge: checked
//! before the tenant is touched, dropped after the tenant's own storage.
//! Each goes by its own record, so a stopped purge finds the rest again.

use super::db_server::{self, DbServer, TenantDatabase};
use super::decommission::{
    check_admin, refuse_named_elsewhere, Doomed, DropAdmin, Report, ServerDrop,
};
use super::error::TenancyError;
use super::operation::{OpReporter, OperationStep as Step};
use super::pools::{tenant_session_tag, TenantPools};
use super::provision_store::RunText;
use super::TenantDb;
use crate::core::tenant::{BackendKind, Org};
use crate::sql::{DatabaseName, Pool};

/// An admin of the server a record names: the purge's own, or a new one.
enum Admin<'a> {
    Purge(&'a DropAdmin),
    Opened(DropAdmin),
}

impl<'a> Admin<'a> {
    async fn of(
        org: &Org,
        own: Option<&'a ServerDrop>,
        server: &DbServer,
    ) -> Result<Self, TenancyError> {
        if let Some(own) = own.filter(|s| s.made_on(&server.name)) {
            return Ok(Self::Purge(&own.admin));
        }
        let admin = server.connect(db_server::ADMIN_CONNECT_TIMEOUT).await?;
        Ok(Self::Opened(DropAdmin::of(&org.slug, admin)?))
    }

    fn get(&self) -> &DropAdmin {
        match self {
            Self::Purge(a) => a,
            Self::Opened(a) => a,
        }
    }

    async fn close(self) {
        if let Self::Opened(a) = self {
            a.close().await;
        }
    }
}

fn name_of(record: &TenantDatabase) -> Result<DatabaseName, TenancyError> {
    DatabaseName::new(record.database_name.clone())
        .map_err(|e| TenancyError::Validation(e.to_string()))
}

/// `org`'s app databases, each refused as the tenant's own would be: another
/// tenant names it, a foreign session is open in it, or the admin may not
/// drop it. Nothing is changed.
pub(super) async fn check<DB: TenantDb>(
    pools: &TenantPools<DB>,
    registry: &Pool,
    org: &Org,
    own: Option<&ServerDrop>,
) -> Result<Vec<TenantDatabase>, TenancyError> {
    let records = TenantDatabase::app_databases(registry, org).await?;
    let id = org.id.require()?;
    let urls = pools.tenant_urls();
    for record in records.iter().filter(|r| r.created) {
        let server = db_server::get(registry, &record.server_name).await?;
        let database = name_of(record)?;
        let what = format!("app database `{database}`");
        refuse_named_elsewhere(&urls, Some(id), &server, &database, &what).await?;
        let admin = Admin::of(org, own, &server).await?;
        let doomed = Doomed {
            admin: admin.get().server(),
            server: &server.name,
            database: &database,
            login: own.and_then(ServerDrop::plain_login),
            tag: &tenant_session_tag(id),
        };
        let twins = server.backend != BackendKind::Postgres;
        let ok = check_admin(pools, registry, org, &doomed, twins).await;
        admin.close().await;
        ok?;
    }
    Ok(records)
}

/// Drop what rustango made of `records`, each record right after its
/// database, so a retry goes on with the rest.
pub(super) async fn drop_all(
    registry: &Pool,
    org: &Org,
    own: Option<&ServerDrop>,
    records: &[TenantDatabase],
    report: &mut Report,
    rep: &OpReporter<'_>,
) -> Result<(), TenancyError> {
    if records.is_empty() {
        return Ok(());
    }
    rep.begin(Step::DropAppDatabases).await?;
    let mut left = Vec::new();
    for (n, record) in records.iter().enumerate() {
        rep.stop_before(Step::DropAppDatabases, n).await?;
        match drop_one(registry, org, own, record).await {
            Ok(None) => {
                let name = &record.database_name;
                report.app_databases_dropped.push(name.clone());
                let text = format!("{} of {}: dropped database `{name}`", n + 1, records.len());
                rep.progress(Step::DropAppDatabases, RunText::app(text))
                    .await;
            }
            Ok(Some(Kept::Nothing)) => {}
            Ok(Some(Kept::Left(why))) => {
                report.notes.push(why.clone());
                left.push(why);
            }
            Err(e) => return rep.fail(Step::DropAppDatabases, e).await,
        }
    }
    let mut text = if report.app_databases_dropped.is_empty() {
        "nothing to drop".to_owned()
    } else {
        format!(
            "dropped: database `{}`",
            report.app_databases_dropped.join("`, `")
        )
    };
    for why in left {
        text.push_str("; ");
        text.push_str(&why);
    }
    rep.done(Step::DropAppDatabases, RunText::app(text)).await;
    Ok(())
}

/// What became of a database whose create never finished.
enum Kept {
    /// It is not there.
    Nothing,
    /// It is there, or nobody could look: the operator is told.
    Left(String),
}

/// `None` when the database was dropped.
async fn drop_one(
    registry: &Pool,
    org: &Org,
    own: Option<&ServerDrop>,
    record: &TenantDatabase,
) -> Result<Option<Kept>, TenancyError> {
    let kept = if record.created {
        let server = db_server::get(registry, &record.server_name).await?;
        let admin = Admin::of(org, own, &server).await?;
        let tag = tenant_session_tag(org.id.require()?);
        let dropped = admin.get().drop_app_database(&name_of(record)?, &tag).await;
        admin.close().await;
        dropped?;
        None
    } else {
        Some(unfinished(registry, org, own, record).await)
    };
    record.clone().delete(registry).await?;
    Ok(kept)
}

/// A run died around this `CREATE`: a database of that name may be someone
/// else's, so it is named and never dropped.
async fn unfinished(
    registry: &Pool,
    org: &Org,
    own: Option<&ServerDrop>,
    record: &TenantDatabase,
) -> Kept {
    let look = async {
        let server = db_server::get(registry, &record.server_name).await?;
        let admin = Admin::of(org, own, &server).await?;
        let there = admin
            .get()
            .server()
            .database_exists(&name_of(record)?)
            .await;
        admin.close().await;
        Ok::<_, TenancyError>(there?)
    };
    let (name, server) = (&record.database_name, &record.server_name);
    match look.await {
        Ok(false) => Kept::Nothing,
        Ok(true) => Kept::Left(format!(
            "database `{name}` on server `{server}` is left: a setup stopped while making it, so \
             it may not be rustango's. Drop it by hand if nothing uses it"
        )),
        Err(e) => {
            tracing::warn!(target: "rustango::tenancy", database = %name, error = %e, "could not look for an unfinished app database");
            Kept::Left(format!(
                "database `{name}` on server `{server}` may be left: a setup stopped while making \
                 it, and the server could not be asked. Look for it by hand"
            ))
        }
    }
}

#[cfg(all(test, feature = "mysql"))]
mod tests {
    use super::*;
    use crate::sql::{Login, LoginName, LoginPassword};
    use crate::tenancy::server_admin::ServerAdmin;

    /// How many grants `mysql.db` holds on `db`, in either spelling.
    async fn grants(admin: &DropAdmin, db: &str) -> i64 {
        let Some(Pool::Mysql(pool)) = admin.server().server_pool() else {
            unreachable!("a MySQL admin");
        };
        crate::sql::sqlx::query_scalar("SELECT COUNT(*) FROM mysql.db WHERE Db IN (?, ?)")
            .bind(db)
            .bind(db.replace('_', "\\_"))
            .fetch_one(pool)
            .await
            .unwrap()
    }

    /// MariaDB, and MySQL before 8.0.30, fail a `REVOKE` of a grant that is
    /// not there, so a retried drop must not ask for one. MariaDB runs with
    /// `MARIADB_TEST_URL`.
    #[tokio::test]
    async fn an_app_database_drops_again_without_its_grant() {
        for var in ["MYSQL_TEST_URL", "MARIADB_TEST_URL"] {
            let Ok(url) = std::env::var(var) else {
                continue;
            };
            let server = ServerAdmin::connect(&url, db_server::ADMIN_CONNECT_TIMEOUT)
                .await
                .unwrap();
            let own = format!("adt{}", std::process::id());
            let app = DatabaseName::new(format!("{own}_x")).unwrap();
            let own = DatabaseName::new(own).unwrap();
            let login = Login::new(LoginName::new(own.as_str()).unwrap());
            server
                .create_tenant_database(&own, &login, &LoginPassword::generate())
                .await
                .unwrap();
            server
                .create_app_database(&app, Some(&login))
                .await
                .unwrap();
            let admin = DropAdmin::of("adt", server).unwrap();
            assert!(grants(&admin, app.as_str()).await > 0, "{var}");
            for time in ["first", "again"] {
                admin
                    .drop_app_database(&app, "rustango-tenant:0")
                    .await
                    .unwrap_or_else(|e| panic!("{var}, {time}: {e}"));
                assert!(!admin.server().database_exists(&app).await.unwrap());
                assert_eq!(grants(&admin, app.as_str()).await, 0, "{var}, {time}");
            }
            admin
                .server()
                .drop_tenant_database(&own, &login)
                .await
                .unwrap();
            admin.close().await;
        }
    }
}
