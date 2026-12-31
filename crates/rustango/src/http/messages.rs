//! Flash messages, backed by a signed cookie.
//!
//! Use it for the POST→303→render flash idiom: a handler stages a
//! one-shot message ("Saved successfully") and redirects. The next
//! render reads the message and clears the cookie.
//!
//! ```ignore
//! use rustango::http::messages;
//!
//! const SECRET: &[u8] = b"app-wide secret: load it from your secret store";
//!
//! async fn save_handler(headers: HeaderMap) -> Response {
//!     // … do the save …
//!     let cookie = messages::success(SECRET, &headers, "Saved successfully.");
//!     let mut res = Redirect::to("/items").into_response();
//!     if let Ok(v) = HeaderValue::from_str(&cookie) {
//!         res.headers_mut().append(header::SET_COOKIE, v);
//!     }
//!     res
//! }
//!
//! async fn list_handler(headers: HeaderMap) -> Response {
//!     let (msgs, clear_cookie) = messages::drain(SECRET, &headers);
//!     // … render template, pass `msgs` ...
//!     // Apply `clear_cookie` to the response so the messages don't repeat.
//! }
//! ```
//!
//! ## Storage
//!
//! The cookie body is `base64url(payload).base64url(signature)`,
//! signed with `HMAC-SHA256`. Reading drops it, so a message shows
//! exactly once.
//!
//! ## Tampering and replay
//!
//! A bad or missing signature makes `drain` return an empty Vec, so a
//! forged cookie is ignored instead of crashing the handler. If the
//! browser replays a cookie past the clear response, the messages show
//! once more and the next drain clears them.
//!
//! ## Security
//!
//! The cookie is sent with `HttpOnly` and `SameSite=Lax`, but **not**
//! `Secure`, so it can travel over plain HTTP. Terminate TLS in front
//! of the app, and don't put anything sensitive in a message body.
//! With an empty secret no message is read back: anyone could forge one.
//!
//! There is no middleware: you must attach the returned `Set-Cookie`
//! to the response yourself.

use axum::http::HeaderMap;
use axum::response::Response;
use std::str::FromStr;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use hmac::{Hmac, Mac};
use sha2::Sha256;

/// Message severity, in five levels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Level {
    Debug,
    Info,
    Success,
    Warning,
    Error,
}

impl Level {
    /// Stable lowercase tag used in the cookie payload and in the
    /// template context, so it drops straight into a class name
    /// (`message message--success`).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Debug => "debug",
            Self::Info => "info",
            Self::Success => "success",
            Self::Warning => "warning",
            Self::Error => "error",
        }
    }
}

impl FromStr for Level {
    type Err = ();
    fn from_str(s: &str) -> Result<Self, ()> {
        Ok(match s {
            "debug" => Self::Debug,
            "info" => Self::Info,
            "success" => Self::Success,
            "warning" => Self::Warning,
            "error" => Self::Error,
            _ => return Err(()),
        })
    }
}

impl serde::Serialize for Level {
    fn serialize<S: serde::Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        ser.serialize_str(self.as_str())
    }
}

impl<'de> serde::Deserialize<'de> for Level {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        let s = String::deserialize(de)?;
        Level::from_str(&s).map_err(|()| serde::de::Error::custom(format!("invalid level: {s}")))
    }
}

/// One flash message. `tags` is a free-form
/// string, usually CSS class names, that the template renders next to
/// the class derived from the level.
/// Stored format: additive; an unknown level drops the cookie.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
pub struct Message {
    pub level: Level,
    pub body: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tags: String,
}

with_setters!(Message {
    with_level => level: Level,
    with_body => body: String,
    with_tags => tags: String,
});

impl Message {
    /// A message with no extra tags.
    #[must_use]
    pub fn new(level: Level, body: impl Into<String>) -> Self {
        Self {
            level,
            body: body.into(),
            tags: String::new(),
        }
    }
}

/// Cookie name this module reads and writes. Separate from the
/// session and CSRF cookies so they don't collide.
pub const MESSAGES_COOKIE: &str = "rustango_messages";

/// How many messages the cookie may hold. Above this the **oldest**
/// is dropped, because the newest flash is the one the user just
/// caused. Each drop logs a `tracing::warn`, so a caller that keeps
/// pushing shows up in the logs. [`MAX_COOKIE_BYTES`] caps the size.
pub const MAX_MESSAGES: usize = 50;

