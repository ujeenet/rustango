//! The pages of the tables themselves. The generic pages are closed for
//! `dyn_table`, so these routes are the only way to it, each behind its codename.

use std::sync::OnceLock;

use axum::body::Body;
use axum::extract::{FromRequest as _, FromRequestParts as _, Path};
use axum::http::request::Parts;
use axum::http::{Method, Request, StatusCode};
use axum::response::{IntoResponse as _, Redirect, Response};
use rustango::__dynmodels::DdlTarget;
use rustango::admin::{AdminCrumb, AdminHtml, AdminPage, AdminSession, AdminViewCtx};
use rustango::core::Model as _;
use rustango::orm::audit::AuditOp;
use rustango::sql::Pool;
use serde_json::{json, Value};
use tera::{Context, Tera};

use super::form::{kind_of, Asked, Form, KINDS};
use super::{rights, Console, INSTALLED};
use crate::{DynColumn, DynDefault, DynModelError, DynModelSpec, DynState, DynTable, TableEditor};

const TABLE: &str = DynTable::SCHEMA.table;

macro_rules! routes {
    ($($method:ident $suffix:literal $perm:literal $label:literal => $handler:path;)*) => {$(
        rustango::register_admin_view!(
            "dyn_table", $suffix, Method::$method, $label,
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
    GET "" "view" "Tables" => list;
    GET "new" "add" "New table" => new_form;
    POST "new" "add" "" => create;
    GET "{id}" "view" "" => detail;
}

/// A refusal is a finished page.
type Answer = Result<Response, Response>;

/// One admitted request, and the tables it is about.
struct Page {
    ctx: AdminViewCtx,
    console: &'static Console,
    tables: TableEditor,
    who: Option<AdminSession>,
    parts: Parts,
    /// Empty for a GET.
    posted: Vec<(String, String)>,
}

impl Page {
    async fn open(pool: &Pool, req: Request<Body>) -> Result<Self, Response> {
        let Some(ctx) = AdminViewCtx::from_extensions(req.extensions()) else {
            return Err(StatusCode::FORBIDDEN.into_response());
        };
        let Some(console) = INSTALLED.get() else {
            let why = "The app has not turned this page on: call `Console::install` at start.";
            return Err(alert(&ctx, StatusCode::SERVICE_UNAVAILABLE, why));
        };
        let (parts, body) = req.into_parts();
        let target = DdlTarget::of_admin(&parts.extensions, pool).map_err(|why| {
            tracing::error!(target: "rustango::dynmodels", why, "table page");
            let why = "No tables can be made in this admin.";
            alert(&ctx, StatusCode::SERVICE_UNAVAILABLE, why)
        })?;
        let who = rustango::admin::session::from_extensions(&parts.extensions);
        let tables = TableEditor::build(&console.rules, target).by(name_of(who.as_ref()));
        let mut posted = Vec::new();
        if parts.method == Method::POST {
            let req = Request::from_parts(parts.clone(), body);
            let form = axum::Form::from_request(req, &()).await;
            axum::Form(posted) =
                form.map_err(|e| alert(&ctx, e.status(), "The form could not be read."))?;
        }
        Ok(Self {
            ctx,
            console,
            tables,
            who,
            parts,
            posted,
        })
    }

    fn refused(&self, e: &DynModelError) -> Response {
        let (status, why) = explain(e);
        alert(&self.ctx, status, &why)
    }

    /// The table the URL names.
    async fn row(&mut self) -> Result<DynTable, Response> {
        let gone = "There is no such table. It may have been dropped.";
        let gone = || alert(&self.ctx, StatusCode::NOT_FOUND, gone);
        let id = Path::<i64>::from_request_parts(&mut self.parts, &()).await;
        let Path(id) = id.map_err(|_| gone())?;
        let all = self.tables.list().await.map_err(|e| self.refused(&e))?;
        let row = all.into_iter().find(|t| t.id.get() == Some(&id));
        row.ok_or_else(gone)
    }

    /// The ready tables this user may view, to link to.
    async fn targets(&self) -> Result<Vec<(String, DynModelSpec)>, Response> {
        let all = self.tables.list().await.map_err(|e| self.refused(&e))?;
        let ready = all
            .iter()
            .filter(|t| t.state == DynState::Ready && self.ctx.holds(&t.name, "view"));
        let spec = |t: &DynTable| Some((self.label(t), t.table_spec().ok()?));
        Ok(ready.filter_map(spec).collect())
    }

    /// The name for people.
    fn label(&self, t: &DynTable) -> String {
        match t.label.trim() {
            "" => self.console.specs.caption(&t.name),
            label => label.to_owned(),
        }
    }

    fn url(&self, path: &str) -> String {
        self.ctx.url(&format!("/{TABLE}{path}"))
    }

    fn render(&self, template: &str, title: &str, mut values: Value, status: StatusCode) -> Answer {
        values["base"] = json!(self.url(""));
        values["csrf"] = json!(self.ctx.csrf_input().as_str());
        let body = fill(template, &values).map_err(|e| {
            tracing::error!(target: "rustango::dynmodels", error = %e, "table page");
            let why = "The page could not be drawn.";
            alert(&self.ctx, StatusCode::INTERNAL_SERVER_ERROR, why)
        })?;
        // The template escapes every value.
        let mut page = AdminPage::new(title, AdminHtml::trusted(body)).with_status(status);
        if template != "list.html" {
            page = page.with_crumbs(vec![AdminCrumb::new("Tables", self.url(""))]);
        }
        Ok(self.ctx.render(page))
    }
}

/// The name the history keeps.
fn name_of(who: Option<&AdminSession>) -> String {
    match who {
        Some(w) => match w.impersonated_by {
            Some(operator) => format!("operator {operator}"),
            None => w.username.clone(),
        },
        None => "admin".to_owned(),
    }
}

/// `name` filled with `values`, each escaped.
fn fill(name: &str, values: &Value) -> Result<String, tera::Error> {
    static TEMPLATES: OnceLock<Result<Tera, String>> = OnceLock::new();
    let tera = TEMPLATES.get_or_init(|| {
        let mut tera = Tera::default();
        // The `.html` names are escaped, as by default.
        tera.autoescape_on(vec![".html"]);
        tera.add_raw_templates(vec![
            ("list.html", include_str!("templates/list.html")),
            ("new.html", include_str!("templates/new.html")),
            ("detail.html", include_str!("templates/detail.html")),
        ])
        .map(|()| tera)
        .map_err(|e| format!("{e:?}"))
    });
    let tera = tera.as_ref().map_err(tera::Error::message)?;
    tera.render(name, &Context::from_serialize(values)?)
}

fn alert(ctx: &AdminViewCtx, status: StatusCode, why: &str) -> Response {
    let body = AdminHtml::trusted(r#"<div class="alert alert-error" role="alert"><p>"#)
        .push(AdminHtml::text(why))
        .push(AdminHtml::trusted(r#"</p></div><p><a href=""#))
        .push(AdminHtml::text(&ctx.url(&format!("/{TABLE}"))))
        .push(AdminHtml::trusted(r#"">All tables</a></p>"#));
    ctx.render(AdminPage::new("Tables", body).with_status(status))
}

/// The status and plain words for `e`. What the database said goes to the log only.
fn explain(e: &DynModelError) -> (StatusCode, String) {
    use DynModelError as E;
    match e {
        E::Exists { table } => (
            StatusCode::CONFLICT,
            format!("The name `{table}` is taken. Choose another name for the table."),
        ),
        E::Busy { .. } => (
            StatusCode::CONFLICT,
            "Another change of the tables is running. Wait a minute and try again.".to_owned(),
        ),
        E::Limit { what, limit } => (
            StatusCode::CONFLICT,
            format!("You have reached the limit of {limit} {what}."),
        ),
        E::HalfDone { table, .. } => (
            StatusCode::CONFLICT,
            format!("The database stopped before `{table}` was done. It is on the list as \"Not finished\"."),
        ),
        E::InvalidSpec { why, .. } => {
            (StatusCode::UNPROCESSABLE_ENTITY, format!("This does not work: {why}."))
        }
        E::ReservedTable { .. } | E::RegisteredTable { .. } | E::InvalidName { .. } => (
            StatusCode::UNPROCESSABLE_ENTITY,
            "This name cannot be used. Choose another one.".to_owned(),
        ),
        E::Ddl { .. } => {
            tracing::error!(target: "rustango::dynmodels", error = %e, "table page");
            let why = "The database refused this, and nothing was changed. The log has the reason.";
            (StatusCode::UNPROCESSABLE_ENTITY, why.to_owned())
        }
        E::UnknownFormat { .. } => (
            StatusCode::CONFLICT,
            "A newer version of the app made this table. This one cannot show it.".to_owned(),
        ),
        e => {
            tracing::error!(target: "rustango::dynmodels", error = %e, "table page");
            let why = "The database did not answer as expected. The log has the reason. On a new \
                       database, run `manage dynmodels sync`, then migrate.";
            (StatusCode::INTERNAL_SERVER_ERROR, why.to_owned())
        }
    }
}

fn id_of(row: &DynTable) -> i64 {
    row.id.get().copied().unwrap_or_default()
}

async fn list(page: Page) -> Answer {
    let all = page.tables.list().await.map_err(|e| page.refused(&e))?;
    let rows: Vec<Value> = all
        .iter()
        .map(|t| {
            let ready = t.state == DynState::Ready;
            json!({
                "id": id_of(t),
                "label": page.label(t),
                "name": t.name,
                "ready": ready,
                // The key is not theirs to count.
                "columns": t.table_spec().ok().map(|s| s.columns.len().saturating_sub(1)),
                "rows_url": (ready && page.ctx.holds(&t.name, "view"))
                    .then(|| page.ctx.url(&format!("/{}", t.name))),
            })
        })
        .collect();
    let values = json!({ "rows": rows, "may_add": page.ctx.holds(TABLE, "add") });
    page.render("list.html", "Tables", values, StatusCode::OK)
}

async fn new_form(page: Page) -> Answer {
    let targets = page.targets().await?;
    show_form(&page, &Form::blank(), &targets, None)
}

/// The form, with what is wrong above it.
fn show_form(
    page: &Page,
    form: &Form,
    targets: &[(String, DynModelSpec)],
    wrong: Option<(StatusCode, String)>,
) -> Answer {
    let (status, error) = wrong.map_or((StatusCode::OK, None), |(s, e)| (s, Some(e)));
    let targets: Vec<Value> = targets
        .iter()
        .map(|(label, spec)| json!({ "name": spec.table, "label": label }))
        .collect();
    let values = json!({
        "f": form, "kinds": KINDS, "targets": targets, "error": error,
        "prefix": page.console.rules.prefix(),
    });
    page.render("new.html", "New table", values, status)
}

async fn create(page: Page) -> Answer {
    let (form, asked) = Form::read(&page.posted);
    let targets = page.targets().await?;
    if asked == Asked::Lines {
        return show_form(&page, &form, &targets, None);
    }
    let specs: Vec<DynModelSpec> = targets.iter().map(|(_, s)| s.clone()).collect();
    let made = match form.spec(page.console.rules.prefix(), &specs) {
        Ok(spec) => page
            .tables
            .create(&spec, &form.label)
            .await
            .map_err(|e| explain(&e)),
        Err(why) => Err((StatusCode::UNPROCESSABLE_ENTITY, why)),
    };
    let row = match made {
        Ok(row) => row,
        Err(wrong) => return show_form(&page, &form, &targets, Some(wrong)),
    };
    let pool = page.tables.pool();
    rights::record(&row, AuditOp::Create, pool).await;
    let given = rights::give_maker(&page.ctx, page.who.as_ref(), &row.name, pool).await;
    if let Err(why) = given {
        tracing::error!(target: "rustango::dynmodels", table = %row.name, why, "rights of a new table");
    }
    // 303, so a reload does not post again.
    let to = page.url(&format!("/{}?_notice=created", id_of(&row)));
    Ok(Redirect::to(&to).into_response())
}

/// A default as a person reads it.
fn default_text(c: &DynColumn) -> Option<String> {
    use crate::DynValue as V;
    Some(match c.default.as_ref()? {
        DynDefault::Now => "The time of the insert".to_owned(),
        DynDefault::Value(v) => match v {
            V::Bool(true) => "Yes".to_owned(),
            V::Bool(false) => "No".to_owned(),
            V::Int(n) => n.to_string(),
            V::Float(n) => n.to_string(),
            V::Text(s) => s.clone(),
            V::Decimal(d) => d.to_string(),
            V::DateTime(t) => t.format("%Y-%m-%d %H:%M UTC").to_string(),
            V::Date(d) => d.to_string(),
            V::Time(t) => t.to_string(),
            V::Uuid(u) => u.to_string(),
        },
    })
}

async fn detail(mut page: Page) -> Answer {
    let row = page.row().await?;
    let spec = row.table_spec().map_err(|e| page.refused(&e))?;
    let all = page.tables.list().await.map_err(|e| page.refused(&e))?;
    let link = |c: &DynColumn| {
        let to = &c.references.as_ref()?.table;
        let to = all.iter().find(|t| t.name == to.as_str())?;
        Some(json!({ "label": page.label(to), "url": page.url(&format!("/{}", id_of(to))) }))
    };
    let columns: Vec<Value> = spec
        .columns
        .iter()
        .filter(|c| !c.is_hidden())
        .map(|c| {
            json!({
                "name": c.name, "kind": kind_of(c), "link": link(c), "key": c.primary_key,
                "required": !c.nullable, "unique": c.unique || c.primary_key,
                "default": default_text(c),
            })
        })
        .collect();
    let ready = row.state == DynState::Ready;
    let rows = |right: &str, path: &str| {
        (ready && page.ctx.holds(&row.name, "view") && page.ctx.holds(&row.name, right))
            .then(|| page.ctx.url(&format!("/{}{path}", row.name)))
    };
    let label = page.label(&row);
    let values = json!({
        "name": row.name, "ready": ready, "columns": columns, "version": row.version,
        "rows_url": rows("view", ""), "add_url": rows("add", "/new"),
    });
    page.render("detail.html", &label, values, StatusCode::OK)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One broken template would close every page.
    #[test]
    fn every_template_parses_and_escapes() {
        let fill = |name, mut values: Value| {
            values["base"] = json!("/admin/dyn_table");
            values["csrf"] = json!("");
            fill(name, &values).unwrap()
        };
        let list = json!({ "rows": [{ "id": 1, "label": "<b>", "name": "ud_t", "columns": 2 }] });
        let page = fill("list.html", list);
        assert!(
            page.contains("&lt;b&gt;") && !page.contains("<b>"),
            "{page}"
        );
        let mut form = Form::blank();
        form.lines[0].kind = "decimal".to_owned();
        let new = json!({ "f": form, "kinds": KINDS, "targets": [], "prefix": "ud_" });
        let page = fill("new.html", new);
        assert!(
            page.contains(r#"<option value="decimal" selected>"#),
            "{page}"
        );
        let detail = json!({ "name": "ud_t", "ready": true, "columns": [], "version": 1 });
        fill("detail.html", detail);
    }
}
