//! Taking a tenant out of service from the console.
//!
//! Two actions with very different consequences, so the page keeps them
//! visibly apart: deactivating is one click and reversible, purging
//! requires typing the slug and destroys the storage.
//!
//! The typed slug is the same guard `purge-tenant --confirm` uses on the
//! command line. It is not security — an operator who can reach this page
//! can already do the damage — it is a pause between intent and an
//! unrecoverable act.

use axum::body::Body;
use axum::extract::State;
use axum::http::{Response, StatusCode};
use axum::response::{IntoResponse, Redirect};
use axum::Extension;
use serde::Deserialize;

use super::super::auth;
use super::super::decommission::Action;
use super::super::error::TenancyError;
use super::super::provision_store::{self as store, RunKind};
use super::flash::{self, Flash};
use super::{urlencoding_lite, withheld, ConsoleState};

#[derive(Deserialize)]
pub(super) struct PurgeForm {
    /// Must repeat the slug verbatim.
    #[serde(default)]
    confirm: String,
    /// Present for a database-mode tenant, whose purge is a
    /// `DROP DATABASE` rather than a `DROP SCHEMA`.
    #[serde(default)]
    purge_database: Option<String>,
}

/// Soft-delete: `active = false`, nothing destroyed.
pub(super) async fn deactivate(
    State(state): State<ConsoleState>,
    Extension(op): Extension<auth::Operator>,
    crate::http::Path(slug): crate::http::Path<String>,
) -> Response<Body> {
    let Some(pools) = state.pools.clone() else {
        return not_available();
    };
    match pools.decommission(&slug, Action::Deactivate).await {
        Ok(report) => {
            audit(&state, &op, &slug, "tenant_deactivate").await;
            let msg = if report.no_change {
                format!("`{slug}` was already inactive")
            } else {
                format!("deactivated `{slug}` — its data is untouched")
            };
            back_to_orgs(Some(&msg), None)
        }
        Err(e) => {
            let msg = e.user_facing().unwrap_or_else(|| {
                withheld(
                    "operator_console::deactivate",
                    &slug,
                    "Could not deactivate",
                    &e,
                )
            });
            back_to_orgs(None, Some(&msg))
        }
    }
}

/// Hard-delete: drop the storage, remove the row.
pub(super) async fn purge(
    State(state): State<ConsoleState>,
    Extension(op): Extension<auth::Operator>,
    crate::http::Path(slug): crate::http::Path<String>,
    crate::http::Form(form): crate::http::Form<PurgeForm>,
) -> Response<Body> {
    use std::fmt::Write as _;

    let Some(pools) = state.pools.clone() else {
        return not_available();
    };
    if form.confirm != slug {
        return back_to_tenant(
            &slug,
            &format!("Type `{slug}` exactly to confirm. Nothing was destroyed."),
        );
    }

    // With a provisioner the purge is a recorded run, followed live.
    if let Some(provisioner) = state.provisioner.clone() {
        return purge_in_run(
            &state,
            &op,
            provisioner,
            slug,
            form.purge_database.is_some(),
        )
        .await;
    }
    let purge_database = form.purge_database.is_some();
    // Detached: a client that goes away does not stop it halfway.
    let task = {
        let (state, op, slug) = (state.clone(), op.clone(), slug.clone());
        crate::serve_core::spawn_on_main(async move {
            // Before the outcome: a purge that stops half-way has destroyed something too.
            let report = pools.purge_by(&slug, purge_database, &op.username).await;
            audit(&state, &op, &slug, "tenant_purge").await;
            let report = report?;
            let brand =
                super::super::branding::delete_brand_assets(&slug, &state.brand_storage).await;
            Ok((report, brand))
        })
    };
    let purged = task.await.unwrap_or_else(|e| {
        Err(TenancyError::Validation(format!(
            "the purge task stopped: {e}"
        )))
    });
    match purged {
        Ok((report, brand)) => {
            let mut msg = format!("purged `{slug}`");
            if let Err(e) = brand {
                let kept = withheld(
                    "operator_console::purge",
                    &slug,
                    "brand files left in place",
                    &e,
                );
                let _ = write!(msg, " — {kept}");
            }
            if let Some(schema) = &report.schema_dropped {
                let _ = write!(msg, " — dropped schema `{schema}`");
            }
            if report.database_dropped.is_some() {
                msg.push_str(" — dropped its database");
            }
            if report.media_deleted > 0 {
                let _ = write!(msg, " — deleted {} media objects", report.media_deleted);
            }
            // Too many for a flash message; the log keeps every key.
            for (disk, key) in &report.media_left {
                tracing::warn!(target: "rustango::tenancy::decommission", tenant = %slug, disk, key, "media object left in storage");
            }
            for (disk, key) in &report.media_pending {
                tracing::warn!(target: "rustango::tenancy::decommission", tenant = %slug, disk, key, "pending upload may still arrive in storage");
            }
            for note in &report.notes {
                let _ = write!(msg, " — {note}");
            }
            back_to_orgs(Some(&msg), None)
        }
        // Back to the tenant, not the list: it still exists, and the
        // reason usually names something to change.
        Err(e) => {
            let msg = e.user_facing().unwrap_or_else(|| {
                let mut msg = withheld("operator_console::purge", &slug, "Could not purge", &e);
                if let Some(gone) = e.already_gone() {
                    let _ = write!(msg, " — already gone: {gone}; purge again to finish");
                }
                msg
            });
            back_to_tenant(&slug, &msg)
        }
    }
}

