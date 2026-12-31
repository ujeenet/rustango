//! Host-header allowlist middleware.
//!
//! The client sends the `Host:` header, so it is only a claim. Code
//! that builds absolute URLs, reset links or cache keys from it trusts
//! whoever called. This layer is the check: a request whose `Host` is
//! not on the list is rejected with a 400. It is an allowlist, not a
//! blocklist, so a host you never named is refused without you having
//! to predict it.
//!
//! Entries may be exact hosts (`example.com`), dot-prefix subdomain
//! wildcards (`.example.com` matches `api.example.com` and
//! `example.com` itself), or the catch-all `*`.
//!
//! ## Quick start
//!
//! ```ignore
//! use rustango::middleware::host_validation::{AllowedHostsLayer, AllowedHostsRouterExt};
//!
//! let app = Router::new()
//!     .route("/", get(home))
//!     .allowed_hosts(AllowedHostsLayer::new([
//!         "example.com",
//!         ".example.com",       // any subdomain
//!         "localhost",
//!     ]));
//! ```
//!
//! The host is `Host`, or the HTTP/2 `:authority` when there is none.
//! A missing or unlisted host gets a `400 Bad Request`. The body
//! echoes the rejected host to help ops, but never the allowed list.
//!
//! ## Settings wiring
//!
//! `Settings.security.allowed_hosts: Vec<String>` feeds
//! [`AllowedHostsLayer::from_settings_list`]. An empty list turns the
//! check off, so the operator has to opt in. When the server mounts
//! `/health` and `/ready`, those two skip the check: probes send the
//! pod IP as host.
//!
//! [`AllowedHostsLayer::from_settings_list`]: crate::middleware::host_validation::AllowedHostsLayer::from_settings_list

use crate::http::api_errors::ApiError;
use crate::http::urls;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::Request;
use axum::http::{Response, StatusCode};
use axum::Router;

/// One allowed-host entry, pre-parsed so matching allocates nothing
/// per request.
#[derive(Clone, Debug)]
enum Pattern {
    /// Catch-all `*`: every host matches, which switches the check
    /// off. Dangerous in production — name your hosts instead.
    Wildcard,
    /// Exact match against the lowercased `Host` header.
    Exact(String),
    /// Dot-prefix wildcard `.example.com`: matches `example.com` and
    /// any subdomain. Stored without the leading dot.
    Subdomain(String),
}

impl Pattern {
    fn parse(entry: &str) -> Option<Self> {
        // Hosts are compared without the trailing FQDN dot; so are entries.
        let entry = entry.trim();
        let entry = entry.strip_suffix('.').unwrap_or(entry);
        if entry.is_empty() {
            return None;
        }
        if entry == "*" {
            return Some(Self::Wildcard);
        }
        if let Some(rest) = entry.strip_prefix('.') {
            if rest.is_empty() {
                return None;
            }
            return Some(Self::Subdomain(rest.to_ascii_lowercase()));
        }
        Some(Self::Exact(entry.to_ascii_lowercase()))
    }

    fn matches(&self, host: &str) -> bool {
        match self {
            Self::Wildcard => true,
            Self::Exact(h) => host == h,
            Self::Subdomain(tail) => {
                // Match the base domain itself, or a host ending in
                // `.<tail>`. The dot matters: without it
                // `eviltail.com` would match `.tail.com`.
                host == tail
                    || host
                        .strip_suffix(tail)
                        .is_some_and(|prefix| prefix.ends_with('.'))
            }
        }
    }
}

/// The parsed pattern list. Apply it with
/// [`AllowedHostsRouterExt::allowed_hosts`].
#[derive(Clone)]
pub struct AllowedHostsLayer {
    patterns: Arc<Vec<Pattern>>,
    /// `/health` and `/ready` pass: probes send the pod IP as host.
    probes_exempt: bool,
}

impl AllowedHostsLayer {
    /// Build a layer from allowed-host entries: exact hostnames,
    /// `.example.com` subdomain wildcards, or the catch-all `*`.
    /// Blank entries are dropped.
    #[must_use]
    pub fn new<I, S>(entries: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let patterns: Vec<Pattern> = entries
            .into_iter()
            .filter_map(|s| Pattern::parse(s.as_ref()))
            .collect();
        Self {
            patterns: Arc::new(patterns),
            probes_exempt: false,
        }
    }

    /// Also allow `host`, unless the list is empty (every host passes).
    #[cfg(all(feature = "tenancy", feature = "sso"))]
    #[must_use]
    pub(crate) fn with_host(mut self, host: &str) -> Self {
        if !self.patterns.is_empty() {
            if let Some(p) = Pattern::parse(host) {
                Arc::make_mut(&mut self.patterns).push(p);
            }
        }
        self
    }

    /// Let the built-in health endpoints through, as the server does
    /// when it mounts them.
    #[cfg_attr(not(all(feature = "manage", feature = "config")), allow(dead_code))]
    #[must_use]
    pub(crate) fn exempt_probes(mut self) -> Self {
        self.probes_exempt = true;
        self
    }

    /// Wire from `Settings.security.allowed_hosts`. An empty list
    /// disables the layer and every host passes.
    #[must_use]
    pub fn from_settings_list<I, S>(entries: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        Self::new(entries)
    }

    /// `true` when the list permits this host header. An empty list
    /// passes every host: the operator opted out.
    #[must_use]
    pub fn permits(&self, host: &str) -> bool {
        if self.patterns.is_empty() {
            return true;
        }
        let Some(host) = urls::normalize_host(host) else {
            return false;
        };
        self.patterns.iter().any(|p| p.matches(&host))
    }
}

