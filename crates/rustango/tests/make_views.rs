//! `make:views`: what it writes, where it mounts it, and what it refuses.
//! `make_views_pages_tri.rs` serves the pages it writes.

#![cfg(all(
    feature = "template_views",
    feature = "admin",
    feature = "config",
    feature = "tenancy"
))]

#[path = "support/made_views.rs"]
mod made_views;

use made_views::{Project, MAIN, URLS};
use rustango::sql::Auto;
use rustango::Model;

/// Nothing a form could fill.
#[derive(Model)]
#[rustango(table = "mv_bare")]
#[allow(dead_code)]
pub struct Bare {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
}

/// A key the user types, a required secret, and names Tera and Rust keep.
#[derive(Model)]
#[rustango(table = "mv_country", verbose_name_plural = "Countries")]
#[allow(dead_code)]
pub struct Country {
    #[rustango(primary_key, max_length = 2)]
    pub code: String,
    #[rustango(max_length = 40)]
    pub r#in: String,
    #[rustango(max_length = 40)]
    pub password: String,
}

#[derive(Model)]
#[rustango(table = "mv_vault")]
#[allow(dead_code)]
pub struct Vault {
    #[rustango(primary_key, max_length = 40)]
    pub token: String,
    #[rustango(max_length = 40)]
    pub label: String,
}

/// The admin serves it, no other page may.
#[derive(Model)]
#[rustango(table = "mv_closed", access = "admin_only")]
#[allow(dead_code)]
pub struct Closed {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 40)]
    pub label: String,
}

/// More fields than a list has columns.
#[derive(Model)]
#[rustango(table = "mv_wide")]
#[allow(dead_code)]
pub struct Wide {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub a_rather_long_name_1: i32,
    pub a_rather_long_name_2: i32,
    pub a_rather_long_name_3: i32,
    pub a_rather_long_name_4: i32,
    pub a_rather_long_name_5: i32,
    pub a_rather_long_name_6: i32,
    pub a_rather_long_name_7: i32,
    pub a_rather_long_name_8: i32,
}

const PAGES: [&str; 6] = [
    "templates/views_base.html",
    "templates/gadget_list.html",
    "templates/gadget_detail.html",
    "templates/gadget_form.html",
    "templates/gadget_confirm_delete.html",
    "src/gadget_views.rs",
];

/// Nothing changed on disk after a refusal.
fn untouched(p: &Project) {
    assert!(!p.dir.path().join("templates").exists());
    assert_eq!(p.read("src/lib.rs"), "pub mod models;\npub mod urls;\n");
    assert_eq!(p.read("src/main.rs"), MAIN);
    assert_eq!(p.read("src/urls.rs"), URLS);
}

#[test]
fn it_writes_the_pages_and_mounts_them() {
    let p = Project::new();
    p.write(
        "Dockerfile",
        "COPY . .\nFROM base\nCOPY migrations /app/migrations\nCOPY config /app/config\n",
    );
    let out = p.make_views(&["Gadget"]).unwrap();
    for file in PAGES {
        assert!(out.contains(&format!("wrote {file}")), "{file}: {out}");
        assert!(!p.read(file).is_empty(), "{file}");
    }
    assert!(p.read("src/lib.rs").contains("pub mod gadget_views;"));
    let call = ".try_nest_with(\"/gadget\", make_views::gadget_views::router)";
    let main = p.read("src/main.rs");
    assert!(main.contains(call), "{main}");
    assert!(
        main.find(call) < main.find(".with_health()"),
        "before the server runs: {main}"
    );
    assert!(p
        .read("Dockerfile")
        .contains("COPY migrations /app/migrations\nCOPY templates /app/templates\n"));
    assert!(out.contains("anyone can read /gadget"), "{out}");
    assert!(out.contains("left out, as secrets: api_key"), "{out}");
    assert!(!out.contains("cannot save"), "{out}");

    let module = p.read("src/gadget_views.rs");
    for (page, path) in [
        ("list", "/gadget"),
        ("create", "/gadget/new"),
        ("detail", "/gadget/{pk}"),
        ("update", "/gadget/{pk}/edit"),
        ("delete", "/gadget/{pk}/delete"),
    ] {
        let line = format!("rustango::register_url!(\"gadget-{page}\", \"{path}\");");
        assert!(module.contains(&line), "{line}: {module}");
    }
    assert!(module.contains("use crate::models::Gadget;"), "{module}");
    assert!(
        module.contains("admin_login(pool)?.protect(writes)"),
        "{module}"
    );
    assert!(module.contains(".success_url(\"gadget-list\")"), "{module}");
    assert!(!module.contains('@'), "an unfilled mark: {module}");
    for page in &PAGES[..5] {
        let html = p.read(page);
        assert!(!html.contains("@T:") && !html.contains("@R"), "{html}");
        assert!(!html.contains("api_key"), "a secret in {page}: {html}");
    }
    assert!(p
        .read(PAGES[0])
        .contains("href=\"/admin/__static__/theme.css\""));
}

