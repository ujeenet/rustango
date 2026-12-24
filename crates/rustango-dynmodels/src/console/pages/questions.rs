//! Views and summary tables: a question over tables, typed in one form, with
//! a look at the first rows. A person asks only what they may see themselves.

use rustango::__dynmodels::app_judges_rows;

use super::super::form::{table_label, table_name};
use super::super::question::{columns_of, links_of, Misfit, Pressed, Question, SHOWS};
use super::super::words::{function_help, kind_of, HIDDEN};
use super::formula::{cell_text, CANNOT};
use super::queue::Queue;
use super::*;
use crate::tables::refresh::{after_imports, began, refresh_shown};
use crate::{
    DynColumn, DynFunction, DynPreview, DynQuerySpec, DynReader, DynRefresh, DynSource,
    RefreshSummary,
};

/// A refresh that says nothing for so long has lost its worker.
const SILENT: chrono::Duration = chrono::Duration::minutes(15);

/// The tables a person may ask, with their names for people.
struct Sources {
    labels: Vec<String>,
    specs: Vec<DynModelSpec>,
}

impl Sources {
    fn has(&self, table: &str) -> bool {
        self.specs.iter().any(|s| s.table.as_str() == table)
    }

    fn label(&self, table: &str) -> &str {
        let at = self.specs.iter().position(|s| s.table.as_str() == table);
        at.map_or("a table you may not see", |i| &self.labels[i])
    }
}

/// What is wrong with a posted question: in one field, or with all of it.
enum Refused {
    Field(Misfit),
    Whole(Wrong),
}

impl From<Wrong> for Refused {
    fn from(wrong: Wrong) -> Self {
        Self::Whole(wrong)
    }
}

impl Page {
    /// Whether this user may ask `table`. Not one with the app's own rules for
    /// who sees a row: everyone with the right to the answer would see it.
    fn may_ask(&self, table: &str) -> bool {
        self.ctx.holds(table, "view") && !app_judges_rows(table, &["view"])
    }

    async fn sources(&self) -> Result<Sources, Response> {
        let mut out = Sources {
            labels: Vec::new(),
            specs: Vec::new(),
        };
        let hidden = self.hidden().await?;
        for t in self.all().await? {
            let Ok(spec) = t.table_spec() else { continue };
            let spec = hidden.mark(spec);
            if t.state == DynState::Ready && !spec.is_view() && self.may_ask(&t.name) {
                out.labels.push(self.label(&t));
                out.specs.push(spec);
            }
        }
        Ok(out)
    }

    /// What this user may read of the tables of `q`.
    async fn reader(&self, q: &DynQuerySpec) -> Result<DynReader, Wrong> {
        let mut reader = DynReader::person().may_view_deleted();
        let mut tables: Vec<&DynIdent> = q.tables().collect();
        tables.sort_unstable();
        tables.dedup();
        for t in tables.into_iter().filter(|t| self.may_ask(t.as_str())) {
            let served = self.console.specs.served(t.as_str(), self.pool()).await;
            if let Some(view) = served.map_err(|e| self.explain(&e))? {
                reader = reader.may_view(&view);
            }
        }
        Ok(reader)
    }

    /// The view or summary table the URL names, and its question.
    async fn answer(&self) -> Result<(Table, DynSource), Response> {
        let t = self.object().await?;
        match t.spec.source.clone().filter(|s| s.query().is_some()) {
            Some(source) => Ok((t, source)),
            None => Err(self.gone("This table has no question.")),
        }
    }

    fn may_ask_all(&self, query: &DynQuerySpec) -> bool {
        query.tables().all(|t| self.may_ask(t.as_str()))
    }

    /// The same, for who may see all tables of the question: it names their
    /// columns.
    async fn question(&self) -> Result<(Table, &'static str, DynQuerySpec), Response> {
        let (t, source) = self.answer().await?;
        let whole = t.stored.source.as_ref().and_then(DynSource::query);
        let q = source
            .query()
            .filter(|_| whole.is_some_and(|w| self.may_ask_all(w)));
        if let Some(q) = q {
            return Ok((t, keep_of(&source), q.clone()));
        }
        let why = "This question reads a table that you may not see, so you cannot change it. Ask \
                   a superuser.";
        Err(alert(&self.ctx, StatusCode::FORBIDDEN, why))
    }

    /// Fill the summary table `row`: by a worker, else in this request.
    pub(super) async fn start_refresh(&self, row: &DynTable) -> Result<(), Response> {
        let Some(queue) = Queue::of(self) else {
            let done = refresh_shown(&row.name, &self.console.specs, self.pool()).await;
            return done.map(drop).map_err(|e| self.refused(&e));
        };
        let (id, job) = (id_of(row), RefreshSummary::new(&*row.name));
        let note = move |pool: Pool| async move { began(id, &pool).await.map(|_| true) };
        self.queue(queue, job, note).await
    }
}

