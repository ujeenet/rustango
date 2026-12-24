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
    golden(name, &page);
    page
}

/// The page as it was agreed. `RUSTANGO_BLESS_CONSOLE=1` writes the files anew.
fn golden(name: &str, page: &str) {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden");
    let file = dir.join(format!("console__{name}"));
    if std::env::var_os("RUSTANGO_BLESS_CONSOLE").is_some() {
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&file, page).unwrap();
    }
    let agreed = std::fs::read_to_string(&file).unwrap_or_default();
    assert!(agreed == page, "{} differs from the page", file.display());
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
    let detail = json!({
        "id": 1, "ready": false, "used_by": [{ "label": "<b>", "url": "/admin/dyn_table/2" }],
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