/// Largest `Set-Cookie` value [`push`] emits; oldest messages go first
/// to stay under it. Browsers cap a cookie at about 4096 bytes.
pub const MAX_COOKIE_BYTES: usize = 4000;

/// Append a message and return the `Set-Cookie` value to attach to
/// the response. `extra_tags` is an extra class-name string for the
/// template; pass `""` if you don't need one.
///
/// ```ignore
/// let cookie = messages::push(
///     secret,
///     &headers,
///     messages::Level::Success,
///     "Saved.",
///     "fade-in",
/// );
/// ```
///
/// Each call starts from the request's cookie, so two calls in one
/// handler give two cookies and the browser keeps only the last. Use
/// [`Outbox`] to stage several messages in one response.
#[must_use]
pub fn push(
    secret: &[u8],
    headers: &HeaderMap,
    level: Level,
    body: &str,
    extra_tags: &str,
) -> String {
    let mut outbox = Outbox::new(secret, headers);
    outbox.push(level, body, extra_tags);
    outbox.set_cookie()
}

/// The messages one response stages: the request's cookie plus every
/// [`Outbox::push`], written as a single `Set-Cookie`.
///
/// ```ignore
/// let mut out = messages::Outbox::new(SECRET, &headers);
/// out.push(messages::Level::Success, "Saved.", "");
/// out.push(messages::Level::Warning, "Email not verified.", "");
/// let cookie = out.set_cookie();
/// ```
pub struct Outbox<'a> {
    secret: &'a [u8],
    messages: Vec<Message>,
}

