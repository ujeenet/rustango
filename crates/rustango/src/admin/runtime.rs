//! Tables an add-on finds at run time ([`crate::__dynmodels::AdminTables`]),
//! for the pages of one request. Without an add-on nothing here runs.

use std::sync::Arc;

use axum::extract::{FromRequestParts as _, RawPathParams};
use axum::http::request::Parts;

use super::errors::AdminError;
use super::urls::{AppState, StateSource};
use crate::__dynmodels::{admin_tables, AdminTableError, AdminTableName, AdminTables};
use crate::core::{ModelSchema, Relation};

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

    /// Add the tables this user may view to the sidebar, under the lister's
    /// heading, which a user without the lister's page has too.
    pub(crate) fn list_in(
        &self,
        groups: &mut Vec<serde_json::Value>,
        state: &AppState,
        active: Option<&str>,
    ) {
        let Some(heading) = admin_tables().map(AdminTables::heading) else {
            return;
        };
        let seen = self.names.iter().filter(|t| state.is_visible(&t.name));
        let entries: Vec<_> = seen
            .take(SIDEBAR)
            .map(|t| {
                serde_json::json!({
                    "name": t.label,
                    "label": t.label,
                    "table": t.name,
                    "active": active == Some(t.name.as_str()),
                })
            })
            .collect();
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

/// The heading of the group `models` is in, when it holds the tables' lister.
pub(crate) fn heading(models: &[&'static crate::core::ModelEntry]) -> Option<&'static str> {
    let tables = admin_tables()?;
    let lister = tables.listed_by().table;
    let here = models.iter().any(|e| e.schema.table == lister);
    here.then(|| tables.heading())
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

fn refused(table: &str, e: AdminTableError) -> AdminError {
    match e {
        AdminTableError::Shown(message) => AdminError::Conflict {
            message,
            details: serde_json::json!({ "table": table }),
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
