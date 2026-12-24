//! One small page in the admin: it asks, then queues the job of a row.

use axum::body::Body;
use axum::extract::{FromRequestParts as _, Path};
use axum::http::{Method, Request, StatusCode};
use axum::response::{IntoResponse as _, Redirect, Response};
use rustango::admin::{AdminCrumb, AdminHtml, AdminPage, AdminViewCtx};
use rustango::jobs::{Dispatch, Job, JobSink as _, TenantJobs};
use rustango::prelude::*;
use rustango::sql::Pool;

use crate::jobs::{key, BuildSummary, ImportCsv};
use crate::models::{CsvImport, Status};

/// What the page starts: a row of one model, and its job.
struct Start {
    table: &'static str,
    list: &'static str,
    title: &'static str,
    question: &'static str,
}

const IMPORT: Start = Start {
    table: "wh_import",
    list: "CSV imports",
    title: "Start import",
    question: "A job reads the lines into the table. You can leave this page while it works.",
};
const SUMMARY: Start = Start {
    table: "wh_summary",
    list: "Summaries",
    title: "Build summary",
    question: "A job counts the rows again and replaces the lines of this summary.",
};

rustango::register_admin_view!(
    "wh_import",
    "{id}/start",
    Method::GET,
    "Start import",
    |_pool: Pool, req| ask(IMPORT, req),
    perm = "run"
);
rustango::register_admin_view!(
    "wh_import",
    "{id}/start",
    Method::POST,
    "",
    start_import,
    perm = "run"
);
rustango::register_admin_view!(
    "wh_summary",
    "{id}/start",
    Method::GET,
    "Build summary",
    |_pool: Pool, req| ask(SUMMARY, req),
    perm = "run"
);
rustango::register_admin_view!(
    "wh_summary",
    "{id}/start",
    Method::POST,
    "",
    start_summary,
    perm = "run"
);

async fn ask(start: Start, req: Request<Body>) -> Response {
    let Some(ctx) = AdminViewCtx::from_extensions(req.extensions()) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let Some(id) = id_of(req).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let row = ctx.url(&format!("/{}/{id}", start.table));
    let body = AdminHtml::trusted("<form method=\"post\">")
        .push(ctx.csrf_input())
        .push(AdminHtml::trusted("<p>"))
        .push(AdminHtml::text(start.question))
        .push(AdminHtml::trusted(
            "</p><p class=\"action-row\"><button type=\"submit\" class=\"btn btn-primary\">",
        ))
        .push(AdminHtml::text(start.title))
        .push(AdminHtml::trusted(
            "</button><a class=\"btn btn-secondary\" href=\"",
        ))
        .push(AdminHtml::text(&row))
        .push(AdminHtml::trusted("\">Cancel</a></p></form>"));
    ctx.render(AdminPage::new(start.title, body).with_crumbs(crumbs(&ctx, &start, id)))
}

async fn start_import(pool: Pool, req: Request<Body>) -> Response {
    let Some((ctx, jobs, id)) = admitted(req).await else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let waiting = CsvImport::objects()
        .where_(CsvImport::id.eq(id))
        .where_(CsvImport::status.is_in([Status::New, Status::Failed]))
        .update()
        .set("status", Status::Waiting.as_str())
        .execute(&pool)
        .await;
    match waiting {
        // Its lines are in the table, or on their way.
        Ok(0) => refused(
            &ctx,
            &IMPORT,
            id,
            "This import has already started, or it is gone.",
        ),
        Ok(_) => queue(&ctx, &jobs, &IMPORT, id, &ImportCsv { import: id }).await,
        Err(e) => failed(&ctx, &IMPORT, id, &e),
    }
}

async fn start_summary(_pool: Pool, req: Request<Body>) -> Response {
    let Some((ctx, jobs, id)) = admitted(req).await else {
        return StatusCode::FORBIDDEN.into_response();
    };
    queue(&ctx, &jobs, &SUMMARY, id, &BuildSummary { summary: id }).await
}

async fn admitted(req: Request<Body>) -> Option<(AdminViewCtx, TenantJobs, i64)> {
    let ctx = AdminViewCtx::from_extensions(req.extensions())?;
    let jobs = req.extensions().get::<TenantJobs>()?.clone();
    Some((ctx, jobs, id_of(req).await?))
}

async fn id_of(req: Request<Body>) -> Option<i64> {
    let (mut parts, _) = req.into_parts();
    let id = Path::<i64>::from_request_parts(&mut parts, &())
        .await
        .ok()?;
    Some(id.0)
}

async fn queue<J: Job>(
    ctx: &AdminViewCtx,
    jobs: &TenantJobs,
    start: &Start,
    id: i64,
    job: &J,
) -> Response {
    let once = match key(start.table, id) {
        Ok(key) => Dispatch::now().unique(key),
        Err(e) => return failed(ctx, start, id, &e),
    };
    match jobs.on(ctx).enqueue(job, once).await {
        Ok(_) => {
            let row = ctx.url(&format!("/{}/{id}?_notice=action", start.table));
            Redirect::to(&row).into_response()
        }
        Err(e) => failed(ctx, start, id, &e),
    }
}

fn failed(ctx: &AdminViewCtx, start: &Start, id: i64, e: &dyn std::error::Error) -> Response {
    tracing::error!(table = start.table, id, error = %e, "the job was not queued");
    let why = "The job was not queued. The log has the reason.";
    page(ctx, start, id, why, StatusCode::INTERNAL_SERVER_ERROR)
}

fn refused(ctx: &AdminViewCtx, start: &Start, id: i64, why: &str) -> Response {
    page(ctx, start, id, why, StatusCode::CONFLICT)
}

fn page(ctx: &AdminViewCtx, start: &Start, id: i64, why: &str, status: StatusCode) -> Response {
    let body = AdminHtml::trusted("<div class=\"alert alert-error\" role=\"alert\"><p>")
        .push(AdminHtml::text(why))
        .push(AdminHtml::trusted("</p></div>"));
    let page = AdminPage::new(start.title, body).with_crumbs(crumbs(ctx, start, id));
    ctx.render(page.with_status(status))
}

fn crumbs(ctx: &AdminViewCtx, start: &Start, id: i64) -> Vec<AdminCrumb> {
    let list = ctx.url(&format!("/{}", start.table));
    let row = format!("{list}/{id}");
    vec![
        AdminCrumb::new(start.list, list),
        AdminCrumb::new(format!("#{id}"), row),
    ]
}