redacted_debug!(Outbox<'_> { messages; secret });

impl<'a> Outbox<'a> {
    /// Start from the messages already in the request's cookie.
    #[must_use]
    pub fn new(secret: &'a [u8], headers: &HeaderMap) -> Self {
        Self {
            secret,
            messages: read_cookie(secret, headers).unwrap_or_default(),
        }
    }

    /// Stage one more message.
    pub fn push(&mut self, level: Level, body: &str, extra_tags: &str) -> &mut Self {
        self.messages.push(Message {
            level,
            body: body.to_owned(),
            tags: extra_tags.to_owned(),
        });
        self
    }

    /// The `Set-Cookie` value carrying every staged message.
    #[must_use]
    pub fn set_cookie(self) -> String {
        capped_cookie(self.secret, self.messages)
    }
}

fn capped_cookie(secret: &[u8], mut existing: Vec<Message>) -> String {
    // Drop oldest first, by count and then by size: a browser drops a
    // cookie over 4 KB whole, taking every message with it.
    loop {
        let cookie = set_cookie(secret, &existing, false);
        if existing.len() <= MAX_MESSAGES && cookie.len() <= MAX_COOKIE_BYTES {
            return cookie;
        }
        if existing.len() <= 1 {
            // Never drop the newest: shorten it until it fits.
            let Some(newest) = existing.pop() else {
                return cookie;
            };
            return truncate_to_fit(secret, newest);
        }
        let dropped = existing.remove(0);
        tracing::warn!(
            target: "rustango::messages",
            level = %dropped.level.as_str(),
            body = %dropped.body,
            "messages cookie over MAX_MESSAGES={MAX_MESSAGES} or {MAX_COOKIE_BYTES} bytes — dropped oldest message"
        );
    }
}

/// The cookie for `msg` alone, its body cut at the longest char
/// boundary that fits [`MAX_COOKIE_BYTES`] (tags too, if they alone overflow).
fn truncate_to_fit(secret: &[u8], mut msg: Message) -> String {
    let fits =
        |m: &Message| set_cookie(secret, std::slice::from_ref(m), false).len() <= MAX_COOKIE_BYTES;
    let full = std::mem::take(&mut msg.body);
    if !fits(&msg) {
        msg.tags.clear();
    }
    let cuts: Vec<usize> = full
        .char_indices()
        .map(|(i, _)| i)
        .chain([full.len()])
        .collect();
    // Largest cut that fits; cut 0 (empty body) always does.
    let (mut lo, mut hi) = (0, cuts.len() - 1);
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        msg.body = full[..cuts[mid]].to_owned();
        if fits(&msg) {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    msg.body = full[..cuts[lo]].to_owned();
    tracing::warn!(
        target: "rustango::messages",
        level = %msg.level.as_str(),
        kept = msg.body.len(),
        of = full.len(),
        "message alone exceeds {MAX_COOKIE_BYTES} bytes — truncated its body"
    );
    set_cookie(secret, std::slice::from_ref(&msg), false)
}

/// Read every staged message, plus a clear-cookie value to attach to
/// the response so they don't show again. Later drains see an empty
/// list until something pushes again.
///
/// The clear-cookie is `None` when no valid cookie was present, since
/// there is nothing to clear.
#[must_use]
pub fn drain(secret: &[u8], headers: &HeaderMap) -> (Vec<Message>, Option<String>) {
    let Some(messages) = read_cookie(secret, headers) else {
        return (Vec::new(), None);
    };
    let clear = set_cookie(secret, &[], true);
    (messages, Some(clear))
}

// ------------------------------------------------------------------ shortcuts

/// Shortcut for `push(Level::Debug, body, "")`.
#[must_use]
pub fn debug(secret: &[u8], headers: &HeaderMap, body: &str) -> String {
    push(secret, headers, Level::Debug, body, "")
}

/// Shortcut for `push(Level::Info, body, "")`.
#[must_use]
pub fn info(secret: &[u8], headers: &HeaderMap, body: &str) -> String {
    push(secret, headers, Level::Info, body, "")
}

/// Shortcut for `push(Level::Success, body, "")`.
#[must_use]
pub fn success(secret: &[u8], headers: &HeaderMap, body: &str) -> String {
    push(secret, headers, Level::Success, body, "")
}

/// Shortcut for `push(Level::Warning, body, "")`.
#[must_use]
pub fn warning(secret: &[u8], headers: &HeaderMap, body: &str) -> String {
    push(secret, headers, Level::Warning, body, "")
}

/// Shortcut for `push(Level::Error, body, "")`.
#[must_use]
pub fn error(secret: &[u8], headers: &HeaderMap, body: &str) -> String {
    push(secret, headers, Level::Error, body, "")
}

// ------------------------------------------------------------------ redirect-with-message

/// Stage a message at `level` and return a `302 Found` redirect to
/// `url` with the `Set-Cookie` already attached — the staging step
/// and the redirect in one call.
///
/// ```ignore
/// use rustango::http::messages::{redirect_with_message, Level};
///
/// async fn save_handler(headers: HeaderMap) -> Response {
///     // ... do the save ...
///     redirect_with_message(
///         SECRET, &headers, Level::Success, "Saved.", "/items",
///     )
/// }
/// ```
///
/// If the cookie value contains a byte a header may not carry (it
/// should not happen with normal message bodies), the redirect is
/// returned without the cookie: navigation still works, but the
/// message is dropped.
#[must_use]
pub fn redirect_with_message(
    secret: &[u8],
    headers: &HeaderMap,
    level: Level,
    body: &str,
    url: &str,
) -> Response {
    let cookie = push(secret, headers, level, body, "");
    let mut res = Response::builder()
        .status(axum::http::StatusCode::FOUND)
        .body(axum::body::Body::empty())
        .expect("302 + empty body is always valid");
    if let Ok(v) = axum::http::HeaderValue::from_str(url) {
        res.headers_mut().insert(axum::http::header::LOCATION, v);
    }
    if let Ok(v) = axum::http::HeaderValue::from_str(&cookie) {
        res.headers_mut().append(axum::http::header::SET_COOKIE, v);
    }
    res
}

/// Sugar for [`redirect_with_message`] at `Level::Success`.
#[must_use]
pub fn redirect_with_success(
    secret: &[u8],
    headers: &HeaderMap,
    body: &str,
    url: &str,
) -> Response {
    redirect_with_message(secret, headers, Level::Success, body, url)
}

/// Sugar for [`redirect_with_message`] at `Level::Info`.
#[must_use]
pub fn redirect_with_info(secret: &[u8], headers: &HeaderMap, body: &str, url: &str) -> Response {
    redirect_with_message(secret, headers, Level::Info, body, url)
}

/// Sugar for [`redirect_with_message`] at `Level::Warning`.
#[must_use]
pub fn redirect_with_warning(
    secret: &[u8],
    headers: &HeaderMap,
    body: &str,
    url: &str,
) -> Response {
    redirect_with_message(secret, headers, Level::Warning, body, url)
}

/// Sugar for [`redirect_with_message`] at `Level::Error`.
#[must_use]
pub fn redirect_with_error(secret: &[u8], headers: &HeaderMap, body: &str, url: &str) -> Response {
    redirect_with_message(secret, headers, Level::Error, body, url)
}

// ------------------------------------------------------------------ Tera helper

/// Drain the messages and put them in the Tera context as
/// `messages`, a list of `{level, body, tags}`. Returns the
/// clear-cookie to attach to the response.
///
/// ```jinja
/// {% for msg in messages %}
///   <div class="message message--{{ msg.level }} {{ msg.tags }}">{{ msg.body }}</div>
/// {% endfor %}
/// ```
#[cfg(feature = "template_views")]
#[must_use]
pub fn stamp_into_context(
    secret: &[u8],
    headers: &HeaderMap,
    ctx: &mut tera::Context,
) -> Option<String> {
    let (msgs, clear) = drain(secret, headers);
    ctx.insert("messages", &msgs);
    clear
}

// ------------------------------------------------------------------ cookie internals

fn read_cookie(secret: &[u8], headers: &HeaderMap) -> Option<Vec<Message>> {
    let value = crate::http::cookies::cookie_from_headers(headers, MESSAGES_COOKIE)?;
    if secret.is_empty() {
        // Anyone can sign with an empty key, so the message proves nothing.
        tracing::error!(target: "rustango::messages", "the messages secret is empty; flash messages are dropped");
        return None;
    }
    let (payload_b64, sig_b64) = value.split_once('.')?;
    let payload = URL_SAFE_NO_PAD.decode(payload_b64).ok()?;
    let sig = URL_SAFE_NO_PAD.decode(sig_b64).ok()?;
    if !verify_sig(secret, &payload, &sig) {
        return None;
    }
    serde_json::from_slice(&payload).ok()
}

fn set_cookie(secret: &[u8], messages: &[Message], clearing: bool) -> String {
    let payload = serde_json::to_vec(messages).expect("Vec<Message> serializes");
    let sig = compute_sig(secret, &payload);
    let body = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(&payload),
        URL_SAFE_NO_PAD.encode(&sig)
    );
    // Path=/ so any later request drains them, SameSite=Lax so they
    // survive the redirect GET, HttpOnly so JS cannot read them
    // (a message body can carry validation hints).
    let max_age = if clearing { "Max-Age=0; " } else { "" };
    format!("{MESSAGES_COOKIE}={body}; Path=/; SameSite=Lax; HttpOnly; {max_age}")
}

fn compute_sig(secret: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut mac = <Hmac<Sha256>>::new_from_slice(secret).expect("HMAC accepts any key");
    mac.update(payload);
    mac.finalize().into_bytes().to_vec()
}

fn verify_sig(secret: &[u8], payload: &[u8], sig: &[u8]) -> bool {
    let mut mac = <Hmac<Sha256>>::new_from_slice(secret).expect("HMAC accepts any key");
    mac.update(payload);
    mac.verify_slice(sig).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &[u8] = b"test-secret-32-bytes-aaaaaaaaaaaa";

    fn empty_headers() -> axum::http::HeaderMap {
        axum::http::HeaderMap::new()
    }

    fn headers_with(cookie: &str) -> axum::http::HeaderMap {
        let mut h = axum::http::HeaderMap::new();
        h.insert(
            axum::http::header::COOKIE,
            axum::http::HeaderValue::from_str(cookie).unwrap(),
        );
        h
    }

    /// Take the `name=value` part of a `Set-Cookie` so it can go back
    /// into the next request's `Cookie:` header.
    fn cookie_from_set(set: &str) -> String {
        let first = set.split(';').next().unwrap();
        first.to_owned()
    }

    #[test]
    fn outbox_debug_hides_the_signing_key() {
        let mut out = Outbox::new(SECRET, &empty_headers());
        out.push(Level::Info, "hi", "");
        let shown = format!("{out:?}");
        assert!(!shown.contains("116, 101, 115, 116"), "{shown}");
        assert!(
            shown.contains("[redacted]") && shown.contains("hi"),
            "{shown}"
        );
    }

    #[test]
    fn level_round_trips_via_str() {
        for l in [
            Level::Debug,
            Level::Info,
            Level::Success,
            Level::Warning,
            Level::Error,
        ] {
            assert_eq!(Level::from_str(l.as_str()), Ok(l));
        }
        assert!(Level::from_str("nope").is_err());
    }

    #[test]
    fn push_then_drain_returns_message() {
        let set = push(SECRET, &empty_headers(), Level::Success, "Saved.", "");
        let cookie = cookie_from_set(&set);
        let (msgs, clear) = drain(SECRET, &headers_with(&cookie));
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].level, Level::Success);
        assert_eq!(msgs[0].body, "Saved.");
        assert!(clear.is_some(), "drain should return a clear-cookie");
    }

    #[test]
    fn push_appends_to_existing_messages() {
        let set1 = push(SECRET, &empty_headers(), Level::Info, "one", "");
        let cookie1 = cookie_from_set(&set1);
        let set2 = push(SECRET, &headers_with(&cookie1), Level::Warning, "two", "");
        let cookie2 = cookie_from_set(&set2);
        let (msgs, _) = drain(SECRET, &headers_with(&cookie2));
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].body, "one");
        assert_eq!(msgs[1].body, "two");
    }

    /// Two messages staged in one handler both reach the next request.
    #[test]
    fn outbox_keeps_every_message_of_one_response() {
        let first = push(SECRET, &empty_headers(), Level::Info, "older", "");
        let inbound = headers_with(&cookie_from_set(&first));
        let mut out = Outbox::new(SECRET, &inbound);
        out.push(Level::Success, "one", "")
            .push(Level::Warning, "two", "x");
        let set = out.set_cookie();
        let (msgs, _) = drain(SECRET, &headers_with(&cookie_from_set(&set)));
        let bodies: Vec<_> = msgs.iter().map(|m| m.body.as_str()).collect();
        assert_eq!(bodies, ["older", "one", "two"]);
        assert_eq!(msgs[2].tags, "x");
    }

    #[test]
    fn drain_with_no_cookie_returns_empty_no_clear() {
        let (msgs, clear) = drain(SECRET, &empty_headers());
        assert!(msgs.is_empty());
        assert!(clear.is_none(), "no cookie → nothing to clear");
    }

    #[test]
    fn drain_clears_cookie_via_max_age_zero() {
        let set = push(SECRET, &empty_headers(), Level::Info, "msg", "");
        let cookie = cookie_from_set(&set);
        let (_, clear) = drain(SECRET, &headers_with(&cookie));
        let clear = clear.unwrap();
        assert!(
            clear.contains("Max-Age=0"),
            "clear cookie should set Max-Age=0: {clear}"
        );
    }

    #[test]
    fn tampered_cookie_returns_empty_doesnt_crash() {
        let set = push(SECRET, &empty_headers(), Level::Success, "real", "");
        let cookie = cookie_from_set(&set);
        // Change one byte of the payload so the signature fails.
        // Stays ASCII so the `&str` boundaries don't shift.
        let eq = cookie.find('=').unwrap();
        let mut tampered = String::with_capacity(cookie.len());
        tampered.push_str(&cookie[..=eq]);
        let target = &cookie[eq + 1..];
        let first_char = target.chars().next().unwrap();
        // Swapping case gives another valid base64url symbol.
        let flipped = if first_char.is_ascii_uppercase() {
            first_char.to_ascii_lowercase()
        } else if first_char.is_ascii_lowercase() {
            first_char.to_ascii_uppercase()
        } else {
            // Digit or `-`/`_`: use a symbol we know differs.
            'X'
        };
        tampered.push(flipped);
        tampered.push_str(&target[first_char.len_utf8()..]);
        let (msgs, _) = drain(SECRET, &headers_with(&tampered));
        assert!(msgs.is_empty(), "tampered cookie must NOT round-trip");
    }

    #[test]
    fn wrong_secret_rejects_cookie() {
        let set = push(SECRET, &empty_headers(), Level::Success, "real", "");
        let cookie = cookie_from_set(&set);
        let (msgs, _) = drain(b"different-secret", &headers_with(&cookie));
        assert!(msgs.is_empty());
    }

    #[test]
    fn five_shortcuts_emit_the_right_level() {
        let cases: &[(fn(&[u8], &axum::http::HeaderMap, &str) -> String, Level)] = &[
            (debug, Level::Debug),
            (info, Level::Info),
            (success, Level::Success),
            (warning, Level::Warning),
            (error, Level::Error),
        ];
        for (shortcut, want) in cases {
            let set = shortcut(SECRET, &empty_headers(), "hi");
            let cookie = cookie_from_set(&set);
            let (msgs, _) = drain(SECRET, &headers_with(&cookie));
            assert_eq!(msgs[0].level, *want);
        }
    }

    #[test]
    fn extra_tags_round_trip_through_cookie() {
        let set = push(
            SECRET,
            &empty_headers(),
            Level::Warning,
            "Heads up",
            "dismissible fade",
        );
        let cookie = cookie_from_set(&set);
        let (msgs, _) = drain(SECRET, &headers_with(&cookie));
        assert_eq!(msgs[0].tags, "dismissible fade");
    }

    #[test]
    fn push_caps_at_max_messages_drops_oldest() {
        // Push past MAX_MESSAGES; the oldest should go first.
        let mut headers = empty_headers();
        let total = MAX_MESSAGES + 5;
        for i in 0..total {
            let body = format!("msg-{i}");
            let set = push(SECRET, &headers, Level::Info, &body, "");
            let cookie = cookie_from_set(&set);
            headers = headers_with(&cookie);
        }
        let (msgs, _) = drain(SECRET, &headers);
        assert_eq!(msgs.len(), MAX_MESSAGES, "must cap at MAX_MESSAGES");
        // We pushed 0..54, so the first survivor is `msg-5`.
        assert_eq!(msgs[0].body, "msg-5");
        assert_eq!(msgs.last().unwrap().body, format!("msg-{}", total - 1));
    }

    /// Long messages stay under the browser's cookie size limit by
    /// dropping the oldest, so the newest still arrives.
    #[test]
    fn push_caps_the_cookie_size_and_keeps_the_newest() {
        let mut headers = empty_headers();
        let mut set = String::new();
        for i in 0..10 {
            let body = format!("{i}-{}", "x".repeat(600));
            set = push(SECRET, &headers, Level::Info, &body, "");
            headers = headers_with(&cookie_from_set(&set));
        }
        assert!(
            set.len() <= MAX_COOKIE_BYTES,
            "cookie is {} bytes",
            set.len()
        );
        let (msgs, _) = drain(SECRET, &headers);
        assert!(!msgs.is_empty() && msgs.len() < 10);
        assert!(msgs.last().unwrap().body.starts_with("9-"), "newest lost");
    }

    /// A single message over the size cap is truncated, never dropped.
    #[test]
    fn push_truncates_an_oversized_newest_message() {
        let mut headers = empty_headers();
        let first = push(SECRET, &headers, Level::Info, "older", "");
        headers = headers_with(&cookie_from_set(&first));
        let body = format!("newest-{}", "é".repeat(5000));
        let set = push(SECRET, &headers, Level::Error, &body, "");
        assert!(
            set.len() <= MAX_COOKIE_BYTES,
            "cookie is {} bytes",
            set.len()
        );
        let (msgs, _) = drain(SECRET, &headers_with(&cookie_from_set(&set)));
        assert_eq!(msgs.len(), 1, "the newest must survive");
        assert_eq!(msgs[0].level, Level::Error);
        assert!(msgs[0].body.starts_with("newest-") && msgs[0].body.len() > 100);
        assert!(body.starts_with(&msgs[0].body));
    }

    #[cfg(feature = "template_views")]
    #[test]
    fn stamp_into_context_inserts_messages_as_list() {
        let set = push(SECRET, &empty_headers(), Level::Success, "Saved", "");
        let cookie = cookie_from_set(&set);
        let mut ctx = tera::Context::new();
        let clear = stamp_into_context(SECRET, &headers_with(&cookie), &mut ctx);
        assert!(clear.is_some());

        // Render through Tera to confirm the context shape.
        let mut tera = tera::Tera::default();
        tera.add_raw_template(
            "_",
            "{% for m in messages %}{{ m.level }}:{{ m.body }};{% endfor %}",
        )
        .unwrap();
        let out = tera.render("_", &ctx).unwrap();
        assert_eq!(out, "success:Saved;");
    }

    // -------- redirect_with_message + sugar helpers --------

    /// Pull `name=value` off a response's `Set-Cookie` so the next
    /// request can send it back.
    fn set_cookie_value(res: &axum::response::Response) -> String {
        let v = res
            .headers()
            .get(axum::http::header::SET_COOKIE)
            .expect("Set-Cookie present");
        cookie_from_set(v.to_str().unwrap())
    }

    #[test]
    fn redirect_with_message_emits_302_with_location_and_set_cookie() {
        let res =
            redirect_with_message(SECRET, &empty_headers(), Level::Success, "Saved.", "/items");
        assert_eq!(res.status(), axum::http::StatusCode::FOUND);
        let loc = res
            .headers()
            .get(axum::http::header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap();
        assert_eq!(loc, "/items");
        assert!(res.headers().get(axum::http::header::SET_COOKIE).is_some());
    }

    #[test]
    fn redirect_with_message_cookie_decodes_back_to_message() {
        // Read the cookie back through `drain` to prove the helper
        // signed a payload our own reader accepts.
        let res =
            redirect_with_message(SECRET, &empty_headers(), Level::Warning, "Heads up.", "/x");
        let cookie = set_cookie_value(&res);
        let (msgs, _clear) = drain(SECRET, &headers_with(&cookie));
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].level, Level::Warning);
        assert_eq!(msgs[0].body, "Heads up.");
    }

    #[test]
    fn redirect_with_success_stages_at_success_level() {
        let res = redirect_with_success(SECRET, &empty_headers(), "Created.", "/items");
        let cookie = set_cookie_value(&res);
        let (msgs, _) = drain(SECRET, &headers_with(&cookie));
        assert_eq!(msgs[0].level, Level::Success);
        assert_eq!(msgs[0].body, "Created.");
    }

    #[test]
    fn redirect_with_info_stages_at_info_level() {
        let res = redirect_with_info(SECRET, &empty_headers(), "FYI.", "/x");
        let cookie = set_cookie_value(&res);
        let (msgs, _) = drain(SECRET, &headers_with(&cookie));
        assert_eq!(msgs[0].level, Level::Info);
    }

    #[test]
    fn redirect_with_warning_stages_at_warning_level() {
        let res = redirect_with_warning(SECRET, &empty_headers(), "Careful.", "/x");
        let cookie = set_cookie_value(&res);
        let (msgs, _) = drain(SECRET, &headers_with(&cookie));
        assert_eq!(msgs[0].level, Level::Warning);
    }

    #[test]
    fn redirect_with_error_stages_at_error_level() {
        let res = redirect_with_error(SECRET, &empty_headers(), "Boom.", "/x");
        let cookie = set_cookie_value(&res);
        let (msgs, _) = drain(SECRET, &headers_with(&cookie));
        assert_eq!(msgs[0].level, Level::Error);
    }

    #[test]
    fn redirect_with_message_preserves_existing_staged_messages() {
        // The redirect's cookie must carry both messages.
        let first_set = push(SECRET, &empty_headers(), Level::Info, "First.", "");
        let inbound = headers_with(&cookie_from_set(&first_set));
        let res = redirect_with_message(SECRET, &inbound, Level::Success, "Second.", "/x");
        let cookie = set_cookie_value(&res);
        let (msgs, _) = drain(SECRET, &headers_with(&cookie));
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].body, "First.");
        assert_eq!(msgs[1].body, "Second.");
    }

    #[test]
    fn redirect_with_message_drops_cookie_on_invalid_url_but_keeps_redirect_status() {
        // `HeaderValue::from_str` rejects CRLF in the URL, which
        // blocks response splitting. The cookie is still valid.
        let res = redirect_with_message(
            SECRET,
            &empty_headers(),
            Level::Info,
            "Note.",
            "/safe\r\nX: y",
        );
        assert_eq!(res.status(), axum::http::StatusCode::FOUND);
        assert!(
            res.headers().get(axum::http::header::LOCATION).is_none(),
            "CRLF URL must be dropped",
        );
        // The cookie still rides along, so the message isn't lost.
        assert!(res.headers().get(axum::http::header::SET_COOKIE).is_some());
    }

    /// Anyone can sign with an empty key, so such a cookie proves nothing.
    #[test]
    fn an_empty_secret_reads_no_message() {
        let set = push(b"", &empty_headers(), Level::Success, "forged", "");
        let headers = headers_with(&cookie_from_set(&set));
        assert!(drain(b"", &headers).0.is_empty());
    }
}
