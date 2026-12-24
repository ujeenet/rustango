//! The pages about all rows of one table, at `<admin>/{table}/__data/…`.

use futures_util::stream;
use rustango::__dynmodels::{admin_rows, app_judges_rows, AdminButton, AdminRows, AdminTable};
use rustango::core::ModelSchema;

use super::super::uploads::{delimiter, IMPORTS, SPLITS};
use super::*;
use crate::tables::PREVIEW_TIME;
use crate::{CsvExport, DynModel};

/// The most rows of a file that is read in one go: a view shows no number to
/// read it by in parts.
const MOST: u32 = 100_000;

/// The buttons above the rows of `table`.
pub(in super::super) fn buttons(table: &AdminTable, ctx: &AdminViewCtx) -> Vec<AdminButton> {
    let button = |label, page, filtered| AdminButton {
        label,
        page,
        filtered,
    };
    let mut all = Vec::new();
    let name = table.model.table;
    if !table.read_only && ctx.holds(name, "add") && !app_judges_rows(name, &IMPORTS) {
        all.push(button("Import", "import", false));
    }
    all.push(button("Export", "export", true));
    all
}

/// A page about all rows of `table`; its user holds `{table}.view`.
pub(in super::super) async fn about_rows(
    console: &'static Console,
    table: &'static ModelSchema,
    page: String,
    pool: Pool,
    req: Request<Body>,
) -> Response {
    match answer(console, table, &page, &pool, req).await {
        Ok(done) | Err(done) => done,
    }
}

async fn answer(
    console: &'static Console,
    table: &'static ModelSchema,
    page: &str,
    pool: &Pool,
    req: Request<Body>,
) -> Answer {
    let ctx = AdminViewCtx::from_extensions(req.extensions());
    let ctx = ctx.ok_or_else(|| StatusCode::FORBIDDEN.into_response())?;
    let (parts, body) = req.into_parts();
    let opened = Page::build(ctx, console, pool, parts.clone()).await?;
    let the = Rows::of(opened, table).await?;
    let method = parts.method.clone();
    match (method, page) {
        (Method::GET, "export") => the.export_form().await,
        (Method::GET, "export.csv") => the.export().await,
        (Method::GET | Method::POST, page) if page.starts_with("import") => {
            let name = page.trim_start_matches("import");
            the.import(name, Request::from_parts(parts, body)).await
        }
        _ => Err(the.page.gone("There is no such page.")),
    }
}

/// One request about the rows of one table.
pub(super) struct Rows {
    pub(super) page: Page,
    pub(super) row: DynTable,
    pub(super) model: DynModel,
}

pub(super) fn splits() -> Vec<(&'static str, &'static str)> {
    SPLITS.iter().map(|(n, label, _)| (*n, *label)).collect()
}

impl Rows {
    async fn of(page: Page, table: &'static ModelSchema) -> Result<Self, Response> {
        let refused = |e: DynModelError| page.refused(&e);
        let row = page.tables.get(table.table).await.map_err(refused)?;
        let specs = &page.console.specs;
        let found = specs
            .for_admin(table.table, &|_| false, (true, page.pool()))
            .await;
        let found = found.map_err(refused)?;
        let gone = || page.gone("There is no such table. It may have been dropped.");
        let model = found.ok_or_else(gone)?.model;
        Ok(Self { page, row, model })
    }

    /// The page `name` of this table.
    pub(super) fn url(&self, name: &str) -> String {
        let table = &self.row.name;
        self.page.ctx.url(&format!("/{table}/__data/{name}"))
    }

    pub(super) fn draw(
        &self,
        template: &str,
        title: &str,
        mut values: Value,
        status: StatusCode,
    ) -> Answer {
        let list = self.page.ctx.url(&format!("/{}", self.row.name));
        values["label"] = json!(self.page.label(&self.row));
        values["list"] = json!(list);
        let crumbs = vec![AdminCrumb::new(self.page.label(&self.row), list)];
        self.page.draw(template, title, crumbs, values, status)
    }

    /// The rows the list shows for the query of this request.
    async fn shown(&self) -> Result<AdminRows, Response> {
        let page = &self.page;
        let rows = admin_rows(&page.ctx, self.model.schema(), &page.parts).await?;
        if rows.unsure {
            let why = "You may see only some of these rows, and there are too many to check. Use \
                       a filter first.";
            return Err(alert(&page.ctx, StatusCode::CONFLICT, why));
        }
        Ok(rows)
    }

    async fn export_form(self) -> Answer {
        let rows = self.shown().await?;
        let count = self.model.objects().shown(rows).count(self.page.pool());
        let count = count.await.map_err(|e| self.page.refused(&e))?;
        let values = json!({
            "to": self.url("export.csv"), "kept": self.page.query, "count": count,
            "splits": splits(),
        });
        self.draw("export.html", "Export", values, StatusCode::OK)
    }

    /// The file, sent while it is read.
    async fn export(self) -> Answer {
        let rows = self.shown().await?;
        let mut how = CsvExport::new().delimiter(delimiter(self.page.query("_split")));
        if self.page.query("_raw") == "1" {
            how = how.raw();
        }
        let refused = |e: DynModelError| self.page.refused(&e);
        let mut parts = how
            .parts(self.model.objects().shown(rows))
            .map_err(refused)?
            .at_most(MOST, PREVIEW_TIME);
        let pool = self.page.pool().clone();
        // Read before the answer begins: what is wrong gets a page.
        let first = parts.next(&pool).await.map_err(|e| {
            let why = match &e {
                DynModelError::Limit { .. } => "The file would have more than 100,000 rows".into(),
                DynModelError::TooSlow { seconds, .. } => {
                    format!("The database needs more than {seconds} seconds for the file")
                }
                e => return self.page.refused(e),
            };
            let why = format!("{why}. Filter the list first, or make it a summary table.");
            alert(&self.page.ctx, StatusCode::CONFLICT, &why)
        })?;
        let name = format!(
            "{}-{}.csv",
            self.row.name,
            chrono::Utc::now().format("%Y-%m-%d")
        );
        let rest = stream::try_unfold((parts, pool, first), |(mut parts, pool, now)| async move {
            let now = match now {
                Some(now) => Some(now),
                None => parts.next(&pool).await.inspect_err(|e| {
                    tracing::error!(target: "rustango::dynmodels", error = %e, "export");
                })?,
            };
            Ok::<_, DynModelError>(now.map(|now| (now, (parts, pool, None))))
        });
        let head = [
            (header::CONTENT_TYPE, "text/csv; charset=utf-8".to_owned()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{name}\""),
            ),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
            (header::CACHE_CONTROL, "no-store".to_owned()),
        ];
        Ok((head, Body::from_stream(rest)).into_response())
    }
}
