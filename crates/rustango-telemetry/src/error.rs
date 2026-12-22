use std::fmt;

/// Why [`init`](crate::init) refused. No message holds a header value or an
/// address with a password in it.
#[derive(thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// Something else set up the logs first.
    #[error(
        "telemetry: the logs are already set up. Write `#[rustango::main(logging = false)]`, \
         call `rustango_telemetry::init()` first in `main`, and drop `logging::setup()` if you have it"
    )]
    LogsAlreadySetUp,
    /// `init` ran before in this process.
    #[error("telemetry: `init` was called twice; call it once, first in `main`")]
    CalledTwice,
    /// The project's settings could not be read. Holds the place, not the text:
    /// that quotes the line, which can hold a secret.
    #[error("telemetry: the settings could not be read: {0}")]
    Settings(String),
    /// An `OTEL_*` variable has a value this crate cannot use.
    #[error("telemetry: {var} {reason}")]
    Variable {
        /// The variable's name.
        var: String,
        /// What is wrong, without the value when it may be a secret.
        reason: String,
    },
    /// A key would travel over plain http.
    #[error(
        "telemetry: {headers} holds a key, but {address} is plain http, so anyone on the way can \
         read it. Use an https address; plain http is fine in development and for a collector \
         on the same machine"
    )]
    KeyOverHttp {
        /// The variable that holds the key.
        headers: String,
        /// Where it would go.
        address: String,
    },
    /// An entry of [`Setup::trust_callers`](crate::Setup::trust_callers) is not an address or a network.
    #[error("telemetry: trust_callers: `{0}` is not an address or a network like 10.0.0.0/8")]
    Network(String),
    /// [`Setup::spans`](crate::Setup::spans) could not be read.
    #[error("telemetry: spans: `{filter}` is not a filter like `info,my_app=debug`: {reason}")]
    SpanFilter {
        /// The filter as given.
        filter: String,
        /// The parser's reason.
        reason: String,
    },
    /// The export could not be built.
    #[error("telemetry: the export could not be set up: {0}")]
    Export(String),
}

/// The message, because `main` prints an error it returns with `Debug`.
impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl Error {
    pub(crate) fn var(var: impl Into<String>, reason: impl Into<String>) -> Self {
        Self::Variable {
            var: var.into(),
            reason: reason.into(),
        }
    }
}
