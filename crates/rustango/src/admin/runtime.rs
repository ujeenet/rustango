//! Tables an add-on finds at run time ([`crate::__dynmodels::AdminTables`]),
//! for the pages of one request. Without an add-on nothing here runs.

use std::sync::Arc;

use axum::extract::{FromRequestParts as _, Path, RawPathParams, Request};
use axum::http::request::Parts;
use axum::response::Response;

use super::app_heading::heading_of;
use super::errors::AdminError;
use super::frame::AdminViewCtx;
use super::urls::{AppState, StateSource};
use crate::__dynmodels::{admin_tables, AdminButton, AdminTableError, AdminTableName, AdminTables};
use crate::core::{FieldSchema, ModelSchema, Relation};

/// What the add-on found for one request; empty for a registered table.
#[derive(Clone, Default)]
pub(crate) struct RuntimeTables {
    /// The table the request names, and the model that lists it.
    page: Option<(&'static ModelSchema, &'static ModelSchema)>,
    /// The tables its links point to: the user may view each.
    linked: Vec<&'static ModelSchema>,
    /// Every table of this database, for [`Self::codenames`] and the sidebar.
    names: Arc<[AdminTableName]>,
}

impl RuntimeTables {
    pub(crate) fn model(&self, table: &str) -> Option<&'static ModelSchema> {
        let page = self.page.map(|(m, _)| m);
        let mut all = page.into_iter().chain(self.linked.iter().copied());
        all.find(|m| m.table == table)
    }

    /// The model that lists the page's table: its breadcrumb goes there.
    pub(crate) fn lister(&self) -> Option<&'static ModelSchema> {
        self.page.map(|(_, lister)| lister)
    }

    /// The links of `model`, this page's runtime table, to a table the user
    /// may not view.
    pub(crate) fn hidden_links(&self, model: &ModelSchema, state: &AppState) -> Vec<&'static str> {
        let Some((page, _)) = self.page.filter(|(m, _)| m.table == model.table) else {
            return Vec::new();
        };
        let hidden = |f: &&FieldSchema| match f.relation {
            Some(Relation::Fk { to, .. } | Relation::O2O { to, .. }) => !state.is_visible(to),
            _ => false,
        };
        page.scalar_fields()
            .filter(hidden)
            .map(|f| f.name)
            .collect()
    }

    /// Add the tables this user may view to the sidebar, under the lister's
    /// heading, which a user without the lister's page has too.
    pub(crate) fn list_in(
        &self,
        groups: &mut Vec<serde_json::Value>,
        state: &AppState,
        active: Option<&str>,
    ) {
        let Some(lister) = finder(state).map(AdminTables::listed_by) else {
            return;
        };
        let heading = heading_of(lister.app_label.unwrap_or_default());
        let seen = self.names.iter().filter(|t| state.is_visible(&t.name));
        let mut entries: Vec<_> = seen
            .map(|t| entry(&t.label, &t.name, active == Some(t.name.as_str())))
            .collect();
        // Cut only for who has the page with the rest.
        if entries.len() > SIDEBAR && state.is_visible(lister.table) {
            let more = format!("{} more: see all tables", entries.len() - SIDEBAR);
            entries.truncate(SIDEBAR);
            entries.push(entry(&more, lister.table, false));
        }
        if entries.is_empty() {
            return;
        }
        let framework = |g: &serde_json::Value| g["framework"] == true;
        let own = groups
            .iter_mut()
            .find(|g| !framework(g) && g["app"] == heading);
        if let Some(models) = own.and_then(|g| g["models"].as_array_mut()) {
            models.extend(entries);
            return;
        }
        let at = groups.iter().position(framework).unwrap_or(groups.len());
        let group = serde_json::json!({
            "app": heading, "framework": false, "fold_start": false, "models": entries,
        });
        groups.insert(at, group);
    }

    #[cfg(feature = "admin-staff")]
    pub(crate) fn codenames(
        &self,
        serves: impl Fn(&str) -> bool,
    ) -> std::collections::BTreeSet<String> {
        let actions = ["add", "change", "delete", "view"];
        let tables = self.names.iter().map(|t| &t.name).filter(|t| serves(t));
        tables
            .flat_map(|t| actions.map(|a| format!("{t}.{a}")))
            .collect()
    }
}

/// The most tables the sidebar lists; the page "Tables" has them all.
const SIDEBAR: usize = 50;

fn entry(label: &str, table: &str, active: bool) -> serde_json::Value {
    serde_json::json!({ "name": label, "label": label, "table": table, "active": active })
}

/// The codenames of the runtime tables on `pool`, for a command.
#[cfg(feature = "admin-staff")]
pub(crate) async fn codenames_on(
    pool: &crate::sql::Pool,
) -> Result<std::collections::BTreeSet<String>, AdminTableError> {
    let Some(tables) = admin_tables() else {
        return Ok(std::collections::BTreeSet::new());
    };
    let names = tables.names(pool).await?.into();
    let found = RuntimeTables {
        names,
        ..RuntimeTables::default()
    };
    Ok(found.codenames(|_| true))
}

/// The add-on's finder, when this admin's database has its tables.
fn finder(state: &AppState) -> Option<&'static dyn AdminTables> {
    admin_tables().filter(|t| state.config.database.holds(t.listed_by()))
}

