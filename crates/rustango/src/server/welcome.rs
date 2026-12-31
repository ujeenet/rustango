//! First-run welcome page: the project's first model, and the table, admin
//! page and API it already is.
//!
//! A new project's `views::index` returns it; [`welcome_router`](crate::server::welcome::welcome_router)
//! serves it at `/` for a project without one. Replace it with your own page.
//!
//! ```ignore
//! use rustango::server::welcome::Welcome;
//!
//! pub async fn index() -> axum::response::Html<String> {
//!     Welcome::new("My shop").admin("/admin").render()
//! }
//! ```
//!
//! It names models and commands, so off the `dev` and `test` tiers it says
//! only that the app is running.

use crate::env;
use axum::http::header;
use axum::response::{Html, Response};
use axum::routing::get;
use axum::Router;

use crate::core::{FieldSchema, FieldType, ModelEntry, ModelSchema};
use crate::text::html_escape;

const RUSTANGO_ICON_PNG: &[u8] = include_bytes!("../tenancy/static/icon.png");

/// Fields of the model the page shows before "and N more".
const SHOWN_FIELDS: usize = 6;

/// The start page of a new project.
#[derive(Clone, Debug)]
#[must_use]
pub struct Welcome {
    name: String,
    admin: Option<String>,
    note: Option<String>,
}

