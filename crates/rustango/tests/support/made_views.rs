//! `make:views` run in a project of its own, for the model `Gadget`.
#![allow(dead_code)]

use std::collections::HashMap;

use rustango::core::ModelSchema;
use rustango::prelude::*;
use rustango::sql::Auto;
use rustango::templates::extensions::{adapt_function, html_tera, load_glob, Error};
use rustango::Model;
use serde_json::Value;
use tempfile::TempDir;
use tera::Tera;

#[derive(Model, Debug, Clone)]
#[rustango(table = "mv_owner", app = "mv", display = "name")]
pub struct Owner {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 40)]
    pub name: String,
}

/// One field of most kinds, and one of each the pages must leave out.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "gadget",
    app = "mv",
    display = "name",
    verbose_name = "Gadget & \"Co\""
)]
pub struct Gadget {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 40)]
    pub name: String,
    #[rustango(max_length = 16, choices = "draft:Draft, live:Live")]
    pub status: String,
    pub active: bool,
    pub size: i32,
    pub weight: Option<f64>,
    pub made_on: Option<chrono::NaiveDate>,
    pub notes: Option<String>,
    #[rustango(verbose_name = "Extra \"data\"")]
    pub extra: Option<serde_json::Value>,
    pub checked: Option<bool>,
    #[rustango(fk = "mv_owner", on = "id")]
    pub owner_id: Option<i64>,
    #[rustango(max_length = 64)]
    pub api_key: Option<String>,
    #[rustango(editable = false, default = "0")]
    pub score: i32,
    #[rustango(auto_now_add)]
    pub created_at: Auto<chrono::DateTime<chrono::Utc>>,
    #[rustango(soft_delete)]
    pub deleted_at: Option<chrono::DateTime<chrono::Utc>>,
}

pub fn schemas() -> [&'static ModelSchema; 2] {
    [Owner::SCHEMA, Gadget::SCHEMA]
}

pub const MAIN: &str = "    Cli::new()\n        .with_health() // probes\n";
pub const URLS: &str = "use axum::Router;\n\npub fn api() -> Router<()> {\n    Router::new()\n        .route(\"/\", get(index))\n}\n";

pub struct Project {
    pub dir: TempDir,
}

impl Project {
    /// A project named as this test crate, so its models are the project's.
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let project = Self { dir };
        let manifest = format!(
            "[package]\nname = \"{}\"\n\n[dependencies]\nrustango = \"0.99\"\n",
            env!("CARGO_CRATE_NAME")
        );
        project.write("Cargo.toml", &manifest);
        project.write("src/lib.rs", "pub mod models;\npub mod urls;\n");
        project.write("src/main.rs", MAIN);
        project.write("src/urls.rs", URLS);
        project
    }

    pub fn write(&self, path: &str, text: &str) {
        let path = self.dir.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// The file, or `""` when there is none.
    pub fn read(&self, path: &str) -> String {
        std::fs::read_to_string(self.dir.path().join(path)).unwrap_or_default()
    }

    /// Run `make:views args`: what it printed, or its refusal.
    pub fn make_views(&self, args: &[&str]) -> Result<String, String> {
        // The verb writes to the process's folder.
        static CWD: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = CWD.lock().unwrap_or_else(|e| e.into_inner());
        let before = std::env::current_dir().unwrap();
        std::env::set_current_dir(self.dir.path()).unwrap();
        let mut argv = vec!["make:views".to_owned()];
        argv.extend(args.iter().map(|a| (*a).to_owned()));
        let mut out = Vec::new();
        let ran = rustango::manage::migrate::run_pool_free(&argv, "migrations".as_ref(), &mut out);
        std::env::set_current_dir(before).unwrap();
        let ran = ran.expect("needs no database");
        ran.map(|()| String::from_utf8(out).unwrap())
            .map_err(|e| e.to_string())
    }

    /// The project's templates. This binary has no `register_url!` for the
    /// pages, so `url` spells their paths.
    pub fn tera(&self) -> Tera {
        let mut tera = html_tera();
        tera.register_function(
            "url",
            adapt_function(|args: &HashMap<String, Value>| {
                let arg = |k: &str| match args.get(k) {
                    Some(Value::String(s)) => s.clone(),
                    Some(v) => v.to_string(),
                    None => String::new(),
                };
                let (name, pk) = (arg("name"), arg("pk"));
                let path = match name.strip_prefix("gadget-") {
                    Some("list") => "/gadget".to_owned(),
                    Some("create") => "/gadget/new".to_owned(),
                    Some("detail") => format!("/gadget/{pk}"),
                    Some("update") => format!("/gadget/{pk}/edit"),
                    Some("delete") => format!("/gadget/{pk}/delete"),
                    _ => return Err(Error::msg(format!("no route `{name}`"))),
                };
                Ok(Value::String(path))
            }),
        );
        let glob = self.dir.path().join("templates/**/*");
        load_glob(&mut tera, glob.to_str().unwrap()).unwrap_or_else(|e| panic!("{e}"));
        tera
    }

    /// The `const` list `name` of the generated module.
    pub fn list(&self, name: &str) -> Vec<String> {
        let module = self.read("src/gadget_views.rs");
        let open = format!("const {name}: &[&str] = &[");
        let start = module.find(&open).expect("the const") + open.len();
        let end = start + module[start..].find(']').expect("closed");
        module[start..end]
            .split(',')
            .map(|s| s.trim().trim_matches('"').to_owned())
            .filter(|s| !s.is_empty())
            .collect()
    }
}
