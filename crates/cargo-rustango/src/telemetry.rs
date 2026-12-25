//! `cargo rustango new --telemetry`: what the add-on crate `rustango-telemetry`
//! changes in a generated project. Without an address the app sends nothing.

use std::path::Path;

use super::{templates, Backend};

/// The add-on's own version line. `telemetry_version_is_the_crates_own` holds
/// it to the manifest.
pub const VERSION: &str = "0.2";

/// Where the add-on is, next to a local checkout of rustango.
pub fn beside(rustango_path: &str) -> String {
    let path = rustango_path.trim_end_matches(['/', '\\']);
    match path.rfind(['/', '\\']) {
        Some(cut) => format!("{}rustango-telemetry", &path[..=cut]),
        None => "rustango-telemetry".to_owned(),
    }
}

/// Refuse a checkout without the add-on: its published copy brings a second
/// rustango, and the app would then trace nothing.
pub fn check_beside(rustango_path: &str) -> Result<(), String> {
    // As the file system sees it: `.` and `..` have no name to replace.
    let real = Path::new(rustango_path)
        .canonicalize()
        .map_err(|e| format!("--rustango-path `{rustango_path}`: {e}"))?;
    let named = real.file_name().is_some_and(|n| {
        rustango_path
            .trim_end_matches(['/', '\\'])
            .ends_with(&*n.to_string_lossy())
    });
    if named
        && Path::new(&beside(rustango_path))
            .join("Cargo.toml")
            .is_file()
    {
        return Ok(());
    }
    Err(format!(
        "--telemetry with --rustango-path needs the crate `rustango-telemetry` beside `{rustango_path}`"
    ))
}

/// Swap `from` for `to` in a generated file. A template that lost `from` is a
/// bug here, not the user's: the tests generate every template.
fn swap(text: &str, from: &str, to: &str) -> String {
    debug_assert!(text.contains(from), "no `{from}` to change");
    text.replacen(from, to, 1)
}

pub fn cargo_toml(manifest: &str, rustango_path: Option<&str>) -> String {
    let dep = match rustango_path {
        Some(p) => format!("{{ path = {} }}", templates::toml_string(&beside(p))),
        None => format!("\"{VERSION}\""),
    };
    swap(
        manifest,
        "\ntokio = ",
        &format!("\nrustango-telemetry = {dep}\ntokio = "),
    )
}

pub fn main_rs(source: &str, backend: Backend) -> String {
    // The address of a MariaDB server says `mysql`.
    let init = if backend == Backend::Mariadb {
        "rustango_telemetry::Setup::new()\n        .database_system(\"mariadb\")\n        .init()?"
    } else {
        "rustango_telemetry::init()?"
    };
    let source = swap(
        source,
        "#[rustango::main]\n",
        "#[rustango::main(logging = false)] // `init()` below sets up the logs\n",
    );
    let source = swap(
        &source,
        "    rustango::env::load_dotenv();\n",
        &format!(
            "    rustango::env::load_dotenv();\n    \
             // Traces and metrics go to OTEL_EXPORTER_OTLP_ENDPOINT; without it, nowhere.\n    \
             // Keep the name: the value sends what is left when `run` ends.\n    \
             let _telemetry = {init};\n"
        ),
    );
    swap(
        &source,
        "//! Logging is auto-configured by `#[rustango::main]` —
//! `tracing_subscriber::fmt` with env-filter, default
//! `info,sqlx=warn`. Override with `RUST_LOG` (env, or `./.env`: the macro reads that key)
//! or replace the macro with a hand-rolled subscriber in front of
//! `Cli::new()` for JSON / file-rotation / OTel export.
",
        "//! `rustango_telemetry::init()` sets up the logs (`[logging]` in
//! `config/*.toml`; `RUST_LOG` wins) and sends traces and metrics.
",
    )
}

pub fn env_example(name: &str, env: &str) -> String {
    format!(
        "{env}
# Telemetry (traces and metrics). Without an address nothing is sent.
# `localhost` is right for cargo on your computer. Inside the rust container
# write http://host.docker.internal:4318.
# OTEL_SERVICE_NAME={name}
# OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:4318
# Jaeger takes traces only. Without this line the log says that metrics failed.
# OTEL_METRICS_EXPORTER=none
"
    )
}

/// Docker Desktop knows the name already; Linux needs the line.
pub fn docker_compose(compose: &str) -> String {
    swap(
        compose,
        "    env_file:\n",
        "    # A collector on your computer, seen from inside the container.
    extra_hosts:
      - \"host.docker.internal:host-gateway\"
    env_file:\n",
    )
}

/// `init()` reads `[logging]`, so the notes on switching it on are wrong here.
pub fn config_default_toml(config: &str) -> String {
    swap(
        config,
        "# [logging]                        # needs `Cli::with_logging()` AND
#                                  # `#[rustango::main(logging = false)]` —
#                                  # see config/prod_settings.toml for why
",
        "# [logging]                        # read by `rustango_telemetry::init()`\n",
    )
}

/// As [`config_default_toml`].
pub fn config_prod_settings_toml(config: &str) -> String {
    let start = "# Read by `Cli::with_logging()`";
    let end = "# `RUST_LOG` overrides `level` either way, and works today.\n";
    let cut = config.find(start).zip(config.find(end));
    debug_assert!(cut.is_some(), "the [logging] note moved");
    match cut {
        Some((from, to)) => format!(
            "{}# Read by `rustango_telemetry::init()`; `RUST_LOG` overrides `level`.\n{}",
            &config[..from],
            &config[to + end.len()..]
        ),
        None => config.to_owned(),
    }
}

pub fn readme(readme: &str) -> String {
    swap(
        readme,
        "## Project layout\n",
        "## Telemetry

The app can send traces and metrics to any collector that speaks OpenTelemetry. To see
your first trace, start Jaeger:

```sh
docker run --rm -p 16686:16686 -p 4318:4318 jaegertracing/jaeger:2.23.0
```

Remove the `#` before the three `OTEL_*` lines in `.env`, start the app, open a page, and
look at <http://localhost:16686>. Jaeger takes no metrics, so the third line switches them
off. Remove it when you have a collector that does. The guide:
<https://github.com/ujeenet/rustango/blob/main/docs/telemetry.md>

## Project layout\n",
    )
}
