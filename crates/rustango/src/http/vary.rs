//! `Vary` header merging shared by the response layers.

use axum::http::header::VARY;
use axum::http::{HeaderMap, HeaderValue};

/// Request headers that carry a caller credential.
#[cfg(any(feature = "cache-page", all(feature = "admin", feature = "cache")))]
pub(crate) const CREDENTIAL_HEADERS: [axum::http::HeaderName; 3] = [
    axum::http::header::AUTHORIZATION,
    axum::http::header::COOKIE,
    axum::http::HeaderName::from_static("x-api-key"),
];

/// Add `token` to `Vary` unless it (or `*`) is already listed, folding
/// every existing `Vary` value into one header.
pub(crate) fn add_vary(headers: &mut HeaderMap, token: &'static str) {
    if headers.contains_key(VARY) {
        add_vary_name(headers, token);
    } else {
        headers.insert(VARY, HeaderValue::from_static(token));
    }
}

/// [`add_vary`] for a name known only at run time.
pub(crate) fn add_vary_name(headers: &mut HeaderMap, token: &str) {
    let existing: Vec<&str> = headers
        .get_all(VARY)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .collect();
    if existing
        .iter()
        .any(|t| *t == "*" || t.eq_ignore_ascii_case(token))
    {
        return;
    }
    let mut joined = existing.join(", ");
    if !joined.is_empty() {
        joined.push_str(", ");
    }
    joined.push_str(token);
    if let Ok(v) = HeaderValue::from_str(&joined) {
        headers.insert(VARY, v);
    }
}

/// Whether any `Cache-Control` line holds `directive`, with or without a value.
pub(crate) fn has_directive(headers: &HeaderMap, directive: &str) -> bool {
    headers
        .get_all(axum::http::header::CACHE_CONTROL)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|d| {
            let name = d.split_once('=').map_or(d, |(name, _)| name);
            name.trim().eq_ignore_ascii_case(directive)
        })
}

/// Make `Cache-Control` `private`: any `public` is dropped, freshness
/// directives such as `max-age` are kept.
#[cfg_attr(
    not(any(
        feature = "tenancy",
        feature = "template_views",
        feature = "cache-page"
    )),
    allow(dead_code)
)]
pub(crate) fn mark_private(headers: &mut HeaderMap) {
    use axum::http::header::CACHE_CONTROL;
    // Every line, so a `no-store` on a second one survives the rewrite.
    let mut directives: Vec<String> = headers
        .get_all(CACHE_CONTROL)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|d| d.trim().to_owned())
        .filter(|d| {
            !d.is_empty() && !d.eq_ignore_ascii_case("public") && !d.eq_ignore_ascii_case("private")
        })
        .collect();
    directives.insert(0, "private".to_owned());
    if let Ok(v) = HeaderValue::from_str(&directives.join(", ")) {
        headers.insert(CACHE_CONTROL, v);
    }
}

/// [`mark_private`] plus `no-store`, for pages that carry secrets.
#[cfg_attr(
    not(any(feature = "tenancy", feature = "template_views")),
    allow(dead_code)
)]
pub(crate) fn mark_no_store(headers: &mut HeaderMap) {
    use axum::http::header::CACHE_CONTROL;
    mark_private(headers);
    if has_directive(headers, "no-store") {
        return;
    }
    let current = headers
        .get(CACHE_CONTROL)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("private");
    if let Ok(v) = HeaderValue::from_str(&format!("{current}, no-store")) {
        headers.insert(CACHE_CONTROL, v);
    }
}

/// A reply that carries or refuses a credential: `no-store` and
/// `Pragma: no-cache` (RFC 6749 §5.1). For `middleware::map_response`.
#[cfg(any(feature = "tenancy", feature = "mcp"))]
pub(crate) async fn token_reply(mut resp: axum::response::Response) -> axum::response::Response {
    use axum::http::header::{CACHE_CONTROL, PRAGMA};
    let h = resp.headers_mut();
    h.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(PRAGMA, HeaderValue::from_static("no-cache"));
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_and_dedupes() {
        let mut h = HeaderMap::new();
        h.append(VARY, HeaderValue::from_static("Origin"));
        h.append(VARY, HeaderValue::from_static("cookie"));
        add_vary(&mut h, "Accept-Language");
        add_vary(&mut h, "Cookie");
        assert_eq!(h.get_all(VARY).iter().count(), 1);
        assert_eq!(h[VARY], "Origin, cookie, Accept-Language");
    }

    /// Every `Cache-Control` line is kept; only `public` goes.
    #[test]
    fn mark_private_keeps_directives_from_every_line() {
        use axum::http::header::CACHE_CONTROL;
        let mut h = HeaderMap::new();
        h.append(
            CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=60"),
        );
        h.append(CACHE_CONTROL, HeaderValue::from_static("no-store"));
        mark_private(&mut h);
        assert_eq!(h.get_all(CACHE_CONTROL).iter().count(), 1);
        assert_eq!(h[CACHE_CONTROL], "private, max-age=60, no-store");
    }

    /// `Vary: *` already covers every header, so it stays as is.
    #[test]
    fn star_is_left_alone() {
        let mut h = HeaderMap::new();
        h.insert(VARY, HeaderValue::from_static("*"));
        add_vary(&mut h, "Accept-Language");
        assert_eq!(h[VARY], "*");
    }

    /// A name on any line counts as listed, and `*` covers them all.
    #[test]
    fn add_vary_reads_every_line() {
        let mut h = HeaderMap::new();
        h.append(VARY, HeaderValue::from_static("Accept"));
        h.append(VARY, HeaderValue::from_static("Cookie"));
        add_vary(&mut h, "cookie");
        add_vary_name(&mut h, "HX-Request");
        let lines: Vec<_> = h.get_all(VARY).iter().collect();
        assert_eq!(lines, ["Accept, Cookie, HX-Request"]);
        h.append(VARY, HeaderValue::from_static("*"));
        add_vary(&mut h, "Origin");
        assert!(!h.get_all(VARY).iter().any(|v| v == "Origin"));
    }

    #[test]
    fn a_directive_is_found_on_any_line_with_or_without_a_value() {
        use axum::http::header::CACHE_CONTROL;
        let mut h = HeaderMap::new();
        h.append(CACHE_CONTROL, HeaderValue::from_static("max-age=60"));
        h.append(
            CACHE_CONTROL,
            HeaderValue::from_static("No-Store, private=\"x\""),
        );
        for d in ["max-age", "no-store", "private"] {
            assert!(has_directive(&h, d), "{d}");
        }
        assert!(!has_directive(&h, "public"));
        assert!(!has_directive(&h, "store"));
    }
}
