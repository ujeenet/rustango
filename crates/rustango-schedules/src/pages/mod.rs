//! The schedule pages inside the admin. The generic pages are closed for the
//! table, so these routes are the only way to it, each behind its codename.

mod form;
mod show;

use std::sync::{Arc, Mutex, PoisonError};

use axum::body::Body;
use axum::extract::{FromRequest as _, FromRequestParts as _, Path};
use axum::http::request::Parts;
use axum::http::{Method, Request, StatusCode};
use axum::response::{IntoResponse as _, Redirect, Response};
use chrono::Utc;
use rustango::admin::{AdminCrumb, AdminHtml, AdminPage, AdminViewCtx};
use rustango::core::{Column as _, Model as _};
use rustango::jobs::DatabaseJobQueue;
use rustango::sql::{Pool, RetryError as _};
use serde_json::{json, Value};

use crate::{Error, Home, ScheduleRow, Schedules};
use form::{Form, Posted};

const TABLE: &str = ScheduleRow::SCHEMA.table;

/// What `install` and `install_tenant` were called with: the code's
/// declarations, the same for every tenant, never a tenant's data. The app's
/// come with a way to its queue, for one wrapped in a type this crate cannot name.
static INSTALLED: Mutex<Installed> = Mutex::new(Installed {
    apps: Vec::new(),
    #[cfg(feature = "tenancy")]
    tenants: None,
});

struct Installed {
    /// One for each database, by its [`Pool::scope_key`].
    apps: Vec<(u64, Schedules, Home)>,
    #[cfg(feature = "tenancy")]
    tenants: Option<Schedules>,
}

impl Installed {
    fn put(&mut self, schedules: &Schedules, home: Home) {
        let database = home.pool().scope_key();
        self.apps.retain(|app| app.0 != database);
        self.apps.push((database, schedules.clone(), home));
    }

    /// Those of the database `pool` leads to, never another one's.
    fn on(&self, pool: &Pool) -> Option<(Schedules, Home)> {
        let database = pool.scope_key();
        let (_, schedules, home) = self.apps.iter().find(|app| app.0 == database)?;
        Some((schedules.clone(), home.clone()))
    }
}

/// Show `schedules` on the pages of the app's admin on the database of `home`.
pub(crate) fn offer_app(schedules: &Schedules, home: Home) {
    let mut slot = INSTALLED.lock().unwrap_or_else(PoisonError::into_inner);
    slot.put(schedules, home);
}

/// Show `schedules` on every tenant's pages.
#[cfg(feature = "tenancy")]
pub(crate) fn offer_tenants(schedules: &Schedules) {
    let mut slot = INSTALLED.lock().unwrap_or_else(PoisonError::into_inner);
    slot.tenants = Some(schedules.clone());
}

rustango::inventory::submit! {
    rustango::admin::AdminAppHeading::new("sched", "Schedules")
}

macro_rules! routes {
    ($($method:ident $suffix:literal $perm:literal $label:literal => $handler:path;)*) => {$(
        rustango::register_admin_view!(
            "sched_schedule", $suffix, Method::$method, $label,
            |pool: Pool, req: Request<Body>| async move {
                match Page::open(&pool, req).await {
                    Ok(page) => $handler(page).await.unwrap_or_else(|refused| refused),
                    Err(refused) => refused,
                }
            },
            perm = $perm
        );
    )*};
}

routes! {
    GET "" "view" "Schedules" => list;
    GET "new" "add" "New schedule" => new_form;
    POST "new" "add" "" => create;
    GET "{id}" "view" "" => detail;
    // Two codenames open the form, so its handlers ask for them.
    GET "{id}/edit" "view" "" => edit_form;
    POST "{id}/edit" "view" "" => update;
    POST "{id}/enable" "change" "" => enable;
    POST "{id}/disable" "change" "" => disable;
    POST "{id}/run" "run" "" => run;
    POST "{id}/reset" "change" "" => reset;
    POST "{id}/delete" "delete" "" => delete;
}

/// What this user may do here; nothing that writes in a read-only admin.
#[derive(Clone, Copy)]
#[allow(clippy::struct_excessive_bools)] // One per codename.
struct Rights {
    add: bool,
    change: bool,
    edit_task: bool,
    run: bool,
    delete: bool,
    view_payload: bool,
    view_audit: bool,
    /// The Jobs page's right: it opens the error texts too.
    view_jobs: bool,
}

