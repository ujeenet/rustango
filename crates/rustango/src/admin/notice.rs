//! The toast after a write: a fixed code on the redirect URL, read back
//! for the next page. Only these codes exist, so a crafted link can show
//! one of the stock messages and never text of its own.

/// A finished write the next page confirms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Notice {
    Created,
    Saved,
    Deleted,
    ActionDone,
}

tokio::task_local! {
    static CURRENT: Option<Notice>;
}

impl Notice {
    /// The query key on the redirect URL.
    pub(crate) const PARAM: &'static str = "_notice";

    fn code(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Saved => "saved",
            Self::Deleted => "deleted",
            Self::ActionDone => "action",
        }
    }

    fn text(self) -> &'static str {
        match self {
            Self::Created => "Created.",
            Self::Saved => "Changes saved.",
            Self::Deleted => "Deleted.",
            Self::ActionDone => "Action applied.",
        }
    }

    /// `url` with this notice's code appended.
    pub(crate) fn on(self, url: &str) -> String {
        let sep = if url.contains('?') { '&' } else { '?' };
        format!("{url}{sep}{}={}", Self::PARAM, self.code())
    }

    /// The notice a request's query names, if any.
    pub(crate) fn from_query(query: Option<&str>) -> Option<Self> {
        let value = query?
            .split('&')
            .find_map(|pair| pair.strip_prefix(Self::PARAM)?.strip_prefix('='))?;
        [Self::Created, Self::Saved, Self::Deleted, Self::ActionDone]
            .into_iter()
            .find(|n| n.code() == value)
    }

    /// What the templates render.
    pub(crate) fn view(self) -> serde_json::Value {
        serde_json::json!({ "tone": "success", "text": self.text() })
    }
}

/// Make the request's notice visible to [`current`] while its page renders.
pub(crate) async fn scope_request_notice(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let notice = Notice::from_query(request.uri().query());
    CURRENT.scope(notice, next.run(request)).await
}

/// The notice of the request being rendered.
pub(crate) fn current() -> Option<Notice> {
    CURRENT.try_with(|n| *n).ok().flatten()
}

#[cfg(test)]
mod tests {
    use super::Notice;

    #[test]
    fn round_trips_through_the_url() {
        for n in [
            Notice::Created,
            Notice::Saved,
            Notice::Deleted,
            Notice::ActionDone,
        ] {
            let url = n.on("/admin/post");
            let q = url.split_once('?').map(|(_, q)| q);
            assert_eq!(Notice::from_query(q), Some(n));
        }
        assert_eq!(
            Notice::Saved.on("/a?trashed=1"),
            "/a?trashed=1&_notice=saved"
        );
        assert_eq!(Notice::from_query(Some("_notice=<script>")), None);
        assert_eq!(Notice::from_query(Some("x_notice=saved")), None);
        assert_eq!(Notice::from_query(None), None);
    }
}