impl Welcome {
    /// A page for the app `name`.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            admin: None,
            note: None,
        }
    }

    /// Link the admin mounted at `path`.
    pub fn admin(mut self, path: impl Into<String>) -> Self {
        self.admin = Some(path.into());
        self
    }

    /// One more sentence under the title.
    pub fn note(mut self, note: impl Into<String>) -> Self {
        self.note = Some(note.into());
        self
    }

    /// The page. Off the `dev` and `test` tiers it has no models, commands or
    /// version.
    pub fn render(&self) -> Html<String> {
        if !env::is_dev_tier(&env::tier_from_env()) {
            return Html(self.plain());
        }
        let model = inventory::iter::<ModelEntry>
            .into_iter()
            .filter(|e| is_the_projects(e.module_path))
            .map(|e| e.schema)
            .min_by_key(|s| s.name);
        Html(self.full(model))
    }

    fn plain(&self) -> String {
        let main = format!(
            r#"<main class="plain"><h1>{} is running</h1></main>"#,
            html_escape(&self.name)
        );
        page(&self.name, &main)
    }

    fn full(&self, model: Option<&'static ModelSchema>) -> String {
        let name = html_escape(&self.name);
        let note = self
            .note
            .as_deref()
            .map(|n| format!(r#"<p class="note">{}</p>"#, html_escape(n)))
            .unwrap_or_default();
        let lead = if model.is_some() {
            "You wrote one struct. This is what it already does."
        } else {
            "Write one struct, and get a table, an admin page and an API."
        };
        let show = model.map(|m| self.show(m)).unwrap_or_default();
        let steps = self.steps(model);
        let version = env!("CARGO_PKG_VERSION");
        let docs = super::VERSION_DOCS_URL;
        let main = format!(
            r#"<header class="bar">
<span class="mark"><svg viewBox="-108 -108 216 216" aria-hidden="true"><path d="{GEAR}"/><circle r="38"/></svg>rustango <small>{version}</small></span>
<nav><a href="{docs}">Docs</a><a href="https://github.com/ujeenet/rustango/tree/main/crates/rustango/examples">Examples</a><a href="https://github.com/ujeenet/rustango">GitHub</a></nav>
</header>
<main>
<h1>{name} <span>is running.</span></h1>
<p class="lead">{lead}</p>
{note}{show}
<h2>Keep going</h2>
<ol class="steps">{steps}</ol>
</main>
<footer>This page is <code>index</code> in <code>src/views.rs</code>. Return your own HTML there, and it is gone. In production it shows only that the app is running.</footer>"#
        );
        page(&self.name, &main)
    }

    /// The model as code, wired to what the framework made of it.
    fn show(&self, model: &'static ModelSchema) -> String {
        let mut tiles = vec![table_tile(model)];
        if let Some(admin) = &self.admin {
            tiles.push(admin_tile(model, admin));
        }
        if cfg!(any(feature = "admin", feature = "tenancy")) {
            tiles.push(api_tile(model));
        }
        let wires: String = (0..tiles.len())
            .map(|i| {
                #[allow(clippy::cast_precision_loss)] // three tiles at most
                let y = (i as f32 + 0.5) * 100.0 / tiles.len() as f32;
                let d = format!("M0 50C55 50 45 {y:.1} 100 {y:.1}");
                format!(r#"<path d="{d}"/><path class="run" d="{d}"/>"#)
            })
            .collect();
        format!(
            r#"<section class="show">
<figure class="code"><figcaption>src/models.rs</figcaption><pre>{}</pre></figure>
<svg class="wires" viewBox="0 0 100 100" preserveAspectRatio="none" aria-hidden="true">{wires}</svg>
<div class="tiles">{}</div>
</section>"#,
            struct_code(model),
            tiles.concat()
        )
    }

    fn steps(&self, model: Option<&ModelSchema>) -> String {
        let mut steps = Vec::new();
        if self.admin.is_some() && cfg!(not(feature = "tenancy")) {
            steps.push((
                "Make yourself an admin",
                "It asks for a password, then you can sign in.",
                vec!["cargo run -- create-admin admin --superuser".to_owned()],
            ));
        }
        if let Some(m) = model.filter(|_| cfg!(any(feature = "admin", feature = "tenancy"))) {
            steps.push((
                "Open an API",
                "Then start the server again.",
                vec![format!(
                    "cargo run -- make:viewset {0}ViewSet --model {0}",
                    m.name
                )],
            ));
        }
        steps.push((
            "Change the model",
            "Add a field in src/models.rs, then update the database.",
            crate::migrate::scaffold::startapp_next(std::path::Path::new(".")),
        ));
        steps.push((
            "Add a part to your app",
            "A folder with its own models, pages and tests.",
            vec!["cargo run -- startapp shop".to_owned()],
        ));
        steps
            .into_iter()
            .map(|(title, text, commands)| {
                format!(
                    "<li><h3>{title}</h3><p>{text}</p><pre>{}</pre></li>",
                    html_escape(&commands.join("\n"))
                )
            })
            .collect()
    }
}

/// Not a model of rustango or of one of its add-on crates.
fn is_the_projects(module_path: &str) -> bool {
    let krate = module_path.split("::").next().unwrap_or_default();
    krate != "rustango" && !krate.starts_with("rustango_")
}

/// `main` in the page's frame.
fn page(name: &str, main: &str) -> String {
    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{}</title>
<link rel="icon" href="data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='-108 -108 216 216' fill='none' stroke='%23FF8A4C' stroke-width='18'%3E%3Cpath d='{GEAR}'/%3E%3Ccircle r='38'/%3E%3C/svg%3E">
{}
</head>
<body class="rg-welcome">
<div class="sky" aria-hidden="true"><svg class="gear" viewBox="-104 -104 208 208"><path d="{GEAR}"/><circle r="74"/>{BOLTS}<circle r="52"/></svg></div>
{main}
</body>
</html>"#,
        html_escape(name),
        crate::styles::inline_style()
    )
}

/// The struct as the user wrote it, near enough: its shown fields and types.
fn struct_code(model: &ModelSchema) -> String {
    let mut out = format!(
        "<i>#[derive(Model)]</i>\n<i>#[rustango(table = </i><s>\"{}\"</s><i>)]</i>\n<b>pub struct</b> <u>{}</u> {{\n",
        html_escape(model.table),
        html_escape(model.name)
    );
    for f in model.fields.iter().take(SHOWN_FIELDS) {
        out.push_str(&format!(
            "    <b>pub</b> {}: <u>{}</u>,\n",
            html_escape(f.name),
            html_escape(&rust_type(f))
        ));
    }
    if model.fields.len() > SHOWN_FIELDS {
        let more = model.fields.len() - SHOWN_FIELDS;
        out.push_str(&format!("    <i>// and {more} more</i>\n"));
    }
    out.push('}');
    out
}

fn rust_type(f: &FieldSchema) -> String {
    let base = match f.ty {
        FieldType::I16 => "i16",
        FieldType::I32 => "i32",
        FieldType::I64 => "i64",
        FieldType::F32 => "f32",
        FieldType::F64 => "f64",
        FieldType::Bool => "bool",
        FieldType::DateTime => "DateTime<Utc>",
        FieldType::Date => "NaiveDate",
        FieldType::Time => "NaiveTime",
        FieldType::Uuid => "Uuid",
        FieldType::Json => "Value",
        FieldType::Decimal => "Decimal",
        FieldType::Binary => "Vec<u8>",
        FieldType::String => "String",
        _ => "_",
    };
    if f.auto {
        format!("Auto<{base}>")
    } else if f.nullable {
        format!("Option<{base}>")
    } else {
        base.to_owned()
    }
}

/// The fields a tile has room for, without credentials.
fn tile_fields(model: &'static ModelSchema) -> impl Iterator<Item = &'static FieldSchema> {
    model
        .fields
        .iter()
        .filter(|f| !f.stores_credential())
        .take(3)
}

fn table_tile(model: &'static ModelSchema) -> String {
    let heads: String = tile_fields(model)
        .map(|f| format!("<span>{}</span>", html_escape(f.column)))
        .collect();
    let row = "<em></em>".repeat(tile_fields(model).count());
    format!(
        r#"<article><h3>A table</h3><p>Its rows are in <code>{}</code>.</p><div class="grid">{heads}{row}{row}</div></article>"#,
        html_escape(model.table)
    )
}

fn admin_tile(model: &'static ModelSchema, admin: &str) -> String {
    let inputs: String = tile_fields(model)
        .filter(|f| !f.auto)
        .take(2)
        .map(|f| format!("<span>{}</span><em></em>", html_escape(f.name)))
        .collect();
    format!(
        r#"<article class="lit"><h3>An admin page</h3><p>Add, edit and search. <a href="{}">Open the admin</a></p><div class="form">{inputs}</div></article>"#,
        html_escape(admin)
    )
}

fn api_tile(model: &'static ModelSchema) -> String {
    let json: Vec<String> = tile_fields(model)
        .map(|f| {
            let value = match f.ty {
                FieldType::Bool => "true",
                FieldType::I16 | FieldType::I32 | FieldType::I64 => "1",
                FieldType::F32 | FieldType::F64 => "1.5",
                _ => "\"…\"",
            };
            format!("<u>\"{}\"</u>: {value}", html_escape(f.name))
        })
        .collect();
    format!(
        "<article><h3>A JSON API</h3><p>One command away: <code>make:viewset</code></p><pre>{{ {} }}</pre></article>",
        json.join(", ")
    )
}

/// Router serving the welcome page at `/`, for a project without its own.
#[must_use]
pub fn welcome_router() -> Router {
    Router::new().route("/", get(|| async { Welcome::new("Your app").render() }))
}

/// The bundled square favicon, cached for a day. The admins serve it.
#[cfg_attr(not(any(feature = "admin", feature = "tenancy")), allow(dead_code))]
pub(crate) fn icon_png_response() -> Response {
    Response::builder()
        .status(axum::http::StatusCode::OK)
        .header(header::CONTENT_TYPE, "image/png")
        .header(header::CACHE_CONTROL, "public, max-age=86400")
        .body(axum::body::Body::from(RUSTANGO_ICON_PNG))
        .expect("response builds")
}

const GEAR: &str = "M83.5 -8.8L99.8 -5.9L99.8 5.9L83.5 8.8L81.5 20.3L95.8 28.6L91.8 39.7L75.5 36.8L69.6 47.0L80.3 59.6L72.7 68.7L58.4 60.4L49.4 68.0L55.0 83.5L44.8 89.4L34.2 76.7L23.2 80.7L23.2 97.3L11.5 99.3L5.9 83.8L-5.9 83.8L-11.5 99.3L-23.2 97.3L-23.2 80.7L-34.2 76.7L-44.8 89.4L-55.0 83.5L-49.4 68.0L-58.4 60.4L-72.7 68.7L-80.3 59.6L-69.6 47.0L-75.5 36.8L-91.8 39.7L-95.8 28.6L-81.5 20.3L-83.5 8.8L-99.8 5.9L-99.8 -5.9L-83.5 -8.8L-81.5 -20.3L-95.8 -28.6L-91.8 -39.7L-75.5 -36.8L-69.6 -47.0L-80.3 -59.6L-72.7 -68.7L-58.4 -60.4L-49.4 -68.0L-55.0 -83.5L-44.8 -89.4L-34.2 -76.7L-23.2 -80.7L-23.2 -97.3L-11.5 -99.3L-5.9 -83.8L5.9 -83.8L11.5 -99.3L23.2 -97.3L23.2 -80.7L34.2 -76.7L44.8 -89.4L55.0 -83.5L49.4 -68.0L58.4 -60.4L72.7 -68.7L80.3 -59.6L69.6 -47.0L75.5 -36.8L91.8 -39.7L95.8 -28.6L81.5 -20.3Z";
const BOLTS: &str = r#"<circle cx="63.1" cy="19.5" r="4"/><circle cx="14.6" cy="64.4" r="4"/><circle cx="-48.4" cy="44.9" r="4"/><circle cx="-63.1" cy="-19.5" r="4"/><circle cx="-14.6" cy="-64.4" r="4"/><circle cx="48.4" cy="-44.9" r="4"/>"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::Model as _;

    #[derive(crate::Model)]
    #[rustango(table = "welcome_probe")]
    #[allow(dead_code)]
    pub struct Probe {
        #[rustango(primary_key)]
        id: crate::sql::Auto<i64>,
        #[rustango(max_length = 100)]
        title: Option<String>,
        password_hash: String,
    }

    fn html() -> String {
        Welcome::new("a <b> shop")
            .admin("/back")
            .full(Some(Probe::SCHEMA))
    }

    #[test]
    fn it_shows_the_projects_model_and_escapes_the_name() {
        let html = html();
        assert!(html.contains("a &lt;b&gt; shop"), "{html}");
        assert!(html.contains("<u>Probe</u>"), "{html}");
        assert!(html.contains("Option&lt;String&gt;"), "{html}");
        assert!(html.contains("<code>welcome_probe</code>"), "{html}");
        assert!(html.contains(r#"href="/back""#), "{html}");
        let docs = format!(r#"href="{}""#, crate::server::VERSION_DOCS_URL);
        assert!(html.contains(&docs), "{html}");
    }

    /// Without a model or an admin there is nothing to link or draw.
    #[test]
    fn it_renders_without_a_model() {
        let html = Welcome::new("x").full(None);
        assert!(!html.contains("Open the admin"), "{html}");
        assert!(!html.contains(r#"class="show""#), "{html}");
        assert!(html.contains("startapp"), "{html}");
    }

    /// The prod page gives away no model, command or version.
    #[test]
    fn the_prod_page_says_only_that_it_runs() {
        let html = Welcome::new("shop").admin("/back").note("secret").plain();
        let body = &html[html.find("<body").unwrap()..];
        for gone in ["cargo", "/back", "secret", env!("CARGO_PKG_VERSION")] {
            assert!(!body.contains(gone), "{gone}: {body}");
        }
        assert!(body.contains("shop is running"), "{body}");
    }

    #[test]
    fn an_add_ons_model_is_not_the_projects() {
        for theirs in ["rustango::jobs", "rustango_schedules::models"] {
            assert!(!is_the_projects(theirs), "{theirs}");
        }
        assert!(is_the_projects("shop::models"));
    }

    /// Nothing is fetched from another host, and nothing needs a script.
    #[test]
    fn it_is_self_contained() {
        let html = html();
        for remote in ["<script", "<img", "src=", "url(http", r#"rel="stylesheet""#] {
            assert!(!html.contains(remote), "{remote}");
        }
    }
}