impl Rights {
    fn of(ctx: &AdminViewCtx) -> Self {
        let write = !ctx.read_only(TABLE);
        let holds = |codename| ctx.holds(TABLE, codename);
        Self {
            // A new schedule is a new way to run a job.
            add: write && holds("add") && holds("edit_task"),
            change: write && holds("change"),
            edit_task: write && holds("edit_task"),
            run: write && holds("run"),
            delete: write && holds("delete"),
            view_payload: holds("view_payload"),
            view_audit: ctx.reads_audit(),
            view_jobs: ctx.may_view_jobs(),
        }
    }

    /// Why a job failed: the Jobs page's to show.
    fn job_error(self, why: Option<&String>) -> Option<&String> {
        why.filter(|_| self.view_jobs)
    }

    /// Why nothing started: it can quote the payload too.
    fn start_error(self, why: Option<&String>) -> Option<&String> {
        self.job_error(why).filter(|_| self.view_payload)
    }

    fn json(self) -> Value {
        json!({
            "add": self.add, "change": self.change, "edit_task": self.edit_task,
            "run": self.run, "delete": self.delete, "view_payload": self.view_payload,
            "view_audit": self.view_audit,
            "edit": self.change || self.edit_task, "reset": self.change && self.edit_task,
        })
    }
}

/// One admitted request, with the schedules and the database it is about.
struct Page {
    ctx: AdminViewCtx,
    may: Rights,
    schedules: Schedules,
    home: Home,
    parts: Parts,
    /// Empty for a GET.
    posted: Posted,
}

/// A refusal is a finished page.
type Answer = Result<Response, Response>;

impl Page {
    async fn open(pool: &Pool, req: Request<Body>) -> Result<Self, Response> {
        let Some(ctx) = AdminViewCtx::from_extensions(req.extensions()) else {
            return Err(StatusCode::FORBIDDEN.into_response());
        };
        let Some((schedules, home)) = installed(&ctx, pool, &req) else {
            let why =
                "This server runs no schedules for this database. Install them where the app \
                 sets up its jobs: `Schedules::install`, or `install_tenant` with tenants.";
            return Err(alert(&ctx, StatusCode::SERVICE_UNAVAILABLE, why));
        };
        let may = Rights::of(&ctx);
        let (parts, body) = req.into_parts();
        let posted = if parts.method == Method::POST {
            let req = Request::from_parts(parts.clone(), body);
            match axum::Form::from_request(req, &()).await {
                Ok(axum::Form(pairs)) => Posted::new(pairs),
                Err(e) => return Err(alert(&ctx, e.status(), "The form could not be read.")),
            }
        } else {
            Posted::new(Vec::new())
        };
        Ok(Self {
            ctx,
            may,
            schedules,
            home,
            parts,
            posted,
        })
    }

    fn alert(&self, status: StatusCode, why: &str) -> Response {
        alert(&self.ctx, status, why)
    }

    /// 403 naming the codename the user lacks.
    fn need(&self, held: bool, codename: &str) -> Result<(), Response> {
        if held {
            return Ok(());
        }
        let why = format!("You need the permission `{TABLE}.{codename}` for this.");
        Err(self.alert(StatusCode::FORBIDDEN, &why))
    }

    /// `e` as a page. A payload's error can quote it, so only `quote` shows that.
    fn refused(&self, e: &Error, quote: bool) -> Response {
        let (status, why) = explain(e, quote);
        self.alert(status, &why)
    }

    /// The schedule the URL names.
    async fn row(&mut self) -> Result<ScheduleRow, Response> {
        let id = Path::<i64>::from_request_parts(&mut self.parts, &()).await;
        let gone = || self.refused(&Error::NotFound, false);
        let Path(id) = id.map_err(|_| gone())?;
        let found = ScheduleRow::objects()
            .where_(ScheduleRow::id.eq(id))
            .first(self.home.pool())
            .await;
        match found {
            Ok(row) => row.ok_or_else(gone),
            Err(e) => Err(self.refused(&Error::Store(e), false)),
        }
    }

    /// Queue the clock again if its job is gone, such as after a purge.
    async fn repair(&self) -> Result<(), Response> {
        let repaired = self.schedules.repair(&self.home, Utc::now()).await;
        repaired.map_err(|e| self.refused(&e, false))
    }

    fn url(&self, path: &str) -> String {
        self.ctx.url(&format!("/{TABLE}{path}"))
    }

