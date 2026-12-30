//! Email backend layer — pluggable async email sending.
//!
//! ## Quick start
//!
//! ```ignore
//! use rustango::email::{Mailer, Email, ConsoleMailer};
//! use std::sync::Arc;
//!
//! let mailer: Arc<dyn Mailer> = Arc::new(ConsoleMailer::default());
//!
//! let email = Email::new()
//!     .to("user@example.com")
//!     .from("noreply@my-app.com")
//!     .subject("Welcome!")
//!     .body("Thanks for signing up.");
//! mailer.send(&email).await?;
//! ```
//!
//! ## Backends
//!
//! | Backend | When to use |
//! |---------|-------------|
//! | [`ConsoleMailer`] | Development — prints emails to stdout. Default. |
//! | [`InMemoryMailer`] | Tests — captures emails into a `Vec` for assertions. |
//! | [`FileMailer`] | Dev / staging — writes one `.eml` per send under a directory. |
//! | [`NullMailer`] | Production guardrail — accepts and discards every send (CI / disabled mail). |
//! | [`SmtpMailer`] | Production — async lettre + rustls SMTP relay (`email-smtp` feature). |
//!
//! ## Plug your own
//!
//! Implement `Mailer` for any third-party transport (SES, SendGrid, Postmark):
//!
//! ```ignore
//! use rustango::email::{Mailer, Email, MailError};
//! use async_trait::async_trait;
//!
//! pub struct SesMailer { /* ... */ }
//!
//! #[async_trait]
//! impl Mailer for SesMailer {
//!     async fn send(&self, email: &Email) -> Result<(), MailError> {
//!         // POST to AWS SES, etc.
//!         Ok(())
//!     }
//! }
//! ```
//!
//! [`ConsoleMailer`]: crate::email::ConsoleMailer
//! [`InMemoryMailer`]: crate::email::InMemoryMailer
//! [`FileMailer`]: crate::email::FileMailer
//! [`NullMailer`]: crate::email::NullMailer
//! [`SmtpMailer`]: crate::email::smtp::SmtpMailer

use std::sync::{Arc, Mutex};

use async_trait::async_trait;

#[cfg(any(test, not(feature = "email-smtp")))]
mod address;
mod observed;
mod recipients;
pub use observed::observed;
pub use recipients::RecipientAllowList;

#[cfg(feature = "email-smtp")]
pub mod smtp;

#[cfg(feature = "email-smtp")]
pub use smtp::{SmtpMailer, SmtpMailerBuilder, TlsMode};

// ------------------------------------------------------------------ Email

/// One outbound email. Use the builder methods to assemble.
/// Stored format: additive (RELEASING.md, "Stored formats").
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
#[serde(default)]
pub struct Email {
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub from: Option<String>,
    pub reply_to: Option<String>,
    pub subject: String,
    pub body: String,
    pub html_body: Option<String>,
    pub headers: Vec<(String, String)>,
    /// Attachments — file blobs attached to the
    /// outgoing message. Populated via [`Email::attach`] /
    /// [`Email::attach_text`].
    pub attachments: Vec<Attachment>,
}

with_setters!(Email {
    with_to => to: Vec<String>,
    with_cc => cc: Vec<String>,
    with_bcc => bcc: Vec<String>,
    with_from => from: Option<String>,
    with_reply_to => reply_to: Option<String>,
    with_subject => subject: String,
    with_body => body: String,
    with_html_body => html_body: Option<String>,
    with_headers => headers: Vec<(String, String)>,
    with_attachments => attachments: Vec<Attachment>,
});

/// One attached blob. `mimetype` is the MIME type lettre stamps on
/// the SinglePart; when `None` we default to `application/octet-stream`
/// (RFC-9110 recommendation for opaque blobs).
/// Stored format: additive (RELEASING.md, "Stored formats").
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
pub struct Attachment {
    /// File name as it will appear in the `Content-Disposition` header
    /// (`attachment; filename="<this>"`).
    pub filename: String,
    /// Raw bytes. Plain-text attachments can be built via
    /// [`Email::attach_text`] which UTF-8 encodes a `&str`.
    /// Written as base64 text; the integer array older releases wrote
    /// also reads.
    #[serde(with = "base64_bytes")]
    pub content: Vec<u8>,
    /// MIME type. `None` = `application/octet-stream`. Common values:
    /// `text/plain`, `text/csv`, `application/pdf`, `image/png`.
    pub mimetype: Option<String>,
}

with_setters!(Attachment {
    with_filename => filename: String,
    with_content => content: Vec<u8>,
    with_mimetype => mimetype: Option<String>,
});

impl Attachment {
    /// A file with no declared MIME type.
    #[must_use]
    pub fn new(filename: impl Into<String>, content: Vec<u8>) -> Self {
        Self {
            filename: filename.into(),
            content,
            mimetype: None,
        }
    }
}

/// Writes [`Attachment::content`] as base64 text and reads that or an
/// integer array, so jobs queued by releases before 0.62.0 still send.
mod base64_bytes {
    use base64::Engine as _;

    pub(super) fn serialize<S: serde::Serializer>(v: &[u8], s: S) -> Result<S::Ok, S::Error> {
        if !s.is_human_readable() {
            return serde::Serialize::serialize(v, s);
        }
        s.serialize_str(&base64::engine::general_purpose::STANDARD.encode(v))
    }

    pub(super) fn deserialize<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = Vec<u8>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("base64 text or an array of bytes")
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Vec<u8>, E> {
                base64::engine::general_purpose::STANDARD
                    .decode(v)
                    .map_err(E::custom)
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Vec<u8>, A::Error> {
                let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(0));
                while let Some(b) = seq.next_element::<u8>()? {
                    out.push(b);
                }
                Ok(out)
            }
        }
        if !d.is_human_readable() {
            return <Vec<u8> as serde::Deserialize>::deserialize(d);
        }
        d.deserialize_any(V)
    }
}

impl Email {
    /// Construct an empty email — chain builder methods to fill in fields.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a `To` recipient. Call multiple times for multiple recipients.
    #[must_use]
    pub fn to(mut self, addr: impl Into<String>) -> Self {
        self.to.push(addr.into());
        self
    }