/// Shown: all but secrets. Asked for: what a visitor may set.
#[test]
fn it_picks_the_fields() {
    let p = Project::new();
    p.make_views(&["Gadget"]).unwrap();
    assert_eq!(
        p.list("EDITABLE"),
        [
            "name", "status", "active", "size", "weight", "made_on", "notes", "extra", "checked",
            "owner_id"
        ]
    );
    let shown = p.list("SHOWN");
    for f in ["id", "score", "created_at"] {
        assert!(shown.iter().any(|s| s == f), "{f}: {shown:?}");
    }
    assert!(!shown.iter().any(|s| s == "api_key"), "{shown:?}");
    assert_eq!(
        p.list("LISTED"),
        ["id", "name", "status", "active", "size", "weight"]
    );
}

#[test]
fn a_model_with_many_fields_keeps_a_narrow_list() {
    let p = Project::new();
    p.make_views(&["Wide"]).unwrap();
    let list = p.read("templates/mv_wide_list.html");
    assert_eq!(list.matches("<th").count() - 1, 6, "{list}");
    let detail = p.read("templates/mv_wide_detail.html");
    assert_eq!(detail.matches("<dt>").count(), 9, "{detail}");
    // Long lists of names go one per line, as rustfmt has them.
    let module = p.read("src/wide_views.rs");
    assert!(
        module.contains("&[\n    \"a_rather_long_name_1\",\n"),
        "{module}"
    );
}

/// A typed key is in the create form; a required secret is reported.
#[test]
fn a_natural_key_and_a_required_secret() {
    let p = Project::new();
    let out = p.make_views(&["Country"]).unwrap();
    let module = p.read("src/country_views.rs");
    assert!(
        module.contains("EDITABLE: &[&str] = &[\"code\", \"in\"];"),
        "{module}"
    );
    assert!(out.contains("left out, as secrets: password"), "{out}");
    assert!(
        out.contains("cannot save yet: nothing sets password"),
        "{out}"
    );
    let detail = p.read("templates/mv_country_detail.html");
    assert!(detail.contains("{{ object[\"in\"] }}"), "{detail}");
    assert!(detail.contains("key=\"Countries\""), "{detail}");
    assert!(detail.contains("pk=object.code"), "{detail}");
}

/// Tenant mode: one router in `urls.rs`, a permission on each page.
#[test]
fn tenant_pages_check_permissions() {
    let p = Project::new();
    let out = p.make_views(&["Gadget", "--tenant"]).unwrap();
    let module = p.read("src/gadget_views.rs");
    assert_eq!(module.matches(".permissions_for_model()").count(), 5);
    assert_eq!(module.matches(".tenant_router(\"/gadget\"").count(), 5);
    assert!(!module.contains(".allow_anonymous()"), "{module}");
    assert!(
        module.contains(".route_layer(login_required(\"/login\"))"),
        "{module}"
    );
    let urls = p.read("src/urls.rs");
    assert!(
        urls.contains(".merge(crate::gadget_views::router())"),
        "{urls}"
    );
    assert_eq!(p.read("src/main.rs"), MAIN);
    assert!(out.contains("gadget.view, gadget.add"), "{out}");
    assert!(p
        .read("templates/views_base.html")
        .contains("href=\"/_static/theme.css\""));

    // The project's own features pick the mode; the flag overrides them.
    let tenancy = |p: &Project| {
        let manifest = p.read("Cargo.toml").replace(
            "\"0.99\"",
            "{ version = \"0.99\", features = [\"tenancy\"] }",
        );
        p.write("Cargo.toml", &manifest);
    };
    let p = Project::new();
    tenancy(&p);
    let out = p.make_views(&["Gadget"]).unwrap();
    assert!(out.contains("make:views: auto-detected tenancy"), "{out}");
    assert!(p.read("src/gadget_views.rs").contains("tenant_router"));
    let p = Project::new();
    tenancy(&p);
    p.make_views(&["Gadget", "--no-tenant"]).unwrap();
    assert!(p.read("src/gadget_views.rs").contains(".protect(writes)"));
}