    /// The schedule's page with a toast, after a write. 303, so a reload
    /// does not post again.
    fn back_to(&self, id: i64, notice: &str) -> Response {
        Redirect::to(&self.url(&format!("/{id}?_notice={notice}"))).into_response()
    }

    fn render(&self, template: &str, title: &str, mut values: Value, status: StatusCode) -> Answer {
        values["base"] = json!(self.url(""));
        values["csrf"] = json!(self.ctx.csrf_input().as_str());
        values["nonce"] = json!(self.ctx.csp_nonce());
        values["may"] = self.may.json();
        let body = show::template(template, &values).map_err(|e| {
            tracing::error!(target: "rustango::schedules", error = %e, "schedule page");
            self.alert(
                StatusCode::INTERNAL_SERVER_ERROR,
                "The page could not be drawn.",
            )
        })?;
        // The template escapes every value.
        let mut page = AdminPage::new(title, AdminHtml::trusted(body)).with_status(status);
        if template != "list.html" {
            page = page.with_crumbs(vec![AdminCrumb::new("Schedules", self.url(""))]);
        }
        Ok(self.ctx.render(page))
    }
}

/// The schedules and database of this admin: a tenant admin's are its
/// tenant's, and never the app's own.
///
/// The app's own queue comes first: it wakes a worker at once and refuses a job
/// without a handler. Wrapped in another type it is not found, and what
/// `install` kept for the admin's database stands in.
#[cfg_attr(not(feature = "tenancy"), allow(unused_variables))]
fn installed(ctx: &AdminViewCtx, pool: &Pool, req: &Request<Body>) -> Option<(Schedules, Home)> {
    let slot = INSTALLED.lock().unwrap_or_else(PoisonError::into_inner);
    #[cfg(feature = "tenancy")]
    if ctx.is_tenant_admin() {
        let jobs = req.extensions().get::<rustango::jobs::TenantJobs>()?;
        let queue = jobs.on(ctx);
        queue.tenant()?;
        return Some((slot.tenants.clone()?, Home::from(queue)));
    }
    let queue = req.extensions().get::<Arc<DatabaseJobQueue>>();
    // Only with schedules of the queue's own database.
    let own = queue.and_then(|queue| {
        let (schedules, _) = slot.on(queue.pool())?;
        Some((schedules, Home::from(Arc::clone(queue))))
    });
    own.or_else(|| slot.on(pool))
}