    /// Add a `Cc` recipient.
    #[must_use]
    pub fn cc(mut self, addr: impl Into<String>) -> Self {
        self.cc.push(addr.into());
        self
    }

    /// Add a `Bcc` recipient.
    #[must_use]
    pub fn bcc(mut self, addr: impl Into<String>) -> Self {
        self.bcc.push(addr.into());
        self
    }

    /// Set the `From` address.
    #[must_use]
    pub fn from(mut self, addr: impl Into<String>) -> Self {
        self.from = Some(addr.into());
        self
    }

    /// Set the `Reply-To` address.
    #[must_use]
    pub fn reply_to(mut self, addr: impl Into<String>) -> Self {
        self.reply_to = Some(addr.into());
        self
    }

    /// Set the subject line.
    #[must_use]
    pub fn subject(mut self, s: impl Into<String>) -> Self {
        self.subject = s.into();
        self
    }

    /// Set the plaintext body.
    #[must_use]
    pub fn body(mut self, b: impl Into<String>) -> Self {
        self.body = b.into();
        self
    }

    /// Set an HTML alternative body. Sent as a multipart/alternative MIME
    /// when both `body` and `html_body` are present.
    #[must_use]
    pub fn html_body(mut self, b: impl Into<String>) -> Self {
        self.html_body = Some(b.into());
        self
    }

    /// Add a custom header.
    #[must_use]
    pub fn header(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((key.into(), value.into()));
        self
    }

    /// Attach a binary blob. `mimetype = None` means
    /// `application/octet-stream`. Backends serialize the attachment
    /// according to their capabilities:
    ///
    /// * [`SmtpMailer`] (feature `email-smtp`) — sent as a SinglePart
    ///   attachment inside a `multipart/mixed` MIME container.
    /// * [`ConsoleMailer`] — prints a one-line summary (name + size).
    /// * [`FileMailer`] — listed by name in the dev `.eml` dump.
    /// * [`InMemoryMailer`] — captured on the cloned `Email` for
    ///   test assertions.
    #[must_use]
    pub fn attach(
        mut self,
        filename: impl Into<String>,
        content: impl Into<Vec<u8>>,
        mimetype: Option<impl Into<String>>,
    ) -> Self {
        self.attachments.push(Attachment {
            filename: filename.into(),
            content: content.into(),
            mimetype: mimetype.map(Into::into),
        });
        self
    }

    /// Convenience — attach a UTF-8 text blob with
    /// `text/plain` MIME. Equivalent to `attach(filename, content,
    /// Some("text/plain"))` but spares the caller the `Some(_)`.
    #[must_use]
    pub fn attach_text(self, filename: impl Into<String>, content: impl Into<String>) -> Self {
        let s = content.into();
        self.attach(filename, s.into_bytes(), Some("text/plain"))
    }

    /// Validate the minimum required fields: at least one recipient +
    /// non-empty subject, and reject `\\r` / `\\n` in single-line header
    /// fields. That defends against header-injection attacks, where
    /// an attacker-controlled subject or from-address forges extra
    /// `To:` / `Bcc:` lines.
    pub fn validate(&self) -> Result<(), MailError> {
        if self.to.is_empty() && self.cc.is_empty() && self.bcc.is_empty() {
            return Err(MailError::InvalidMessage("no recipients".into()));
        }
        if self.subject.is_empty() {
            return Err(MailError::InvalidMessage("subject is empty".into()));
        }
        check_no_crlf("subject", &self.subject)?;
        if let Some(from) = &self.from {
            check_no_crlf("from", from)?;
        }
        if let Some(rt) = &self.reply_to {
            check_no_crlf("reply_to", rt)?;
        }
        for addr in &self.to {
            check_no_crlf("to", addr)?;
        }
        for addr in &self.cc {
            check_no_crlf("cc", addr)?;
        }
        for addr in &self.bcc {
            check_no_crlf("bcc", addr)?;
        }
        for (name, value) in &self.headers {
            check_no_crlf("header name", name)?;
            check_no_crlf(&format!("header `{name}` value"), value)?;
        }
        Ok(())
    }

    /// Send this message via the supplied mailer.
    ///
    /// ```ignore
    /// Email::new()
    ///     .subject("hi")
    ///     .body("...")
    ///     .to("a@b.com")
    ///     .send(&*mailer)
    ///     .await?;
    /// ```
    ///
    /// Equivalent to `mailer.send(&email).await` — the method shape
    /// just lets fluent builder chains terminate on the `Email` itself
    /// instead of detaching to call `mailer.send(&built)`.
    pub async fn send(&self, mailer: &dyn Mailer) -> Result<(), MailError> {
        mailer.send(self).await
    }
}

/// Format an RFC 5322 address with a display name. Returns
/// `"Display Name <email@example.com>"`
/// when `name` is provided, or just `address` when `name` is `None`
/// or empty.
///
/// Display names containing RFC 5322 specials (`(`, `)`, `<`, `>`,
/// `@`, `,`, `;`, `:`, `\`, `"`, `.`, `[`, `]`) are wrapped in
/// double quotes with embedded `"` and `\` escaped. Plain alphanumeric
/// display names pass through unquoted.
///
/// ```
/// use rustango::email::formataddr;
///
/// assert_eq!(formataddr(Some("Alice"), "a@b.com"),
///            "Alice <a@b.com>");
/// assert_eq!(formataddr(Some("Smith, John"), "j@b.com"),
///            r#""Smith, John" <j@b.com>"#);
/// assert_eq!(formataddr(None, "raw@b.com"), "raw@b.com");
/// ```
#[must_use]
pub fn formataddr(name: Option<&str>, address: &str) -> String {
    let trimmed = name.map(str::trim).filter(|s| !s.is_empty());
    let Some(name) = trimmed else {
        return address.to_owned();
    };
    let needs_quoting = name.chars().any(|c| {
        matches!(
            c,
            '(' | ')' | '<' | '>' | '@' | ',' | ';' | ':' | '\\' | '"' | '.' | '[' | ']'
        )
    });
    if needs_quoting {
        let escaped = name.replace('\\', "\\\\").replace('"', "\\\"");
        format!("\"{escaped}\" <{address}>")
    } else {
        format!("{name} <{address}>")
    }
}

