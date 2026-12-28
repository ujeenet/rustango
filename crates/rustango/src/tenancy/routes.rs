//! [`RouteConfig`] — apex / tenant URL prefixes.
//!
//! Pre-0.28, every framework-internal URL was hardcoded:
//! `/__login`, `/__logout`, `/__admin`, `/__audit`, `/__static__`,
//! `/__brand__`. The `__` prefix was chosen to avoid colliding with
//! user routes, but apps shipping to production want friendly URLs
//! (`/login`, `/admin`) that match user expectations.
//!
//! [`RouteConfig::default`]
//! returns the friendly preset (`/login`, `/admin`, `/audit`, …).
//! Projects that need the older `__`-prefixed paths must
//! opt in via `RouteConfig::legacy()` or set the relevant fields
//! manually. Existing deployments calling
//! `Default::default()` will see their admin/login URLs change
//! shape — bookmarks and external integrations need updating.
//!
//! `RouteConfig` exposes those prefixes so any
//! `Server::Builder` / `TenantAdminBuilder` /
//! `operator_console::router_*` consumer can override them.
//!
//! ## Wiring
//!
//! ```ignore
//! use rustango::tenancy::RouteConfig;
//!
//! let routes = RouteConfig::default()
//!     .with_login_url("/login".to_owned())
//!     .with_logout_url("/logout".to_owned())
//!     .with_admin_url("/admin".to_owned());
//!
//! // Tenancy server builder picks it up via `routes(...)` setter.
//! ```
//!
//! ## Reserved namespace caveat
//!
//! When apps move away from the `__` prefix, user routes like
//! `/admin/settings` could collide with the admin mount. The
//! framework doesn't enforce non-collision — pick a prefix nothing
//! else in your app uses.

use std::time::Duration;

/// Seconds that override [`RouteConfig::impersonation_ttl`] on the server.
pub(crate) const IMPERSONATION_TTL_ENV: &str = "RUSTANGO_OPERATOR_IMPERSONATION_TTL_SECS";

/// Apex / tenant URL prefixes. Every framework-internal URL is
/// derived from this struct (login, logout, admin, audit, static
/// and brand asset paths), plus the session lifetimes.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RouteConfig {
    /// URL of the login form / submit endpoint, on both the
    /// tenant admin and the operator console. Default
    /// `/login`.
    pub login_url: String,
    /// URL of the logout endpoint (POST) on both consoles.
    /// Default `/logout`.
    pub logout_url: String,
    /// URL prefix for the per-tenant admin Router. Same value
    /// the `admin_prefix` template variable carries. The
    /// tenant admin mounts under `<admin_url>/{*rest}`. Must
    /// match between the tenant admin and operator console
    /// when impersonation is enabled, since the operator
    /// console builds the tenant-admin redirect URL from this
    /// value. Default `/admin`.
    pub admin_url: String,
    /// URL of the audit-log view inside the admin. Joined with
    /// `admin_url` in templates as
    /// `{{ admin_prefix }}{{ audit_url }}`. Default `/audit`.
    pub audit_url: String,
    /// URL prefix for embedded static assets (rustango.png,
    /// theme tokens) served for the operator console and
    /// per-tenant admin. Default `/_static`.
    pub static_url: String,
    /// URL prefix for tenant brand asset serving fallback —
    /// `<brand_url>/{slug}/{filename}` resolves to the org's
    /// uploaded logo / favicon when the configured brand
    /// `Storage` doesn't expose direct URLs. Default
    /// `/_brand`.
    pub brand_url: String,
    /// URL of the self-serve change-password page on the tenant
    /// admin. GET renders a form (current password
    /// + new password + confirm); POST verifies the current
    /// password and updates `rustango_users.password_hash`. The
    /// route lives outside [`Self::admin_url`] so it stays a
    /// distinct namespace from per-table admin routes. Default
    /// `/change-password`.
    pub change_password_url: String,
    /// The tenant user's two-factor (TOTP) page: set it up or turn it off.
    /// Reached before the console access check, like
    /// [`Self::change_password_url`]. Default `/account/totp`.
    pub account_totp_url: String,
    /// URL on the tenant admin where the operator console's
    /// impersonation flow lands the browser to redeem a signed
    /// handoff token. Solves the Chromium-localhost
    /// public-suffix-list cookie problem: the operator console
    /// can't set a `Domain=.localhost` cookie that subdomains
    /// receive, so it instead 302s to this URL with a `?token=`
    /// query parameter, and the tenant admin sets a host-scoped
    /// cookie (no `Domain=`) which Chromium accepts. Default
    /// `/_impersonation_handoff`.
    pub impersonation_handoff_url: String,
    /// Tenant-admin session lifetime. Default 7 days. Apps with
    /// tighter compliance requirements lower this; ones with
    /// a "remember me" UX raise it.
    pub tenant_session_ttl: Duration,
    /// Sign a tenant admin user out after this long without a request to
    /// the admin; [`Self::tenant_session_ttl`] still ends the session. An
    /// impersonation too. `None`, the default, and zero are no limit.
    pub tenant_idle_timeout: Option<Duration>,
    /// Longest an operator-console session lasts from sign-in. Default
    /// 12 hours, which is also the most: a longer value is cut to it. An
    /// idle session still ends after 30 minutes.
    pub operator_session_ttl: Duration,
    /// Operator-as-superuser impersonation cookie lifetime.
    /// Default 1 hour. Short by design — long enough
    /// for a debugging session, short enough that an idle
    /// operator gets dropped before they can forget they're
    /// impersonating. `RUSTANGO_OPERATOR_IMPERSONATION_TTL_SECS`
    /// overrides it when `server::Builder` assembles the server.
    pub impersonation_ttl: Duration,
    /// The "Docs" link signed-in users see in the tenant admin and the
    /// operator console. Default: the rustango docs of this version.
    pub docs_link: crate::server::DocsLink,
}

