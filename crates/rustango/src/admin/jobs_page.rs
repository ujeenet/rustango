//! `{admin_prefix}/__jobs`: the background jobs of this admin's database,
//! why one failed, and retry, cancel or delete. Never a secret: a sealed
//! payload stays sealed, a plain one needs its own codename.

use std::collections::HashMap;

use axum::extract::{Path, Query};
use axum::response::{IntoResponse as _, Redirect, Response};
use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use super::errors::AdminError;
use super::frame::{render_in_frame, AdminCrumb, AdminHtml, AdminPage};
use super::notice::{JobNotice, Notice};
use super::urls::AppState;
use crate::http::url_codec::url_encode;
use crate::jobs::admin_ops::{
    self, Cancelled, Cursor, Found, JobDetail, JobsPerm, JobsView, ListQuery, PayloadView, Retried,
    Shape, LIVE,
};
use crate::jobs::JobId;

/// The page's path under the admin prefix, beside `/__audit` and `/__docs`.
pub(crate) const PATH: &str = "/__jobs";

/// The page's routes, mounted with the other admin pages.
pub(crate) fn routes<S>(router: axum::Router<S>) -> axum::Router<S>
where
    S: Clone + Send + Sync + 'static,
    AppState: axum::extract::FromRequestParts<S>,
{
    use axum::routing::{get, post};
    router
        .route(PATH, get(list_view))
        .route(&format!("{PATH}/{{id}}"), get(detail_view))
        .route(&format!("{PATH}/{{id}}/retry"), post(retry_submit))
        .route(&format!("{PATH}/{{id}}/cancel"), post(cancel_submit))
        .route(&format!("{PATH}/{{id}}/delete"), post(delete_submit))
}

/// `perm` allowed, else the 403 that names why.
fn gate(state: &AppState, perm: JobsPerm) -> Result<(), AdminError> {
    if state.jobs_may(perm) {
        return Ok(());
    }
    Err(if perm.writes() && state.config.read_only(LIVE) {
        AdminError::ReadOnly {
            table: LIVE.to_owned(),
        }
    } else {
        AdminError::MissingPermission {
            table: LIVE.to_owned(),
            action: perm.action(),
        }
    })
}

fn not_found(id: &str) -> AdminError {
    AdminError::RowNotFound {
        table: LIVE.to_owned(),
        pk: id.to_owned(),
    }
}

fn base(state: &AppState) -> String {
    format!("{}{PATH}", state.config.admin_prefix)
}

fn job_url(state: &AppState, job: &JobId) -> String {
    job_path(&state.config.admin_prefix, job.as_str())
}

/// The detail page of job `id` under an admin mounted at `prefix`.
pub(crate) fn job_path(prefix: &str, id: &str) -> String {
    format!("{prefix}{PATH}/{}", url_encode(id))
}

fn when(at: Option<DateTime<Utc>>) -> Value {
    at.map_or(Value::Null, |at| {
        json!(at.format("%Y-%m-%d %H:%M:%S UTC").to_string())
    })
}

fn crumbs(state: &AppState) -> Vec<AdminCrumb> {
    vec![AdminCrumb::new("Jobs", base(state))]
}

/// A filter value, or none for an empty one.
fn filter(params: &HashMap<String, String>, key: &str) -> Option<String> {
    params
        .get(key)
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

/// The list URL for `view` with these filters, and the cursor when given.
fn list_url(state: &AppState, q: &ListQuery, view: JobsView, after: Option<Cursor>) -> String {
    let mut url = format!("{}?state={}", base(state), view.slug());
    for (key, value) in [("type", &q.name), ("queue", &q.queue)] {
        if let Some(v) = value {
            url.push_str(&format!("&{key}={}", url_encode(v)));
        }
    }
    if let Some(c) = after {
        url.push_str(&format!("&after={}", c.encode()));
    }
    url
}

fn view_label(view: JobsView) -> &'static str {
    match view {
        JobsView::Waiting => "Waiting",
        JobsView::Running => "Running",
        JobsView::Dead => "Dead",
    }
}