/// How the answer is kept: the posted word, and what the page says.
fn keep_of(source: &DynSource) -> &'static str {
    if source.is_view() {
        "view"
    } else {
        "summary"
    }
}

/// The first page: which table to ask.
fn pick(page: &Page, sources: &Sources) -> Answer {
    let tables: Vec<Value> = names(sources);
    let values = json!({ "tables": tables, "keep": page.query("keep") });
    page.render("question_from.html", "New question", values)
}

fn names(sources: &Sources) -> Vec<Value> {
    let all = sources.labels.iter().zip(&sources.specs);
    let one =
        |(label, spec): (&String, &DynModelSpec)| json!({ "name": spec.table, "label": label });
    all.map(one).collect()
}

/// The form, with what is wrong and what the question gives.
async fn show(
    page: &Page,
    form: &Question,
    sources: &Sources,
    was: Option<&DynTable>,
    refused: Option<Refused>,
    look: Option<&DynPreview>,
) -> Answer {
    let (status, error, field) = match refused {
        None => (StatusCode::OK, None, None),
        Some(Refused::Field(m)) => (StatusCode::UNPROCESSABLE_ENTITY, Some(m.why), Some(m.field)),
        Some(Refused::Whole((status, why))) => (status, Some(why), None),
    };
    let link = |i: usize| {
        let all = links_of(&form.from, &form.links[..i], &sources.specs);
        let one = |(path, _, to): (String, String, DynIdent)| json!({ "path": path, "label": sources.label(to.as_str()) });
        all.into_iter().map(one).collect::<Vec<_>>()
    };
    let columns = columns_of(&form.from, &form.links, &sources.specs);
    let columns = columns.iter();
    let columns: Vec<Value> = columns
        .map(|(name, c)| json!({ "name": name, "kind": kind_of(c) }))
        .collect();
    let functions = DynFunction::ALL.iter().map(|f| function_help(*f));
    let bins = |table: &str| {
        let spec = sources.specs.iter().find(|s| s.table.as_str() == table);
        spec.is_some_and(|s| s.soft_delete.is_some())
    };
    let sharing = match was {
        None => sharing::for_new(page).await,
        Some(_) => Value::Null,
    };
    let values = json!({
        "f": form, "error": error, "wrong": field, "shows": SHOWS, "from": sources.label(&form.from),
        "links": (0..form.links.len()).map(link).collect::<Vec<_>>(),
        "may_link": !link(form.links.len()).is_empty(),
        "may_delete": bins(&form.from), "box": {
            "columns": columns, "functions": functions.collect::<Vec<_>>(),
        },
        "look": look.map(look_json), "prefix": page.console.rules.prefix(), "sharing": sharing,
        "choices": sharing::READ_CHOICES, "version": was.map(|t| t.version),
        "to": match was {
            Some(t) => page.url_of(t, "/query"),
            None => page.url("/new-view"),
        },
        "back": was.map_or_else(|| page.url(""), |t| page.url_of(t, "")),
        "is_new": was.is_none(),
    });
    let mut crumbs = vec![page.home()];
    if let Some(t) = was {
        crumbs.push(AdminCrumb::new(page.label(t), page.url_of(t, "")));
    }
    let title = if was.is_some() {
        "Change the question"
    } else {
        "New question"
    };
    page.draw("question.html", title, crumbs, values, status)
}

fn look_json(look: &DynPreview) -> Value {
    let row = |r: &crate::DynRow| {
        let cells = look.columns.iter();
        let cells = cells.map(|c| cell_text(r.get(c.name.as_str())));
        cells.collect::<Vec<_>>()
    };
    let head = |c: &DynColumn| json!({ "name": c.name, "kind": kind_of(c) });
    json!({
        "head": look.columns.iter().map(head).collect::<Vec<_>>(),
        "rows": look.rows.iter().map(row).collect::<Vec<_>>(),
    })
}

pub(super) async fn new_form(page: Page) -> Answer {
    let sources = page.sources().await?;
    let from = page.query("from");
    if !sources.has(from) {
        return pick(&page, &sources);
    }
    let mut form = Question::blank(from);
    if page.query("keep") == "summary" {
        "summary".clone_into(&mut form.keep);
    }
    show(&page, &form, &sources, None, None, None).await
}

pub(super) async fn create(page: Page) -> Answer {
    let (form, pressed) = Question::read(&page.posted);
    posted(&page, form, pressed, None).await
}

pub(super) async fn change_form(page: Page) -> Answer {
    let (t, keep, query) = page.question().await?;
    let sources = page.sources().await?;
    let mut form = Question::of(&query);
    keep.clone_into(&mut form.keep);
    // What it read of a hidden column is left out, and said.
    let less = t.stored.source != t.spec.source;
    let less = less.then(|| Refused::Whole((StatusCode::OK, HIDDEN.to_owned())));
    show(&page, &form, &sources, Some(&t.row), less, None).await
}

