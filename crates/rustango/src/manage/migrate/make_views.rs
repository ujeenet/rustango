//! `make:views`: the five HTML pages of one model, with their templates.

use super::*;
use crate::core::{FieldSchema, FieldType, ModelSchema, WriteKind};
use crate::migrate::scaffold;

/// The layout every generated page extends; the first run writes it.
const LAYOUT: (&str, &str) = ("views_base.html", include_str!("views_templates/base.html"));

/// `<table>` + suffix is the name each view looks for by default.
const PAGES: &[(&str, &str)] = &[
    ("_list.html", include_str!("views_templates/list.html")),
    ("_detail.html", include_str!("views_templates/detail.html")),
    ("_form.html", include_str!("views_templates/form.html")),
    (
        "_confirm_delete.html",
        include_str!("views_templates/confirm_delete.html"),
    ),
];

/// Columns of the list page; the detail page has them all.
const LIST_COLUMNS: usize = 6;

pub(super) fn make_views_cmd<W: Write>(
    args: &[String],
    w: &mut W,
    has_feature: impl Fn(&str) -> bool,
) -> Result<(), MigrateError> {
    let (tenant, args) = split_tenant_flags("make:views", args, w)?;
    // Before the feature check, so `--help` answers in every build.
    let (name, model, crate_root) = parse_name_and_model_as(&args, NameShape::Model)?;
    refuse_without_html(tenant, has_feature)?;
    if model.is_some() {
        return Err(invalid(
            "make:views names the model itself: `make:views Post`, without --model",
        ));
    }
    let model = ModelRef::resolve(&name, Path::new("src"));
    let app_crate = project_crate_name();
    let schema = registered_model(&model, &app_crate, registered_models())
        .ok_or_else(|| not_compiled_in(&model.name, &app_crate))?;
    let plan = Plan::new(schema, &model.name)?;

    // Every refusal comes before the first file, so a failed run writes nothing.
    let module_file = format!("{}.rs", plan.module);
    refuse_overwrite(&Path::new("src").join(&module_file))?;
    let templates = Path::new("templates");
    for (suffix, _) in PAGES {
        refuse_overwrite(&templates.join(format!("{}{suffix}", plan.schema.table)))?;
    }

    let site = Site::of_project();
    let body = if tenant {
        tenant_module(&plan, &model, &crate_root, &site.login_url)
    } else {
        pool_module(&plan, &model, &crate_root)
    };
    write_generated(w, &module_file, body)?;
    std::fs::create_dir_all(templates)?;
    let theme = if tenant {
        &site.tenant_theme
    } else {
        &site.admin_theme
    };
    let layout = templates.join(LAYOUT.0);
    if layout.exists() {
        writeln!(w, "kept {}", layout.display())?;
    } else {
        let html = LAYOUT
            .1
            .replace("@APP@", &app_crate)
            .replace("@THEME@", theme);
        std::fs::write(&layout, html)?;
        writeln!(w, "wrote {}", layout.display())?;
    }
    for (suffix, source) in PAGES {
        let path = templates.join(format!("{}{suffix}", plan.schema.table));
        std::fs::write(&path, plan.fill(source))?;
        writeln!(w, "wrote {}", path.display())?;
    }

    mount(w, &plan, tenant, &app_crate)?;
    ship_templates(w)?;
    plan.report_left_out(w)
}

fn invalid(message: impl Into<String>) -> MigrateError {
    MigrateError::Validation(message.into())
}

/// HTML pages need Tera, and the guard on the writes needs a login. The api
/// template has neither.
fn refuse_without_html(
    tenant: bool,
    has_feature: impl Fn(&str) -> bool,
) -> Result<(), MigrateError> {
    let needed: &[&str] = if tenant {
        &["template_views", "tenancy"]
    } else {
        &["template_views", "admin", "config"]
    };
    let missing: Vec<String> = needed
        .iter()
        .filter(|f| !has_feature(f))
        .map(|f| format!("`{f}`"))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    Err(invalid(format!(
        "make:views: this project cannot serve the pages: its rustango dependency lacks {}. \
         The api template has no HTML and no login. For JSON use `make:viewset`; for pages \
         start from `cargo rustango new <name> --template fullstack`",
        missing.join(", ")
    )))
}

