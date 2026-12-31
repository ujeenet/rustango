//! Runtime tables in the admin: pages that make a table, and its rows in the
//! admin's own list, form, save, delete and audit log.

mod form;
mod pages;
mod question;
#[cfg(test)]
mod restore_tests;
mod rights;
mod uploads;
mod words;
mod workers;

#[cfg(feature = "tenancy")]
use rustango::tenancy::TenancyError;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::OnceLock;

use axum::body::Body;
use axum::http::Request;
use axum::response::Response;
use rustango::__dynmodels::{
    install_admin_tables, AdminButton, AdminFound, AdminTable, AdminTableError, AdminTableName,
    AdminTables, RowLinks,
};
use rustango::admin::AdminViewCtx;
use rustango::core::ModelSchema;
use rustango::sql::{Pool, RetryError as _};
use rustango::storage::BoxedStorage;

use super::{DynModelError, DynSpecs, DynTable, ReflectOptions, TableRules};

/// The console of this process, once [`Console::install`] ran.
static INSTALLED: OnceLock<Console> = OnceLock::new();

/// The specs of the installed console, with the options of the app.
pub(crate) fn installed() -> Option<&'static DynSpecs> {
    INSTALLED.get().map(|c| &c.specs)
}

/// People make tables in the admin, on the page "Warehouse", and work with the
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
#[derive(Clone)]
pub struct Console {
    specs: DynSpecs,
    rules: TableRules,
    /// Where the files of an import wait.
    files: Option<BoxedStorage>,
    max_upload: usize,
    /// What [`Console::jobs`] was given.
    workers: workers::Workers,
    /// Those that refresh summary tables.
    #[cfg(feature = "schedules")]
    schedules: Option<rustango_schedules::Schedules>,
}

impl fmt::Debug for Console {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Console")
            .field("rules", &self.rules)
            .field("max_upload", &self.max_upload)
            .finish_non_exhaustive()
    }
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
        Ok(Self {
            specs,
            rules,
            files: None,
            max_upload: 20 << 20,
            workers: workers::Workers::default(),
            #[cfg(feature = "schedules")]
            schedules: None,
        })
    }

    /// Where the files wait that people import, under `dyn-imports/`. Every
    /// server and every worker needs the same one: a folder of one computer is
    /// enough only while there is one. Without it there is no import.
    #[must_use]
    pub fn storage(mut self, files: BoxedStorage) -> Self {
        self.files = Some(files);
        self
    }

    /// The largest file to import; 20 MB by default. A worker holds the file
    /// in memory. A body limit of your app may be lower.
    #[must_use]
    pub fn max_upload(mut self, bytes: usize) -> Self {
        self.max_upload = bytes;
        self
    }

    /// Options from your code for the columns of every table: `skip`, `secret`,
    /// `read_only` and `soft_delete` hold on all pages, in an import and in a
    /// file, and what a view or a summary table made before shows of a hidden
    /// column is hidden too. A table without such a column is served as it is. Give
    /// [`DynSpecs::options`] the same, so REST does as the pages do. With
    /// [`ReflectOptions::audit_all`] an import writes one audit entry for each
    /// row; without, one for the file. All other writes in the admin always
    /// have their entry.
    #[must_use]
    pub fn options(mut self, opts: ReflectOptions) -> Self {
        self.specs = self.specs.lenient(opts);
        self
    }

    /// Let people give a summary table a timetable: every hour, day or week.
    /// Give it the `schedules` your app installs, with
    /// `.task::<RefreshSummary>()` among their jobs.
    #[cfg(feature = "schedules")]
    #[must_use]
    pub fn schedules(mut self, schedules: &rustango_schedules::Schedules) -> Self {
        self.schedules = Some(schedules.clone());
        self
    }

    fn can_import(&self) -> bool {
        self.files.is_some()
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
    pub async fn sync_permissions(&self, pool: &Pool) -> Result<(), TenancyError> {
        let names = self.specs.labels(pool).await;
        for (table, _) in names.map_err(|e| TenancyError::Validation(e.to_string()))? {
            rights::list(&table, pool).await?;
        }
        Ok(())
    }
}

/// `e` for the admin; a database that is busy or away is told apart.
fn failed(what: &str, e: DynModelError) -> AdminTableError {
    match e {
        DynModelError::Exec(e) if e.__is_try_later() => AdminTableError::Database(*e),
        e => AdminTableError::Logged(format!("{what}: {e}")),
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
        linked: &'a (dyn Fn(&str) -> bool + Send + Sync),
        pool: &'a Pool,
    ) -> AdminFound<'a, Option<AdminTable>> {
        Box::pin(async move {
            let found = self.specs.for_admin(table, linked, (true, pool)).await;
            let found = found.map_err(|e| match e {
                DynModelError::Busy { .. } | DynModelError::HalfDone { .. } => {
                    AdminTableError::Changing
                }
                DynModelError::SpecMismatch { column, why } if why.is_drift() => {
                    let what = match column.is_empty() {
                        true => "It is about a hidden column".to_owned(),
                        false => format!("Column `{column}`: {why}"),
                    };
                    AdminTableError::Shown(format!(
                        "The table `{table}` has changed and no longer fits its description. \
                         {what}."
                    ))
                }
                e => failed(&format!("runtime table `{table}`"), e),
            })?;
            Ok(found.map(|t| AdminTable {
                model: t.model.schema(),
                label: t.label,
                rules: t.model.links.rules.clone(),
                linked: t.linked,
                read_only: t.model.is_read_only(),
            }))
        })
    }

    fn links<'a>(
        &'a self,
        table: &'static ModelSchema,
        pool: &'a Pool,
    ) -> AdminFound<'a, RowLinks> {
        Box::pin(async move {
            let links = self.specs.admin_links(table, pool).await;
            links.map_err(|e| failed(&format!("links to `{}`", table.table), e))
        })
    }

    fn names<'a>(&'a self, pool: &'a Pool) -> AdminFound<'a, Vec<AdminTableName>> {
        Box::pin(async move {
            let names = self.specs.labels(pool).await;
            let names = names.map_err(|e| failed("runtime tables", e));
            let one = |(name, label)| AdminTableName { name, label };
            Ok(names?.into_iter().map(one).collect())
        })
    }

    fn page(
        &'static self,
        table: &'static ModelSchema,
        page: String,
        pool: Pool,
        req: Request<Body>,
    ) -> Pin<Box<dyn Future<Output = Response> + Send>> {
        Box::pin(pages::about_rows(self, table, page, pool, req))
    }

    fn buttons(&self, table: &AdminTable, ctx: &AdminViewCtx) -> Vec<AdminButton> {
        pages::buttons(table, ctx)
    }
}