fn alert(ctx: &AdminViewCtx, status: StatusCode, why: &str) -> Response {
    let body = AdminHtml::trusted(r#"<div class="alert alert-error" role="alert"><p>"#)
        .push(AdminHtml::text(why))
        .push(AdminHtml::trusted(r#"</p></div><p><a href=""#))
        .push(AdminHtml::text(&ctx.url(&format!("/{TABLE}"))))
        .push(AdminHtml::trusted(r#"">All schedules</a></p>"#));
    ctx.render(AdminPage::new("Schedules", body).with_status(status))
}

/// The status and text for `e`. A database error goes to the log only.
fn explain(e: &Error, quote: bool) -> (StatusCode, String) {
    let status = match e {
        Error::NotFound => StatusCode::NOT_FOUND,
        Error::Taken(_) | Error::AlreadyStarted | Error::Seeded | Error::NotSeeded => {
            StatusCode::CONFLICT
        }
        e if e.__is_try_later() => StatusCode::SERVICE_UNAVAILABLE,
        Error::Store(_) | Error::Setup(_) | Error::NoDatabase => StatusCode::INTERNAL_SERVER_ERROR,
        _ => StatusCode::UNPROCESSABLE_ENTITY,
    };
    let text = match e {
        Error::Store(e) if status == StatusCode::SERVICE_UNAVAILABLE => {
            tracing::error!(target: "rustango::schedules", error = %e, "schedule page");
            "The database is busy or away. Try again in a moment.".to_owned()
        }
        Error::Store(e) => {
            tracing::error!(target: "rustango::schedules", error = %e, "schedule page");
            "The database refused this; nothing was changed. The log has the reason. On a new \
             database, run `manage schedules sync`, then migrate."
                .to_owned()
        }
        Error::Payload { task, .. } if !quote => format!(
            "The stored payload does not fit `{task}`. You need `{TABLE}.view_payload` to see why."
        ),
        e => {
            let text = e.to_string();
            let mut chars = text.chars();
            let first = chars.next().map(|c| c.to_uppercase().to_string());
            format!("{}{}.", first.unwrap_or_default(), chars.as_str())
        }
    };
    (status, text)
}

fn id_of(row: &ScheduleRow) -> i64 {
    row.id.get().copied().unwrap_or_default()
}

async fn list(page: Page) -> Answer {
    page.repair().await?;
    let number = page
        .parts
        .uri
        .query()
        .and_then(|q| {
            q.split('&')
                .find_map(|p| p.strip_prefix("page=")?.parse().ok())
        })
        .unwrap_or(1);
    let values = show::list(&page, number).await;
    let values = values.map_err(|e| page.refused(&e, false))?;
    page.render("list.html", "Schedules", values, StatusCode::OK)
}

async fn detail(mut page: Page) -> Answer {
    let row = page.row().await?;
    page.repair().await?;
    show_row(&page, &row, None).await
}

/// The schedule's page, with what went wrong above it.
async fn show_row(page: &Page, row: &ScheduleRow, wrong: Option<(StatusCode, String)>) -> Answer {
    let (status, error) = wrong.map_or((StatusCode::OK, None), |(s, e)| (s, Some(e)));
    let mut values = show::detail(page, row)
        .await
        .map_err(|e| page.refused(&e, false))?;
    values["error"] = json!(error);
    page.render("detail.html", &row.name, values, status)
}

async fn new_form(page: Page) -> Answer {
    page.need(page.may.edit_task, "edit_task")?;
    show_form(&page, None, &Form::blank(), None)
}

async fn create(page: Page) -> Answer {
    page.need(page.may.edit_task, "edit_task")?;
    let form = Form::blank().with(&page.posted);
    if page.posted.has("_preview") {
        return show_form(&page, None, &form, None);
    }
    let made = match form.draft() {
        Ok(draft) => {
            let made = page.schedules.create(&page.home, draft, Utc::now()).await;
            made.map_err(|e| explain(&e, true))
        }
        Err(why) => Err((StatusCode::UNPROCESSABLE_ENTITY, why)),
    };
    match made {
        Ok(row) => Ok(page.back_to(id_of(&row), "created")),
        Err(wrong) => show_form(&page, None, &form, Some(wrong)),
    }
}

async fn edit_form(mut page: Page) -> Answer {
    page.need(page.may.change || page.may.edit_task, "change")?;
    let row = page.row().await?;
    let form = Form::of(&row, page.may.view_payload);
    show_form(&page, Some(&row), &form, None)
}

async fn update(mut page: Page) -> Answer {
    page.need(page.may.change || page.may.edit_task, "change")?;
    let row = page.row().await?;
    let posted = &page.posted;
    // The page sends neither without its right, so such a post was made by hand.
    page.need(page.may.change || !posted.has_any(form::TIME), "change")?;
    page.need(
        page.may.edit_task || !posted.has_any(form::TASK),
        "edit_task",
    )?;
    let stored = Form::of(&row, true);
    let mut form = stored.clone();
    if page.may.change {
        form = form.with_time(posted);
    }
    let mut quote = page.may.view_payload;
    if page.may.edit_task {
        form = form.with_task(posted);
        // Empty from someone who cannot see it means "keep it".
        if !quote && form.payload.trim().is_empty() {
            form.payload = stored.payload;
        } else {
            quote = true;
        }
    }
    let saved = if posted.has("_preview") {
        None
    } else {
        Some(match form.draft() {
            Ok(draft) => {
                let (home, id) = (&page.home, id_of(&row));
                let saved = page.schedules.update(home, id, draft, Utc::now()).await;
                saved.map_err(|e| explain(&e, quote))
            }
            Err(why) => Err((StatusCode::UNPROCESSABLE_ENTITY, why)),
        })
    };
    let wrong = match saved {
        Some(Ok(_)) => return Ok(page.back_to(id_of(&row), "saved")),
        Some(Err(wrong)) => Some(wrong),
        None => None,
    };
    if !quote {
        form.payload = String::new();
    }
    show_form(&page, Some(&row), &form, wrong)
}

fn show_form(
    page: &Page,
    row: Option<&ScheduleRow>,
    form: &Form,
    wrong: Option<(StatusCode, String)>,
) -> Answer {
    let (status, error) = wrong.map_or((StatusCode::OK, None), |(s, e)| (s, Some(e)));
    let mut values = show::form(page, row, form);
    values["error"] = json!(error);
    let title = row.map_or_else(|| "New schedule".to_owned(), |r| format!("Edit {}", r.name));
    page.render("form.html", &title, values, status)
}

/// The end of an action on `row`: its page, with a toast or with the error.
async fn finished<T>(page: Page, row: ScheduleRow, done: Result<T, Error>) -> Answer {
    match done {
        Ok(_) => Ok(page.back_to(id_of(&row), "action")),
        Err(e) => {
            let wrong = explain(&e, page.may.view_payload);
            let now = ScheduleRow::objects()
                .where_(ScheduleRow::id.eq(id_of(&row)))
                .first(page.home.pool())
                .await;
            match now {
                Ok(Some(row)) => show_row(&page, &row, Some(wrong)).await,
                _ => Err(page.alert(wrong.0, &wrong.1)),
            }
        }
    }
}

async fn switch(mut page: Page, on: bool) -> Answer {
    page.need(page.may.change, "change")?;
    let row = page.row().await?;
    let (home, id) = (&page.home, id_of(&row));
    let done = page.schedules.set_enabled(home, id, on, Utc::now()).await;
    finished(page, row, done).await
}

async fn enable(page: Page) -> Answer {
    switch(page, true).await
}

async fn disable(page: Page) -> Answer {
    switch(page, false).await
}

async fn run(mut page: Page) -> Answer {
    page.need(page.may.run, "run")?;
    let row = page.row().await?;
    let Some(seen) = page.posted.get("seen").and_then(|s| s.parse().ok()) else {
        return Err(page.alert(StatusCode::BAD_REQUEST, "The form could not be read."));
    };
    let (home, id) = (&page.home, id_of(&row));
    let done = page.schedules.run_now(home, id, seen, Utc::now()).await;
    finished(page, row, done).await
}

async fn reset(mut page: Page) -> Answer {
    page.need(page.may.change, "change")?;
    // The code's task and payload come back too.
    page.need(page.may.edit_task, "edit_task")?;
    let row = page.row().await?;
    let done = page
        .schedules
        .reset(&page.home, id_of(&row), Utc::now())
        .await;
    finished(page, row, done).await
}

async fn delete(mut page: Page) -> Answer {
    page.need(page.may.delete, "delete")?;
    let row = page.row().await?;
    let done = page
        .schedules
        .delete(&page.home, id_of(&row), Utc::now())
        .await;
    match done {
        Ok(()) => Ok(Redirect::to(&page.url("?_notice=deleted")).into_response()),
        Err(e) => finished::<()>(page, row, Err(e)).await,
    }
}

#[cfg(all(test, feature = "sqlite"))]
mod tests {
    use super::*;
    use rustango::sql::{sqlx, ExecError};

    /// An admin gets the schedules of its own database, or none.
    #[tokio::test]
    async fn an_admin_gets_its_own_database() {
        let lazy = |name| Pool::connect_lazy(&format!("sqlite://{name}.db")).unwrap();
        let mut slot = Installed {
            apps: Vec::new(),
            #[cfg(feature = "tenancy")]
            tenants: None,
        };
        assert!(slot.on(&lazy("one")).is_none());
        for name in ["one", "two", "two"] {
            let queue = DatabaseJobQueue::new(lazy(name));
            slot.put(&Schedules::new(), Arc::new(queue).into());
        }
        assert_eq!(slot.apps.len(), 2);
        for name in ["one", "two"] {
            let (_, home) = slot.on(&lazy(name)).unwrap();
            assert_eq!(home.pool().scope_key(), lazy(name).scope_key());
        }
        assert!(slot.on(&lazy("three")).is_none());
    }

    /// Busy or away is a 503: the same page works a moment later.
    #[test]
    fn a_database_that_is_away_is_a_503() {
        let status = |e| explain(&Error::Store(ExecError::Driver(e)), false).0;
        let away = status(sqlx::Error::PoolClosed);
        assert_eq!(away, StatusCode::SERVICE_UNAVAILABLE);
        let busy = status(sqlx::Error::PoolTimedOut);
        assert_eq!(busy, StatusCode::SERVICE_UNAVAILABLE);
        let other = status(sqlx::Error::RowNotFound);
        assert_eq!(other, StatusCode::INTERNAL_SERVER_ERROR);
    }
}