fn not_compiled_in(name: &str, app_crate: &str) -> MigrateError {
    let own = format!("{app_crate}::");
    let mut known: Vec<&str> = registered_models()
        .into_iter()
        .filter(|(path, _, _)| *path == app_crate || path.starts_with(&own))
        .map(|(_, model, _)| model)
        .collect();
    known.sort_unstable();
    let known = if known.is_empty() {
        "this project has no models yet".to_owned()
    } else {
        format!("the project's models: {}", known.join(", "))
    };
    invalid(format!(
        "make:views reads the model's fields, and no model `{name}` is compiled in ({known}). \
         Add it to src/models.rs first; two models of one name need the path, \
         like `blog::models::{name}`"
    ))
}

/// What the generated files say about one model.
struct Plan {
    schema: &'static ModelSchema,
    pk: &'static FieldSchema,
    /// `blog_post_views`, the module.
    module: String,
    /// `blog-post`, the start of the route names.
    route: String,
    shown: Vec<&'static FieldSchema>,
    left_out: Vec<&'static str>,
}

impl Plan {
    fn new(schema: &'static ModelSchema, model: &str) -> Result<Self, MigrateError> {
        let table = schema.table;
        if !crate::core::table_policy::is_open(schema) {
            return Err(invalid(format!(
                "make:views: only the admin serves `{table}`, so it gets no pages of its own"
            )));
        }
        let url_safe = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.');
        if !table.chars().all(url_safe) {
            return Err(invalid(format!(
                "make:views: the pages answer at `/{table}`, and that is no plain URL path"
            )));
        }
        let mut keys = schema.fields.iter().filter(|f| f.primary_key);
        let (Some(pk), None) = (keys.next(), keys.next()) else {
            return Err(invalid(format!(
                "make:views: `{model}` needs one primary key column, which each page's address names"
            )));
        };
        let (shown, left_out) = viewset_fields(schema);
        if left_out.contains(&pk.name) {
            return Err(invalid(format!(
                "make:views: the primary key `{}` of `{model}` is a secret, and every address would show it",
                pk.name
            )));
        }
        let snake = pascal_to_snake(model);
        let plan = Self {
            schema,
            pk,
            module: format!("{snake}_views"),
            route: snake.replace('_', "-"),
            shown: shown.iter().filter_map(|n| schema.field(n)).collect(),
            left_out,
        };
        if plan.editable().is_empty() {
            return Err(invalid(format!(
                "make:views: no field of `{model}` is for a form to fill, so there is nothing to create or edit"
            )));
        }
        #[cfg(feature = "template_views")]
        for page in ["list", "detail", "create", "update", "delete"] {
            let name = format!("{}-{page}", plan.route);
            if crate::http::urls::route_params(&name).is_ok() {
                return Err(invalid(format!(
                    "make:views: the route name `{name}` is taken already"
                )));
            }
        }
        Ok(plan)
    }

