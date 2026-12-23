use std::sync::Arc;

use rustango::email::{BoxedMailer, Email, MailError, Mailer};
use tracing_opentelemetry::OpenTelemetrySpanExt as _;

use super::{bytes, failed, part_span, watched};

/// `mailer` with a span `email.send` for each mail: how long it took and how
/// big it was. Never who it went to, the subject or the text.
///
/// Give it to `Cli::mailer`: a mailer that `[mail]` in the settings builds has
/// no spans.
pub fn traced_mailer<M: Mailer + ?Sized>(mailer: Arc<M>) -> BoxedMailer {
    Arc::new(TracedMailer { inner: mailer })
}

struct TracedMailer<M: ?Sized> {
    inner: Arc<M>,
}

#[rustango::async_trait]
impl<M: Mailer + ?Sized> Mailer for TracedMailer<M> {
    async fn send(&self, email: &Email) -> Result<(), MailError> {
        let span = part_span!("email", "client", "email.send");
        span.set_attribute("email.bytes", bytes(size(email)));
        watched(span, self.inner.send(email), |span, out| {
            if let Err(e) = out {
                failed(span, kind(e));
            }
        })
        .await
    }

    fn is_process_local(&self) -> bool {
        self.inner.is_process_local()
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
        _ => "other",
    }
}
