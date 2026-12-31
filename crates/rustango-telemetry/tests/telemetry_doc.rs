//! Backing test for `docs/telemetry.md` and the crate's README: each Rust block
//! is code that compiles here or in `examples/app`, and the tables name every
//! option and every error.

use std::path::Path;

/// The pages' blocks that the example app does not have. Paths stay full, as on the page.
#[allow(dead_code)]
mod blocks {
    use axum::body::Body;
    use axum::http::HeaderMap;
    use futures_util::{stream, StreamExt as _};
    use rustango::sql::{ExecError, Pool};
    use rustango_telemetry::{Setup, TenantField};

    mod my_app {
        pub mod urls {
            use axum::Router;

            pub fn api() -> Router {
                Router::new()
            }
        }
    }

    #[rustango::main(logging = false)]
    async fn main() -> std::process::ExitCode {
        if let Err(e) = run().await {
            eprintln!("Error: {e}");
            return rustango::manage::exit_code(&*e);
        }
        std::process::ExitCode::SUCCESS
    }

    async fn run() -> Result<(), Box<dyn std::error::Error>> {
        rustango::env::load_dotenv();
        let _telemetry = rustango_telemetry::init()?;
        rustango::manage::Cli::new()
            .api(my_app::urls::api())
            .with_health()
            .with_settings_from_env()
            .run()
            .await
    }

    async fn price(client: &reqwest::Client, product: u32) -> Result<String, reqwest::Error> {
        let mut headers = HeaderMap::new();
        rustango_telemetry::inject(&mut headers);
        let url = format!("http://prices.internal/{product}");
        client.get(url).headers(headers).send().await?.text().await
    }

    #[derive(rustango::Model)]
    #[rustango(table = "tel_doc_posts")]
    pub struct Post {
        #[rustango(primary_key)]
        id: rustango::sql::Auto<i64>,
    }

    async fn save(post: &mut Post, pool: &Pool) -> Result<(), ExecError> {
        let saved = post.insert(pool).await;
        if let Err(e) = &saved {
            rustango_telemetry::record_db_error(e);
        }
        saved
    }

    #[allow(clippy::unused_async)]
    async fn export() -> Body {
        let lines = stream::iter(["1\n", "2\n"]).map(Ok::<_, std::io::Error>);
        Body::from_stream(rustango_telemetry::in_request(lines))
    }

    fn trusted() -> Result<(), rustango_telemetry::Error> {
        let _telemetry = Setup::new()
            .trust_callers(["10.20.0.0/16", "192.168.1.7"])
            .init()?;
        Ok(())
    }

    fn tenant_number() -> Result<(), rustango_telemetry::Error> {
        let _telemetry = Setup::new().tenant(TenantField::Id).init()?;
        Ok(())
    }

    fn facts() -> Result<(), rustango_telemetry::Error> {
        let _telemetry = Setup::new()
            .resource([("deployment.environment.name", "staging")])
            .init()?;
        Ok(())
    }

    fn all_options() -> Result<(), Box<dyn std::error::Error>> {
        let settings = rustango::config::Settings::load_from_env()?;
        let _telemetry = Setup::new()
            .settings(&settings)
            .tenant(TenantField::Id)
            .trust_callers(["10.20.0.0/16"])
            .spans("info,my_app=debug")
            .span_events(true)
            .body_sizes(true)
            .query_spans(true)
            .query_metrics(true)
            .max_queries(500)
            .database_system("mariadb")
            .resource([("deployment.environment.name", "staging")])
            .init()?;
        Ok(())
    }
}

fn read(path: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(path);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// The lines that count, without their indent.
fn lines(code: &str) -> Vec<&str> {
    code.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect()
}

#[test]
fn every_rust_block_is_code_that_compiles() {
    let sources = [
        read("crates/rustango-telemetry/examples/app/main.rs"),
        read("crates/rustango-telemetry/examples/tour/main.rs"),
        read("crates/rustango-telemetry/tests/parts_doc.rs"),
        read("crates/rustango-telemetry/tests/telemetry_doc.rs"),
    ];
    let sources: Vec<Vec<&str>> = sources.iter().map(|s| lines(s)).collect();
    for name in ["docs/telemetry.md", "crates/rustango-telemetry/README.md"] {
        let page = read(name);
        let blocks: Vec<_> = page
            .split("\n```")
            .skip(1)
            .step_by(2)
            .filter_map(|block| block.strip_prefix("rust\n").map(lines))
            .collect();
        assert!(!blocks.is_empty(), "{name}");
        for block in blocks {
            let found = |s: &Vec<&str>| s.windows(block.len()).any(|w| w == block);
            assert!(sources.iter().any(found), "{name}: {}", block.join("\n"));
        }
    }
}

/// The table rows of the guide that start with `` `name ``.
fn has_row(page: &str, name: &str, columns: usize) -> bool {
    let start = format!("| `{name}");
    page.lines()
        .any(|l| l.starts_with(&start) && l.matches('|').count() == columns + 1)
}

#[test]
fn every_error_is_on_the_page() {
    let source = read("crates/rustango-telemetry/src/error.rs");
    let body = source.split("pub enum Error {\n").nth(1).unwrap();
    let names: Vec<&str> = body
        .split("\n}")
        .next()
        .unwrap()
        .lines()
        .filter_map(|l| l.strip_prefix("    "))
        .filter(|l| l.starts_with(|c: char| c.is_ascii_uppercase()))
        .map(|l| l.split(|c: char| !c.is_alphanumeric()).next().unwrap())
        .collect();
    assert_eq!(names.len(), 8, "{names:?}");
    let page = read("docs/telemetry.md");
    for name in names {
        assert!(has_row(&page, &format!("{name}`"), 3), "no row for {name}");
    }
}

#[test]
fn every_option_is_on_the_page() {
    let source = read("crates/rustango-telemetry/src/setup.rs");
    let names: Vec<&str> = source
        .lines()
        .filter_map(|l| l.trim().strip_prefix("pub fn "))
        .filter(|l| l.contains("(mut self"))
        .map(|l| l.split(['(', '<']).next().unwrap())
        .collect();
    assert_eq!(names.len(), 11, "{names:?}");
    let page = read("docs/telemetry.md");
    for name in names {
        assert!(has_row(&page, &format!("{name}("), 3), "no row for {name}");
    }
}