    /// The fields the forms ask for: the pages' own, minus what the server sets.
    fn editable(&self) -> Vec<&'static FieldSchema> {
        self.shown
            .iter()
            .copied()
            .filter(|f| {
                f.accepts_input(WriteKind::Insert)
                    && self.schema.soft_delete_column != Some(f.column)
            })
            .collect()
    }

    /// The key, the display field, then the first short ones.
    fn listed(&self) -> Vec<&'static FieldSchema> {
        let display = self.display();
        let mut out = vec![self.pk];
        out.extend(display);
        let rest = self.shown.iter().copied().filter(|f| {
            !f.primary_key && display.is_none_or(|d| d.name != f.name) && fits_a_cell(f)
        });
        out.extend(rest.take(LIST_COLUMNS.saturating_sub(out.len())));
        out
    }

    /// The field that names a row, when it is not the key and not a secret.
    fn display(&self) -> Option<&'static FieldSchema> {
        let field = self.schema.display_field()?;
        (!field.primary_key && self.shown.iter().any(|f| f.name == field.name)).then_some(field)
    }

    /// `source` with its `@…@` marks filled in.
    fn fill(&self, source: &str) -> String {
        let listed = self.listed();
        let head: Vec<String> = listed
            .iter()
            .map(|f| {
                let class = num_class(f);
                format!("          <th{class}>{}</th>", translated(&label(f)))
            })
            .collect();
        let cells: Vec<String> = listed.iter().map(|f| self.list_cell(f)).collect();
        let rows: Vec<String> = self
            .shown
            .iter()
            .map(|f| {
                format!(
                    "    <dt>{}</dt>\n    <dd>{}</dd>",
                    translated(&label(f)),
                    value(f, "object")
                )
            })
            .collect();
        let editable = self.editable();
        let labels: Vec<String> = editable
            .iter()
            .map(|f| format!("{}: {}", tera_str(f.name), tera_str(&label(f))))
            .collect();
        let choices: Vec<String> = editable
            .iter()
            .filter_map(|f| {
                let pairs: Vec<String> = f
                    .choices?
                    .iter()
                    .map(|(v, l)| format!("[{}, {}]", tera_str(v), tera_str(l)))
                    .collect();
                Some(format!("{}: [{}]", tera_str(f.name), pairs.join(", ")))
            })
            .collect();
        let pk = format!("#{{{{ {} }}}}", attr("object", self.pk));
        let heading = match self.display() {
            Some(f) => format!(
                "{{% if {0} %}}{{{{ {0} }}}}{{% else %}}{pk}{{% endif %}}",
                attr("object", f)
            ),
            None => pk,
        };
        let filled = source
            .replace("@LIST_HEAD@", &head.join("\n"))
            .replace("@LIST_CELLS@", &cells.join("\n"))
            .replace("@DETAIL_ROWS@", &rows.join("\n"))
            .replace("@LABELS@", &labels.join(", "))
            .replace("@CHOICES@", &choices.join(", "))
            .replace("@HEADING@", &heading)
            .replace("object.@PK@", &attr("object", self.pk))
            .replace("@ROUTE@", &self.route)
            .replace("@T:SINGULAR@", &translated(self.schema.display_label()))
            .replace(
                "@T:PLURAL@",
                &translated(&self.schema.display_label_plural()),
            );
        translate_marks(&filled)
    }

    /// The key and the display field link to the row's own page.
    fn list_cell(&self, field: &FieldSchema) -> String {
        let link = |inner: String| {
            format!(
                "<a href=\"{{{{ url(name=\"{}-detail\", pk={}) }}}}\">{inner}</a>",
                self.route,
                attr("row", self.pk)
            )
        };
        let mut shown = value(field, "row");
        if field.primary_key || self.display().is_some_and(|d| d.name == field.name) {
            shown = link(shown);
        }
        let class = if field.primary_key {
            " class=\"id\""
        } else {
            num_class(field)
        };
        format!("          <td{class}>{shown}</td>")
    }

    fn report_left_out<W: Write>(&self, w: &mut W) -> Result<(), MigrateError> {
        if !self.left_out.is_empty() {
            writeln!(w, "  left out, as secrets: {}", self.left_out.join(", "))?;
        }
        let editable = self.editable();
        let unset: Vec<&str> = self
            .schema
            .fields
            .iter()
            .filter(|f| {
                !(f.nullable || f.auto || f.is_auto_timestamp())
                    && f.default.is_none()
                    && f.generated_as.is_none()
                    && !editable.iter().any(|e| e.name == f.name)
            })
            .map(|f| f.name)
            .collect();
        if !unset.is_empty() {
            writeln!(
                w,
                "  the create form cannot save yet: nothing sets {}, which must have a value. \
                 Give it a default, or write your own handler",
                unset.join(", ")
            )?;
        }
        Ok(())
    }
}

/// `verbose_name`, else the field name as words: `author_id` is `Author id`.
fn label(field: &FieldSchema) -> String {
    if let Some(name) = field.verbose_name {
        return name.to_owned();
    }
    let words = field.name.replace('_', " ");
    let words = words.trim();
    let mut chars = words.chars();
    chars.next().map_or_else(String::new, |c| {
        c.to_uppercase().collect::<String>() + chars.as_str()
    })
}

/// Amounts align right. A key, own or foreign, is a name.
fn num_class(f: &FieldSchema) -> &'static str {
    use FieldType as T;
    let number = matches!(
        f.ty,
        T::I16 | T::I32 | T::I64 | T::F32 | T::F64 | T::Decimal
    );
    if number && !f.primary_key && f.relation.is_none() {
        " class=\"num\""
    } else {
        ""
    }
}

/// Whether a list column can hold the value: no long text, no documents.
fn fits_a_cell(f: &FieldSchema) -> bool {
    use FieldType as T;
    match f.ty {
        T::String => f.max_length.is_some_and(|n| n <= 255),
        T::Bool | T::DateTime | T::Date | T::Time | T::Uuid | T::Decimal => true,
        T::I16 | T::I32 | T::I64 | T::F32 | T::F64 => true,
        T::Json | T::Binary | T::Array(_) | T::Range(_) => false,
        T::HStore | T::Vector(_) | T::Geometry(_) => false,
    }
}

