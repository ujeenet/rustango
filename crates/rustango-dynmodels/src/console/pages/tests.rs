use super::super::form::{Form, Line, KINDS, ON_DELETE};
use super::*;
use std::fs;

fn filled(name: &str, values: Value) -> String {
    filled_as(name, name, values)
}

fn filled_as(name: &str, agreed: &str, mut values: Value) -> String {
    values["base"] = json!("/admin/dyn_table");
    values["here"] = json!("/admin/dyn_table/1");
    values["csrf"] = json!("");
    values["nonce"] = json!("");
    values["error"] = json!("No <b>.");
    values["version"] = json!(1);
    values["name"] = json!("ud_t");
    values["label"] = json!("<b>");
    values["choices"] = json!(sharing::CHOICES);
    let page = fill(name, &values).unwrap();
    assert!(!page.contains("<b>"), "{name}: {page}");
    golden(agreed, &page);
    page
}

/// The page as it was agreed. `RUSTANGO_BLESS_CONSOLE=1` writes the files anew.
fn golden(name: &str, page: &str) {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
    let file = dir.join(format!("console__{name}"));
    if std::env::var_os("RUSTANGO_BLESS_CONSOLE").is_some() {
        fs::create_dir_all(&dir).unwrap();
        fs::write(&file, page).unwrap();
    }
    let agreed = fs::read_to_string(&file).unwrap_or_default();
    assert!(agreed == page, "{} differs from the page", file.display());
}

