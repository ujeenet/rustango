//! The pages of the tables themselves. The generic pages are closed for
//! `dyn_table`, so these routes are the only way to it, each behind its codename.

mod columns;
mod formula;
mod history;
mod home;
mod import;
mod parts;
mod questions;
mod queue;
mod rows;
mod sharing;
mod table;
#[cfg(feature = "schedules")]
mod timetable;

use std::sync::OnceLock;

use axum::body::Body;
use axum::extract::{FromRequest as _, FromRequestParts as _, RawPathParams};
use axum::http::request::Parts;
use axum::http::{header, Method, Request, StatusCode};
use axum::response::{IntoResponse as _, Redirect, Response};
use rustango::__dynmodels::DdlTarget;
use rustango::admin::{AdminCrumb, AdminHtml, AdminPage, AdminSession, AdminViewCtx};
use rustango::core::{Column as _, Model as _};
use rustango::orm::audit::AuditOp;
use rustango::query::QuerySet;
use rustango::sql::Pool;
use serde_json::{json, Value};
use tera::{Context, Tera};

pub(super) use rows::{about_rows, buttons};

use super::rights::Person;
use super::words::explain;
use super::{rights, Console, INSTALLED};
use crate::hidden::Hidden;
use crate::{
    DynIdent, DynModelError, DynModelSpec, DynSource, DynState, DynStep, DynTable, DynUpload,
    TableEditor,
};

const TABLE: &str = DynTable::SCHEMA.table;
/// The start page.
const HOME: &str = "Warehouse";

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
    GET "" "view" "Warehouse" => home::show;
    GET "new" "add" "New table" => table::new_form;
    POST "new" "add" "" => table::create;
    GET "new-view" "add" "" => questions::new_form;
    POST "new-view" "add" "" => questions::create;
    GET "new-link" "add" "" => parts::link_form;
    POST "new-link" "add" "" => parts::link;
    GET "{id}" "view" "" => table::detail;
    GET "{id}/rename" "change" "" => table::rename_form;
    POST "{id}/rename" "change" "" => table::rename;
    GET "{id}/drop" "delete" "" => table::drop_form;
    POST "{id}/drop" "delete" "" => table::drop_it;
    POST "{id}/finish" "view" "" => table::finish;
    POST "{id}/undo" "view" "" => table::undo;
    GET "{id}/query" "change" "" => questions::change_form;
    POST "{id}/query" "change" "" => questions::change;
    POST "{id}/refresh" "change" "" => questions::refresh;
    POST "{id}/when" "change" "" => questions::when;
    POST "{id}/sharing" "change" "" => sharing::save;
    GET "{id}/new-column" "change" "" => columns::new_form;
    POST "{id}/new-column" "change" "" => columns::create;
    GET "{id}/new-formula" "change" "" => formula::new_form;
    POST "{id}/new-formula" "change" "" => formula::create;
    GET "{id}/column/{part}" "change" "" => columns::form;
    POST "{id}/column/{part}" "change" "" => columns::change;
    POST "{id}/column/{part}/rename" "change" "" => columns::rename;
    GET "{id}/column/{part}/drop" "change" "" => columns::drop_form;
    POST "{id}/column/{part}/drop" "change" "" => columns::drop_it;
    GET "{id}/new-index" "change" "" => parts::index_form;
    POST "{id}/new-index" "change" "" => parts::add_index;
    POST "{id}/index/{part}/drop" "change" "" => parts::drop_index;
    GET "{id}/new-rule" "change" "" => parts::rule_form;
    POST "{id}/new-rule" "change" "" => parts::add_rule;
    POST "{id}/rule/{part}/drop" "change" "" => parts::drop_rule;
}

/// A refusal is a finished page.
type Answer = Result<Response, Response>;

/// What to say, and with which status.
type Wrong = (StatusCode, String);

/// A form that does not fit.
fn unfit(why: String) -> Wrong {
    (StatusCode::UNPROCESSABLE_ENTITY, why)
}