with_setters!(RouteConfig {
    with_login_url => login_url: String,
    with_logout_url => logout_url: String,
    with_admin_url => admin_url: String,
    with_audit_url => audit_url: String,
    with_static_url => static_url: String,
    with_brand_url => brand_url: String,
    with_change_password_url => change_password_url: String,
    with_account_totp_url => account_totp_url: String,
    with_impersonation_handoff_url => impersonation_handoff_url: String,
    with_tenant_session_ttl => tenant_session_ttl: Duration,
    with_tenant_idle_timeout => tenant_idle_timeout: Option<Duration>,
    with_operator_session_ttl => operator_session_ttl: Duration,
    with_impersonation_ttl => impersonation_ttl: Duration,
    with_docs_link => docs_link: crate::server::DocsLink,
});

/// `Default` returns the friendly preset — plain paths such as
/// `/login` and `/admin`. Projects that need the `__`-prefixed
/// URLs must opt in via [`RouteConfig::legacy`].
impl Default for RouteConfig {
    fn default() -> Self {
        Self {
            login_url: "/login".to_owned(),
            logout_url: "/logout".to_owned(),
            admin_url: "/admin".to_owned(),
            audit_url: "/audit".to_owned(),
            static_url: "/_static".to_owned(),
            brand_url: "/_brand".to_owned(),
            change_password_url: "/change-password".to_owned(),
            account_totp_url: "/account/totp".to_owned(),
            impersonation_handoff_url: "/_impersonation_handoff".to_owned(),
            tenant_session_ttl: Duration::from_secs(7 * 24 * 60 * 60),
            tenant_idle_timeout: None,
            operator_session_ttl: Duration::from_secs(12 * 60 * 60),
            impersonation_ttl: Duration::from_secs(60 * 60),
            docs_link: crate::server::DocsLink::default(),
        }
    }
}

impl RouteConfig {
    /// Alias for [`RouteConfig::default`] — friendly
    /// is now the default. Kept for source-compatibility with code
    /// that explicitly opted into
    /// `friendly()`.
    #[must_use]
    pub fn friendly() -> Self {
        Self::default()
    }

