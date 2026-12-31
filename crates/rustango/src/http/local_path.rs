//! Paths on this site: which `?next=` a redirect may follow, and how a browser
//! resolves a path. The one copy of these rules.

use crate::http::url_codec;
#[cfg(any(feature = "tenancy", feature = "admin"))]
use axum::http::Method;

/// Open-redirect defence. Returns `Some(next)` only for a
/// same-origin, root-relative path. Rejects:
///
/// - URLs with a scheme (`http://evil.example/`, `//evil.example/x`)
/// - Backslash forms a browser turns into a host (`/\evil.example/x`)
/// - Percent-encoded forms of those
///   (`%2F%2Fevil.example/x` decodes to `//evil.example/x`)
/// - Control characters, empty and whitespace-only values
///
/// ```rust
/// use rustango::auth::decorators::safe_next;
/// assert_eq!(safe_next("/profile"), Some("/profile".to_owned()));
/// assert_eq!(safe_next("http://evil.example/x"), None);
/// assert_eq!(safe_next("//evil.example/x"), None);
/// assert_eq!(safe_next("/\\evil.example/x"), None);
/// assert_eq!(safe_next("%2F%2Fevil.example/x"), None);  // decoded → //evil
/// assert_eq!(safe_next(""), None);
/// ```
///
/// It does **not** check that the path is a real route. That is
/// intended: a 404 after login is far better than a phishing
/// redirect.
#[must_use]
pub fn safe_next(next: &str) -> Option<String> {
    let trimmed = next.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Raw control characters are the dangerous form. A browser strips
    // a raw TAB while parsing, so `/<TAB>/evil` leaves as the
    // protocol-relative `//evil`; a raw CR or LF breaks `HeaderValue`.
    // An encoded one is inert, since this returns the still-encoded
    // value.
    if trimmed.chars().any(char::is_control) {
        return None;
    }
    // Only the first two bytes decide the shape, so decode a bounded
    // prefix. Decoding the whole caller-supplied value to read two
    // bytes is costly on a pre-auth path.
    const SHAPE_PREFIX: usize = 24;
    let head: String = trimmed.chars().take(SHAPE_PREFIX).collect();
    if !is_safe_path(&url_codec::url_decode(&head)) {
        return None;
    }
    // The raw form must be path-shaped too: decoding can only reveal
    // a `//`, never hide one.
    if !is_safe_path(trimmed) {
        return None;
    }
    Some(trimmed.to_owned())
}

/// Shared check for the raw and the decoded form of `next`. The path
/// must start with `/` and must NOT start with `//` (scheme-relative)
/// or `/\` (backslash host).
fn is_safe_path(s: &str) -> bool {
    // Control characters first. A browser strips TAB, CR and LF while
    // parsing a URL, so `/<TAB>/evil.example/x` looks path-shaped here
    // and leaves as the protocol-relative `//evil.example/x`.
    // `HeaderValue` accepts TAB, so nothing downstream catches it.
    // Other callers rely on this check, so do not move it.
    if s.chars().any(char::is_control) {
        return false;
    }
    // Compare bytes instead of normalising a copy: the decision needs
    // only two bytes. A browser rewrites `\` to `/`, so `//` and `/\`
    // are both protocol-relative once the request leaves.
    let b = s.as_bytes();
    if b.first() != Some(&b'/') {
        return false;
    }
    !matches!(b.get(1), Some(b'/' | b'\\'))
}

/// A post-login `next` to land on: [`safe_next`], and not back on the
/// login or logout page, which would loop.
#[cfg(any(feature = "tenancy", feature = "admin"))]
pub(crate) fn login_next(next: Option<&str>, login_url: &str, logout_url: &str) -> Option<String> {
    let next = next.and_then(safe_next)?;
    let path = resolved_path(&next);
    // `/login_attempts` is a page like any other.
    let loops = |url: &str| path_is_under(&path, &resolved_path(url));
    (!loops(login_url) && !loops(logout_url)).then_some(next)
}

/// The page to come back to after a sign-in: what a GET asked for, with its
/// query. Another method has none; repeating its path as a GET would only 405.
#[cfg(any(feature = "tenancy", feature = "admin"))]
pub(crate) fn wanted_page<'a>(method: &Method, wanted: &'a str) -> Option<&'a str> {
    (method == Method::GET || method == Method::HEAD).then_some(wanted)
}