// Lives in `core` so `core::validators` can split addresses without this module.
pub use crate::core::email_address::parseaddr;

// ------------------------------------------------------------------ MailError

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum MailError {
    #[error("invalid message: {0}")]
    InvalidMessage(String),
    #[error("bad header: {0}")]
    BadHeader(String),
    #[error("transport error: {0}")]
    Transport(String),
    /// The server refused the message or a recipient for good (SMTP
    /// 550–555). Auth and connect failures stay [`Self::Transport`].
    #[error("rejected: {0}")]
    Rejected(String),
    /// Recipients a [`RecipientAllowList`] does not name. Nobody got the
    /// message, the allowed recipients neither.
    #[error(
        "recipient not allowed: {} (not in [mail] allow_recipients); nothing was sent",
        .0.join(", ")
    )]
    RecipientNotAllowed(Vec<String>),
    /// The `[mail]` settings cannot build the backend they ask for.
    #[error("mail config: {0}")]
    Config(String),
}

impl MailError {
    /// Only a transport failure can succeed on a later try.
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        matches!(self, Self::Transport(_))
    }
}

/// Reject `\r` / `\n` in single-line header fields. Returns
/// [`MailError::BadHeader`]. Defends against header-injection
/// attacks where attacker input lands in `Subject:` / `From:` /
/// `To:` and forges extra envelope headers via embedded newlines.
fn check_no_crlf(field: &str, value: &str) -> Result<(), MailError> {
    if value.contains('\n') || value.contains('\r') {
        return Err(MailError::BadHeader(format!(
            "newline in {field} — possible header injection"
        )));
    }
    Ok(())
}

/// [`Email::validate`] plus the address parse `SmtpMailer` does, so the
/// test and dev mailers refuse what production refuses.
fn validate_like_smtp(email: &Email) -> Result<(), MailError> {
    email.validate()?;
    let addrs = email.to.iter().chain(&email.cc).chain(&email.bcc);
    for addr in addrs.chain(&email.from).chain(&email.reply_to) {
        mailbox_parts(addr)?;
    }
    email
        .headers
        .iter()
        .try_for_each(|(name, _)| check_custom_header(name))
}

/// Headers the envelope and MIME body own; a custom one would replace them.
const RESERVED_HEADERS: &[&str] = &[
    "from",
    "to",
    "cc",
    "bcc",
    "reply-to",
    "sender",
    "subject",
    "mime-version",
    "content-type",
    "content-transfer-encoding",
];

/// Refuse an `Email.headers` name that is reserved.
fn check_custom_header(name: &str) -> Result<(), MailError> {
    if RESERVED_HEADERS
        .iter()
        .any(|r| r.eq_ignore_ascii_case(name))
    {
        return Err(MailError::BadHeader(format!(
            "`{name}` is set from the Email fields, not a custom header"
        )));
    }
    Ok(())
}

/// The local part and the domain `SmtpMailer` would send `addr` to.
#[cfg(feature = "email-smtp")]
fn mailbox_parts(addr: &str) -> Result<(String, String), MailError> {
    let m = smtp::parse_mailbox(addr)?;
    Ok((m.email.user().to_owned(), m.email.domain().to_owned()))
}

/// `true` when `SmtpMailer` would accept `s` as a bare address (no display name).
#[cfg(all(feature = "email-smtp", feature = "forms"))]
pub(crate) fn is_address(s: &str) -> bool {
    s.parse::<lettre::Address>().is_ok()
}

/// `true` when `SmtpMailer` would accept `s` as a bare address (no display name).
#[cfg(all(not(feature = "email-smtp"), feature = "forms"))]
pub(crate) fn is_address(s: &str) -> bool {
    address::is_address(s)
}

#[cfg(not(feature = "email-smtp"))]
fn mailbox_parts(addr: &str) -> Result<(String, String), MailError> {
    address::mailbox(addr).ok_or_else(|| MailError::InvalidMessage(format!("bad address `{addr}`")))
}

// ------------------------------------------------------------------ Mailer trait

/// Pluggable async email backend.
///
/// Keeps `#[async_trait]` because it is used as `dyn`: `Email::send` takes `&dyn Mailer` and apps hold `Arc<dyn Mailer>`.
#[async_trait]
pub trait Mailer: Send + Sync + 'static {
    /// Send `email`. Implementations should validate before transmitting
    /// (the helper [`Email::validate`] is the canonical check).
    async fn send(&self, email: &Email) -> Result<(), MailError>;

    /// `true` when mail stays in this process (printed or captured), so it
    /// never reaches anyone. The prod tier refuses such a mailer in `Cli`.
    fn is_process_local(&self) -> bool {
        false
    }

    /// `true` when [`observed()`] is in it already.
    #[doc(hidden)]
    fn is_observed(&self) -> bool {
        false
    }
}

impl crate::weak_store::Backing for dyn Mailer + '_ {
    fn weakness(&self) -> Option<crate::weak_store::Weakness> {
        self.is_process_local()
            .then_some(crate::weak_store::Weakness::ProcessLocal)
    }
}

/// `Arc<dyn Mailer>` alias.
pub type BoxedMailer = Arc<dyn Mailer>;

// ------------------------------------------------------------------ ConsoleMailer

/// Development mailer — prints emails to stdout instead of sending.
#[derive(Default)]
pub struct ConsoleMailer;

#[async_trait]
impl Mailer for ConsoleMailer {
    fn is_process_local(&self) -> bool {
        true
    }

    async fn send(&self, email: &Email) -> Result<(), MailError> {
        validate_like_smtp(email)?;
        println!("============= [ConsoleMailer] outgoing =============");
        if let Some(f) = &email.from {
            println!("From: {f}");
        }
        if !email.to.is_empty() {
            println!("To: {}", email.to.join(", "));
        }
        if !email.cc.is_empty() {
            println!("Cc: {}", email.cc.join(", "));
        }
        if !email.bcc.is_empty() {
            println!("Bcc: {}", email.bcc.join(", "));
        }
        if let Some(rt) = &email.reply_to {
            println!("Reply-To: {rt}");
        }
        println!("Subject: {}", email.subject);
        for (k, v) in &email.headers {
            println!("{k}: {v}");
        }
        println!();
        println!("{}", email.body);
        if let Some(html) = &email.html_body {
            println!("\n--- HTML alternative ---\n{html}");
        }
        for att in &email.attachments {
            println!(
                "--- attachment: {} ({} bytes, {}) ---",
                att.filename,
                att.content.len(),
                att.mimetype
                    .as_deref()
                    .unwrap_or("application/octet-stream"),
            );
        }
        println!("====================================================");
        Ok(())
    }
}

