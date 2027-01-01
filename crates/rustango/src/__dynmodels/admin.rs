//! The admin side: the add-on finds a table, the admin's own pages serve it.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};

use axum::body::Body;
use axum::extract::Query;
use axum::http::request::Parts;
use axum::http::Request;
use axum::response::{IntoResponse as _, Response};

use super::{RowLinks, RuleText};
use crate::admin::AdminViewCtx;
use crate::auth::grants::Effective;
#[cfg(any(feature = "tenancy", feature = "admin-staff"))]
use crate::auth::grants::Holder;
use crate::auth::object_permissions::{Actor, Hooks};
#[cfg(any(feature = "tenancy", feature = "admin-staff"))]
use crate::core::UserId;
use crate::core::{ModelSchema, SearchClause, WhereExpr};
use crate::sql::{ExecError, Pool};

/// What a finder answers.
pub type AdminFound<'a, T> = Pin<Box<dyn Future<Output = Result<T, AdminTableError>> + Send + 'a>>;

/// Why a finder has no answer.
#[derive(Debug)]
pub enum AdminTableError {
    /// Words for the user, who may view the table.
    Shown(String),
    /// The table is being changed: a 503 with `Retry-After`.
    Changing,
    /// The database failed: busy or away is a 503, else as [`Self::Logged`].
    Database(ExecError),
    /// For the log only.
    Logged(String),
}

/// Finds tables no model registers, for one request on that request's pool.
pub trait AdminTables: Send + Sync + 'static {
    /// The registered model that lists the tables: its sidebar entry is theirs,
    /// and only an admin over its database has them.
    fn listed_by(&self) -> &'static ModelSchema;

    /// `table` as it is now, with the tables it links to that `linked` wants.
    /// Asked only when no model registers `table` and the user holds
    /// `{table}.view`.
    fn find<'a>(
        &'a self,
        table: &'a str,
        linked: &'a (dyn Fn(&str) -> bool + Send + Sync),
        pool: &'a Pool,
    ) -> AdminFound<'a, Option<AdminTable>>;

    /// What a delete of rows of `table` also takes or changes.
    fn links<'a>(&'a self, table: &'static ModelSchema, pool: &'a Pool)
        -> AdminFound<'a, RowLinks>;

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
    fn buttons(&self, table: &AdminTable, ctx: &AdminViewCtx) -> Vec<AdminButton>;
}

/// One runtime table for one request. What people typed is here, not in the
/// model, which lives as long as the process.
#[derive(Clone, Debug)]
pub struct AdminTable {
    pub model: &'static ModelSchema,
    pub label: String,
    pub rules: Arc<[RuleText]>,
    /// The tables it links to, for the names of their rows; one that is not
    /// here shows its plain keys.
    pub linked: Vec<&'static ModelSchema>,
    /// Its rows come from a query: no page adds, changes or deletes one.
    pub read_only: bool,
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

/// Whether the app has rules of its own for which single rows of `table` a
/// user sees, or may do one of `actions` with. Only a request can ask them.
#[must_use]
pub fn app_judges_rows(table: &str, actions: &[&str]) -> bool {
    let hooks = Hooks::All;
    let judged = actions.iter().any(|a| hooks.any(table, a));
    judged || !hooks.scope_filters_empty(table)
}

/// What a user holds at one moment, outside a request.
pub struct HeldNow {
    superuser: bool,
    held: Effective,
}

impl HeldNow {
    #[must_use]
    pub fn has(&self, codename: &str) -> bool {
        self.superuser || self.held.has(codename)
    }
}

/// What `who` holds on `pool` now, by the check of every request: nothing for
/// a user who is gone or not active. `None` for who is no user there.
///
/// # Errors
/// The rights cannot be read; the reason is for the log.
pub async fn held_now(who: &Actor, pool: &Pool) -> Result<Option<HeldNow>, String> {
    #[cfg(any(feature = "tenancy", feature = "admin-staff"))]
    let read = async |holder| {
        let held = Effective::read(holder, pool).await;
        let held = held.map_err(|e| e.to_string())?;
        let superuser = held.is_superuser();
        Ok(Some(HeldNow { superuser, held }))
    };
    match who {
        #[cfg(feature = "tenancy")]
        Actor::TenantUser { id, .. } => read(Holder::TenantUser(UserId::new(*id))).await,
        #[cfg(feature = "admin-staff")]
        Actor::AdminUser { id, .. } => read(Holder::AdminUser(UserId::new(*id))).await,
        // Only superusers sign in to an admin without staff.
        #[cfg(not(feature = "admin-staff"))]
        Actor::AdminUser { id, .. } => {
            use crate::sql::FetcherPool as _;
            let rows = crate::admin::AdminUser::objects().filter("id", *id);
            let rows = rows.fetch(pool).await.map_err(|e| e.to_string())?;
            Ok(Some(HeldNow {
                superuser: rows.iter().any(|u| u.active && u.is_superuser),
                held: Effective::default(),
            }))
        }
        _ => Ok(None),
    }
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