/// One broken template would close every page.
#[test]
fn every_template_parses_and_escapes() {
    let row = json!({ "url": "/", "label": "<b>", "name": "ud_t", "ready": true, "columns": 2,
                      "rows_url": "/", "fill": "failed", "at": "now" });
    let list = json!({
        "tables": [&row], "views": [&row], "summaries": [&row], "may_add": true,
        "imports": [{ "url": "/", "name": "<b>", "table": "<b>", "at": "now", "state": "Done" }],
        "now": [{ "url": "/", "label": "<b>", "bad": true, "says": "<b>" }],
    });
    assert!(filled("list.html", list).contains("&lt;b&gt;"));
    filled_as(
        "list.html",
        "list_empty.html",
        json!({ "tables": [], "views": [], "summaries": [], "imports": [],
                                "now": [], "may_add": true }),
    );
    let mut form = Form::blank();
    form.lines[0].kind = "decimal".to_owned();
    let roles = json!({ "roles": [
        { "id": 1, "name": "<b>", "mine": false, "choice": "view", "held": ["view"] },
        { "id": 2, "name": "Mine", "mine": true, "choice": "keep", "held": ["add"] },
    ], "cut": true, "new": true, "from": 1, "to": 2, "total": 5, "page": 1, "before": null,
       "after": null });
    let new = json!({
        "f": form, "kinds": KINDS, "targets": [], "prefix": "ud_", "sharing": &roles,
    });
    let page = filled("new.html", new);
    assert!(
        page.contains(r#"<option value="decimal" selected>"#),
        "{page}"
    );
    assert!(page.contains(r#"<option value="view" selected>"#), "{page}");
    let mut turned = roles;
    turned["new"] = json!(false);
    turned["page"] = json!(2);
    turned["before"] = json!("/admin/dyn_table/1?roles=1#sharing");
    turned["after"] = json!("/admin/dyn_table/1?roles=3#sharing");
    let mut detail = json!({
        "id": 1, "ready": false, "plain": true, "what": "table", "question": null,
        "ask_url": "/", "used_by": [{ "label": "<b>", "url": "/admin/dyn_table/2" }],
        "columns": [
            { "name": "id", "kind": "Whole number", "link": null, "key": true, "required": true,
              "unique": false, "default": null, "choices": [] },
            { "name": "supplier", "kind": "Link", "key": false, "required": true, "unique": true,
              "link": { "label": "<b>", "url": "/admin/dyn_table/2", "on_delete": "Deleted together" },
              "default": null, "choices": [] },
            { "name": "state", "kind": "Text, up to 9", "link": null, "key": false,
              "required": false, "unique": false, "default": "<b>", "choices": ["<b>", "used"] },
        ],
        "indexes": [{ "name": "ud_t_idx", "columns": ["state"], "unique": true, "only": "<b>" }],
        "checks": [{ "name": "ud_t_ok", "text": "<b>" }],
        "history": [{ "who": "<b>", "at": "now", "said": ["<b>"] }], "sharing": turned,
        "add_url": "/admin/ud_t/new", "rows_url": "/admin/ud_t", "may_change": true,
        "may_drop": true, "may_finish": true, "being_made": false,
    });
    filled("detail.html", detail.clone());
    detail["plain"] = json!(false);
    detail["what"] = json!("summary table");
    detail["question"] = json!({
        "keep": "summary", "open": true, "tables": [{ "label": "<b>", "url": "/" }, null],
        "columns": [{ "name": "n", "says": "<b>" }], "only": ["<b>", "a > 1"], "having": [""],
        "order": [{ "name": "n", "desc": true }], "limit": "10", "with_deleted": true,
        "refresh": {
            "state": "failed", "at": "now", "failed": "now", "rows": 3, "error": "<b>",
            "after_import": true, "may_import": true, "times": {
                "every": "week", "own": false, "on": true, "next": "now", "url": "/", "zone": "<b>",
                "time": "03:00", "day": 1, "days": ["Sunday", "Monday"],
                "all": [["never", "Not by itself"], ["week", "Every week"]],
            },
        },
    });
    filled_as("detail.html", "detail_summary.html", detail);
    filled(
        "rename.html",
        json!({ "new_label": "<b>", "new_name": "<b>" }),
    );
    let drop = json!({ "rows": 2, "used_by": [{ "label": "<b>", "url": "/" }], "hidden": 1,
                       "what": "table" });
    filled("drop.html", drop);
    let column = json!({
        "l": Line::default(), "kinds": KINDS, "targets": [], "on_delete": ON_DELETE,
        "column": null, "is_text": true, "is_link": true, "has_size": true, "lossy": true,
    });
    filled("column.html", column);
    let drop = json!({ "column": "city", "kind": "Text", "used_by": ["index <b>"] });
    filled("drop_column.html", drop);
    let the = json!({
        "text": "<b>", "wrong": { "why": "<b>", "before": "1 + ", "word": "<b>", "after": "" },
        "look": { "head": ["<b>"], "title": "Result", "rows": [["<b>", ""]] },
        "columns": [{ "name": "city", "kind": "Text" }], "functions": [["round(<b>)", "<b>"]],
    });
    let index = json!({ "picked": ["", ""], "unique": false, "columns": ["city"], "box": &the });
    filled("index.html", index);
    let rule = json!({
        "f": super::super::form::RuleForm::default(), "columns": ["city"],
        "tests": super::super::form::TESTS, "box": &the,
    });
    filled("rule.html", rule);
    let calculated = json!({
        "box": &the, "column": null, "new_name": "<b>", "gives": "Text", "l": { "name": null },
        "may_drop": false,
    });
    filled("calculated.html", calculated);
    let export = json!({
        "to": "/admin/ud_t/__data/export.csv", "kept": [["q", "<b>"]], "count": 2,
        "splits": rows::splits(), "list": "/admin/ud_t",
    });
    filled("export.html", export);
    let problems = json!([{ "line": 3, "column": "<b>", "why": "<b>" }]);
    let import = json!({
        "to": "/admin/ud_t/__data/import", "missing": null, "limit": "20 MB",
        "list": "/admin/ud_t",
        "recent": [{ "name": "<b>", "url": "/", "state": "Done", "at": "now" }],
    });
    filled("import.html", import);
    let columns = json!({
        "to": "/", "file": "<b>", "size": "1 KB", "splits": rows::splits(), "split": "comma",
        "columns": [{ "n": 0, "header": "<b>", "to": "city", "example": ["<b>"] }],
        "fields": [{ "name": "city", "needed": true }], "keys": ["a,b"], "by": "a,b",
        "keep_good": false, "looked": true, "checked": 2, "all": true, "wrong_rows": 1,
        "problems": &problems,
    });
    filled("import_columns.html", columns);
    let status = json!({
        "to": "/", "new": "/", "file": "<b>", "state": "failed", "runs": false,
        "silent": false, "percent": 10, "why": "<b>", "saved": 1, "refused": 1, "rows": 2,
        "problems": problems, "by": "", "more": 1, "may_choose": true, "may_keep": true,
        "list": "/admin/ud_t",
    });
    filled("import_status.html", status);
    let link = json!({ "left": "", "right": "", "targets": [], "sharing": null });
    filled("link.html", link);
    let from = json!({ "tables": [{ "name": "ud_t", "label": "<b>" }], "keep": "summary" });
    filled("question_from.html", from);
    let mut ask = super::super::question::Question::blank("ud_t");
    ask.keep = "summary".to_owned();
    ask.links = vec![Default::default()];
    ask.links[0].path = "city_id".to_owned();
    ask.links[0].name = "city".to_owned();
    ask.columns[0].of = "<b>".to_owned();
    ask.columns[0].show = "sum".to_owned();
    ask.columns[0].name = "<b>".to_owned();
    let question = json!({
        "f": ask, "wrong": "c0_of", "shows": super::super::question::SHOWS, "from": "<b>",
        "links": [[{ "path": "city_id", "label": "<b>" }]], "may_link": true, "may_delete": true,
        "box": { "columns": [{ "name": "city", "kind": "Text" }], "functions": [["round(<b>)", "<b>"]] },
        "look": { "head": [{ "name": "<b>", "kind": "Text" }], "rows": [["<b>"], [""]] },
        "prefix": "ud_", "sharing": null, "to": "/", "back": "/", "is_new": true,
    });
    let page = filled("question.html", question);
    assert!(page.contains(r#"aria-invalid="true""#), "{page}");
}

#[test]
fn a_size_is_rounded() {
    for (n, text) in [
        (900, "900 bytes"),
        (1_500, "1 KB"),
        (1_600, "2 KB"),
        ((1 << 20) - 1, "1 MB"),
        ((2 << 20) - 1, "2 MB"),
        (20 << 20, "20 MB"),
    ] {
        assert_eq!(import::size_text(n), text, "{n}");
    }
}