pub(super) async fn change(page: Page) -> Answer {
    let (t, keep, query) = page.question().await?;
    let (mut form, pressed) = Question::read(&page.posted);
    // What the table is, no form changes.
    keep.clone_into(&mut form.keep);
    query.from.as_str().clone_into(&mut form.from);
    posted(&page, form, pressed, Some(&t.row)).await
}

/// The posted form of a new question, or of the one of `was`.
async fn posted(
    page: &Page,
    mut form: Question,
    pressed: Pressed,
    was: Option<&DynTable>,
) -> Answer {
    let sources = page.sources().await?;
    if !sources.has(&form.from) {
        return Err(page.gone("There is no such table that you may ask."));
    }
    form.name_links(&sources.specs);
    let done = match pressed {
        Pressed::Lines => return show(page, &form, &sources, was, None, None).await,
        Pressed::Look => look(page, &form, &sources).await.map(Ok),
        Pressed::Save => save(page, &form, &sources, was).await.map(Err),
    };
    match done {
        Ok(Ok(look)) => show(page, &form, &sources, was, None, Some(&look)).await,
        Ok(Err(row)) => {
            if form.keep == "summary" {
                // It is made, whatever the first refresh does: its page tells.
                if let Err(e) = page.start_refresh(&row).await {
                    tracing::warn!(target: "rustango::dynmodels", table = %row.name, status = %e.status(), "a first refresh");
                }
            }
            match was {
                None => page.made(&row).await,
                Some(_) => page.done(&row, AuditOp::Update).await,
            }
        }
        Err(refused) => show(page, &form, &sources, was, Some(refused), None).await,
    }
}

fn query_of(page: &Page, form: &Question, sources: &Sources) -> Result<DynQuerySpec, Refused> {
    let q = form.query(&sources.specs).map_err(Refused::Field)?;
    page.free(q.outputs.iter().map(|o| &o.name))?;
    Ok(q)
}

async fn look(page: &Page, form: &Question, sources: &Sources) -> Result<DynPreview, Refused> {
    let q = query_of(page, form, sources)?;
    let reader = page.reader(&q).await?;
    let look = page.tables.preview(&q, &reader).await;
    look.map_err(|e| match e {
        DynModelError::Exec(e) => {
            tracing::warn!(target: "rustango::dynmodels", error = %e, "a look at a question");
            Refused::Whole(unfit(CANNOT.to_owned()))
        }
        e => Refused::Whole(page.explain(&e)),
    })
}

async fn save(
    page: &Page,
    form: &Question,
    sources: &Sources,
    was: Option<&DynTable>,
) -> Result<DynTable, Refused> {
    let at = |field: &str, why: String| {
        let field = field.to_owned();
        Refused::Field(Misfit { field, why })
    };
    let (tables, name) = match was {
        Some(t) => (page.fresh(t)?, stored(&t.name)),
        None => {
            table_label(&form.label).map_err(|why| at("label", why))?;
            let typed = if form.name.is_empty() {
                &form.label
            } else {
                &form.name
            };
            let name = table_name(page.console.rules.prefix(), typed);
            let name = name.map_err(|why| at("name", why))?;
            (page.tables.clone(), name)
        }
    };
    let q = query_of(page, form, sources)?;
    let reader = page.reader(&q).await?;
    let label = &form.label;
    let saved = match (was, &*form.keep) {
        (Some(_), _) => tables.change_query(&name, &q, &reader).await,
        (None, "summary") => tables.create_summary(&name, &q, label, &reader).await,
        (None, _) => tables.create_view(&name, &q, label, &reader).await,
    };
    saved.map_err(|e| Refused::Whole(page.explain(&e)))
}

pub(super) async fn refresh(page: Page) -> Answer {
    let (t, _) = page.summary().await?;
    page.start_refresh(&t.row).await?;
    Ok(Redirect::to(&page.url_of(&t.row, "")).into_response())
}

/// When the summary table is filled without a person: after an import, and at
/// some time of the day.
pub(super) async fn when(page: Page) -> Answer {
    let (t, _) = page.summary().await?;
    page.fresh(&t.row)
        .map(drop)
        .map_err(|(status, why)| alert(&page.ctx, status, &why))?;
    #[cfg(feature = "schedules")]
    timetable::save(&page, &t.row).await?;
    let wanted = !page.posted("after_import").is_empty();
    let saved = after_imports(id_of(&t.row), wanted, page.pool()).await;
    saved.map_err(|e| page.refused(&e))?;
    let to = page.url_of(&t.row, "?_notice=saved");
    Ok(Redirect::to(&to).into_response())
}

