//! Runtime tables in the admin's own pages: the list, the form, save, delete,
//! bulk delete and the audit log are the admin's, not copies.

use rustango::__dynmodels::{install_admin_tables, AdminFound, AdminTableError, AdminTables};
use rustango::core::ModelSchema;
use rustango::sql::Pool;

use super::{DynModelError, DynSpecs};

/// Serves the tables of [`DynSpecs`] in the admin, each at
/// `<admin>/{table}`, to users who hold `{table}.view` and the like.
///
/// Credential columns are not on any page and are never written. The sidebar
/// has one entry for all tables: the model that holds the specs.
/// [`DynSpecs::view`] shapes the REST views only.
///
/// ```no_run
/// # use rustango_dynmodels::{Console, DynModelError, DynSpecSource, DynSpecs};
/// # fn start<TableSpec: DynSpecSource>() -> Result<(), DynModelError> {
/// // Once, before the server starts.
/// Console::new(DynSpecs::new::<TableSpec>("ud_")?).install()?;
/// # Ok(())
/// # }
/// ```
#[derive(Clone, Debug)]
pub struct Console {
    specs: DynSpecs,
}

impl Console {
    #[must_use]
    pub fn new(specs: DynSpecs) -> Self {
        Self { specs }
    }

    /// Turn the pages on in every admin of this process.
    ///
    /// # Errors
    /// [`DynModelError::ConsoleInstalled`] when one is installed already.
    pub fn install(self) -> Result<(), DynModelError> {
        if install_admin_tables(self) {
            Ok(())
        } else {
            Err(DynModelError::ConsoleInstalled)
        }
    }

    /// List the codenames of every runtime table in `rustango_permissions` on
    /// `pool`, as `migrate` does for models. Safe to repeat; call it after a
    /// table is made.
    ///
    /// # Errors
    /// Reading the specs or writing a row failed.
    #[cfg(feature = "tenancy")]
    pub async fn sync_permissions(
        &self,
        pool: &Pool,
    ) -> Result<(), rustango::tenancy::TenancyError> {
        use rustango::auth::permissions::seed_reserved_codename;
        use rustango::tenancy::TenancyError;
        let names = self.specs.names(pool).await;
        for table in names.map_err(|e| TenancyError::Validation(e.to_string()))? {
            for action in ["add", "change", "delete", "view"] {
                let codename = format!("{table}.{action}");
                let label = format!("Can {action} {table}");
                seed_reserved_codename(pool, &table, &codename, &label).await?;
            }
        }
        Ok(())
    }
}

impl AdminTables for Console {
    fn listed_by(&self) -> &'static ModelSchema {
        self.specs.lister()
    }

    fn find<'a>(
        &'a self,
        table: &'a str,
        pool: &'a Pool,
    ) -> AdminFound<'a, Option<&'static ModelSchema>> {
        Box::pin(async move {
            let found = self.specs.for_admin(table, pool).await;
            let found = found.map_err(|e| match e {
                DynModelError::SpecMismatch { column, why } if why.is_drift() => {
                    AdminTableError::Shown(format!(
                        "The table `{table}` has changed and no longer fits its description. \
                         Column `{column}`: {why}."
                    ))
                }
                e => AdminTableError::Logged(format!("runtime table `{table}`: {e}")),
            })?;
            Ok(found.map(|m| m.schema()))
        })
    }

    fn names<'a>(&'a self, pool: &'a Pool) -> AdminFound<'a, Vec<String>> {
        Box::pin(async move {
            let names = self.specs.names(pool).await;
            names.map_err(|e| AdminTableError::Logged(format!("runtime tables: {e}")))
        })
    }
}