/// Open a purge run, start it detached, and send the operator to its
/// page. A refusal shows there, on the `check` step.
async fn purge_in_run(
    state: &ConsoleState,
    op: &auth::Operator,
    provisioner: std::sync::Arc<dyn super::super::provision::TenantProvisioner>,
    slug: String,
    purge_database: bool,
) -> Response<Body> {
    let run = match open_run(state, op, &slug, RunKind::Purge, "tenant_purge").await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    // Its run page follows it, so nothing waits here.
    drop(super::super::decommission::spawn_purge(
        provisioner,
        run,
        slug,
        purge_database,
        state.brand_storage.clone(),
    ));
    Redirect::to(&format!("/orgs/provision/{run}")).into_response()
}

/// Open a run of `kind` for `slug` and audit it as `verb`, with the run id.
pub(super) async fn open_run(
    state: &ConsoleState,
    op: &auth::Operator,
    slug: &str,
    kind: RunKind,
    verb: &str,
) -> Result<i64, Response<Body>> {
    use crate::core::Column as _;
    let org = match crate::core::tenant::Org::objects()
        .where_(crate::core::tenant::Org::slug.eq(slug.to_owned()))
        .first(&state.registry)
        .await
    {
        Ok(Some(org)) => org,
        Ok(None) => return Err(back_to_orgs(None, Some(&format!("no tenant `{slug}`")))),
        Err(e) => return Err(super::registry_fault("could not read the tenant", &e)),
    };
    let run = match store::open_operation_run(&state.registry, kind, &org, Some(&op.username)).await
    {
        Ok(run) => run,
        // Another operation is running for the tenant: say so.
        Err(TenancyError::Validation(why)) => return Err(back_to_orgs(None, Some(&why))),
        Err(e) => return Err(super::registry_fault("could not open a run", &e)),
    };
    let run_id = run.id.require().map_err(super::unsaved_response)?;
    let mut extra = serde_json::Map::new();
    extra.insert("run_id".into(), serde_json::json!(run_id));
    super::emit_op_audit(&state.registry, slug, op, verb, extra).await;
    Ok(run_id)
}

fn not_available() -> Response<Body> {
    (
        StatusCode::NOT_FOUND,
        "this console is read-only".to_owned(),
    )
        .into_response()
}

fn back_to_orgs(notice: Option<&str>, error: Option<&str>) -> Response<Body> {
    match (notice, error) {
        (Some(n), _) => flash::redirect("/orgs", Flash::Notice(n)),
        (_, Some(e)) => flash::redirect("/orgs", Flash::Error(e)),
        _ => Redirect::to("/orgs").into_response(),
    }
}

fn back_to_tenant(slug: &str, error: &str) -> Response<Body> {
    flash::redirect(
        &format!("/orgs/{}/edit", urlencoding_lite(slug)),
        Flash::Error(error),
    )
}

async fn audit(state: &ConsoleState, op: &auth::Operator, slug: &str, verb: &str) {
    super::emit_op_audit(&state.registry, slug, op, verb, serde_json::Map::new()).await;
}