    /// The default before 0.29 — `/__login`, `/__admin`, `/__audit`,
    /// `/__static__`, `/__brand__`, `/__change-password`. Use
    /// when:
    /// - your app has user routes at `/admin` or `/login` that
    ///   would collide with the friendly defaults, OR
    /// - you're upgrading an older deployment and want to preserve
    ///   bookmarks / external integrations / SSO callback URLs
    ///   that point at the `__`-prefixed paths.
    ///
    /// ```ignore
    /// rustango::manage::Cli::new()
    ///     .tenancy()
    ///     .routes(RouteConfig::legacy())
    ///     .api(urls::api())
    ///     .run().await
    /// ```
    #[must_use]
    pub fn legacy() -> Self {
        Self {
            login_url: "/__login".to_owned(),
            logout_url: "/__logout".to_owned(),
            admin_url: "/__admin".to_owned(),
            audit_url: "/__audit".to_owned(),
            static_url: "/__static__".to_owned(),
            brand_url: "/__brand__".to_owned(),
            change_password_url: "/__change-password".to_owned(),
            account_totp_url: "/__account/totp".to_owned(),
            // Note: keep the underscore-prefixed handoff URL even on
            // the legacy preset — older deployments didn't have
            // this surface at all, so any path is non-breaking; the
            // single underscore matches the rest of `legacy()` style.
            impersonation_handoff_url: "/__impersonation_handoff".to_owned(),
            ..Default::default()
        }
    }

    /// Joined path for the audit view: `<admin_url><audit_url>`.
    /// Useful for emit sites that need the full external URL
    /// without involving Tera.
    #[must_use]
    pub fn audit_full_url(&self) -> String {
        format!("{}{}", self.admin_url, self.audit_url)
    }

    /// [`Self::tenant_idle_timeout`] as the session check reads it.
    pub(crate) fn idle_limit(&self) -> Option<crate::auth::signed_cookie::IdleLimit> {
        crate::auth::signed_cookie::IdleLimit::new(self.tenant_idle_timeout)
    }

    /// Public URL of a tenant's logo / favicon on a tenant host, built
    /// from [`Self::brand_url`], the prefix the tenant host serves.
    /// A direct storage URL wins. `None` when `path` is unset or unsafe.
    #[must_use]
    pub fn brand_asset_url(
        &self,
        slug: &str,
        path: Option<&str>,
        storage: &crate::storage::BoxedStorage,
    ) -> Option<String> {
        super::branding::brand_asset_url_at(self.brand_prefix(), slug, path, storage)
    }

    /// `self` with [`IMPERSONATION_TTL_ENV`] applied, when it is set.
    ///
    /// # Errors
    /// The var is set but is not a whole number of seconds, or is `0`.
    pub(crate) fn with_env_overrides(mut self) -> Result<Self, crate::env::EnvError> {
        if let Some(secs) = crate::env::optional::<u32>(IMPERSONATION_TTL_ENV)? {
            if secs == 0 {
                return Err(crate::env::EnvError::Parse {
                    name: IMPERSONATION_TTL_ENV.to_owned(),
                    ty: "seconds",
                    detail: "0 ends every impersonation at once; use 1 or more".to_owned(),
                });
            }
            self.impersonation_ttl = Duration::from_secs(u64::from(secs));
        }
        Ok(self)
    }

    /// [`Self::brand_url`] without a trailing `/`, so links and routes never get `//`.
    pub(crate) fn brand_prefix(&self) -> &str {
        self.brand_url.trim_end_matches('/')
    }

    /// The tenant-admin URLs as seen under a path-prefix tenant's
    /// `prefix`, so routes match and links keep the prefix.
    /// `brand_url` too: on the apex only the prefix reaches the tenant.
    #[must_use]
    pub(crate) fn under_prefix(&self, prefix: &str) -> Self {
        let p = prefix.trim_end_matches('/');
        let join = |url: &str| format!("{p}{url}");
        Self {
            login_url: join(&self.login_url),
            logout_url: join(&self.logout_url),
            admin_url: join(&self.admin_url),
            static_url: join(&self.static_url),
            change_password_url: join(&self.change_password_url),
            account_totp_url: join(&self.account_totp_url),
            impersonation_handoff_url: join(&self.impersonation_handoff_url),
            brand_url: join(self.brand_prefix()),
            ..self.clone()
        }
    }
}

