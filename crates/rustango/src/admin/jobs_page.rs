//! `{admin_prefix}/__jobs`: the background jobs of this admin's database,
//! why one failed, and retry, cancel or delete. Never a secret: a sealed
//! payload stays sealed, a plain one needs its own codename.

use std::collections::HashMap;

use axum::extract::{Path, Query};
use axum::response::{IntoResponse as _, Redirect, Response};
use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use super::errors::AdminError;
use super::frame::{duration_words, render_in_frame, AdminCrumb, AdminHtml, AdminPage};
use super::notice::{JobNotice, Notice};
use super::urls::AppState;
use crate::http::url_codec::url_encode;
use crate::jobs::admin_ops::{
    self, Cancelled, Cursor, Found, HistorySummary, JobDetail, JobsPerm, JobsView, ListQuery,
    PayloadView, Retried, Shape, LIVE,
};
use crate::jobs::{JobId, JobRun, RunOutcome, RunSummary};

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

/// The most tries a page shows: none for a job that may try for ever, such as
/// a schedule's clock.
fn shown_limit(max: Option<i32>) -> Option<i32> {
    max.filter(|&n| n != i32::MAX)
}

fn when(at: Option<DateTime<Utc>>) -> Value {
    at.map_or(Value::Null, |at| {
        json!(at.format("%Y-%m-%d %H:%M:%S UTC").to_string())
    })
}

fn crumbs(state: &AppState) -> Vec<AdminCrumb> {
    vec![AdminCrumb::new("Jobs", base(state))]
}

/// Characters of a run's error the history shows.
const RUN_ERROR_CHARS: usize = 200;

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
    if let Some(outcome) = q.outcome.filter(|_| view == JobsView::History) {
        url.push_str(&format!("&result={}", outcome.as_str()));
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
        JobsView::History => "History",
    }
}

/// How a run went: its word and its badge.
fn result(outcome: RunOutcome) -> (&'static str, &'static str) {
    match outcome {
        RunOutcome::Ok => ("OK", "b-success"),
        // True before the next try and after it.
        RunOutcome::Retry => ("Failed, tries left", "b-warning"),
        RunOutcome::Failed => ("Failed", "b-error"),
        RunOutcome::Lost => ("Lost", "b-neutral"),
    }
}

/// A run as the history and the job's page show it.
fn run_json(state: &AppState, run: &JobRun, error_chars: usize) -> Value {
    let (label, badge) = result(run.outcome);
    let error = run
        .error
        .as_ref()
        .map(|e| match e.char_indices().nth(error_chars) {
            Some((end, _)) => format!("{}…", &e[..end]),
            None => e.clone(),
        });
    json!({
        "url": job_url(state, &run.job),
        "job": run.job.as_str(),
        "name": run.name,
        "result": label,
        "badge": badge,
        "attempt": run.attempt,
        "started": when(Some(run.started_at)),
        "finished": when(Some(run.finished_at)),
        "took": duration_words(run.duration),
        "waited": run.waited().map(duration_words),
        "worker": run.worker,
        "error": error,
    })
}

fn summary_json(summary: &HistorySummary) -> Value {
    let now = Utc::now();
    let of_type = |t: &RunSummary| {
        json!({
            "name": t.name,
            "ok": t.ok,
            "failed": t.failed,
            "average": duration_words(t.average),
            "longest": duration_words(t.longest),
            "last": when(Some(t.last_run)),
        })
    };
    json!({
        "types": summary.types.iter().map(of_type).collect::<Vec<_>>(),
        "runs": admin_ops::SUMMARY_RUNS,
        // How long the first waiting job is overdue; none due is fine.
        "waiting": summary.oldest_due.filter(|due| *due <= now)
            .and_then(|due| (now - due).to_std().ok())
            .map(duration_words),
    })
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
    let view = params
        .get("state")
        .and_then(|s| JobsView::from_slug(s))
        .filter(|v| shape.runs || *v != JobsView::History)
        .unwrap_or(JobsView::Dead);
    let q = ListQuery {
        view,
        // A bad cursor is the first page.
        after: params.get("after").and_then(|s| Cursor::decode(s)),
        name: filter(&params, "type"),
        queue: filter(&params, "queue"),
        outcome: params
            .get("result")
            .and_then(|r| RunOutcome::from_name(r))
            .filter(|_| view == JobsView::History),
    };
    let found = admin_ops::list(&state.pool, &shape, &q, state.count_cap()).await?;
    let tabs: Vec<Value> = found
        .counts
        .iter()
        .map(|(view, total)| {
            json!({
                "label": view_label(*view),
                "url": list_url(&state, &q, *view, None),
                "count": total.label(if *view == JobsView::History { ("run", "runs") } else { ("job", "jobs") }),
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
                "max_attempts": shown_limit(r.max_attempts),
                "out_of_attempts": q.view != JobsView::Dead && r.out_of_attempts(),
                "reclaimed": q.view == JobsView::Waiting && r.attempts > 0 && r.error.is_none(),
                "at": when(Some(r.at)),
                "started": when(r.started_at),
                "error": r.error,
            })
        })
        .collect();
    let at_label = match q.view {
        JobsView::Waiting => "Due",
        // `locked_at` moves on every heartbeat, so it is not the start.
        JobsView::Running => "Last seen",
        JobsView::Dead => "Failed",
        JobsView::History => "Finished",
    };
    let runs: Vec<Value> = found
        .runs
        .iter()
        .map(|run| run_json(&state, run, RUN_ERROR_CHARS))
        .collect();
    let results: Vec<Value> = RunOutcome::ALL
        .iter()
        .map(|o| json!({ "value": o.as_str(), "label": result(*o).0, "on": q.outcome == Some(*o) }))
        .collect();
    Ok(render_in_frame(
        &state,
        "__jobs",
        "jobs_list.html",
        page.with_subtitle("Background jobs in this database.".to_owned()),
        json!({
            "tabs": tabs,
            "rows": rows,
            // Only a run the history records has a start.
            "started": found.rows.iter().any(|r| r.started_at.is_some()),
            "runs": runs,
            "run_types": true,
            "summary": found.summary.as_ref().map(summary_json),
            "results": results,
            "state": q.view.slug(),
            "state_label": view_label(q.view),
            "at_label": at_label,
            "filter_type": q.name,
            "filter_queue": q.queue,
            "filtered": q.filtered(),
            "matched": found.matched,
            "window": admin_ops::WINDOW,
            "window_full": found.window_full,
            "first_url": q.after.map(|_| list_url(&state, &q, q.view, None)),
            "next_url": found.next.map(|c| list_url(&state, &q, q.view, Some(c))),
            "clear_url": list_url(&state, &ListQuery { name: None, queue: None, outcome: None, ..q.clone() }, q.view, None),
            "base": base(&state),
        }),
    ))
}