/// One admitted request, and the tables it is about.
struct Page {
    ctx: AdminViewCtx,
    console: &'static Console,
    tables: TableEditor,
    who: Option<AdminSession>,
    /// The request; a page of the tables has it without its query, as hooks
    /// may ask for any of it.
    parts: Parts,
    params: Vec<(String, String)>,
    query: Vec<(String, String)>,
    /// Empty for a GET.
    posted: Vec<(String, String)>,
    /// What [`Page::hidden`] found.
    hidden: OnceLock<Hidden<'static>>,
}

/// The ready table a page changes.
struct Table {
    row: DynTable,
    /// With the columns marked that the app hides in code: only to read.
    spec: DynModelSpec,
    /// As it is stored.
    stored: DynModelSpec,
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
        let method = parts.method.clone();
        let mut page = Self::build(ctx, console, pool, parts.clone()).await?;
        page.parts.uri = parts.uri.path().parse().unwrap_or_default();
        if method == Method::POST {
            page.read_form(Request::from_parts(parts, body)).await?;
        }
        Ok(page)
    }

    async fn read_form(&mut self, req: Request<Body>) -> Result<(), Response> {
        let form = axum::Form::from_request(req, &()).await;
        let form = form.map_err(|e| alert(&self.ctx, e.status(), "The form could not be read."))?;
        self.posted = form.0;
        Ok(())
    }

    /// The page of a request whose form is not read yet.
    async fn build(
        ctx: AdminViewCtx,
        console: &'static Console,
        pool: &Pool,
        mut parts: Parts,
    ) -> Result<Self, Response> {
        let target = DdlTarget::of_admin(&parts.extensions, pool).map_err(|why| {
            tracing::error!(target: "rustango::dynmodels", why, "table page");
            let why = "No tables can be made in this admin.";
            alert(&ctx, StatusCode::SERVICE_UNAVAILABLE, why)
        })?;
        let who = rustango::admin::session::from_extensions(&parts.extensions);
        let tables = TableEditor::build(&console.rules, target).by(name_of(who.as_ref()));
        let tables = tables.logged(rights::changed);
        let params = params_of(&mut parts).await;
        let query = axum::extract::Query::try_from_uri(&parts.uri);
        let query = query.map_or_else(|_| Vec::new(), |q| q.0);
        Ok(Self {
            ctx,
            console,
            tables,
            who,
            parts,
            params,
            query,
            posted: Vec::new(),
            hidden: OnceLock::new(),
        })
    }

    fn pool(&self) -> &Pool {
        self.tables.pool()
    }

    fn param(&self, name: &str) -> &str {
        let found = self.params.iter().find(|(n, _)| n == name);
        found.map_or("", |(_, v)| v)
    }

    fn query(&self, name: &str) -> &str {
        let found = self.query.iter().find(|(n, _)| n == name);
        found.map_or("", |(_, v)| v)
    }

    fn posted(&self, name: &str) -> &str {
        let found = self.posted.iter().find(|(n, _)| n == name);
        found.map_or("", |(_, v)| v.trim())
    }

    /// Whether this user sees `t` at all. One that is still being made has no
    /// rights yet, so whoever may make tables sees it, and can finish it.
    fn sees(&self, t: &DynTable) -> bool {
        self.ctx.holds(&t.name, "view") || (is_being_made(t) && self.ctx.holds(TABLE, "add"))
    }

    /// Every table, also those this user may not see.
    async fn rows(&self) -> Result<Vec<DynTable>, Response> {
        self.tables.list().await.map_err(|e| self.refused(&e))
    }

    /// The tables this user sees.
    async fn all(&self) -> Result<Vec<DynTable>, Response> {
        let all = self.rows().await?;
        Ok(all.into_iter().filter(|t| self.sees(t)).collect())
    }

    /// The table the URL names, and all this user sees.
    async fn row(&self) -> Result<(DynTable, Vec<DynTable>), Response> {
        let all = self.all().await?;
        let id = self.param("id").parse::<i64>().ok();
        let row = all
            .iter()
            .find(|t| id.is_some() && t.id.get() == id.as_ref());
        match row.cloned() {
            Some(row) => Ok((row, all)),
            None => Err(self.gone("There is no such table. It may have been dropped.")),
        }
    }

    /// The table the URL names, to change its columns. Those of a view or a
    /// summary table come from its question.
    async fn table(&self) -> Result<Table, Response> {
        let t = self.object().await?;
        let why = match &t.spec.source {
            None => return Ok(t),
            Some(DynSource::OldRows(_)) => "Its columns follow the table whose old rows it keeps.",
            Some(_) => "Its columns come from its question. Change the question.",
        };
        Err(alert(&self.ctx, StatusCode::CONFLICT, why))
    }

    /// The table, view or summary table the URL names, to change it: finished,
    /// and opened by this user.
    async fn object(&self) -> Result<Table, Response> {
        let (row, _) = self.row().await?;
        if row.state != DynState::Ready {
            let why = "The last change of this table is not finished. Open the table and press \
                       \"Try again\" first.";
            return Err(alert(&self.ctx, StatusCode::CONFLICT, why));
        }
        let stored = row.table_spec().map_err(|e| self.refused(&e))?;
        let spec = self.hidden().await?.mark(stored.clone());
        Ok(Table { row, spec, stored })
    }

    /// What the options of the app hide in the tables of this tenant. It reads
    /// them all when there is such an option.
    async fn hidden(&self) -> Result<&Hidden<'static>, Response> {
        if let Some(known) = self.hidden.get() {
            return Ok(known);
        }
        let opts = self.console.specs.opts();
        let rows = match opts.hide_any() {
            true => self.rows().await?,
            false => Vec::new(),
        };
        let specs = rows.iter().filter_map(|t| t.table_spec().ok());
        let found = Hidden::new(opts, &specs.collect::<Vec<_>>());
        Ok(self.hidden.get_or_init(|| found))
    }

    /// Whether a column may get one of `names`: not one the app hides in code.
    fn free<'n>(&self, names: impl IntoIterator<Item = &'n DynIdent>) -> Result<(), Wrong> {
        let opts = self.console.specs.opts();
        let kept = names.into_iter().find(|n| opts.hides(n.as_str()));
        let why = |n| {
            format!(
                "The app keeps this name for itself, and no page would show the column `{n}`. \
                 Choose another name."
            )
        };
        kept.map_or(Ok(()), |n| Err(unfit(why(n))))
    }

    /// Whether the column `name` may go or get another name: the options of
    /// the app would not find it any more, and what they hide would be seen.
    fn loose(&self, name: &DynIdent) -> Result<(), Wrong> {
        let mut used = self.console.specs.opts().named();
        if !used.any(|n| n == name.as_str()) {
            return Ok(());
        }
        let why = format!("The code of the app uses the column `{name}`, so its name must stay.");
        Err((StatusCode::CONFLICT, why))
    }

    /// The way to change `row`, when what was posted was typed for it as it is
    /// now. The change asks again under its lock, as two forms may come at once.
    fn fresh(&self, row: &DynTable) -> Result<TableEditor, Wrong> {
        if self.posted("version") == row.version.to_string() {
            return Ok(self.tables.clone().seen(row.version));
        }
        Err(self.explain(&DynModelError::Stale {
            table: row.name.clone(),
        }))
    }

    /// The uploads [`owns`](Self::owns) lets this user see, newest first.
    fn own_uploads(&self) -> QuerySet<DynUpload> {
        let all = DynUpload::objects().order_by(&[("id", true)]);
        if self.is_trusted() {
            return all;
        }
        all.where_(DynUpload::person.eq(json!(Person::of(&self.parts))))
    }

    /// Who gave a file may see its import, and a superuser.
    fn owns(&self, upload: &DynUpload) -> bool {
        self.is_trusted() || upload.person == json!(Person::of(&self.parts))
    }

    /// Losing rows, or a column of them, needs the right to delete rows too.
    fn may_lose(&self, table: &str) -> bool {
        self.ctx.holds(table, "delete")
    }

    /// The ready tables this user may view, to link to.
    async fn targets(&self) -> Result<Vec<(String, DynModelSpec)>, Response> {
        let all = self.all().await?;
        let ready = all.iter().filter(|t| t.state == DynState::Ready);
        let hidden = self.hidden().await?;
        let spec = |t: &DynTable| Some((self.label(t), hidden.mark(t.table_spec().ok()?)));
        // The rows of a summary table are other ones after each refresh.
        let kept = |(_, spec): &(String, DynModelSpec)| spec.source.is_none();
        Ok(ready.filter_map(spec).filter(kept).collect())
    }

    /// The name for people.
    fn label(&self, t: &DynTable) -> String {
        match t.label.trim() {
            "" => self.console.specs.caption(&t.name),
            label => label.to_owned(),
        }
    }

    fn home(&self) -> AdminCrumb {
        AdminCrumb::new(HOME, self.url(""))
    }

    fn url(&self, path: &str) -> String {
        self.ctx.url(&format!("/{TABLE}{path}"))
    }

    fn url_of(&self, t: &DynTable, path: &str) -> String {
        self.url(&format!("/{}{path}", id_of(t)))
    }

    /// The status and plain words for `e`; a table this user may not see
    /// stays without a name.
    fn explain(&self, e: &DynModelError) -> Wrong {
        use DynModelError as E;
        let shown = |by: &String| self.may_name(by).unwrap_or_else(|| by.clone());
        match e {
            E::StillUsed { what, by } => {
                let mut by: Vec<String> = by.iter().map(shown).collect();
                by.dedup();
                let what = what.clone();
                explain(&E::StillUsed { what, by })
            }
            E::NameTaken { name, by } => {
                let (name, by) = (name.clone(), shown(by));
                explain(&E::NameTaken { name, by })
            }
            E::Breaks { table, by, why } => {
                let (table, unseen) = (table.clone(), self.may_name(by));
                // It names the columns of the other one.
                let why = unseen
                    .as_ref()
                    .map_or_else(|| why.clone(), |_| String::new());
                let by = unseen.unwrap_or_else(|| by.clone());
                explain(&E::Breaks { table, by, why })
            }
            E::HiddenColumn { column, .. } if self.is_trusted() => {
                let (status, why) = explain(e);
                (status, format!("{why} The column is `{column}`."))
            }
            e => explain(e),
        }
    }

    /// `None` when this user may know of `by`, such as "view ud_best", else
    /// what to call it.
    fn may_name(&self, by: &str) -> Option<String> {
        let kinds = ["summary table", "table", "view"];
        let (kind, name) = kinds.iter().find_map(|k| {
            let name = by.strip_prefix(k)?.strip_prefix(' ')?;
            Some((k, name))
        })?;
        (!self.ctx.holds(name, "view")).then(|| match *kind {
            "view" => "a view you may not see".to_owned(),
            _ => "a table you may not see".to_owned(),
        })
    }

    /// A superuser, or whoever the app lets in without a login of its own.
    fn is_trusted(&self) -> bool {
        self.who.as_ref().is_none_or(|w| w.is_superuser)
    }

    fn refused(&self, e: &DynModelError) -> Response {
        let (status, why) = self.explain(e);
        alert(&self.ctx, status, &why)
    }

    fn gone(&self, why: &str) -> Response {
        alert(&self.ctx, StatusCode::NOT_FOUND, why)
    }

    fn render(&self, template: &str, title: &str, values: Value) -> Answer {
        let crumbs = match template {
            "list.html" => Vec::new(),
            _ => vec![self.home()],
        };
        self.draw(template, title, crumbs, values, StatusCode::OK)
    }

    /// A form about `t`, with what is wrong above it.
    fn form(
        &self,
        template: &str,
        title: &str,
        t: &DynTable,
        mut values: Value,
        wrong: Option<Wrong>,
    ) -> Answer {
        values["name"] = json!(t.name);
        values["label"] = json!(self.label(t));
        values["version"] = json!(t.version);
        values["here"] = json!(self.url_of(t, ""));
        let (status, error) = wrong.map_or((StatusCode::OK, None), |(s, e)| (s, Some(e)));
        values["error"] = json!(error);
        let crumbs = vec![
            self.home(),
            AdminCrumb::new(self.label(t), self.url_of(t, "")),
        ];
        self.draw(template, title, crumbs, values, status)
    }

    fn draw(
        &self,
        template: &str,
        title: &str,
        crumbs: Vec<AdminCrumb>,
        mut values: Value,
        status: StatusCode,
    ) -> Answer {
        values["base"] = json!(self.url(""));
        values["csrf"] = json!(self.ctx.csrf_input().as_str());
        values["nonce"] = json!(self.ctx.csp_nonce());
        let body = fill(template, &values).map_err(|e| {
            tracing::error!(target: "rustango::dynmodels", error = %e, "table page");
            let why = "The page could not be drawn.";
            alert(&self.ctx, StatusCode::INTERNAL_SERVER_ERROR, why)
        })?;
        // The template escapes every value.
        let page = AdminPage::new(title, AdminHtml::trusted(body)).with_status(status);
        Ok(self.ctx.render(page.with_crumbs(crumbs)))
    }

    /// Show the table after a change.
    async fn done(&self, row: &DynTable, op: AuditOp) -> Answer {
        #[cfg(feature = "schedules")]
        timetable::follow(self, row).await;
        // 303, so a reload does not post again.
        let to = match (row.state == DynState::Dropped, op) {
            (true, _) => self.url("?_notice=deleted"),
            (_, AuditOp::Create) => self.url_of(row, "?_notice=created"),
            _ => self.url_of(row, "?_notice=saved"),
        };
        Ok(Redirect::to(&to).into_response())
    }
}