/// Router extension: `.allowed_hosts(layer)`.
pub trait AllowedHostsRouterExt {
    #[must_use]
    fn allowed_hosts(self, layer: AllowedHostsLayer) -> Self;
}

impl<S: Clone + Send + Sync + 'static> AllowedHostsRouterExt for Router<S> {
    fn allowed_hosts(self, layer: AllowedHostsLayer) -> Self {
        self.layer(crate::middleware::gate::GateLayer::new(layer))
    }
}

impl crate::middleware::gate::Gate for AllowedHostsLayer {
    fn check(&self, req: &mut Request<Body>) -> Option<Response<Body>> {
        refuse(self, req)
    }
}

/// The `400` for a Host not on the list, or `None` when it may pass.
fn refuse(cfg: &AllowedHostsLayer, req: &Request<Body>) -> Option<Response<Body>> {
    if cfg.probes_exempt && crate::http::health::is_probe_path(req.uri().path()) {
        return None;
    }
    // HTTP/2 sends `:authority`, not `Host`.
    let host = urls::request_authority(req.headers(), req.uri()).unwrap_or("");
    if cfg.permits(host) {
        None
    } else {
        let msg = format!(
            "DisallowedHost: rejected Host header {host:?} — \
             add it to Settings.security.allowed_hosts to allow"
        );
        Some(ApiError::rejection(StatusCode::BAD_REQUEST, &msg))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_list_passes_every_host() {
        let layer = AllowedHostsLayer::new(Vec::<String>::new());
        assert!(layer.permits("anywhere.example.com"));
        assert!(layer.permits(""));
    }

    #[test]
    fn exact_match_is_case_insensitive() {
        let layer = AllowedHostsLayer::new(["Example.COM"]);
        assert!(layer.permits("example.com"));
        assert!(layer.permits("EXAMPLE.com"));
        assert!(!layer.permits("api.example.com"));
    }

    #[test]
    fn dot_prefix_wildcard_matches_subdomains_plus_base() {
        let layer = AllowedHostsLayer::new([".example.com"]);
        assert!(layer.permits("example.com"));
        assert!(layer.permits("api.example.com"));
        assert!(layer.permits("a.b.example.com"));
        // `evilexample.com` ends with "example.com" but is not a
        // subdomain: the boundary character is not a dot.
        assert!(!layer.permits("evilexample.com"));
    }

    #[test]
    fn star_is_catchall() {
        let layer = AllowedHostsLayer::new(["*"]);
        assert!(layer.permits("anything"));
        assert!(layer.permits("attacker.com"));
    }

    #[test]
    fn port_is_stripped_before_comparison() {
        let layer = AllowedHostsLayer::new(["example.com"]);
        assert!(layer.permits("example.com:8080"));
        assert!(layer.permits("example.com:443"));
    }

    /// The refusals of this layer and of the HTTPS redirect are in the app's
    /// error format.
    #[tokio::test]
    async fn a_refused_host_is_in_the_error_format() {
        use crate::http::error_format::{ErrorFormat, ErrorFormatRouterExt as _};
        use crate::middleware::ssl_redirect::{SslRedirectLayer, SslRedirectRouterExt as _};
        use tower::ServiceExt as _;
        let app = || axum::Router::new().route("/", axum::routing::get(|| async {}));
        let hosts = app().allowed_hosts(AllowedHostsLayer::new(["example.com"]));
        let https = app().ssl_redirect(SslRedirectLayer::new());
        for (app, host) in [(hosts, "evil.example"), (https, "a b")] {
            let app = app.error_format(ErrorFormat::ProblemDetails);
            let req = Request::builder()
                .uri("/")
                .header("host", host)
                .body(Body::empty())
                .unwrap();
            let res = app.oneshot(req).await.unwrap();
            assert_eq!(res.status(), StatusCode::BAD_REQUEST);
            assert_eq!(
                res.headers()[axum::http::header::CONTENT_TYPE],
                "application/problem+json",
                "{host}"
            );
        }
    }

    #[test]
    fn trailing_dot_host_matches_like_the_resolver() {
        let layer = AllowedHostsLayer::new(["example.com", ".app.test", "fqdn.test."]);
        assert!(layer.permits("example.com."));
        assert!(layer.permits("Example.COM.:8080"));
        assert!(layer.permits("acme.app.test."));
        assert!(layer.permits("fqdn.test"));
        assert!(!layer.permits("example.com.."));
    }

    #[test]
    fn ipv6_with_port_is_handled() {
        let layer = AllowedHostsLayer::new(["[::1]"]);
        assert!(layer.permits("[::1]:8080"));
    }

    /// A non-digit port is refused, not cut to its first host.
    #[test]
    fn a_port_is_digits_only() {
        let layer = AllowedHostsLayer::new(["good.com", "[::1]", "*"]);
        assert!(layer.permits("good.com:80"));
        assert!(layer.permits("[::1]:8080"));
        for bad in [
            "good.com:1@evil.com:2",
            "good.com:@evil.com",
            "[::1]:@evil.com",
        ] {
            assert!(!layer.permits(bad), "{bad}");
        }
    }

    #[test]
    fn whitespace_entries_are_ignored() {
        let layer = AllowedHostsLayer::new(["", "   ", "example.com"]);
        // Only the real entry counts; other hosts are still rejected.
        assert!(layer.permits("example.com"));
        assert!(!layer.permits("attacker.com"));
    }

    #[test]
    fn rejected_host_does_not_match_other_patterns_in_list() {
        let layer = AllowedHostsLayer::new(["a.com", ".b.com", "c.com"]);
        assert!(layer.permits("a.com"));
        assert!(layer.permits("foo.b.com"));
        assert!(layer.permits("c.com"));
        assert!(!layer.permits("d.com"));
        assert!(!layer.permits("malicious.a.com"));
    }
}