/// `GET /__jobs`: one state at a time, newest dead jobs by default.
pub(crate) async fn list_view(
    Query(params): Query<HashMap<String, String>>,
    state: AppState,
) -> Result<Response, AdminError> {
    gate(&state, JobsPerm::View)?;
    let page = AdminPage::new("Jobs", AdminHtml::default()).with_crumbs(Vec::new());
    let Some(shape) = Shape::read(&state.pool).await? else {
        return Ok(render_in_frame(
            &state,
            "__jobs",
            "jobs_list.html",
            page,
            json!({ "no_tables": true }),
        ));
    };
    let q = ListQuery {
        view: params
            .get("state")
            .and_then(|s| JobsView::from_slug(s))
            .unwrap_or(JobsView::Dead),
        // A bad cursor is the first page.
        after: params.get("after").and_then(|s| Cursor::decode(s)),
        name: filter(&params, "type"),
        queue: filter(&params, "queue"),
    };
    let found = admin_ops::list(&state.pool, &shape, &q, state.count_cap()).await?;
    let tabs: Vec<Value> = found
        .counts
        .iter()
        .map(|(view, total)| {
            json!({
                "label": view_label(*view),
                "url": list_url(&state, &q, *view, None),
                "count": total.label(("job", "jobs")),
                "active": *view == q.view,
            })
        })
        .collect();
    let rows: Vec<Value> = found
        .rows
        .iter()
        .map(|r| {
            json!({
                "url": job_url(&state, &r.job),
                "id": r.job.as_str(),
                "name": r.name,
                "queue": r.queue,
                "attempts": r.attempts,
                "max_attempts": r.max_attempts,
                "out_of_attempts": q.view != JobsView::Dead && r.out_of_attempts(),
                "reclaimed": q.view == JobsView::Waiting && r.attempts > 0 && r.error.is_none(),
                "at": when(Some(r.at)),
                "error": r.error,
            })
        })
        .collect();
    let at_label = match q.view {
        JobsView::Waiting => "Due",
        // `locked_at` moves on every heartbeat, so it is not the start.
        JobsView::Running => "Last seen",
        JobsView::Dead => "Failed",
    };
    Ok(render_in_frame(
        &state,
        "__jobs",
        "jobs_list.html",
        page.with_subtitle("Background jobs in this database.".to_owned()),
        json!({
            "tabs": tabs,
            "rows": rows,
            "state": q.view.slug(),
            "state_label": view_label(q.view),
            "at_label": at_label,
            "filter_type": q.name,
            "filter_queue": q.queue,
            "filtered": q.name.is_some() || q.queue.is_some(),
            "matched": found.matched,
            "window": admin_ops::WINDOW,
            "window_full": found.window_full,
            "first_url": q.after.map(|_| list_url(&state, &q, q.view, None)),
            "next_url": found.next.map(|c| list_url(&state, &q, q.view, Some(c))),
            "clear_url": list_url(&state, &ListQuery { name: None, queue: None, ..q.clone() }, q.view, None),
            "base": base(&state),
        }),
    ))
}

/// The job `id` names in this admin's database, or a 404.
async fn find(state: &AppState, id: &str) -> Result<(admin_ops::Key, JobDetail), AdminError> {
    let key = JobId::parse(id).ok_or_else(|| not_found(id))?;
    let shape = Shape::read(&state.pool)
        .await?
        .ok_or_else(|| not_found(id))?;
    let job = admin_ops::detail(&state.pool, &shape, key)
        .await?
        .ok_or_else(|| not_found(id))?;
    Ok((key, job))
}

/// What this user may do to `job`.
fn may(state: &AppState, job: &JobDetail, cutoff: DateTime<Utc>) -> Value {
    let protected = admin_ops::is_protected(&job.name);
    let manage = state.jobs_may(JobsPerm::Manage);
    let delete = state.jobs_may(JobsPerm::Delete);
    json!({
        "retry": manage && job.found == Found::Dead && job.created_at.is_some(),
        "cancel": manage && job.found == Found::Waiting && !protected,
        "delete": delete && !protected && job.deletable(cutoff),
        "protected": protected,
    })
}

