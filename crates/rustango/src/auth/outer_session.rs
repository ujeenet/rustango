//! The session of a layer outside the one that asks. [`SessionLayer`] adds its
//! cookie only after the layers inside it returned, so a layer that stores
//! responses cannot see it in the headers.
//!
//! [`SessionLayer`]: crate::auth::session_store::SessionLayer

use axum::http::{header, Extensions, HeaderMap};

#[cfg(feature = "sessions")]
use super::session_store::CurrentSession;

/// Taken from the request before the handler runs, asked after it.
pub(crate) struct OuterSession {
    #[cfg(feature = "sessions")]
    session: Option<CurrentSession>,
}

impl OuterSession {
    #[cfg_attr(not(feature = "sessions"), allow(unused_variables))]
    pub(crate) fn of(request: &Extensions) -> Self {
        Self {
            #[cfg(feature = "sessions")]
            session: request.get::<CurrentSession>().cloned(),
        }
    }

    /// Whether the client gets a cookie with this response: one already in
    /// `headers`, or the session's, still to come.
    #[cfg(feature = "cache-page")]
    pub(crate) fn sets_cookie(&self, headers: &HeaderMap) -> bool {
        #[cfg(feature = "sessions")]
        if (self.session.as_ref()).is_some_and(CurrentSession::will_set_cookie) {
            return true;
        }
        headers.contains_key(header::SET_COOKIE)
    }

    /// Like `sets_cookie`, but a session cookie still to come counts only when
    /// the client would miss it: its id is new, or it ends.
    pub(crate) fn changes_cookie(&self, headers: &HeaderMap) -> bool {
        #[cfg(feature = "sessions")]
        if (self.session.as_ref()).is_some_and(CurrentSession::id_changes) {
            return true;
        }
        headers.contains_key(header::SET_COOKIE)
    }
}
