//! The path of a request as a log line may show it.

use std::fmt;
#[cfg(feature = "_http_layers")]
use std::sync::Arc;

use axum::http::{Request, Uri};

#[cfg(feature = "_http_layers")]
use super::access_log::RedactPaths;

/// Prints the path with the segments `[audit] redact_paths` hides replaced,
/// so a line written after the request was consumed never holds a token.
pub(crate) struct LoggedPath {
    uri: Uri,
    #[cfg(feature = "_http_layers")]
    hidden: Option<Arc<RedactPaths>>,
}

impl LoggedPath {
    pub(crate) fn of<B>(req: &Request<B>) -> Self {
        #[cfg(feature = "_http_layers")]
        if let Some(hidden) = RedactPaths::shared(req.extensions()) {
            // Templates are full paths; `nest` strips its prefix.
            let uri = crate::http::urls::original_uri(req.uri(), req.extensions());
            return Self {
                uri: uri.clone(),
                hidden: Some(hidden),
            };
        }
        Self {
            uri: req.uri().clone(),
            #[cfg(feature = "_http_layers")]
            hidden: None,
        }
    }
}

impl fmt::Display for LoggedPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        #[cfg(feature = "_http_layers")]
        if let Some(hidden) = &self.hidden {
            return f.write_str(&hidden.apply(self.uri.path()));
        }
        f.write_str(self.uri.path())
    }
}