/// `row.title`; a word Tera keeps for itself goes in brackets.
fn attr(var: &str, field: &FieldSchema) -> String {
    const TERA_WORDS: &[&str] = &[
        "true", "false", "loop", "self", "and", "or", "not", "is", "in", "continue", "break",
        "none", "null", "if", "else",
    ];
    if TERA_WORDS.contains(&field.name) {
        format!("{var}[\"{}\"]", field.name)
    } else {
        format!("{var}.{}", field.name)
    }
}

/// The markup that shows `var`'s `field`; a NULL is a dash.
fn value(field: &FieldSchema, var: &str) -> String {
    use FieldType as T;
    let attr = attr(var, field);
    let shown = match field.ty {
        T::Bool => format!(
            "{{% if {attr} %}}<span class=\"badge b-success\">@T:Yes@</span>\
             {{% else %}}<span class=\"badge b-neutral\">@T:No@</span>{{% endif %}}"
        ),
        T::DateTime => format!("{{{{ {attr} | dateformat(format=\"Y-m-d H:i\") }}}}"),
        // `json_encode` escapes for HTML.
        T::Json | T::Array(_) | T::Range(_) | T::HStore | T::Vector(_) | T::Geometry(_) => {
            format!("<code>{{{{ {attr} | json_encode | safe }}}}</code>")
        }
        _ => format!("{{{{ {attr} }}}}"),
    };
    if field.nullable {
        format!("{{% if {attr} is none %}}<span class=\"null\">—</span>{{% else %}}{shown}{{% endif %}}")
    } else {
        shown
    }
}

fn tera_str(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// `text` through the catalog, in the request's language.
fn translated(text: &str) -> String {
    format!(
        "{{{{ translate(key={}, locale=LANG | default(value=\"en\")) }}}}",
        tera_str(text)
    )
}

/// Each `@T:text@` as a [`translated`] call.
fn translate_marks(source: &str) -> String {
    let mut out = String::with_capacity(source.len() * 2);
    let mut rest = source;
    while let Some(at) = rest.find("@T:") {
        out.push_str(&rest[..at]);
        let (text, after) = rest[at + 3..]
            .split_once('@')
            .expect("a closed `@T:…@` mark");
        out.push_str(&translated(text));
        rest = after;
    }
    out.push_str(rest);
    out
}

/// The URLs the project's settings give its login and stylesheets.
struct Site {
    admin_theme: String,
    tenant_theme: String,
    login_url: String,
}

impl Site {
    fn of_project() -> Self {
        #[allow(unused_mut)]
        let mut site = Self {
            admin_theme: "/admin/__static__/theme.css".to_owned(),
            tenant_theme: "/_static/theme.css".to_owned(),
            login_url: "/login".to_owned(),
        };
        #[cfg(all(feature = "config", feature = "manage"))]
        if let Ok(settings) = crate::config::Settings::load_from_env() {
            if let Some(prefix) = settings.admin_prefix() {
                site.admin_theme = format!("{prefix}/__static__/theme.css");
            }
            #[cfg(feature = "tenancy")]
            {
                let routes = crate::manage::cli::routes_from_settings(&settings.routes, None);
                site.tenant_theme = format!("{}/theme.css", routes.static_url);
                site.login_url = routes.login_url;
            }
        }
        site
    }
}

/// `&[...]` as rustfmt lays it out: one line up to 60 columns, then short
/// names packed and long ones one per line.
fn str_slice(names: &[&str]) -> String {
    let items: Vec<String> = names.iter().map(|n| format!("\"{n}\"")).collect();
    let one_line = items.join(", ");
    if one_line.len() <= 60 {
        return format!("&[{one_line}]");
    }
    let mut out = String::from("&[");
    if items.iter().all(|i| i.len() <= 10) {
        let mut width = 100;
        for item in &items {
            if width + item.len() + 2 > 100 {
                out.push_str("\n    ");
                width = 4;
            } else {
                out.push(' ');
                width += 1;
            }
            out.push_str(item);
            out.push(',');
            width += item.len() + 1;
        }
    } else {
        for item in &items {
            out.push_str("\n    ");
            out.push_str(item);
            out.push(',');
        }
    }
    out.push_str("\n]");
    out
}

/// The part both modules share: the field lists and the route names.
fn consts(plan: &Plan, crate_root: &str) -> String {
    let names = |fields: Vec<&'static FieldSchema>| {
        str_slice(&fields.iter().map(|f| f.name).collect::<Vec<_>>())
    };
    let (route, table) = (&plan.route, plan.schema.table);
    let mut out = format!(
        "/// The columns of the list page.
const LISTED: &[&str] = {};

/// The fields the detail and delete pages show. Secrets stay out.
const SHOWN: &[&str] = {};

/// The fields the forms ask for. A POST can set no other field.
const EDITABLE: &[&str] = {};

// Templates link by name: `{{{{ url(name=\"{route}-detail\", pk=row.{}) }}}}`.
",
        names(plan.listed()),
        names(plan.shown.clone()),
        names(plan.editable()),
        plan.pk.name,
    );
    for (page, path) in [
        ("list", ""),
        ("create", "/new"),
        ("detail", "/{pk}"),
        ("update", "/{pk}/edit"),
        ("delete", "/{pk}/delete"),
    ] {
        out.push_str(&format!(
            "{crate_root}::register_url!(\"{route}-{page}\", \"/{table}{path}\");\n"
        ));
    }
    out
}

