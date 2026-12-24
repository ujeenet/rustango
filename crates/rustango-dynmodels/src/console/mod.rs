//! Runtime tables in the admin: pages that make a table, and its rows in the
//! admin's own list, form, save, delete and audit log.

mod form;
mod pages;
#[cfg(test)]
mod restore_tests;
mod rights;
mod words;

use std::sync::OnceLock;

use rustango::__dynmodels::{
    install_admin_tables, AdminFound, AdminTableError, AdminTableName, AdminTables,
};
use rustango::core::ModelSchema;
use rustango::sql::Pool;

use super::{DynModelError, DynSpecs, DynTable, TableRules};

/// The console of this process, once [`Console::install`] ran.
static INSTALLED: OnceLock<Console> = OnceLock::new();

/// People make tables in the admin, on the page "Tables", and work with the
/// rows at `<admin>/{table}`.
///
/// `dyn_table.view` and `dyn_table.add` open the pages; `{table}.view` and the
/// like open the rows. Credential columns are on no page and are never written.
///
/// ```no_run
/// # use rustango_dynmodels::{Console, DynModelError};
/// # fn start() -> Result<(), DynModelError> {
/// // Once, before the server starts.
/// Console::new("ud_")?.install()?;
/// # Ok(())
/// # }
/// ```
#[derive(Clone, Debug)]
pub struct Console {
    specs: DynSpecs,
    rules: TableRules,
}

impl Console {
    /// Every table made here gets a name that starts with `prefix`.
    ///
    /// # Errors
    /// As [`TableRules::new`].
    pub fn new(prefix: &str) -> Result<Self, DynModelError> {
        Self::with_rules(TableRules::new(prefix)?)
    }

    /// [`Self::new`] with your own limits.
    ///
    /// # Errors
    /// As [`DynSpecs::new`].
    pub fn with_rules(rules: TableRules) -> Result<Self, DynModelError> {
        let specs = DynSpecs::new::<DynTable>(rules.prefix())?;
        Ok(Self { specs, rules })
    }

    /// Turn the pages on in every admin of this process.
    ///
    /// # Errors
    /// [`DynModelError::ConsoleInstalled`] when one is installed already.
    pub fn install(self) -> Result<(), DynModelError> {
        if INSTALLED.set(self.clone()).is_ok() && install_admin_tables(self) {
            Ok(())
        } else {
            Err(DynModelError::ConsoleInstalled)
        }
    }

    /// List the codenames of every runtime table in `rustango_permissions` on
    /// `pool`, as `migrate` does for models. The pages do it for the tables made
    /// there; call it for those your code makes. Safe to repeat.
    ///
    /// # Errors
    /// Reading the specs or writing a row failed.
    #[cfg(feature = "tenancy")]
    pub async fn sync_permissions(
        &self,
        pool: &Pool,
    ) -> Result<(), rustango::tenancy::TenancyError> {
        use rustango::tenancy::TenancyError;
        let names = self.specs.labels(pool).await;
        for (table, _) in names.map_err(|e| TenancyError::Validation(e.to_string()))? {
            rights::list(&table, pool).await?;
        }
        Ok(())
    }
}

rustango::inventory::submit! {
    rustango::admin::AdminAppHeading::new("dyn", "Data")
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
                DynModelError::Busy { .. } | DynModelError::HalfDone { .. } => {
                    AdminTableError::Changing
                }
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

    fn names<'a>(&'a self, pool: &'a Pool) -> AdminFound<'a, Vec<AdminTableName>> {
        Box::pin(async move {
            let names = self.specs.labels(pool).await;
            let names = names.map_err(|e| AdminTableError::Logged(format!("runtime tables: {e}")));
            let one = |(name, label)| AdminTableName { name, label };
            Ok(names?.into_iter().map(one).collect())
        })
    }
}