// ------------------------------------------------------------------ InMemoryMailer

/// Test mailer — captures every sent email into a shared `Vec` for assertions.
/// Refuses the addresses `SmtpMailer` refuses; a missing `from` passes,
/// as with an SMTP `default_from`, unless [`Self::require_from`] is set.
#[derive(Default)]
pub struct InMemoryMailer {
    sent: Mutex<Vec<Email>>,
    require_from: bool,
}

impl InMemoryMailer {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Refuse mail with no `from`, as an `SmtpMailer` without `default_from` does.
    #[must_use]
    pub fn require_from(mut self) -> Self {
        self.require_from = true;
        self
    }

    /// Snapshot all emails sent so far. Doesn't clear the buffer.
    #[must_use]
    pub fn sent(&self) -> Vec<Email> {
        self.sent.lock().expect("sent mutex poisoned").clone()
    }

    /// Number of emails sent so far.
    #[must_use]
    pub fn count(&self) -> usize {
        self.sent.lock().expect("sent mutex poisoned").len()
    }

    /// Clear the captured email buffer.
    pub fn clear(&self) {
        self.sent.lock().expect("sent mutex poisoned").clear();
    }
}

#[async_trait]
impl Mailer for InMemoryMailer {
    fn is_process_local(&self) -> bool {
        true
    }

    async fn send(&self, email: &Email) -> Result<(), MailError> {
        validate_like_smtp(email)?;
        if self.require_from && email.from.is_none() {
            return Err(MailError::InvalidMessage("Email has no `from`".into()));
        }
        self.sent
            .lock()
            .expect("sent mutex poisoned")
            .push(email.clone());
        Ok(())
    }
}

// ------------------------------------------------------------------ FileMailer

/// Development / debug mailer — writes each outgoing email to a
/// timestamped `.eml` file in a configured directory instead of
/// sending it.
///
/// Useful when you want to inspect rendered email
/// content (password-reset links, signup confirmations) during
/// development without wiring an SMTP relay or piping stdout into a
/// log file.
///
/// File names are `YYYYMMDDHHMMSS-<pid>-<seq>.eml`, and a send never
/// overwrites an existing file, so several processes can share one
/// directory. The directory is created on `send` if it doesn't yet exist.
/// On unix files are 0600 and a new directory 0700; an existing directory
/// keeps its mode.
pub struct FileMailer {
    dir: std::path::PathBuf,
    seq: std::sync::atomic::AtomicU64,
}