async fn params_of(parts: &mut Parts) -> Vec<(String, String)> {
    let params = RawPathParams::from_request_parts(parts, &()).await;
    let pair = |(n, v): (&str, &str)| (n.to_owned(), v.to_owned());
    params.map_or_else(|_| Vec::new(), |p| p.iter().map(pair).collect())
}

/// `t` never was ready: its first change is not finished.
fn is_being_made(t: &DynTable) -> bool {
    let old = t.pending.as_ref().map(|p| p["old"].is_null());
    t.state == DynState::Pending && old == Some(true)
}

/// The steps to tell of: what follows a rename is a part of it.
fn steps_of(stored: &Value) -> Vec<DynStep> {
    let steps: Vec<DynStep> = serde_json::from_value(stored.clone()).unwrap_or_default();
    rights::told(&steps).to_vec()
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

/// A name taken from a stored table.
fn stored(name: &str) -> DynIdent {
    DynIdent::new(name).expect("a stored name was checked when it was made")
}

/// `name` filled with `values`, each escaped.
fn fill(name: &str, values: &Value) -> Result<String, tera::Error> {
    static TEMPLATES: OnceLock<Result<Tera, String>> = OnceLock::new();
    macro_rules! templates {
        ($($name:literal),*) => { vec![$(($name, include_str!(concat!("../templates/", $name)))),*] };
    }
    let tera = TEMPLATES.get_or_init(|| {
        let mut tera = Tera::default();
        // The `.html` names are escaped, as by default.
        tera.autoescape_on(vec![".html"]);
        tera.add_raw_templates(templates![
            "list.html",
            "new.html",
            "detail.html",
            "rename.html",
            "drop.html",
            "column.html",
            "calculated.html",
            "column_end.html",
            "formula.html",
            "formula_help.html",
            "question.html",
            "question_from.html",
            "question_card.html",
            "drop_column.html",
            "index.html",
            "rule.html",
            "link.html",
            "export.html",
            "import.html",
            "import_columns.html",
            "import_problems.html",
            "import_status.html",
            "error.html",
            "line_rules.html",
            "list_actions.html",
            "sharing.html",
            "sharing_box.html",
            "style.html"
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
        .push(AdminHtml::trusted(r#"">Back to the start page</a></p>"#));
    ctx.render(AdminPage::new(HOME, body).with_status(status))
}

fn id_of(row: &DynTable) -> i64 {
    row.id.get().copied().unwrap_or_default()
}

#[cfg(test)]
mod tests;
