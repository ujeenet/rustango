//! The admin side: the add-on finds a table, the admin's own pages serve it.

use std::future::Future;
use std::pin::Pin;
use std::sync::OnceLock;

use crate::core::ModelSchema;
use crate::sql::Pool;

/// What a finder answers.
pub type AdminFound<'a, T> = Pin<Box<dyn Future<Output = Result<T, AdminTableError>> + Send + 'a>>;

/// Why a finder has no answer.
#[derive(Debug)]
pub enum AdminTableError {
    /// Words for the user, who may view the table.
    Shown(String),
    /// For the log only.
    Logged(String),
}

/// Finds tables no model registers, for one request on that request's pool.
pub trait AdminTables: Send + Sync + 'static {
    /// The registered model that lists the tables: its sidebar entry is theirs,
    /// and only an admin over its database has them.
    fn listed_by(&self) -> &'static ModelSchema;

    /// The model of `table` as it is now. Asked only when no model registers
    /// `table` and the user holds `{table}.view`.
    fn find<'a>(
        &'a self,
        table: &'a str,
        pool: &'a Pool,
    ) -> AdminFound<'a, Option<&'static ModelSchema>>;

    /// Every table on `pool`, for the sidebar and the lists of codenames.
    fn names<'a>(&'a self, pool: &'a Pool) -> AdminFound<'a, Vec<AdminTableName>>;

    /// The sidebar heading over the tables and the page that lists them.
    fn heading(&self) -> &'static str;
}

/// One runtime table, as the database and as people call it.
#[derive(Clone, Debug)]
pub struct AdminTableName {
    pub name: String,
    pub label: String,
}

static TABLES: OnceLock<Box<dyn AdminTables>> = OnceLock::new();

/// Serve `tables` in every admin of this process. `false` when another one
/// is there already: nothing changes.
pub fn install_admin_tables(tables: impl AdminTables) -> bool {
    TABLES.set(Box::new(tables)).is_ok()
}

pub(crate) fn admin_tables() -> Option<&'static dyn AdminTables> {
    TABLES.get().map(AsRef::as_ref)
}