impl FileMailer {
    /// Build a mailer that writes `.eml` files into `dir`. The
    /// directory is auto-created on the first `send` call.
    #[must_use]
    pub fn new(dir: impl Into<std::path::PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            seq: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// The directory `.eml` files are written into.
    #[must_use]
    pub fn dir(&self) -> &std::path::Path {
        &self.dir
    }
}

/// Serialize an `Email` to RFC-822-ish text. Headers first, blank
/// line, then body. HTML alternative (when present) is appended as a
/// `--- HTML alternative ---` block, which reads well during dev
/// inspection. This is NOT a spec-compliant multipart MIME message;
/// it is a debugging dump format.
fn serialize_eml(email: &Email) -> String {
    let mut out = String::with_capacity(256 + email.body.len());
    if let Some(f) = &email.from {
        out.push_str("From: ");
        out.push_str(f);
        out.push('\n');
    }
    if !email.to.is_empty() {
        out.push_str("To: ");
        out.push_str(&email.to.join(", "));
        out.push('\n');
    }
    if !email.cc.is_empty() {
        out.push_str("Cc: ");
        out.push_str(&email.cc.join(", "));
        out.push('\n');
    }
    if !email.bcc.is_empty() {
        out.push_str("Bcc: ");
        out.push_str(&email.bcc.join(", "));
        out.push('\n');
    }
    if let Some(rt) = &email.reply_to {
        out.push_str("Reply-To: ");
        out.push_str(rt);
        out.push('\n');
    }
    out.push_str("Subject: ");
    out.push_str(&email.subject);
    out.push('\n');
    for (k, v) in &email.headers {
        out.push_str(k);
        out.push_str(": ");
        out.push_str(v);
        out.push('\n');
    }
    out.push('\n');
    out.push_str(&email.body);
    if let Some(html) = &email.html_body {
        out.push_str("\n\n--- HTML alternative ---\n");
        out.push_str(html);
    }
    for att in &email.attachments {
        out.push_str(&format!(
            "\n\n--- attachment: {} ({} bytes, {}) ---",
            att.filename,
            att.content.len(),
            att.mimetype
                .as_deref()
                .unwrap_or("application/octet-stream"),
        ));
    }
    out
}

#[async_trait]
impl Mailer for FileMailer {
    async fn send(&self, email: &Email) -> Result<(), MailError> {
        validate_like_smtp(email)?;
        // Owner-only: the files hold reset links and other tokens.
        let mut dir = std::fs::DirBuilder::new();
        dir.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut dir, 0o700);
        dir.create(&self.dir)
            .map_err(|e| MailError::Transport(format!("create_dir_all: {e}")))?;
        let stamp = chrono::Utc::now().format("%Y%m%d%H%M%S");
        let pid = std::process::id();
        // `create_new` never overwrites: another process (or a container
        // with the same pid) writing this name makes us take the next seq.
        loop {
            let seq = self.seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = self.dir.join(format!("{stamp}-{pid}-{seq:04}.eml"));
            match crate::private_file::create(&path) {
                Ok(mut f) => {
                    use std::io::Write as _;
                    return f.write_all(serialize_eml(email).as_bytes()).map_err(|e| {
                        MailError::Transport(format!("write {}: {e}", path.display()))
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(MailError::Transport(format!(
                        "write {}: {e}",
                        path.display()
                    )))
                }
            }
        }
    }
}

// ------------------------------------------------------------------ NullMailer

/// Discards all emails. Useful for disabling email sending in environments
/// (e.g. CI) without changing call sites.
#[derive(Default)]
pub struct NullMailer;

#[async_trait]
impl Mailer for NullMailer {
    async fn send(&self, email: &Email) -> Result<(), MailError> {
        // A production no-op too: no address parse.
        email.validate()?;
        Ok(())
    }
}

/// Fire-and-forget single-message helper. Returns `Ok(())` on
/// success.
///
/// ```ignore
/// rustango::email::send_mail(
///     &*mailer,
///     "Subject here",
///     "Here is the message.",
///     Some("from@example.com"),
///     &["to@example.com"],
/// ).await?;
/// ```
///
/// `from_email = None` lets the mailer fall through to its own
/// configured default. `recipient_list` must be non-empty — the mailer's
/// `Email::validate()` surfaces a `MailError::InvalidMessage` otherwise.
///
/// # Errors
/// Forwarded from the mailer's `send` call.
pub async fn send_mail(
    mailer: &dyn Mailer,
    subject: impl Into<String>,
    body: impl Into<String>,
    from_email: Option<&str>,
    recipient_list: &[&str],
) -> Result<(), MailError> {
    let mut email = Email::new().subject(subject).body(body);
    if let Some(from) = from_email {
        email = email.from(from.to_owned());
    }
    for to in recipient_list {
        email = email.to((*to).to_owned());
    }
    mailer.send(&email).await
}

/// Bulk-send a batch of messages. Takes a slice of pre-built
/// `Email`s, so each one carries its own subject, sender and
/// recipients.
///
/// Sequential by default — backends with native pipelining (lettre's
/// SMTP transport over a kept-open connection) get the same call shape
/// without extra plumbing; future iteration can swap the loop for a
/// pooled batch send.
///
/// Returns `Ok(count)` where `count` is the number of successfully
/// sent messages. Per-message errors short-circuit on the first
/// failure — errors are not swallowed.
///
/// # Errors
/// Forwarded from the mailer's `send` call on the first failing message.
pub async fn send_many(mailer: &dyn Mailer, emails: &[Email]) -> Result<usize, MailError> {
    let mut sent = 0;
    for email in emails {
        mailer.send(email).await?;
        sent += 1;
    }
    Ok(sent)
}

/// Send to the addresses configured in `MailSettings.admins`.
/// Returns Ok(0) when the list is empty — a silent no-op, so an
/// unconfigured deployment does not error on every alert.
///
/// `subject` is prefixed with `"[admin] "`. Set
/// `email_subject_prefix` to brand it differently.
///
/// `from` falls back to `MailSettings.from_address`; if neither is
/// set the mailer's `Email::validate()` will surface a
/// `MailError::InvalidMessage`.
///
/// # Errors
/// Forwarded from the mailer's `send` call. Returns `Ok(count)` on
/// success — `count` is the number of recipients the message went to.
/// All recipients share one message: over SMTP one refused address
/// fails the send for every one of them.
#[cfg(feature = "config")]
pub async fn mail_admins(
    mailer: &dyn Mailer,
    s: &crate::config::MailSettings,
    subject: impl Into<String>,
    body: impl Into<String>,
) -> Result<usize, MailError> {
    send_to_list(
        mailer,
        s,
        &s.admins,
        "[admin] ",
        subject.into(),
        body.into(),
    )
    .await
}

/// Send to the addresses configured in `MailSettings.managers`. Same
/// shape as [`mail_admins`]; subject is prefixed with `"[manager] "`.
#[cfg(feature = "config")]
pub async fn mail_managers(
    mailer: &dyn Mailer,
    s: &crate::config::MailSettings,
    subject: impl Into<String>,
    body: impl Into<String>,
) -> Result<usize, MailError> {
    send_to_list(
        mailer,
        s,
        &s.managers,
        "[manager] ",
        subject.into(),
        body.into(),
    )
    .await
}

/// Pick the `From:` address for a server-generated mail
/// (`mail_admins`, `mail_managers`, error notifications). Falls back
/// to `from_address` when unset.
#[cfg(feature = "config")]
fn server_from_address(s: &crate::config::MailSettings) -> Option<&str> {
    s.server_email.as_deref().or(s.from_address.as_deref())
}

#[cfg(feature = "config")]
async fn send_to_list(
    mailer: &dyn Mailer,
    s: &crate::config::MailSettings,
    list: &[String],
    fallback_prefix: &str,
    subject: String,
    body: String,
) -> Result<usize, MailError> {
    if list.is_empty() {
        return Ok(0);
    }
    // `email_subject_prefix`, when set, wins over the `[admin] ` /
    // `[manager] ` fallback, so projects can brand server mail with
    // `"[Acme] "` — include the trailing space.
    let prefix = s.email_subject_prefix.as_deref().unwrap_or(fallback_prefix);
    let mut email = Email::new()
        .subject(format!("{prefix}{subject}"))
        .body(body);
    // SERVER_EMAIL → DEFAULT_FROM_EMAIL → no header.
    if let Some(from) = server_from_address(s) {
        email = email.from(from.to_owned());
    }
    for addr in list {
        email = email.to(addr.clone());
    }
    mailer.send(&email).await?;
    Ok(list.len())
}

/// Build a [`BoxedMailer`] from the `[mail]` section.
///
/// `backend`: `"console"` (default), `"memory"`, `"null"` / `"none"`,
/// `"file"` (needs `file_email_dir`) or `"smtp"` ([`smtp::SmtpMailer`],
/// feature `email-smtp`).
///
/// ```ignore
/// let cfg = rustango::config::Settings::load_from_env()?;
/// let mailer = rustango::email::from_settings(&cfg.mail)?;
/// ```
///
/// # Errors
/// [`MailError::Config`] when `backend = "smtp"` cannot be built: no
/// `smtp_host`, a bad `from_address` or `smtp_tls`, or no `email-smtp`
/// feature; also for `file` without `file_email_dir` or an unknown
/// backend. Falling back to the console put reset links in logs.
/// On the prod tier an unset backend is an error too; `console` must be
/// named. A bad `allow_recipients` entry is one as well.
#[cfg(feature = "config")]
pub fn from_settings(s: &crate::config::MailSettings) -> Result<BoxedMailer, MailError> {
    from_settings_on_tier(s, &crate::env::tier_from_env())
}

#[cfg(feature = "config")]
fn from_settings_on_tier(
    s: &crate::config::MailSettings,
    tier: &str,
) -> Result<BoxedMailer, MailError> {
    if s.backend.is_none() && crate::env::is_prod_tier(tier) {
        return Err(MailError::Config(
            "[mail].backend is unset on the prod tier; the console default prints \
             password-reset links to the log, so name the backend"
                .into(),
        ));
    }
    let mailer: BoxedMailer = match s.backend.as_deref() {
        Some("smtp") => smtp_from_settings(s)?,
        Some("memory") => Arc::new(InMemoryMailer::new()),
        Some("null" | "none") => Arc::new(NullMailer),
        Some("file") => match s.file_email_dir.as_deref() {
            Some(dir) => Arc::new(FileMailer::new(dir)),
            // An error, like smtp: the console would put mail in logs.
            None => {
                return Err(MailError::Config(
                    "mail.backend = \"file\" but [mail].file_email_dir is unset".into(),
                ))
            }
        },
        Some("console") | None => Arc::new(ConsoleMailer),
        Some(other) => {
            return Err(MailError::Config(format!(
                "unknown mail.backend `{other}`; use console, memory, null, file or smtp"
            )))
        }
    };
    // Outside the list, so a mail the list refuses shows too.
    limit_recipients(s, mailer).map(observed)
}

/// `mailer` behind `[mail] allow_recipients`, when it is set.
#[cfg(feature = "config")]
pub(crate) fn limit_recipients(
    s: &crate::config::MailSettings,
    mailer: BoxedMailer,
) -> Result<BoxedMailer, MailError> {
    match &s.allow_recipients {
        Some(list) => Ok(RecipientAllowList::parse(list)?.wrap(mailer)),
        None => Ok(mailer),
    }
}

/// `backend = "smtp"`: an [`SmtpMailer`] or an error, never the console.
#[cfg(all(feature = "config", feature = "email-smtp"))]
fn smtp_from_settings(s: &crate::config::MailSettings) -> Result<BoxedMailer, MailError> {
    match smtp::from_settings(s) {
        Ok(Some(m)) => Ok(m),
        Ok(None) => Err(MailError::Config(
            "mail.backend = \"smtp\" but [mail].smtp_host is unset".into(),
        )),
        Err(e) => Err(MailError::Config(format!(
            "mail.backend = \"smtp\" cannot be built: {e}"
        ))),
    }
}

#[cfg(all(feature = "config", not(feature = "email-smtp")))]
fn smtp_from_settings(_s: &crate::config::MailSettings) -> Result<BoxedMailer, MailError> {
    Err(MailError::Config(
        "mail.backend = \"smtp\" but this build has no `email-smtp` feature".into(),
    ))
}

/// Send email off the request path through the [`crate::jobs`] queue, so a
/// temporary SMTP failure retries instead of failing the handler.
/// See [`jobs::register_email_job`] + [`jobs::dispatch_email`].
#[cfg(all(feature = "email", feature = "jobs"))]
pub mod jobs;

/// `Mailable` trait — an email type as a struct that owns its
/// template and recipient logic. Pairs with
/// [`templates::EmailRenderer`] and [`jobs`].
/// See [`mailable::Mailable`].
#[cfg(all(feature = "email", feature = "admin"))]
pub mod mailable;

/// Tera-rendered email helpers — bridge [`crate::email`] mailers and
/// the Tera templating engine. Each email = `<name>.subject.txt` +
/// `<name>.txt` + optional `<name>.html`. See
/// [`templates::EmailRenderer`].
#[cfg(all(feature = "email", feature = "admin"))]
pub mod templates;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn email_builder_chains() {
        let e = Email::new()
            .to("a@x.com")
            .to("b@x.com")
            .from("noreply@my.app")
            .subject("hi")
            .body("hello");
        assert_eq!(e.to, vec!["a@x.com", "b@x.com"]);
        assert_eq!(e.from.as_deref(), Some("noreply@my.app"));
        assert_eq!(e.subject, "hi");
    }

