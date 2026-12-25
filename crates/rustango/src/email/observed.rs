//! A mailer whose mails the [observer](crate::observe) hears.

use std::sync::Arc;

use async_trait::async_trait;

use super::{BoxedMailer, Email, MailError, Mailer};
use crate::observe::{self, End, Part, Work};

/// `mailer` with each mail told to the [observer](crate::observe): how big it
/// was and how it ended. Never who it went to, the subject or the text.
///
/// Wrap a mailer you build and use yourself. One from `[mail]` in the settings
/// or given to `Cli::mailer` is wrapped already, and wrapping it again does
/// nothing. Without an observer it returns `mailer` as it is, so install that
/// first.
#[must_use]
pub fn observed(mailer: BoxedMailer) -> BoxedMailer {
    if !observe::wants(Part::Mail) || mailer.is_observed() {
        return mailer;
    }
    Arc::new(Observed { inner: mailer })
}

struct Observed {
    inner: BoxedMailer,
}

#[async_trait]
impl Mailer for Observed {
    async fn send(&self, email: &Email) -> Result<(), MailError> {
        let watch = observe::begin(&Work::email(observe::size(size(email))));
        observe::watched(
            watch,
            || self.inner.send(email),
            |out| match out {
                Ok(()) => End::done(),
                Err(e) => End::Failed(kind(e)),
            },
        )
        .await
    }

    fn is_process_local(&self) -> bool {
        self.inner.is_process_local()
    }

    fn is_observed(&self) -> bool {
        true
    }
}

/// The texts and the attachments, before the mail server's encoding.
fn size(email: &Email) -> usize {
    let html = email.html_body.as_ref().map_or(0, String::len);
    let files: usize = email.attachments.iter().map(|a| a.content.len()).sum();
    email.body.len() + html + files
}

fn kind(e: &MailError) -> &'static str {
    match e {
        MailError::InvalidMessage(_) => "invalid_message",
        MailError::BadHeader(_) => "bad_header",
        MailError::Transport(_) => "transport",
        MailError::Rejected(_) => "rejected",
        MailError::RecipientNotAllowed(_) => "recipient_not_allowed",
        MailError::Config(_) => "config",
    }
}
