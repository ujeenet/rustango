//! The start page "Warehouse": tables, views, summary tables and imports,
//! with what is running or went wrong above them.

use rustango::sql::FetcherPool as _;

use super::super::uploads::id_of as upload_id;
use super::import::state_text;
use super::questions::{notes, time_text, Fill};
use super::table::shown_columns;
use super::*;
use crate::{DynSource, DynUpload, DynUploadState};

/// The newest imports it lists.
const IMPORTS: usize = 10;

pub(super) async fn show(page: Page) -> Answer {
    let all = page.all().await?;
    let mut tables = Vec::new();
    let mut views = Vec::new();
    let mut summaries = Vec::new();
    let mut now = Vec::new();
    let is_summary = |t: &DynTable| t.kind == "summary";
    let notes = match all.iter().any(is_summary) {
        true => notes(&page).await,
        false => Vec::new(),
    };
    let hidden = page.hidden().await?;
    for t in &all {
        let spec = t.table_spec().ok().map(|s| hidden.mark(s));
        let ready = t.state == DynState::Ready;
        let mut one = json!({
            "url": page.url_of(t, ""), "label": page.label(t), "name": t.name, "ready": ready,
            "columns": spec.as_ref().map(|s| shown_columns(s).count()),
            "rows_url": (ready && page.ctx.holds(&t.name, "view"))
                .then(|| page.ctx.url(&format!("/{}", t.name))),
        });
        let mut tell = |bad: bool, says: &str| {
            now.push(json!({
                "bad": bad, "label": page.label(t), "url": page.url_of(t, ""), "says": says,
            }));
        };
        if !ready {
            tell(true, "The last change is not finished.");
        }
        let source = spec.as_ref().and_then(|s| s.source.as_ref());
        if !source.is_some_and(|s| matches!(s, DynSource::Summary(_))) {
            match source {
                None | Some(DynSource::OldRows(_)) => tables.push(one),
                Some(_) => views.push(one),
            }
            continue;
        }
        let note = notes.iter().find(|n| n.summary_id == id_of(t));
        let fill = Fill::of(note);
        match fill {
            Fill::Runs => tell(false, "It is being refreshed."),
            Fill::Lost => tell(true, "A refresh began and did not end."),
            Fill::Failed => tell(true, "The last refresh failed. The older rows are shown."),
            Fill::Never => tell(true, "It is empty: nobody refreshed it yet."),
            Fill::Done => {}
        }
        one["fill"] = json!(fill.word());
        one["at"] = json!(time_text(note.and_then(|n| n.finished_at)));
        summaries.push(one);
    }
    let imports = imports(&page, &all).await;
    for (state, one) in &imports {
        let (bad, says) = match state {
            DynUploadState::Waiting => (false, "An import waits for a worker."),
            DynUploadState::Running => (false, "An import is running."),
            DynUploadState::Failed => (true, "An import stopped."),
            _ => continue,
        };
        now.push(json!({
            "bad": bad, "label": one["name"], "url": one["url"], "says": says,
        }));
    }
    let imports: Vec<Value> = imports.into_iter().map(|(_, one)| one).collect();
    let values = json!({
        "tables": tables, "views": views, "summaries": summaries, "imports": imports, "now": now,
        "may_add": page.ctx.holds(TABLE, "add"),
    });
    page.render("list.html", HOME, values)
}

/// The newest imports this user may open.
async fn imports(page: &Page, all: &[DynTable]) -> Vec<(DynUploadState, Value)> {
    if !page.console.can_import() {
        return Vec::new();
    }
    let newest = DynUpload::objects().order_by(&[("id", true)]).limit(200);
    let newest = newest.fetch(page.pool()).await.unwrap_or_else(|e| {
        tracing::warn!(target: "rustango::dynmodels", error = %e, "the imports");
        Vec::new()
    });
    let one = |u: &DynUpload| {
        let t = all.iter().find(|t| id_of(t) == u.table_id)?;
        if !page.owns(u) || !page.ctx.holds(&t.name, "add") {
            return None;
        }
        let url = format!("/{}/__data/import/{}", t.name, upload_id(u));
        let at = u.created_at.get().copied();
        let one = json!({
            "name": u.name, "table": page.label(t), "url": page.ctx.url(&url),
            "state": state_text(u.state), "at": time_text(at),
        });
        Some((u.state, one))
    };
    newest.iter().filter_map(one).take(IMPORTS).collect()
}