    /// Two mailers on one directory stand in for two processes: each
    /// starts at seq 0, so neither may overwrite the other.
    #[tokio::test]
    async fn file_mailers_sharing_a_dir_never_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (FileMailer::new(dir.path()), FileMailer::new(dir.path()));
        let e = Email::new().to("a@x.com").subject("s").body("b");
        for _ in 0..5 {
            a.send(&e).await.unwrap();
            b.send(&e).await.unwrap();
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 10);
    }

    /// Mail files hold reset tokens: owner-only dir and files.
    #[cfg(unix)]
    #[tokio::test]
    async fn file_mailer_writes_owner_only() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("mail");
        let e = Email::new().to("a@x.com").subject("s").body("b");
        FileMailer::new(&dir).send(&e).await.unwrap();
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        let file = std::fs::read_dir(&dir)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert_eq!(mode(&file), 0o600);
    }

    #[tokio::test]
    async fn validate_rejects_no_recipients() {
        let e = Email::new().subject("x").body("y");
        assert!(matches!(e.validate(), Err(MailError::InvalidMessage(_))));
    }

    #[tokio::test]
    async fn validate_rejects_empty_subject() {
        let e = Email::new().to("x@y.com").body("z");
        assert!(matches!(e.validate(), Err(MailError::InvalidMessage(_))));
    }

    #[tokio::test]
    async fn in_memory_mailer_captures_sent() {
        let m = InMemoryMailer::new();
        m.send(&Email::new().to("a@x").subject("s").body("b"))
            .await
            .unwrap();
        m.send(&Email::new().to("b@x").subject("s2").body("b2"))
            .await
            .unwrap();
        assert_eq!(m.count(), 2);
        assert_eq!(m.sent()[0].to, vec!["a@x"]);
        m.clear();
        assert_eq!(m.count(), 0);
    }

    /// `(address, lettre 0.11 parses it)`, verdicts read from lettre itself.
    const MAILBOXES: &[(&str, bool)] = &[
        ("a@x", true),
        ("Alice <alice@example.com>", true),
        ("\"Smith, J.\" <j@example.com>", true),
        ("\"a b\" <a@x.com>", true),
        ("A.B <a@x.com>", true),
        (" a@x.com ", true),
        ("a@ x.com", true),
        ("jöhn@example.com", true),
        ("例え@example.com", true),
        ("jo☃hn@example.com", true),
        ("\"john\"@example.com", true),
        ("\"john doe\"@example.com", true),
        ("\"\"@x.com", false),
        ("\"a@b\"@c.com", true),
        ("a@[127.0.0.1]", true),
        ("a@[::1]", true),
        ("a@[192.0.2.1]", true),
        ("a@[IPv6:2001:db8::1]", true),
        ("A <a@[192.0.2.1]>", true),
        ("a@::1", true),
        ("a@[999.0.2.1]", false),
        ("a@[example.com]", false),
        ("a@[192.0.2.1", false),
        ("a@\u{ff3b}192.0.2.1\u{ff3d}", false),
        ("a@1.2.3.4", true),
        ("a@x_y.com", true),
        ("a@x!y.com", true),
        ("a@_x.com", false),
        ("a@x-.com", false),
        ("a@münchen.de", true),
        ("a@☃.com", true),
        ("a@x..com", false),
        ("a..b@x.com", false),
        ("a.@x.com", false),
        ("< a@x.com >", false),
        ("a@x .com", false),
        ("a@x.com, b@x.com", false),
        ("not an address", false),
        ("alice@", false),
        ("@example.com", false),
        ("a b@example.com", false),
        ("Alice <alice@example.com", false),
        ("nope", false),
    ];

    /// Over the RFC length limits: local part 64, label 63, domain 254.
    fn long_mailboxes() -> Vec<(String, bool)> {
        let label = "b".repeat(60);
        let label63 = "b".repeat(63);
        let domain253 = format!("{0}.{0}.{0}.{1}", label63, "c".repeat(61));
        vec![
            (format!("a@{domain253}"), true),
            (format!("a@{domain253}c"), true),
            (format!("a@{domain253}cc"), false),
            // 255 bytes before the mapping drops the soft hyphens
            (format!("a@exa{}mple.com", "\u{ad}".repeat(122)), false),
            (format!("{}@x.com", "a".repeat(64)), true),
            (format!("{}@x.com", "a".repeat(65)), false),
            (format!("a@{}.com", "b".repeat(63)), true),
            (format!("a@{}.com", "b".repeat(64)), false),
            (format!("a@{}.com", vec![label.as_str(); 4].join(".")), true),
            (
                format!("a@{}.com", vec![label.as_str(); 5].join(".")),
                false,
            ),
        ]
    }

    /// The doubles refuse an address SMTP cannot parse, so tests catch it;
    /// run with and without `email-smtp`, on the same verdicts.
    #[tokio::test]
    async fn doubles_refuse_what_smtp_refuses() {
        let dir = std::env::temp_dir().join(format!("rg-mail-{}", std::process::id()));
        let file = FileMailer::new(&dir);
        let mailers: [&dyn Mailer; 3] = [&InMemoryMailer::new(), &ConsoleMailer, &file];
        let ok = || Email::new().to("a@x").subject("s").body("b");
        let cases = MAILBOXES
            .iter()
            .map(|(a, v)| ((*a).to_owned(), *v))
            .chain(long_mailboxes());
        for (addr, valid) in cases {
            for email in [
                ok().to(&addr),
                ok().cc(&addr),
                ok().bcc(&addr),
                ok().from(&addr),
                ok().reply_to(&addr),
            ] {
                for m in mailers {
                    let sent = m.send(&email).await;
                    assert_eq!(sent.is_ok(), valid, "{addr:?}: {sent:?}");
                    if !valid {
                        assert!(matches!(sent, Err(MailError::InvalidMessage(_))));
                    }
                }
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The fallback agrees with lettre on every case and their mixes.
    #[cfg(feature = "email-smtp")]
    #[test]
    fn fallback_matches_lettre() {
        let mut cases: Vec<String> = MAILBOXES.iter().map(|(a, _)| (*a).to_owned()).collect();
        cases.extend(long_mailboxes().into_iter().map(|(a, _)| a));
        let locals = [
            "a",
            "a.b",
            "\"a\"",
            "\"a b\"",
            "\"a\\\"b\"",
            "ä",
            "☃",
            "a..b",
            "",
            "a(b)",
            " a",
        ];
        let domains = [
            "x",
            "x.com",
            "1.2.3.4",
            "[1.2.3.4]",
            "x_y",
            "-x",
            "ä.de",
            "☃",
            "x.",
            " x",
            "😀.com",
            "[192.0.2.1]",
            "[IPv6:2001:db8::1]",
            "[ipv6:::1]",
            "[::1]",
            "[::ffff:192.0.2.1]",
            "::1",
            "2001:db8::1",
            "[IPv6:192.0.2.1]",
            "[999.0.2.1]",
            "[example.com]",
            "[]",
            "[a b]",
            "[192.0.2.1",
            "192.0.2.1]",
            "\u{ff3b}192.0.2.1\u{ff3d}",
            "\u{ff3b}::1\u{ff3d}",
            "[192.0.2.1\u{ff3d}",
            "2001:db8\u{ff1a}:1",
            "a<\u{338}b.com",
            "<\u{ad}\u{338}.com",
            "a\u{1f101}b.com",
            "a\u{ff20}b.com",
            "\u{ff11}.\u{ff12}.\u{ff13}.\u{ff14}",
            "\u{ff45}xample\u{ff0e}com",
            "b\u{fc}cher-2.example",
        ];
        let wraps = [
            "{}",
            "<{}>",
            "N <{}>",
            "\"N, M\" <{}>",
            " {} ",
            "<{}> ",
            "N<{}>",
            "N <{}",
        ];
        for l in locals {
            for d in domains {
                for w in wraps {
                    cases.push(w.replace("{}", &format!("{l}@{d}")));
                }
            }
        }
        for c in &cases {
            // The parts too: the recipient allow list compares them.
            assert_eq!(address::mailbox(c), mailbox_parts(c).ok(), "{c:?}");
            assert_eq!(
                address::is_address(c),
                c.parse::<lettre::Address>().is_ok(),
                "{c:?}"
            );
        }
    }

    /// `NullMailer` also disables mail in production, so it stays silent.
    #[tokio::test]
    async fn null_mailer_does_not_parse_addresses() {
        let e = Email::new().to("not an address").subject("s").body("b");
        NullMailer.send(&e).await.unwrap();
    }

    /// `require_from` refuses what an `SmtpMailer` without `default_from` does.
    #[tokio::test]
    async fn in_memory_require_from_refuses_mail_without_from() {
        let m = InMemoryMailer::new().require_from();
        let e = Email::new().to("a@x").subject("s").body("b");
        assert!(matches!(
            m.send(&e).await,
            Err(MailError::InvalidMessage(_))
        ));
        m.send(&e.from("noreply@x")).await.unwrap();
        assert_eq!(m.count(), 1);
    }

    #[tokio::test]
    async fn null_mailer_succeeds_silently() {
        let m = NullMailer;
        m.send(&Email::new().to("x@y").subject("s").body("b"))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn null_mailer_still_validates() {
        let m = NullMailer;
        let result = m.send(&Email::new().subject("s")).await;
        assert!(result.is_err());
    }

    // ---- from_settings ----

    /// Memory backend captures sends so tests can assert on them.
    /// Other backends would either print to stdout or no-op, so
    /// memory is the easiest to exercise here.
    #[cfg(feature = "config")]
    #[tokio::test]
    async fn from_settings_memory_backend_captures_send() {
        let mut s = crate::config::MailSettings::default();
        s.backend = Some("memory".into());
        let m = from_settings(&s).expect("mailer");
        let email = Email::new()
            .to("a@x.com")
            .from("noreply@x.com")
            .subject("hi")
            .body("body");
        m.send(&email).await.expect("send ok");
        // Memory backend wraps an Arc<Mutex<Vec<Email>>>; we don't
        // expose it here, but the round-trip not erroring confirms
        // the right backend was selected (NullMailer would also
        // succeed; ConsoleMailer would print). See the dedicated
        // memory_mailer_records_send test for the storage assertion.
    }

    /// Null backend silently drops, even on a valid email.
    #[cfg(feature = "config")]
    #[tokio::test]
    async fn from_settings_null_backend_drops_send() {
        let mut s = crate::config::MailSettings::default();
        s.backend = Some("null".into());
        let m = from_settings(&s).expect("mailer");
        let email = Email::new()
            .to("a@x.com")
            .from("noreply@x.com")
            .subject("hi")
            .body("body");
        m.send(&email)
            .await
            .expect("null backend never errors on valid email");
    }

    /// A `file` backend with no directory, or an unknown backend, is an
    /// error rather than a console that logs the mail.
    #[cfg(feature = "config")]
    #[test]
    fn a_file_backend_without_a_dir_or_an_unknown_backend_is_an_error() {
        let mut s = crate::config::MailSettings::default();
        s.backend = Some("file".into());
        assert!(matches!(from_settings(&s), Err(MailError::Config(_))));
        s.backend = Some("smtpp".into());
        assert!(matches!(from_settings(&s), Err(MailError::Config(_))));
    }

    /// Unset backend falls back to ConsoleMailer (which
    /// prints — we just check the call succeeds; capturing stdout
    /// in a unit test would race with parallel runners).
    #[cfg(feature = "config")]
    #[tokio::test]
    async fn from_settings_unset_falls_back_to_console() {
        let s = crate::config::MailSettings::default();
        let m = from_settings_on_tier(&s, "dev").expect("mailer");
        let email = Email::new()
            .to("a@x.com")
            .from("noreply@x.com")
            .subject("hi")
            .body("body");
        m.send(&email).await.expect("console mailer ok");
    }

    /// On the prod tier an unset backend is refused; a named `console` is not.
    #[cfg(feature = "config")]
    #[test]
    fn prod_refuses_an_unset_backend() {
        let mut s = crate::config::MailSettings::default();
        assert!(matches!(
            from_settings_on_tier(&s, "prod"),
            Err(MailError::Config(_))
        ));
        s.backend = Some("console".into());
        assert!(from_settings_on_tier(&s, "prod").is_ok());
    }

    /// `smtp` with a host builds a mailer; no contact is made.
    #[cfg(all(feature = "config", feature = "email-smtp"))]
    #[tokio::test]
    async fn from_settings_smtp_builds_mailer_when_host_given() {
        let mut s = crate::config::MailSettings::default();
        s.backend = Some("smtp".into());
        s.smtp_host = Some("mail.example.com".into());
        s.smtp_tls = Some("starttls".into());
        from_settings(&s).expect("smtp mailer");
    }

    /// A broken `smtp` section is an error, not a console that sends
    /// reset links to the log.
    #[cfg(feature = "config")]
    #[test]
    fn a_broken_smtp_section_is_an_error() {
        let smtp = |f: fn(&mut crate::config::MailSettings)| {
            let mut s = crate::config::MailSettings::default();
            s.backend = Some("smtp".into());
            s.smtp_host = Some("mail.example.com".into());
            f(&mut s);
            from_settings(&s).map(|_| ())
        };
        assert!(matches!(
            smtp(|s| s.smtp_host = None),
            Err(MailError::Config(_))
        ));
        assert!(matches!(
            smtp(|s| s.from_address = Some("not an address".into())),
            Err(MailError::Config(_))
        ));
        // `tls` reads as STARTTLS to most people but meant implicit TLS.
        assert!(matches!(
            smtp(|s| s.smtp_tls = Some("tls".into())),
            Err(MailError::Config(_))
        ));
        assert!(matches!(
            smtp(|s| s.smtp_tls = Some("bogus".into())),
            Err(MailError::Config(_))
        ));
    }
}