/// One database: anyone reads, and the admin's login guards the writes.
fn pool_module(plan: &Plan, model: &ModelRef, crate_root: &str) -> String {
    let ModelRef { path, name } = model;
    let (route, table) = (&plan.route, plan.schema.table);
    let consts = consts(plan, crate_root);
    format!(
        r#"//! HTML pages for `{name}`: a list, a detail page, and the create, edit and
//! delete forms. Written by `manage make:views {name}`; change it as you like.
//!
//! Anyone can read. To write, sign in to the admin as a superuser.

use std::error::Error;
use std::path::Path;
use std::sync::Arc;

use axum::Router;
use {crate_root}::admin;
use {crate_root}::auth::signed_cookie::{{tier_from_env, try_load_session_secret_for_tier}};
use {crate_root}::config::Settings;
use {crate_root}::core::Model as _;
use {crate_root}::sql::Pool;
use {crate_root}::templates::extensions::html_tera_from_glob;
use {crate_root}::templates::views::{{CreateView, DeleteView, DetailView, ListView, UpdateView}};

use {path};

{consts}
/// `src/main.rs` nests this at `/{table}`.
pub fn router(pool: Pool) -> Result<Router, Box<dyn Error + Send + Sync>> {{
    let tera = Arc::new(html_tera_from_glob("templates/**/*")?);

    let list = ListView::for_model({name}::SCHEMA)
        .fields(LISTED)
        .allow_anonymous()
        .router("/", tera.clone(), pool.clone());
    let detail = DetailView::for_model({name}::SCHEMA)
        .fields(SHOWN)
        .allow_anonymous()
        .router("/", tera.clone(), pool.clone());

    // `allow_anonymous` means "no check here": the admin's login is in front.
    let create = CreateView::for_model({name}::SCHEMA, EDITABLE)
        .success_url("{route}-detail")
        .allow_anonymous()
        .router("/", tera.clone(), pool.clone());
    let update = UpdateView::for_model({name}::SCHEMA, EDITABLE)
        .success_url("{route}-detail")
        .allow_anonymous()
        .router("/", tera.clone(), pool.clone());
    let delete = DeleteView::for_model({name}::SCHEMA)
        .fields(SHOWN)
        .success_url("{route}-list")
        .allow_anonymous()
        .router("/", tera, pool.clone());

    let writes = Router::new().merge(create).merge(update).merge(delete);
    let writes = admin_login(pool)?.protect(writes);
    Ok(Router::new().merge(list).merge(detail).merge(writes))
}}

/// The admin that `src/urls.rs` mounts: the same login and the same key.
fn admin_login(pool: Pool) -> Result<admin::Builder, Box<dyn Error + Send + Sync>> {{
    let settings = Settings::load_from_env().unwrap_or_default();
    let prefix = admin::Builder::settings_prefix(&settings).unwrap_or("/admin");
    let key = Path::new("./var/.rustango_session.key");
    let secret = try_load_session_secret_for_tier(&tier_from_env(), key)?;
    Ok(admin::Builder::from_settings(pool, &settings)
        .admin_prefix(prefix)
        .with_session_auth(secret))
}}
"#
    )
}