/// `GET /__jobs/{id}`.
pub(crate) async fn detail_view(
    Path(id): Path<String>,
    state: AppState,
) -> Result<Response, AdminError> {
    gate(&state, JobsPerm::View)?;
    let (_, job) = find(&state, &id).await?;
    let payload = match PayloadView::of(&job.payload, state.jobs_may(JobsPerm::ViewPayload)) {
        PayloadView::Sealed { key_id, bytes } => {
            json!({ "sealed": true, "key_id": key_id, "bytes": bytes })
        }
        PayloadView::Hidden { bytes } => json!({ "hidden": true, "bytes": bytes }),
        PayloadView::Plain { json, cut } => json!({ "json": json, "cut": cut }),
    };
    let state_label = match job.found {
        Found::Waiting => "Waiting",
        Found::Running => "Running",
        Found::Dead => "Dead",
    };
    let vars = json!({
        "job": {
            "id": job.job.as_str(),
            "url": job_url(&state, &job.job),
            "state": state_label,
            "dead": job.found == Found::Dead,
            "name": job.name,
            "queue": job.queue,
            "unique_key": job.unique_key,
            "attempts": job.attempts,
            "max_attempts": job.max_attempts,
            "out_of_attempts": job.out_of_attempts(),
            "created_at": when(job.created_at),
            "run_at": when(job.run_at),
            "locked_at": when(job.locked_at),
            "locked_by": job.locked_by,
            "failed_at": when(job.failed_at),
            "error": job.error,
            "queued_by": admin_ops::queued_by(job.context.as_deref()),
        },
        "payload": payload,
        "may": may(&state, &job, admin_ops::lease_cutoff(&state.pool).await?),
    });
    let page = AdminPage::new(format!("Job {}", job.job.as_str()), AdminHtml::default())
        .with_subtitle(job.name.clone())
        .with_crumbs(crumbs(&state));
    Ok(render_in_frame(
        &state,
        "__jobs",
        "jobs_detail.html",
        page,
        vars,
    ))
}

/// The request's tenant, by org id: whose workers a retry wakes.
fn tenant_of(extensions: &axum::http::Extensions) -> Option<i64> {
    #[cfg(feature = "tenancy")]
    if let Some(crate::core::tenant::RequestTenant::Tenant(t)) =
        crate::core::tenant::RequestTenant::get(extensions)
    {
        return Some(t.org_id);
    }
    let _ = extensions;
    None
}

/// After a POST: the list, or the job's page, with a fixed notice.
fn back(url: &str, notice: Notice) -> Response {
    Redirect::to(&notice.on(url)).into_response()
}

fn dead_list(state: &AppState) -> String {
    format!("{}?state=dead", base(state))
}

/// What the audit entry of an action keeps: sizes and a hash of the error,
/// never its text, the payload or the context.
fn audit(
    state: &AppState,
    action: &str,
    job: &JobDetail,
    extra: Value,
) -> crate::orm::audit::PendingEntry {
    let error = job.error.as_deref().unwrap_or("");
    let hash = crate::crypto::internal::sha256_hex(error.as_bytes());
    let mut changes = json!({
        "__action": action,
        "name": job.name,
        "queue": job.queue,
        "attempts": job.attempts,
        "payload_bytes": job.payload.len(),
        "error_bytes": error.len(),
        "error_sha256": hash,
    });
    if let (Some(map), Value::Object(more)) = (changes.as_object_mut(), extra) {
        map.extend(more);
    }
    let _ = state;
    crate::orm::audit::PendingEntry::new(
        LIVE,
        job.job.as_str().to_owned(),
        crate::orm::audit::AuditOp::Action,
        crate::orm::audit::current_source(),
        changes,
    )
}

