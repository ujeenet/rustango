//! Reads the `OTEL_*` variables: which signals leave, and where to.

use std::fmt;
use std::time::Duration;

use axum::http::{HeaderName, Uri};
use rustango::env::Tier;

use crate::Error;

/// One kind of data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Signal {
    Traces,
    Metrics,
    Logs,
}

impl Signal {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Traces => "traces",
            Self::Metrics => "metrics",
            Self::Logs => "logs",
        }
    }

    /// `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`, else `OTEL_EXPORTER_OTLP_ENDPOINT`:
    /// the name that is set, and its value.
    fn otlp(self, what: &str) -> Option<(String, String)> {
        let own = format!(
            "OTEL_EXPORTER_OTLP_{}_{what}",
            self.name().to_ascii_uppercase()
        );
        [own, format!("OTEL_EXPORTER_OTLP_{what}")]
            .into_iter()
            .find_map(|name| var(&name).map(|value| (name, value)))
    }
}

/// Where one signal goes, and how.
#[derive(Clone)]
pub(crate) struct Target {
    pub(crate) url: String,
    pub(crate) timeout: Duration,
    /// Trusted next to the public ones.
    pub(crate) certificates: Vec<reqwest::Certificate>,
}

/// A signal is sent to a target, or stays off for a reason.
pub(crate) enum Plan {
    On(Target),
    Off(String),
}

impl fmt::Display for Plan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::On(target) => write!(f, "to {}", target.url),
            Self::Off(why) => write!(f, "off ({why})"),
        }
    }
}