/// A page the tenant admin answers outside [`RouteConfig::admin_url`]. The
/// admin dispatches on it and the server mounts every one, in front of the
/// app's own routes, so no page is answered but never mounted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TenantPage {
    Login,
    #[cfg(feature = "totp")]
    LoginTotp,
    Logout,
    ChangePassword,
    #[cfg(feature = "totp")]
    AccountTotp,
    #[cfg(feature = "totp")]
    AccountTotpDisable,
    ImpersonationHandoff,
    /// For direct API callers; the console posts to it under `admin_url`.
    EndImpersonation,
    /// `{login_url}/sso/{slug}` and its `/callback` and `/handoff`.
    #[cfg(feature = "admin-sso")]
    Sso,
    Static,
    Brand,
}

/// Where a [`TenantPage`] lives: one path, or everything below it.
pub(crate) struct Mount<'a> {
    base: &'a str,
    tail: &'static str,
    subtree: bool,
}

impl Mount<'_> {
    /// The path itself, without the wildcard of a subtree.
    pub(crate) fn path(&self) -> String {
        format!("{}{}", self.base, self.tail)
    }

    /// The axum route that claims it.
    pub(crate) fn pattern(&self) -> String {
        let wildcard = if self.subtree { "/{*rest}" } else { "" };
        format!("{}{wildcard}", self.path())
    }

    /// What `path` holds below the mount (`""` on a single path), or `None`
    /// when it is elsewhere.
    fn rest<'p>(&self, path: &'p str) -> Option<&'p str> {
        let below = path.strip_prefix(self.base)?.strip_prefix(self.tail)?;
        if self.subtree {
            below.strip_prefix('/')
        } else {
            below.is_empty().then_some(below)
        }
    }
}

impl TenantPage {
    /// Every page; a single path comes before a subtree that may hold it.
    pub(crate) const ALL: &'static [Self] = &[
        Self::Login,
        #[cfg(feature = "totp")]
        Self::LoginTotp,
        Self::Logout,
        Self::ChangePassword,
        #[cfg(feature = "totp")]
        Self::AccountTotp,
        #[cfg(feature = "totp")]
        Self::AccountTotpDisable,
        Self::ImpersonationHandoff,
        Self::EndImpersonation,
        #[cfg(feature = "admin-sso")]
        Self::Sso,
        Self::Static,
        Self::Brand,
    ];

    pub(crate) fn mount(self, routes: &RouteConfig) -> Mount<'_> {
        let at = |base, tail| Mount {
            base,
            tail,
            subtree: false,
        };
        let below = |base, tail| Mount {
            base,
            tail,
            subtree: true,
        };
        match self {
            Self::Login => at(&routes.login_url, ""),
            #[cfg(feature = "totp")]
            Self::LoginTotp => at(&routes.login_url, "/totp"),
            Self::Logout => at(&routes.logout_url, ""),
            Self::ChangePassword => at(&routes.change_password_url, ""),
            #[cfg(feature = "totp")]
            Self::AccountTotp => at(&routes.account_totp_url, ""),
            #[cfg(feature = "totp")]
            Self::AccountTotpDisable => at(&routes.account_totp_url, "/disable"),
            Self::ImpersonationHandoff => at(&routes.impersonation_handoff_url, ""),
            Self::EndImpersonation => at("", "/__end-impersonation"),
            #[cfg(feature = "admin-sso")]
            Self::Sso => below(&routes.login_url, "/sso"),
            Self::Static => below(&routes.static_url, ""),
            Self::Brand => below(routes.brand_prefix(), ""),
        }
    }

    /// The page at `path`, with what `path` holds below its mount.
    pub(crate) fn at<'p>(routes: &RouteConfig, path: &'p str) -> Option<(Self, &'p str)> {
        Self::ALL
            .iter()
            .find_map(|page| Some((*page, page.mount(routes).rest(path)?)))
    }
}

/// The cookie `Path` for `org` at request `path`: its prefix when `path`
/// is under it, so prefix tenants on one host keep apart; else `/`.
pub(crate) fn cookie_path<'a>(org: &'a crate::core::tenant::Org, path: &str) -> &'a str {
    org.path_prefix
        .as_deref()
        .filter(|p| path_is_under(path, p))
        .map_or("/", |p| p.trim_end_matches('/'))
}

