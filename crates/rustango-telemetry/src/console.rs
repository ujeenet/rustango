//! The terminal and file logs of `[logging]`, as layers the export can sit
//! next to. rustango's own setup installs a whole subscriber, so it has no
//! place for one more layer.

use rustango::config::LoggingSettings;
use rustango::logging::{Color, DEFAULT_FILTER};
use tracing::Metadata;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::filter::{filter_fn, FilterExt as _};
use tracing_subscriber::fmt::writer::BoxMakeWriter;
use tracing_subscriber::{EnvFilter, Layer, Registry};

pub(crate) type Erased = Box<dyn Layer<Registry> + Send + Sync>;

/// The layers, what keeps the log file's writer alive, and warnings to log
/// once the logs work.
pub(crate) struct Console {
    pub(crate) layers: Vec<Erased>,
    pub(crate) file: Option<WorkerGuard>,
    pub(crate) warnings: Vec<String>,
}

pub(crate) fn layers(s: &LoggingSettings) -> Console {
    let mut out = Console {
        layers: Vec::new(),
        file: None,
        warnings: Vec::new(),
    };
    let format = one_of(
        "format",
        s.format.as_deref(),
        &["full", "pretty", "compact", "json"],
        &mut out.warnings,
    );
    let color = match one_of(
        "color",
        s.color.as_deref(),
        &["auto", "always", "never"],
        &mut out.warnings,
    ) {
        "always" => Color::Always,
        "never" => Color::Never,
        _ => Color::Auto,
    };
    if let Some(dir) = s.file_dir.as_deref() {
        let rotation = match one_of(
            "file_rotation",
            s.file_rotation.as_deref(),
            &["daily", "hourly", "minutely", "never"],
            &mut out.warnings,
        ) {
            "hourly" => Rotation::HOURLY,
            "minutely" => Rotation::MINUTELY,
            "never" => Rotation::NEVER,
            _ => Rotation::DAILY,
        };
        let prefix = s.file_prefix.as_deref().unwrap_or("app");
        let appender = RollingFileAppender::new(rotation, dir, prefix);
        let (writer, guard) = tracing_appender::non_blocking(appender);
        out.file = Some(guard);
        out.layers
            .push(sink(s, format, false, BoxMakeWriter::new(writer)));
    }
    if out.file.is_none() || s.file_only != Some(true) {
        // A command's stdout is its output (`dumpdata > file`).
        let writer = if is_server(std::env::args().nth(1).as_deref()) {
            BoxMakeWriter::new(std::io::stdout)
        } else {
            BoxMakeWriter::new(std::io::stderr)
        };
        out.layers
            .push(sink(s, format, color.should_colour(), writer));
    }
    out
}

/// The verbs that run until stopped; their stdout is their log.
fn is_server(verb: Option<&str>) -> bool {
    matches!(
        verb,
        None | Some("" | "runserver" | "run-server" | "run-workers")
    )
}

fn sink(s: &LoggingSettings, format: &str, ansi: bool, writer: BoxMakeWriter) -> Erased {
    let base = tracing_subscriber::fmt::layer()
        .with_target(s.without_targets != Some(true))
        .with_thread_ids(s.with_thread_ids == Some(true))
        .with_line_number(s.with_line_numbers == Some(true))
        .with_ansi(ansi)
        .with_writer(writer);
    let filter = level(s).and(filter_fn(|m| !is_export_noise(m)));
    match format {
        "json" => base.json().with_filter(filter).boxed(),
        "pretty" => base.pretty().with_filter(filter).boxed(),
        "compact" => base.compact().with_filter(filter).boxed(),
        _ => base.with_filter(filter).boxed(),
    }
}

/// `RUST_LOG`, else `[logging] level`, else rustango's default.
pub(crate) fn level(s: &LoggingSettings) -> EnvFilter {
    std::env::var(EnvFilter::DEFAULT_ENV)
        .ok()
        .and_then(|spec| EnvFilter::try_new(level_names(&spec)).ok())
        .unwrap_or_else(|| {
            EnvFilter::new(level_names(s.level.as_deref().unwrap_or(DEFAULT_FILTER)))
        })
}

/// `warning`, `critical` and `fatal` as rustango reads them: tracing takes a
/// bare one as a target and logs nothing.
fn level_names(spec: &str) -> String {
    let name = |level: &str| match level.trim().to_ascii_lowercase().as_str() {
        "warning" => "warn".to_owned(),
        "critical" | "fatal" => "error".to_owned(),
        _ => level.to_owned(),
    };
    spec.split(',')
        .map(|directive| match directive.rsplit_once('=') {
            Some((target, level)) => format!("{target}={}", name(level)),
            None => name(directive),
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// What the SDK says about itself: its notes, and a line for every failed batch,
/// of which this crate logs the first.
fn is_export_noise(meta: &Metadata<'_>) -> bool {
    meta.target().starts_with("opentelemetry")
        && (*meta.level() > tracing::Level::WARN
            || matches!(
                meta.name(),
                "BatchSpanProcessor.ExportError"
                    | "BatchLogProcessor.ExportError"
                    | "PeriodicReader.ExportError"
                    | "Export.Failed.Exhausted"
                    | "BatchSpanProcessor.Shutdown.Timeout"
                    | "BatchLogProcessor.Shutdown.Timeout"
            ))
}

/// `value` when it is one of `known`, else the first of them and a warning.
fn one_of<'a>(
    key: &str,
    value: Option<&'a str>,
    known: &[&'a str],
    warnings: &mut Vec<String>,
) -> &'a str {
    match value {
        None => known[0],
        Some(v) if known.contains(&v) => v,
        Some(other) => {
            warnings.push(format!(
                "unknown [logging] {key} `{other}`; falling back to {}",
                known[0]
            ));
            known[0]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_server_logs_to_stdout() {
        for verb in [
            None,
            Some("runserver"),
            Some("run-server"),
            Some("run-workers"),
        ] {
            assert!(is_server(verb), "{verb:?}");
        }
        for verb in ["dumpdata", "dbmigrate", "help", "--help"] {
            assert!(!is_server(Some(verb)), "{verb}");
        }
    }

    #[test]
    fn level_names_are_rustangos() {
        assert_eq!(level_names("warning"), "warn");
        assert_eq!(level_names("info,sqlx=critical"), "info,sqlx=error");
        assert_eq!(level_names("debug"), "debug");
    }

    #[test]
    fn a_wrong_value_warns_and_falls_back() {
        let mut settings = LoggingSettings::default();
        settings.format = Some("xml".to_owned());
        settings.color = Some("never".to_owned());
        let console = layers(&settings);
        assert_eq!(console.layers.len(), 1);
        assert_eq!(
            console.warnings,
            ["unknown [logging] format `xml`; falling back to full"]
        );
    }
}