/// `POST /__jobs/{id}/retry`: a dead job waits again under its own id.
pub(crate) async fn retry_submit(
    Path(id): Path<String>,
    state: AppState,
    extensions: axum::http::Extensions,
) -> Result<Response, AdminError> {
    gate(&state, JobsPerm::Manage)?;
    let (key, job) = find(&state, &id).await?;
    if job.found != Found::Dead {
        return Err(not_found(&id));
    }
    let shape = Shape::read(&state.pool)
        .await?
        .ok_or_else(|| not_found(&id))?;
    let page = job_url(&state, &job.job);
    let answer = match admin_ops::retry(&state.pool, &shape, key).await? {
        Retried::Done { max_attempts, .. } => {
            let entry = audit(
                &state,
                "retry",
                &job,
                json!({ "max_attempts_after": max_attempts }),
            );
            super::audit::emit_best_effort(&state, &entry).await;
            let woke = crate::jobs::local_wake::wake(tenant_of(&extensions));
            back(
                &dead_list(&state),
                if woke {
                    Notice::Job(JobNotice::Retried)
                } else {
                    Notice::Job(JobNotice::RetriedLater)
                },
            )
        }
        Retried::Gone => back(&dead_list(&state), Notice::Job(JobNotice::Gone)),
        Retried::NoEnqueueTime => back(&page, Notice::Job(JobNotice::NoEnqueueTime)),
        Retried::Stranded(_) => back(&page, Notice::Job(JobNotice::NeedsMigrate)),
        Retried::IdAhead => back(&page, Notice::Job(JobNotice::IdAhead)),
        Retried::IdTaken => back(&page, Notice::Job(JobNotice::IdTaken)),
        Retried::UniqueTaken(holder) => back(
            &job_url(&state, &holder),
            Notice::Job(JobNotice::UniqueTaken),
        ),
    };
    Ok(answer)
}

/// `POST /__jobs/{id}/cancel`: drop a waiting job.
pub(crate) async fn cancel_submit(
    Path(id): Path<String>,
    state: AppState,
) -> Result<Response, AdminError> {
    gate(&state, JobsPerm::Manage)?;
    let (key, job) = find(&state, &id).await?;
    let page = job_url(&state, &job.job);
    if admin_ops::is_protected(&job.name) {
        return Ok(back(&page, Notice::Job(JobNotice::Protected)));
    }
    if job.found != Found::Waiting {
        return Ok(back(&page, Notice::Job(JobNotice::Started)));
    }
    let list = format!("{}?state=waiting", base(&state));
    Ok(match admin_ops::cancel(&state.pool, key).await? {
        Cancelled::Done => {
            let entry = audit(&state, "cancel", &job, Value::Null);
            super::audit::emit_best_effort(&state, &entry).await;
            back(&list, Notice::Job(JobNotice::Cancelled))
        }
        Cancelled::Started => back(&page, Notice::Job(JobNotice::Started)),
        Cancelled::Gone => back(&list, Notice::Job(JobNotice::Gone)),
    })
}

/// `POST /__jobs/{id}/delete`: a dead job, or a live one out of attempts.
pub(crate) async fn delete_submit(
    Path(id): Path<String>,
    state: AppState,
) -> Result<Response, AdminError> {
    gate(&state, JobsPerm::Delete)?;
    let (_, job) = find(&state, &id).await?;
    let page = job_url(&state, &job.job);
    if admin_ops::is_protected(&job.name) {
        return Ok(back(&page, Notice::Job(JobNotice::Protected)));
    }
    let cutoff = admin_ops::lease_cutoff(&state.pool).await?;
    if !job.deletable(cutoff) {
        let why = if job.out_of_attempts() {
            JobNotice::StillRunning
        } else {
            JobNotice::HasAttempts
        };
        return Ok(back(&page, Notice::Job(why)));
    }
    let list = format!(
        "{}?state={}",
        base(&state),
        match job.found {
            Found::Dead => "dead",
            Found::Running => "running",
            Found::Waiting => "waiting",
        }
    );
    Ok(if admin_ops::delete(&state.pool, &job, cutoff).await? {
        let entry = audit(&state, "delete", &job, Value::Null);
        super::audit::emit_best_effort(&state, &entry).await;
        back(&list, Notice::Deleted)
    } else {
        back(&list, Notice::Job(JobNotice::Gone))
    })
}
