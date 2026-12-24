//! The admin side: the add-on finds a table, the admin's own pages serve it.

use std::future::Future;
use std::pin::Pin;
use std::sync::OnceLock;

use axum::body::Body;
use axum::extract::Query;
use axum::http::request::Parts;
use axum::http::Request;
use axum::response::{IntoResponse as _, Response};

use crate::admin::AdminViewCtx;
use crate::core::{ModelSchema, SearchClause, WhereExpr};
use crate::sql::Pool;

/// What a finder answers.
pub type AdminFound<'a, T> = Pin<Box<dyn Future<Output = Result<T, AdminTableError>> + Send + 'a>>;

/// Why a finder has no answer.
#[derive(Debug)]
pub enum AdminTableError {
    /// Words for the user, who may view the table.
    Shown(String),
    /// The table is being changed: a 503 with `Retry-After`.
    Changing,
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

    /// A page about all rows of `table`, at `<admin>/{table}/__data/{page}`.
    /// The user holds `{table}.view`; the page asks the [`AdminViewCtx`] in
    /// `req` for more.
    fn page(
        &'static self,
        table: &'static ModelSchema,
        page: String,
        pool: Pool,
        req: Request<Body>,
    ) -> Pin<Box<dyn Future<Output = Response> + Send>>;

    /// The buttons of those pages above the list of `table`.
    fn buttons(&self, table: &str, ctx: &AdminViewCtx) -> Vec<AdminButton>;
}

/// A button above a list.
#[derive(Clone, Copy, Debug)]
pub struct AdminButton {
    pub label: &'static str,
    /// The page of [`AdminTables::page`] it opens.
    pub page: &'static str,
    /// The page is about the rows the list shows: it gets the same filters.
    pub filtered: bool,
}

/// The rows one user sees in a list: its filters and search, the rows their
/// role is limited to, and those the "view" hook allows.
#[derive(Clone, Debug)]
pub struct AdminRows {
    pub only: WhereExpr,
    pub search: Option<SearchClause>,
    /// The hook would judge more rows than it may, so some of these may be hidden.
    pub unsure: bool,
}

/// The rows of `model` the list shows for the query of `parts`.
///
/// # Errors
/// The page that says what is wrong.
pub async fn admin_rows(
    ctx: &AdminViewCtx,
    model: &'static ModelSchema,
    parts: &Parts,
) -> Result<AdminRows, Response> {
    let query = Query::try_from_uri(&parts.uri).map_err(|e| e.into_response())?;
    let picked = crate::admin::views::ListSelection::read(ctx.state(), parts, model, &query.0);
    let picked = picked.await.map_err(|e| e.into_response())?;
    Ok(AdminRows {
        only: picked.where_clause(),
        unsure: picked.aggregates_withheld,
        search: picked.search,
    })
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