/// Does a redirect to `next` stay under `cookie_path` (`/`: anywhere on this
/// host), once the browser resolves `\`, `%2e` and dot segments?
pub(crate) fn stays_under(next: &str, cookie_path: &str) -> bool {
    use crate::auth::decorators::{has_dot_segment, resolved_path};
    if cookie_path == "/" {
        return true;
    }
    let raw = next.split(['?', '#']).next().unwrap_or_default();
    let path = resolved_path(next);
    path_is_under(raw, cookie_path) && path_is_under(&path, cookie_path) && !has_dot_segment(&path)
}

/// Is `path` at or below the path prefix `prefix` (`/acme`)?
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

    /// Tenant brand URLs follow the prefix the tenant host serves.
    #[test]
    fn brand_asset_url_uses_brand_url() {
        let storage: crate::storage::BoxedStorage =
            std::sync::Arc::new(crate::storage::InMemoryStorage::new());
        let url = |r: &RouteConfig| r.brand_asset_url("acme", Some("logo.png"), &storage);
        assert_eq!(
            url(&RouteConfig::default()).as_deref(),
            Some("/_brand/acme/logo.png")
        );
        assert_eq!(
            url(&RouteConfig::legacy()).as_deref(),
            Some("/__brand__/acme/logo.png")
        );
        let slash = RouteConfig {
            brand_url: "/_brand/".to_owned(),
            ..RouteConfig::default()
        };
        assert_eq!(url(&slash).as_deref(), Some("/_brand/acme/logo.png"));
    }

    /// Each page is found at its own address, under a tenant's prefix too.
    #[test]
    fn every_tenant_page_is_found_at_its_mount() {
        for routes in [
            RouteConfig::default(),
            RouteConfig::legacy(),
            RouteConfig::default().under_prefix("/acme"),
        ] {
            for page in TenantPage::ALL {
                let path = page.mount(&routes).pattern().replace("{*rest}", "x/y");
                let (found, rest) = TenantPage::at(&routes, &path).expect("a page");
                assert_eq!(found, *page, "{path}");
                assert_eq!(rest.is_empty(), !path.ends_with("/x/y"), "{path}");
            }
            assert_eq!(TenantPage::at(&routes, &routes.admin_url), None);
            assert_eq!(TenantPage::at(&routes, "/about"), None);
        }
    }

    /// A new URL in the config belongs to a page, or here with a reason.
    #[test]
    fn every_configured_url_has_a_tenant_page() {
        let routes = RouteConfig::default();
        let RouteConfig {
            login_url,
            logout_url,
            static_url,
            brand_url,
            change_password_url,
            account_totp_url,
            impersonation_handoff_url,
            // The admin itself, and a path inside it.
            admin_url: _,
            audit_url: _,
            tenant_session_ttl: _,
            tenant_idle_timeout: _,
            operator_session_ttl: _,
            impersonation_ttl: _,
            docs_link: _,
        } = &routes;
        let mut urls = vec![
            login_url,
            logout_url,
            static_url,
            brand_url,
            change_password_url,
            impersonation_handoff_url,
        ];
        if cfg!(feature = "totp") {
            urls.push(account_totp_url);
        }
        for url in urls {
            assert!(
                TenantPage::ALL
                    .iter()
                    .any(|p| p.mount(&routes).path() == *url),
                "{url} has no page"
            );
        }
    }

    /// Cookies scope to the prefix only when the request is under it.
    #[test]
    fn cookie_path_follows_the_request() {
        let org = crate::testkit::org_with(|o| {
            o.path_prefix = Some("/acme".into());
        });
        assert_eq!(cookie_path(&org, "/acme/__login"), "/acme");
        assert_eq!(cookie_path(&org, "/acmecorp/__login"), "/");
        assert_eq!(cookie_path(&crate::testkit::org(), "/acme/x"), "/");
    }

    #[test]
    fn a_path_prefix_covers_its_segment_only() {
        assert!(path_is_under("/acme", "/acme"));
        assert!(path_is_under("/acme/admin", "/acme"));
        assert!(!path_is_under("/acmecorp/admin", "/acme"));
        assert!(!path_is_under("/admin", "/acme"));
        let r = RouteConfig::default().under_prefix("/acme");
        assert_eq!(r.admin_url, "/acme/admin");
        assert_eq!(r.impersonation_handoff_url, "/acme/_impersonation_handoff");
        assert_eq!(r.brand_url, "/acme/_brand");
    }

    /// Under a prefix the brand URL keeps it; a direct storage URL still wins.
    #[test]
    fn prefixed_brand_asset_url() {
        let r = RouteConfig::default().under_prefix("/acme");
        let local: crate::storage::BoxedStorage =
            std::sync::Arc::new(crate::storage::InMemoryStorage::new());
        assert_eq!(
            r.brand_asset_url("acme", Some("logo.png"), &local)
                .as_deref(),
            Some("/acme/_brand/acme/logo.png")
        );
        let cdn: crate::storage::BoxedStorage = std::sync::Arc::new(
            crate::storage::LocalStorage::new(std::env::temp_dir())
                .with_base_url("https://cdn.example.com/b"),
        );
        assert_eq!(
            r.brand_asset_url("acme", Some("logo.png"), &cdn).as_deref(),
            Some("https://cdn.example.com/b/acme/logo.png")
        );
    }

    /// `Default::default()` returns the
    /// friendly preset. Apps that haven't opted into `.routes(...)`
    /// see `/login`, `/admin`, `/audit`, etc.
    #[test]
    fn defaults_now_match_friendly() {
        let r = RouteConfig::default();
        assert_eq!(r.login_url, "/login");
        assert_eq!(r.logout_url, "/logout");
        assert_eq!(r.admin_url, "/admin");
        assert_eq!(r.audit_url, "/audit");
        assert_eq!(r.static_url, "/_static");
        assert_eq!(r.brand_url, "/_brand");
        assert_eq!(r.change_password_url, "/change-password");
        assert_eq!(r.impersonation_handoff_url, "/_impersonation_handoff");
    }

    /// `friendly()` is now an alias for `default()` — same
    /// shape, kept for source-compat with code that
    /// explicitly opted in.
    #[test]
    fn friendly_is_alias_for_default() {
        let f = RouteConfig::friendly();
        let d = RouteConfig::default();
        assert_eq!(f.login_url, d.login_url);
        assert_eq!(f.admin_url, d.admin_url);
        assert_eq!(f.audit_url, d.audit_url);
        assert_eq!(f.static_url, d.static_url);
        assert_eq!(f.brand_url, d.brand_url);
        assert_eq!(f.change_password_url, d.change_password_url);
    }

    /// `legacy()` returns the `__`-prefixed shape.
    /// Use when upgrading deployments that need to preserve
    /// bookmarks or external integrations.
    #[test]
    fn legacy_preset_keeps_underscores() {
        let r = RouteConfig::legacy();
        assert_eq!(r.login_url, "/__login");
        assert_eq!(r.logout_url, "/__logout");
        assert_eq!(r.admin_url, "/__admin");
        assert_eq!(r.audit_url, "/__audit");
        assert_eq!(r.static_url, "/__static__");
        assert_eq!(r.brand_url, "/__brand__");
        assert_eq!(r.change_password_url, "/__change-password");
        assert_eq!(r.impersonation_handoff_url, "/__impersonation_handoff");
    }

    #[test]
    fn audit_full_url_joins_prefixes() {
        assert_eq!(RouteConfig::default().audit_full_url(), "/admin/audit");
        assert_eq!(RouteConfig::legacy().audit_full_url(), "/__admin/__audit");
    }

    #[test]
    fn ttls_have_sensible_defaults() {
        let r = RouteConfig::default();
        assert_eq!(r.tenant_session_ttl.as_secs(), 7 * 24 * 60 * 60);
        assert_eq!(r.operator_session_ttl.as_secs(), 12 * 60 * 60);
        assert_eq!(r.impersonation_ttl.as_secs(), 60 * 60);
    }
}