/// Tenants: every page needs a signed-in user with the model's permission.
fn tenant_module(plan: &Plan, model: &ModelRef, crate_root: &str, login_url: &str) -> String {
    let ModelRef { path, name } = model;
    let (route, table) = (&plan.route, plan.schema.table);
    let consts = consts(plan, crate_root);
    format!(
        r#"//! HTML pages for `{name}`: a list, a detail page, and the create, edit and
//! delete forms. Written by `manage make:views {name}`; change it as you like.
//!
//! A visitor signs in first, and then needs the permission of the page:
//! `{table}.view`, `{table}.add`, `{table}.change` or `{table}.delete`.

use std::sync::Arc;

use axum::Router;
use {crate_root}::auth::decorators::login_required;
use {crate_root}::core::Model as _;
use {crate_root}::templates::extensions::html_tera_from_glob;
use {crate_root}::templates::views::{{CreateView, DeleteView, DetailView, ListView, UpdateView}};

use {path};

{consts}
/// `src/urls.rs` merges this. Each request uses its own tenant's database.
///
/// # Panics
/// When a file in `templates/` does not load; the message names it.
pub fn router() -> Router {{
    let tera = html_tera_from_glob("templates/**/*").unwrap_or_else(|e| panic!("{{e}}"));
    let tera = Arc::new(tera);

    let list = ListView::for_model({name}::SCHEMA)
        .fields(LISTED)
        .permissions_for_model()
        .tenant_router("/{table}", tera.clone());
    let detail = DetailView::for_model({name}::SCHEMA)
        .fields(SHOWN)
        .permissions_for_model()
        .tenant_router("/{table}", tera.clone());
    let create = CreateView::for_model({name}::SCHEMA, EDITABLE)
        .success_url("{route}-detail")
        .permissions_for_model()
        .tenant_router("/{table}", tera.clone());
    let update = UpdateView::for_model({name}::SCHEMA, EDITABLE)
        .success_url("{route}-detail")
        .permissions_for_model()
        .tenant_router("/{table}", tera.clone());
    let delete = DeleteView::for_model({name}::SCHEMA)
        .fields(SHOWN)
        .success_url("{route}-list")
        .permissions_for_model()
        .tenant_router("/{table}", tera);

    Router::new()
        .merge(list)
        .merge(detail)
        .merge(create)
        .merge(update)
        .merge(delete)
        // Without a session the browser goes to the login page, not to a 401.
        .route_layer(login_required("{login_url}"))
}}
"#
    )
}

/// Mount the router, and say who can reach it.
fn mount<W: Write>(
    w: &mut W,
    plan: &Plan,
    tenant: bool,
    app_crate: &str,
) -> Result<(), MigrateError> {
    let root = Path::new(".");
    let (module, table) = (&plan.module, plan.schema.table);
    let (file, mounted, call) = if tenant {
        let path = format!("crate::{module}::router()");
        let mounted = scaffold::merge_into_urls(root, &path)?;
        ("src/urls.rs", mounted, format!(".merge({path})"))
    } else {
        let path = format!("/{table}");
        let args = format!("\"{path}\", {app_crate}::{module}::router");
        let call = if args.len() <= 60 {
            format!(".try_nest_with({args})")
        } else {
            format!(".try_nest_with(\n    \"{path}\",\n    {app_crate}::{module}::router,\n)")
        };
        let mounted = scaffold::add_cli_nest(root, &path, &call)?;
        ("src/main.rs", mounted, call)
    };
    if mounted {
        writeln!(w, "  mounted in {file} at /{table}")?;
    } else {
        writeln!(
            w,
            "  answers at /{table} after you add this to {file}:\n{call}"
        )?;
    }
    if tenant {
        writeln!(
            w,
            "  every page needs a signed-in tenant user with its permission: {table}.view, {table}.add, {table}.change or {table}.delete"
        )?;
    } else {
        writeln!(
            w,
            "  anyone can read /{table}; to create, edit or delete, sign in to the admin as a superuser"
        )?;
    }
    Ok(())
}

/// The pages are read at run time, so the image needs them too.
fn ship_templates<W: Write>(w: &mut W) -> Result<(), MigrateError> {
    use scaffold::DockerCopy;
    match scaffold::copy_dir_in_dockerfile(Path::new("."), "templates")? {
        DockerCopy::Added => writeln!(w, "  added `COPY templates /app/templates` to Dockerfile")?,
        DockerCopy::NoPlace => writeln!(
            w,
            "  Dockerfile: copy `templates` next to the binary; the pages are read at run time"
        )?,
        DockerCopy::AlreadyThere | DockerCopy::NoDockerfile => {}
    }
    Ok(())
}