/// `state` with the runtime table the path names. A user without
/// `{table}.view` gets the 404 of an unknown table, and nothing is read.
pub(crate) async fn find(mut state: AppState, parts: &mut Parts) -> Result<AppState, AdminError> {
    let Some(finder) = finder(&state) else {
        return Ok(state);
    };
    match finder.names(&state.pool).await {
        Ok(names) => state.runtime.names = names.into(),
        // The page itself may need none of them.
        Err(e) => tracing::warn!(target: "rustango::admin", error = ?e, "runtime tables"),
    }
    let Ok(params) = RawPathParams::from_request_parts(parts, &()).await else {
        return Ok(state);
    };
    let Some((_, table)) = params.iter().find(|(name, _)| *name == "table") else {
        return Ok(state);
    };
    if super::helpers::served_entry(table).is_some() || !state.is_visible(table) {
        return Ok(state);
    }
    let found = finder.find(table, &state.pool).await;
    let model = found.map_err(|e| refused(table, e))?;
    let Some(model) = model.filter(|m| m.table == table) else {
        return Ok(state);
    };
    if let Some(served) = parts.extensions.get::<Served>() {
        let _ = served.0.set((model, state.pool.clone()));
    }
    state.runtime.page = Some((model, finder.listed_by()));
    for f in model.scalar_fields() {
        let Some(Relation::Fk { to, .. } | Relation::O2O { to, .. }) = f.relation else {
            continue;
        };
        let known = super::helpers::served_entry(to).is_some() || state.runtime.model(to).is_some();
        if known || !state.is_visible(to) {
            continue;
        }
        // Without its target a link shows the plain key.
        match finder.find(to, &state.pool).await {
            Ok(found) => state.runtime.linked.extend(found),
            Err(e) => {
                tracing::warn!(target: "rustango::admin", error = ?e, table = to, "link target")
            }
        }
    }
    Ok(state)
}

/// `/{table}/__data/{page}`: an add-on's own page about a runtime table's rows.
pub(crate) async fn data_page(
    state: AppState,
    Path((table, page)): Path<(String, String)>,
    mut req: Request,
) -> Result<Response, AdminError> {
    let found = state.runtime.page.map(|(m, _)| m);
    let model = found.filter(|m| m.table == table);
    let (Some(finder), Some(model)) = (finder(&state), model) else {
        return Err(AdminError::TableNotFound { table });
    };
    let pool = state.pool.clone();
    let ctx = AdminViewCtx::admitted(state, model.table, req.extensions());
    req.extensions_mut().insert(ctx);
    Ok(finder.page(model, page, pool, req).await)
}

/// The add-on's buttons above the list of `model`, as links; `query` is the
/// list's own.
pub(crate) fn buttons(
    state: &AppState,
    parts: &Parts,
    model: &'static ModelSchema,
    query: &str,
) -> Vec<serde_json::Value> {
    if state
        .runtime
        .page
        .is_none_or(|(m, _)| m.table != model.table)
    {
        return Vec::new();
    }
    let ctx = AdminViewCtx::admitted(state.clone(), model.table, &parts.extensions);
    let buttons = finder(state).map(|f| f.buttons(model.table, &ctx));
    let link = |b: AdminButton| {
        let query = query.trim_start_matches('&');
        let query = match b.filtered && !query.is_empty() {
            true => format!("?{query}"),
            false => String::new(),
        };
        let path = format!("/{}/__data/{}{query}", model.table, b.page);
        serde_json::json!({ "label": b.label, "url": ctx.url(&path) })
    };
    buttons.into_iter().flatten().map(link).collect()
}

/// The runtime table a request read, for [`Served::check`].
#[derive(Clone, Default)]
pub(crate) struct Served(
    std::sync::Arc<std::sync::OnceLock<(&'static ModelSchema, crate::sql::Pool)>>,
);

impl Served {
    /// `response`, or a 503 when it failed because its table changed under it.
    pub(crate) async fn check(
        self,
        response: axum::response::Response,
    ) -> axum::response::Response {
        use axum::response::IntoResponse as _;
        let failed = response.status().is_server_error();
        let (Some((was, pool)), Some(tables)) = (self.0.get().filter(|_| failed), admin_tables())
        else {
            return response;
        };
        let changed = match tables.find(was.table, pool).await {
            Ok(now) => now.is_none_or(|now| !std::ptr::eq(now, *was)),
            Err(e) => matches!(e, AdminTableError::Changing),
        };
        if !changed {
            return response;
        }
        let table = was.table.to_owned();
        AdminError::TableChanging { table }.into_response()
    }
}

fn refused(table: &str, e: AdminTableError) -> AdminError {
    match e {
        AdminTableError::Shown(message) => AdminError::Conflict {
            message,
            details: serde_json::json!({ "table": table }),
        },
        AdminTableError::Changing => AdminError::TableChanging {
            table: table.to_owned(),
        },
        AdminTableError::Logged(e) => AdminError::Internal(e),
    }
}

/// Every runtime table's name.
pub(crate) fn names(state: &AppState) -> Vec<String> {
    let names = state.runtime.names.iter();
    names.map(|t| t.name.clone()).collect()
}

/// The schema a schema-mode tenant's runtime tables are in: every statement
/// on one names it.
pub(crate) fn tenant_schema(
    source: &StateSource,
    req: &axum::extract::Request,
) -> Option<Arc<str>> {
    let state = match source {
        StateSource::Fixed(state) => state,
        #[cfg(feature = "tenancy")]
        StateSource::PerRequest => &req.extensions().get::<super::urls::RequestState>()?.0,
    };
    #[cfg(not(feature = "tenancy"))]
    let _ = req;
    crate::sql::tenant_schema_of(&state.pool).map(Arc::from)
}
