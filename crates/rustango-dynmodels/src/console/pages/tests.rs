use super::super::form::{Form, Line, KINDS, ON_DELETE};
use super::*;

fn filled(name: &str, mut values: Value) -> String {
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
    page
}

/// One broken template would close every page.
#[test]
fn every_template_parses_and_escapes() {
    let list = json!({ "rows": [{ "id": 1, "label": "<b>", "name": "ud_t", "columns": 2 }] });
    assert!(filled("list.html", list).contains("&lt;b&gt;"));
    let mut form = Form::blank();
    form.lines[0].kind = "decimal".to_owned();
    let roles = json!({ "roles": [
        { "id": 1, "name": "<b>", "mine": false, "choice": "view", "held": ["view"] },
        { "id": 2, "name": "Mine", "mine": true, "choice": "keep", "held": ["add"] },
    ] });
    let new = json!({
        "f": form, "kinds": KINDS, "targets": [], "prefix": "ud_", "sharing": roles,
    });
    let page = filled("new.html", new);
    assert!(
        page.contains(r#"<option value="decimal" selected>"#),
        "{page}"
    );
    assert!(page.contains(r#"<option value="view" selected>"#), "{page}");
    let detail = json!({
        "id": 1, "ready": true, "columns": [], "indexes": [], "checks": [], "used_by": [],
        "history": [{ "who": "<b>", "at": "now", "said": ["<b>"] }], "sharing": roles,
        "add_url": null, "rows_url": null, "may_change": true, "may_drop": true,
        "may_finish": false, "being_made": false,
    });
    filled("detail.html", detail);
    filled(
        "rename.html",
        json!({ "new_label": "<b>", "new_name": "<b>" }),
    );
    let drop = json!({ "rows": 2, "used_by": [{ "label": "<b>", "url": "/" }], "hidden": 1 });
    filled("drop.html", drop);
    let column = json!({
        "l": Line::default(), "kinds": KINDS, "targets": [], "on_delete": ON_DELETE,
        "column": null, "is_text": true, "is_link": true, "has_size": true, "lossy": true,
    });
    filled("column.html", column);
    let drop = json!({ "column": "city", "kind": "Text", "used_by": ["index <b>"] });
    filled("drop_column.html", drop);
    let index = json!({ "picked": ["", ""], "unique": false, "columns": ["city"] });
    filled("index.html", index);
    let rule = json!({
        "f": super::super::form::RuleForm::default(), "columns": ["city"],
        "tests": super::super::form::TESTS,
    });
    filled("rule.html", rule);
    let link = json!({ "left": "", "right": "", "targets": [], "sharing": null });
    filled("link.html", link);
}