/// The path of `next` as a browser resolves it: query and fragment cut,
/// percent-decoded, `\` read as `/`.
#[cfg(any(feature = "tenancy", feature = "admin"))]
pub(crate) fn resolved_path(next: &str) -> String {
    let raw = next.split(['?', '#']).next().unwrap_or_default();
    url_codec::url_decode(raw).replace('\\', "/")
}

/// Whether a resolved path has a `.` or `..` segment a browser would collapse.
#[cfg(any(feature = "tenancy", all(feature = "admin", feature = "sso")))]
pub(crate) fn has_dot_segment(resolved: &str) -> bool {
    resolved.split('/').any(|seg| seg == "." || seg == "..")
}

/// Is `path` at or below the path prefix `prefix` (`/acme`)?
#[cfg(any(feature = "tenancy", feature = "admin"))]
pub(crate) fn path_is_under(path: &str, prefix: &str) -> bool {
    let p = prefix.trim_end_matches('/');
    !p.is_empty()
        && path
            .strip_prefix(p)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_next_accepts_root_relative_paths() {
        assert_eq!(safe_next("/profile"), Some("/profile".to_owned()));
        assert_eq!(safe_next("/posts/42"), Some("/posts/42".to_owned()));
        assert_eq!(
            safe_next("/search?q=hello"),
            Some("/search?q=hello".to_owned())
        );
    }

    #[test]
    fn safe_next_rejects_absolute_urls() {
        assert_eq!(safe_next("http://evil.example/x"), None);
        assert_eq!(safe_next("https://evil.example/x"), None);
        assert_eq!(safe_next("ftp://evil.example/"), None);
        // Scheme-relative is a phishing vector: a browser routes
        // this to <host>/x.
        assert_eq!(safe_next("//evil.example/x"), None);
    }

    #[test]
    fn safe_next_rejects_backslash_variant() {
        // A browser rewrites the backslash to `/`, giving
        // `//evil.example/x`, which routes to the attacker's host.
        assert_eq!(safe_next("/\\evil.example/x"), None);
    }

    #[test]
    fn safe_next_rejects_percent_encoded_bypass() {
        // These start with `/` but decode to `//evil.example/x`, a
        // phishing redirect. The fix is to decode before checking.
        assert_eq!(safe_next("%2F%2Fevil.example/x"), None);
        assert_eq!(safe_next("%2f%2fevil.example/x"), None);
        // Double-slash with the second slash encoded.
        assert_eq!(safe_next("/%2Fevil.example/x"), None);
        // Backslash variant percent-encoded.
        assert_eq!(safe_next("/%5Cevil.example/x"), None);
    }

    #[test]
    fn safe_next_accepts_legitimate_percent_encodes_in_path() {
        // Only percent-encodes that decode to a host pattern are
        // rejected. A literal `%20` in the path stays valid.
        assert_eq!(
            safe_next("/profile/hello%20world"),
            Some("/profile/hello%20world".to_owned())
        );
    }

    #[test]
    fn safe_next_rejects_empty_and_whitespace() {
        assert_eq!(safe_next(""), None);
        assert_eq!(safe_next("   "), None);
        assert_eq!(safe_next("\t\n"), None);
    }

    #[test]
    fn safe_next_strips_surrounding_whitespace() {
        assert_eq!(safe_next("  /profile  "), Some("/profile".to_owned()));
    }

    #[cfg(any(feature = "tenancy", feature = "admin"))]
    #[test]
    fn only_a_get_has_a_page_to_come_back_to() {
        let wanted = "/admin/posts?page=2";
        for (method, page) in [
            (Method::GET, Some(wanted)),
            (Method::HEAD, Some(wanted)),
            (Method::POST, None),
            (Method::DELETE, None),
        ] {
            assert_eq!(wanted_page(&method, wanted), page, "{method}");
        }
    }

    /// Only the login and logout pages and what is below them loop.
    #[cfg(any(feature = "tenancy", feature = "admin"))]
    #[test]
    fn login_next_keeps_pages_that_only_begin_like_the_login_page() {
        let next = |n| login_next(Some(n), "/admin/login", "/admin/logout");
        for page in [
            "/admin/login_attempts",
            "/admin/login-history?page=2",
            "/admin/logouts",
        ] {
            assert_eq!(next(page).as_deref(), Some(page));
        }
        for page in [
            "/admin/login",
            "/admin/login/totp",
            "/admin/login?next=/x",
            "/admin/logout#x",
            "/admin/%6Cogin",
            "//evil.example",
        ] {
            assert_eq!(next(page), None, "{page}");
        }
    }
}