/// What an id leads to in this admin's database.
struct Lookup {
    key: admin_ops::Key,
    shape: Shape,
    /// `None`: finished, cancelled, deleted or never there.
    job: Option<JobDetail>,
}

/// Look `id` up; a 404 for a text no job has as its id.
async fn look_up(state: &AppState, id: &str) -> Result<Lookup, AdminError> {
    let key = JobId::parse(id).ok_or_else(|| not_found(id))?;
    let shape = Shape::read(&state.pool)
        .await?
        .ok_or_else(|| not_found(id))?;
    let job = admin_ops::detail(&state.pool, &shape, key).await?;
    Ok(Lookup { key, shape, job })
}

/// The job `id` names, for an action on it, or a 404.
async fn find(
    state: &AppState,
    id: &str,
) -> Result<(admin_ops::Key, Shape, JobDetail), AdminError> {
    let Lookup { key, shape, job } = look_up(state, id).await?;
    Ok((key, shape, job.ok_or_else(|| not_found(id))?))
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
    extensions: axum::http::Extensions,
) -> Result<Response, AdminError> {
    gate(&state, JobsPerm::View)?;
    let tenant = tenant_of(&extensions).map(|t| t.1);
    let Lookup { key, shape, job } = look_up(&state, &id).await?;
    let (runs, more_runs) = admin_ops::runs_of(&state.pool, &shape, key).await?;
    let runs_json: Vec<Value> = runs
        .iter()
        .map(|run| run_json(&state, run, usize::MAX))
        .collect();
    let Some(job) = job else {
        let newest = runs.first().ok_or_else(|| not_found(&id))?;
        return Ok(gone_view(&state, newest, runs_json, more_runs));
    };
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
            "max_attempts": shown_limit(job.max_attempts),
            "out_of_attempts": job.out_of_attempts(),
            "created_at": when(job.created_at),
            "run_at": when(job.run_at),
            "locked_at": when(job.locked_at),
            "started_at": when(job.started_at),
            "locked_by": job.locked_by,
            "failed_at": when(job.failed_at),
            "error": job.error,
            "queued_by": crate::jobs::pg::source_of(job.context.as_deref(), tenant.as_deref()),
        },
        "runs": runs_json,
        "more_runs": more_runs,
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

/// The page of a job that is gone but has runs in the history: what it did,
/// without a payload or buttons.
fn gone_view(state: &AppState, newest: &JobRun, runs: Vec<Value>, more_runs: bool) -> Response {
    let finished = newest.outcome == RunOutcome::Ok;
    let id = newest.job.as_str();
    let created_at = JobId::parse(id).and_then(|key| key.1);
    let vars = json!({
        "job": {
            "id": id,
            "gone": true,
            "finished": finished,
            // A cancelled or deleted job leaves the runs it had.
            "state": if finished { "Finished" } else { "Gone" },
            "name": newest.name,
            "queue": newest.queue,
            "attempts": newest.attempt,
            "created_at": when(created_at),
            "queued_by": newest.source,
        },
        "runs": runs,
        "more_runs": more_runs,
        "may": {},
    });
    let page = AdminPage::new(format!("Job {id}"), AdminHtml::default())
        .with_subtitle(newest.name.clone())
        .with_crumbs(crumbs(state));
    render_in_frame(state, "__jobs", "jobs_detail.html", page, vars)
}

/// The request's tenant, by org id and slug: whose workers a retry wakes,
/// and whose users a job's page names.
fn tenant_of(extensions: &axum::http::Extensions) -> Option<(i64, String)> {
    #[cfg(feature = "tenancy")]
    if let Some(crate::core::tenant::RequestTenant::Tenant(t)) =
        crate::core::tenant::RequestTenant::get(extensions)
    {
        return Some((t.org_id, t.slug.clone()));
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
    let (key, shape, job) = find(&state, &id).await?;
    if job.found != Found::Dead {
        return Err(not_found(&id));
    }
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
            let woke = crate::jobs::local_wake::wake(tenant_of(&extensions).map(|t| t.0));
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
    let (key, _, job) = find(&state, &id).await?;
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
    let (key, shape, job) = find(&state, &id).await?;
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
    let deleted = admin_ops::delete(&state.pool, &shape, key, &job, cutoff).await?;
    Ok(if deleted {
        let entry = audit(&state, "delete", &job, Value::Null);
        super::audit::emit_best_effort(&state, &entry).await;
        back(&list, Notice::Deleted)
    } else {
        back(&list, Notice::Job(JobNotice::Gone))
    })
}