impl Page {
    async fn summary(&self) -> Result<(Table, DynSource), Response> {
        let (t, source) = self.answer().await?;
        if source.is_view() {
            return Err(self.gone("A view keeps no rows, so there is nothing to refresh."));
        }
        Ok((t, source))
    }
}

/// How far the refresh of a summary table is.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Fill {
    Never,
    Runs,
    /// It began, and nobody heard of it again.
    Lost,
    Failed,
    Done,
}

impl Fill {
    pub(super) fn of(note: Option<&DynRefresh>) -> Self {
        let Some(note) = note.filter(|n| n.started_at.is_some()) else {
            return Self::Never;
        };
        let runs = note.started_at > note.finished_at.max(note.failed_at);
        if runs {
            let old = chrono::Utc::now() - SILENT;
            return match note.started_at.is_some_and(|t| t < old) {
                true => Self::Lost,
                false => Self::Runs,
            };
        }
        if note.failed_at.is_some() {
            Self::Failed
        } else {
            Self::Done
        }
    }

    pub(super) const fn word(self) -> &'static str {
        match self {
            Self::Never => "never",
            Self::Runs => "runs",
            Self::Lost => "lost",
            Self::Failed => "failed",
            Self::Done => "done",
        }
    }
}

pub(super) fn time_text(t: Option<chrono::DateTime<chrono::Utc>>) -> Option<String> {
    t.map(|t| t.format("%Y-%m-%d %H:%M UTC").to_string())
}

/// The notes about every summary table; none when they cannot be read, as on
/// a database without them yet.
pub(super) async fn notes(page: &Page) -> Vec<DynRefresh> {
    use rustango::sql::FetcherPool as _;
    let all = DynRefresh::objects().fetch(page.pool()).await;
    all.unwrap_or_else(|e| {
        tracing::warn!(target: "rustango::dynmodels", error = %e, "the notes about refreshes");
        Vec::new()
    })
}

/// The card about the question on the page of `row`, whose spec is `stored` and
/// for people `spec`; null for what has none.
pub(super) async fn card(
    page: &Page,
    row: &DynTable,
    [stored, spec]: [&DynModelSpec; 2],
    all: &[DynTable],
) -> Value {
    let with_query = |s: &'_ DynModelSpec| s.source.as_ref().and_then(DynSource::query).cloned();
    let (Some(source), Some(q), Some(shown)) = (&spec.source, with_query(stored), with_query(spec))
    else {
        return Value::Null;
    };
    let (q, shown) = (&q, &shown);
    // Who may not see a table learns nothing of its columns.
    let open = page.may_ask_all(q);
    let named = |t: &DynIdent| {
        let found = all.iter().find(|r| r.name == t.as_str());
        found.map(|r| json!({ "label": page.label(r), "url": page.url_of(r, "") }))
    };
    let mut out = json!({
        "keep": keep_of(source), "open": open, "hidden": (q != shown).then_some(HIDDEN),
        "tables": q.tables().map(named).collect::<Vec<_>>(),
    });
    if open {
        let form = Question::of(shown);
        let word = |show: &str| {
            SHOWS
                .iter()
                .find(|(w, _)| *w == show)
                .map_or("", |(_, l)| *l)
        };
        let columns = form.columns.iter().map(|c| {
            let says = match (&*c.show, &*c.of) {
                ("value", of) => of.to_owned(),
                (show, "") => word(show).to_owned(),
                (show, of) => format!("{}: {of}", word(show)),
            };
            json!({ "name": c.name, "says": says })
        });
        out["columns"] = columns.collect();
        out["only"] = json!(form.only);
        out["having"] = json!(form.having);
        out["order"] = json!(form.order);
        out["limit"] = json!(form.limit);
        out["with_deleted"] = json!(form.deleted);
    }
    if !source.is_view() {
        // So can the name of a hidden column.
        let told = open && (q == shown || page.is_trusted());
        out["refresh"] = refresh_json(page, row, told).await;
    }
    out
}

async fn refresh_json(page: &Page, row: &DynTable, told: bool) -> Value {
    let notes = notes(page).await;
    let note = notes.iter().find(|n| n.summary_id == id_of(row));
    let fill = Fill::of(note);
    // The database's words can quote a value of a table behind it.
    let error = note.and_then(|n| n.error.as_ref()).filter(|_| told);
    #[cfg(feature = "schedules")]
    let times = timetable::json(page, row).await;
    #[cfg(not(feature = "schedules"))]
    let times = Value::Null;
    json!({
        "state": fill.word(), "at": time_text(note.and_then(|n| n.finished_at)),
        "began": time_text(note.and_then(|n| n.started_at)),
        "failed": time_text(note.and_then(|n| n.failed_at)),
        "rows": note.and_then(|n| n.row_count), "error": error,
        "after_import": note.is_some_and(|n| n.after_import),
        "may_import": page.console.can_import(), "times": times,
    })
}
