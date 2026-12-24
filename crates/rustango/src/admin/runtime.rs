//! Tables an add-on finds at run time ([`crate::__dynmodels::AdminTables`]),
//! for the pages of one request. Without an add-on nothing here runs.

use std::sync::Arc;

use axum::extract::{FromRequestParts as _, RawPathParams};
use axum::http::request::Parts;

use super::errors::AdminError;
use super::urls::{AppState, StateSource};
use crate::__dynmodels::{admin_tables, AdminTableError, AdminTables};
use crate::core::ModelSchema;

/// What the add-on found for one request; empty for a registered table.
#[derive(Clone, Default)]
pub(crate) struct RuntimeTables {
    /// The table the request names, and the model that lists it.
    page: Option<(&'static ModelSchema, &'static ModelSchema)>,
    /// Every table's name, on the pages that grant codenames to staff.
    #[cfg(feature = "admin-staff")]
    names: Arc<[String]>,
}

impl RuntimeTables {
    pub(crate) fn model(&self, table: &str) -> Option<&'static ModelSchema> {
        self.page.map(|(m, _)| m).filter(|m| m.table == table)
    }

    /// The sidebar entry a page marks: a runtime table's is its lister's.
    pub(crate) fn sidebar_table<'a>(&self, active: Option<&'a str>) -> Option<&'a str> {
        match self.page {
            Some((model, lister)) if active == Some(model.table) => Some(lister.table),
            _ => active,
        }
    }

    #[cfg(feature = "admin-staff")]
    pub(crate) fn codenames(
        &self,
        serves: impl Fn(&str) -> bool,
    ) -> std::collections::BTreeSet<String> {
        let actions = ["add", "change", "delete", "view"];
        let tables = self.names.iter().filter(|t| serves(t));
        tables
            .flat_map(|t| actions.map(|a| format!("{t}.{a}")))
            .collect()
    }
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
    let Ok(params) = RawPathParams::from_request_parts(parts, &()).await else {
        return Ok(state);
    };
    let Some((_, table)) = params.iter().find(|(name, _)| *name == "table") else {
        return Ok(state);
    };
    if super::helpers::served_entry(table).is_some() {
        #[cfg(feature = "admin-staff")]
        if crate::auth::grants::is_grant_table(table)
            == Some(crate::auth::grants::HolderKind::AdminUser)
        {
            state.runtime.names = names(&state).await?.into();
        }
    } else if state.is_visible(table) {
        let found = finder.find(table, &state.pool).await;
        let model = found.map_err(|e| refused(table, e))?;
        state.runtime.page = model
            .filter(|m| m.table == table)
            .map(|m| (m, finder.listed_by()));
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
pub(crate) async fn names(state: &AppState) -> Result<Vec<String>, AdminError> {
    match finder(state) {
        Some(f) => {
            let names = f.names(&state.pool).await;
            names.map_err(|e| refused(f.listed_by().table, e))
        }
        None => Ok(Vec::new()),
    }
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