/// Any file in the way stops the run before it writes one.
#[test]
fn it_overwrites_nothing() {
    for file in &PAGES[1..] {
        let p = Project::new();
        p.write(file, "mine");
        let err = p.make_views(&["Gadget"]).unwrap_err();
        assert!(err.contains(file) && err.contains("overwrite"), "{err}");
        assert_eq!(p.read(file), "mine");
        for other in PAGES.iter().filter(|f| *f != file) {
            assert_eq!(p.read(other), "", "{file} stops {other}");
        }
        assert_eq!(p.read("src/main.rs"), MAIN);
    }
    // The layout is shared: the project's own one stays.
    let p = Project::new();
    p.write(PAGES[0], "my layout");
    let out = p.make_views(&["Gadget"]).unwrap();
    assert!(out.contains("kept templates/views_base.html"), "{out}");
    assert_eq!(p.read(PAGES[0]), "my layout");
    let err = p.make_views(&["Gadget"]).unwrap_err();
    assert!(err.contains("overwrite"), "a second run: {err}");
}

#[test]
fn it_refuses_a_model_it_cannot_serve() {
    let framework = "rustango_admin_users";
    for (args, says) in [
        (&["Ghost"][..], "Gadget"),
        (&["Ghost"], "src/models.rs"),
        // The framework's own model is not the project's.
        (&["AdminUser"], "no model `AdminUser`"),
        (&["Bare"], "no field of `Bare`"),
        (&["Vault"], "is a secret"),
        (&["Closed"], "only the admin serves `mv_closed`"),
        (&["gadget"], "not a valid Rust type name"),
        (&["Gadget", "Bare"], "unexpected positional"),
        (&["Gadget", "--model", "Bare"], "without --model"),
        (&["Gadget", "--force"], "unknown flag"),
        (&["../Gadget"], "not a valid"),
        (&[], "name is required"),
    ] {
        let p = Project::new();
        let err = p.make_views(args).unwrap_err();
        assert!(err.contains(says), "{args:?}: {err}");
        assert!(!err.contains(framework), "{err}");
        untouched(&p);
    }
}

/// Without a place to mount it, the line to add is printed.
#[test]
fn it_prints_the_mount_it_cannot_make() {
    let p = Project::new();
    p.write("src/main.rs", "fn main() {}\n");
    p.write("Dockerfile", "FROM scratch\n");
    let out = p.make_views(&["Gadget"]).unwrap();
    assert!(out.contains("add this to src/main.rs"), "{out}");
    assert!(
        out.contains(".try_nest_with(\"/gadget\", make_views::gadget_views::router)"),
        "{out}"
    );
    assert!(out.contains("Dockerfile: copy `templates`"), "{out}");
    let p = Project::new();
    p.write("src/urls.rs", "// mine\n");
    let out = p.make_views(&["Gadget", "--tenant"]).unwrap();
    assert!(
        out.contains(".merge(crate::gadget_views::router())"),
        "{out}"
    );
}

/// The stylesheet follows the project's settings.
#[test]
fn the_theme_link_follows_the_settings() {
    let p = Project::new();
    p.write(
        "config/default.toml",
        "[admin]\nurl_prefix = \"/office\"\n[routes]\nstatic_url = \"/files\"\nlogin_url = \"/enter\"\n",
    );
    p.make_views(&["Gadget"]).unwrap();
    let base = p.read("templates/views_base.html");
    assert!(base.contains("/office/__static__/theme.css"), "{base}");
    let p2 = Project::new();
    p2.write("config/default.toml", &p.read("config/default.toml"));
    p2.make_views(&["Gadget", "--tenant"]).unwrap();
    let base = p2.read("templates/views_base.html");
    assert!(base.contains("\"/files/theme.css\""), "{base}");
    let module = p2.read("src/gadget_views.rs");
    assert!(module.contains("login_required(\"/enter\")"), "{module}");
}

/// Every template loads, with every name it calls.
#[test]
fn the_templates_load() {
    for args in [&["Gadget"][..], &["Gadget", "--tenant"]] {
        let p = Project::new();
        p.make_views(args).unwrap();
        assert_eq!(p.tera().get_template_names().count(), 5);
    }
}