/// A set, non-blank variable.
fn var(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

/// What the environment says about `signal`. Logs wait to be asked for.
pub(crate) fn plan(signal: Signal) -> Result<Plan, Error> {
    if var("OTEL_SDK_DISABLED").is_some_and(|v| v.eq_ignore_ascii_case("true")) {
        return Ok(Plan::Off("OTEL_SDK_DISABLED is true".to_owned()));
    }
    let switch = format!("OTEL_{}_EXPORTER", signal.name().to_ascii_uppercase());
    match var(&switch).as_deref() {
        Some("none") => return Ok(Plan::Off(format!("{switch} is none"))),
        Some("otlp") => {}
        None if signal != Signal::Logs => {}
        None => return Ok(Plan::Off("not switched on".to_owned())),
        Some(other) => {
            return Err(Error::var(
                switch,
                format!("is `{other}`; it can be `otlp` or `none`"),
            ))
        }
    }
    let Some((from, address)) = signal.otlp("ENDPOINT") else {
        return Ok(Plan::Off(
            "OTEL_EXPORTER_OTLP_ENDPOINT is not set".to_owned(),
        ));
    };
    let mut url = address;
    if from == "OTEL_EXPORTER_OTLP_ENDPOINT" {
        url = format!("{}/v1/{}", url.trim_end_matches('/'), signal.name());
    }
    let uri = check_address(&from, &url)?;
    if let Some((name, value)) = signal.otlp("PROTOCOL") {
        if value != "http/protobuf" {
            return Err(Error::var(
                name,
                format!(
                    "is `{value}`; this crate speaks only `http/protobuf`. Remove the variable \
                     and use the collector's HTTP port, usually 4318"
                ),
            ));
        }
    }
    if let Some((name, value)) = signal.otlp("HEADERS") {
        check_headers(&name, &value)?;
        let plain = uri.scheme_str() == Some("http");
        if plain && !is_development() && !is_this_machine(&uri) {
            return Err(Error::KeyOverHttp {
                headers: name,
                address: url,
            });
        }
    }
    let timeout = match signal.otlp("TIMEOUT") {
        None => Duration::from_secs(10),
        Some((name, value)) => Duration::from_millis(value.parse().map_err(|_| {
            Error::var(
                name,
                format!("is `{value}`; write milliseconds, like 10000"),
            )
        })?),
    };
    for what in ["CLIENT_CERTIFICATE", "CLIENT_KEY"] {
        if let Some((name, _)) = signal.otlp(what) {
            return Err(Error::var(
                name,
                "is set, but this crate cannot show a client certificate; remove it, and send \
                 through a collector near the app if yours asks for one",
            ));
        }
    }
    let certificates = match signal.otlp("CERTIFICATE") {
        None => Vec::new(),
        Some((name, path)) => certificates(name, &path)?,
    };
    Ok(Plan::On(Target {
        url,
        timeout,
        certificates,
    }))
}

/// A file without a certificate is refused: the export would run without it.
fn certificates(name: String, path: &str) -> Result<Vec<reqwest::Certificate>, Error> {
    let pem = std::fs::read(path).map_err(|e| {
        Error::var(
            name.clone(),
            format!("names `{path}`, which could not be read: {e}"),
        )
    })?;
    match reqwest::Certificate::from_pem_bundle(&pem) {
        Ok(found) if !found.is_empty() => Ok(found),
        _ => Err(Error::var(
            name,
            format!("names `{path}`, which holds no readable PEM certificate"),
        )),
    }
}

/// The address, without a place for a secret: it is printed at the start.
fn check_address(from: &str, url: &str) -> Result<Uri, Error> {
    let shape = || {
        Error::var(
            from,
            "is not an address like http://localhost:4318 (http or https, a host, a port)",
        )
    };
    let uri: Uri = url.parse().map_err(|_| shape())?;
    let authority = uri.authority().ok_or_else(shape)?;
    if !matches!(uri.scheme_str(), Some("http" | "https")) {
        return Err(shape());
    }
    if authority.as_str().contains('@') || uri.query().is_some() {
        return Err(Error::var(
            from,
            "holds a user, a password or a `?` part; put a key in OTEL_EXPORTER_OTLP_HEADERS instead",
        ));
    }
    Ok(uri)
}

/// The exporter skips an entry it cannot read, and the collector then answers
/// 401; say it at the start instead, without the value.
fn check_headers(name: &str, value: &str) -> Result<(), Error> {
    let readable = |entry: &str| {
        entry
            .split_once('=')
            .is_some_and(|(key, _)| HeaderName::try_from(key.trim()).is_ok())
    };
    match value
        .split_terminator(',')
        .position(|entry| !readable(entry))
    {
        None => Ok(()),
        Some(i) => Err(Error::var(
            name,
            format!(
                "could not be read at entry {}; write `name=value,other=value`",
                i + 1
            ),
        )),
    }
}

fn is_development() -> bool {
    matches!(
        Tier::current().as_str(),
        "dev" | "development" | "local" | "test"
    )
}

fn is_this_machine(uri: &Uri) -> bool {
    let host = uri.host().unwrap_or_default();
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// This crate reads and writes `traceparent` only.
pub(crate) fn other_propagators() -> Option<String> {
    let asked = var("OTEL_PROPAGATORS")?;
    let mut names = asked.split(',').map(str::trim);
    names
        .any(|n| !matches!(n, "" | "none" | "tracecontext" | "baggage"))
        .then(|| {
            "OTEL_PROPAGATORS asks for another header than `traceparent`. This crate knows only that one (`tracecontext`)"
                .to_owned()
        })
}

/// The SDK falls back to "record everything" on a bad sampler, and says so
/// before the logs exist.
pub(crate) fn check_sampler() -> Result<(), Error> {
    const NAME: &str = "OTEL_TRACES_SAMPLER";
    const ARG: &str = "OTEL_TRACES_SAMPLER_ARG";
    match var(NAME).as_deref() {
        None
        | Some("always_on" | "always_off" | "parentbased_always_on" | "parentbased_always_off") => {
            Ok(())
        }
        Some(name @ ("traceidratio" | "parentbased_traceidratio")) => {
            let share = var(ARG).and_then(|v| v.parse::<f64>().ok());
            if share.is_some_and(|s| (0.0..=1.0).contains(&s)) {
                return Ok(());
            }
            Err(Error::var(
                ARG,
                format!("must be a number from 0 to 1 when {NAME} is `{name}`; 0.1 keeps one trace in ten"),
            ))
        }
        Some(other) => Err(Error::var(
            NAME,
            format!(
                "is `{other}`; use always_on, always_off, traceidratio, parentbased_always_on, \
                 parentbased_always_off or parentbased_traceidratio"
            ),
        )),
    }
}
