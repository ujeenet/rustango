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
    #[cfg(feature = "jobs-postgres")]
    Job(JobNotice),
}

/// What a Jobs page action did.
#[cfg(feature = "jobs-postgres")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum JobNotice {
    /// A worker of this process was woken.
    Retried,
    RetriedLater,
    Cancelled,
    Gone,
    Started,
    NoEnqueueTime,
    NeedsMigrate,
    IdTaken,
    UniqueTaken,
    Protected,
    HasAttempts,
    IdAhead,
    StillRunning,
}

#[cfg(feature = "jobs-postgres")]
impl JobNotice {
    const ALL: [Self; 13] = [
        Self::Retried,
        Self::RetriedLater,
        Self::Cancelled,
        Self::Gone,
        Self::Started,
        Self::NoEnqueueTime,
        Self::NeedsMigrate,
        Self::IdTaken,
        Self::UniqueTaken,
        Self::Protected,
        Self::HasAttempts,
        Self::IdAhead,
        Self::StillRunning,
    ];

    fn code(self) -> &'static str {
        match self {
            Self::Retried => "job_retried",
            Self::RetriedLater => "job_retried_later",
            Self::Cancelled => "job_cancelled",
            Self::Gone => "job_gone",
            Self::Started => "job_started",
            Self::NoEnqueueTime => "job_no_time",
            Self::NeedsMigrate => "job_migrate",
            Self::IdTaken => "job_id_taken",
            Self::UniqueTaken => "job_unique",
            Self::Protected => "job_protected",
            Self::HasAttempts => "job_has_attempts",
            Self::IdAhead => "job_id_ahead",
            Self::StillRunning => "job_running",
        }
    }

    fn text(self) -> &'static str {
        match self {
            Self::Retried => "Retried. A worker picks it up now.",
            Self::RetriedLater => "Retried. It is due now; a worker picks it up at its next check.",
            Self::Cancelled => "Cancelled. The job will not run.",
            Self::Gone => "Nothing to do: someone else retried or deleted it.",
            Self::Started => "It started meanwhile. A running job cannot be cancelled.",
            Self::NoEnqueueTime => {
                "This old job has no enqueue time, so it cannot come back. Dispatch a new job."
            }
            Self::NeedsMigrate => {
                "The jobs table lacks a column this job needs. Run migrate, then retry."
            }
            Self::IdTaken => "Its id is in use again in the jobs table. Dispatch a new job.",
            Self::UniqueTaken => "Another job holds its unique key, so it stays dead.",
            Self::Protected => "Jobs of this type may not be cancelled or deleted here.",
            Self::HasAttempts => "It still has attempts left. Cancel it while it waits instead.",
            Self::IdAhead => {
                "Its id is beyond what the jobs table has handed out, so a new job could get it. Dispatch a new job."
            }
            Self::StillRunning => {
                "A worker still runs its last attempt. Delete it once that ends or the worker is gone."
            }
        }
    }

    fn error(self) -> bool {
        !matches!(self, Self::Retried | Self::RetriedLater | Self::Cancelled)
    }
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
            #[cfg(feature = "jobs-postgres")]
            Self::Job(n) => n.code(),
        }
    }

    fn text(self) -> &'static str {
        match self {
            Self::Created => "Created.",
            Self::Saved => "Changes saved.",
            Self::Deleted => "Deleted.",
            Self::ActionDone => "Action applied.",
            #[cfg(feature = "jobs-postgres")]
            Self::Job(n) => n.text(),
        }
    }

    fn tone(self) -> &'static str {
        match self {
            #[cfg(feature = "jobs-postgres")]
            Self::Job(n) if n.error() => "error",
            _ => "success",
        }
    }

    /// Every notice a URL may name.
    fn all() -> impl Iterator<Item = Self> {
        let all = [Self::Created, Self::Saved, Self::Deleted, Self::ActionDone].into_iter();
        #[cfg(feature = "jobs-postgres")]
        let all = all.chain(JobNotice::ALL.map(Self::Job));
        all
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
        Self::all().find(|n| n.code() == value)
    }

    /// What the templates render.
    pub(crate) fn view(self) -> serde_json::Value {
        serde_json::json!({ "tone": self.tone(), "text": self.text() })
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
