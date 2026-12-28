//! Admin URL routing: every admin screen's path in one place.
//!
//! `router(pool)` and `Builder` build the axum [`Router`] that maps each
//! HTTP path to a handler in [`super::views`]. Mounted via
//! `Router::new().nest("/admin", admin::router(pool))`.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use crate::sql::Pool;
use axum::routing::{get, post};

/// Path segment for a model's create form. The route below and the
/// post-save redirect in [`super::views`] both read it, so they cannot
/// name different paths.
pub(crate) const CREATE_SEGMENT: &str = "new";
use axum::Router;

use super::access::AdminGrant;
use super::errors::AdminError;
use super::views;

/// Future returned by a custom bulk action handler.
pub type AdminActionFuture<'a> = Pin<Box<dyn Future<Output = Result<(), AdminError>> + Send + 'a>>;

/// The permission a custom bulk action is checked against.
///
/// Any custom action also needs the table writable, so `Delete` needs
/// `{table}.change` too. It audits as an update and sends edit signals.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum ActionPerm {
    /// An edit: `{table}.change` and the `change` object hook.
    #[default]
    Change,
    /// A delete: `{table}.delete` and the `delete` object hook.
    Delete,
}

/// A registered custom action: its handler and the permission it needs.
#[derive(Clone)]
pub(crate) struct RegisteredAction {
    pub(crate) handler: super::ActionFn,
    pub(crate) perm: ActionPerm,
}

/// Action registry: table name, then action name, then action. The
/// action name **must** also be in the model's
/// `admin(actions = "...")` allowlist. That attribute is the
/// allowlist; this registry only holds the callables.
pub(crate) type AdminActionRegistry =
    HashMap<&'static str, HashMap<&'static str, RegisteredAction>>;

/// Set once this process builds an admin without
/// [`Builder::with_session_auth`]; read by `check --deploy`.
static UNGATED_ADMIN_BUILT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// `true` when this process built an admin anyone can read and write.
pub(crate) fn ungated_admin_built() -> bool {
    UNGATED_ADMIN_BUILT.load(std::sync::atomic::Ordering::Relaxed)
}

/// Clear the flag. Callers hold [`ungated_flag_lock`].
#[cfg(all(test, feature = "sqlite"))]
pub(crate) fn reset_ungated_admin_built() {
    UNGATED_ADMIN_BUILT.store(false, std::sync::atomic::Ordering::Relaxed);
}

/// Serialises the tests that read or write the process-wide flag.
#[cfg(all(test, feature = "sqlite"))]
pub(crate) fn ungated_flag_lock() -> &'static tokio::sync::Mutex<()> {
    static M: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    M.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// Mount the admin under any prefix using axum's nesting:
/// `Router::new().nest("/admin", crate::admin::router(pool))`.
///
/// Same as `Builder::new(pool).build()`. Use [`Builder`] for a model
/// allowlist, read-only tables and the other knobs.
///
/// Takes anything that converts into [`Pool`], so a `PgPool`,
/// `MySqlPool` or `SqlitePool` all work.
///
/// # Panics
/// As [`Builder::build`].
pub fn router(pool: impl Into<Pool>) -> Router {
    Builder::new(pool).build()
}

/// Configurable admin builder.
///
/// ```ignore
/// let app = admin::Builder::new(pool)
///     .show_only(["user", "post", "audit_log"])
///     .read_only(["audit_log"])
///     .build();
/// ```
#[must_use]
pub struct Builder {
    pool: Pool,
    config: Config,
}

impl Builder {
    /// The pool the admin serves, for an action that reads beside its transaction.
    #[cfg(feature = "sso")]
    pub(crate) fn pool(&self) -> &Pool {
        &self.pool
    }
}

/// The database an admin serves. Each holds a different set of tables.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum AdminDatabase {
    /// A single-database app: `migrate` runs only the tenant-scope system
    /// chain, so registry-only tables such as `rustango_orgs` are absent.
    #[default]
    Single,
    /// A tenancy registry, set by [`Builder::registry_mode`].
    Registry,
    /// One tenant's storage, set by [`Builder::tenant_mode`]. Registry
    /// models stay out: on a schema-mode tenant `search_path` would reach
    /// the registry's copy and leak cross-tenant data.
    Tenant,
}

impl AdminDatabase {
    /// Whether this database holds `schema`'s table.
    pub(crate) fn holds(self, schema: &crate::core::ModelSchema) -> bool {
        use crate::core::ModelScope;
        use crate::migrate::snapshot::in_system_chain;
        match self {
            Self::Single => {
                !in_system_chain(schema, ModelScope::Registry)
                    || in_system_chain(schema, ModelScope::Tenant)
            }
            Self::Registry => {
                schema.scope == ModelScope::Registry
                    || in_system_chain(schema, ModelScope::Registry)
            }
            Self::Tenant => schema.scope == ModelScope::Tenant,
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct Config {
    /// Sidebar header name. `None` means "Rustango Admin".
    pub(crate) title: Option<String>,
    /// Optional subtitle shown below the title in the sidebar.
    pub(crate) subtitle: Option<String>,
    /// Per-tenant brand name. Falls back to `title`. The tenancy
    /// admin sets it per request from `Org.brand_name`.
    pub(crate) brand_name: Option<String>,
    /// Per-tenant brand tagline. Falls back to `subtitle`.
    pub(crate) brand_tagline: Option<String>,
    /// Public URL of the tenant logo, e.g. `/_brand/{slug}/logo.png`.
    pub(crate) brand_logo_url: Option<String>,
    /// Public URL of the tenant favicon. `None` keeps the bundled icon.
    pub(crate) brand_favicon_url: Option<String>,
    /// `"light"`, `"dark"` or `"auto"`. `None` means `"auto"`.
    pub(crate) theme_mode: Option<String>,
    /// CSS variable assignments built from the tenant's
    /// `primary_color`, inlined into `<style>:root{ ... }`. It goes
    /// in unescaped, so it **must** come from
    /// [`branding::build_brand_css`], which safelists the body.
    pub(crate) tenant_brand_css: Option<String>,
    /// Tables visible in the admin. `None` = every registered model.
    pub(crate) allowed_tables: Option<HashSet<String>>,
    /// Tables whose mutating routes are blocked and whose write
    /// buttons are hidden.
    pub(crate) read_only_tables: HashSet<String>,
    /// When true, **every** visible table is read-only, whatever
    /// `read_only_tables` says. the tenancy layer uses it to gate
    /// non-superuser tenant users without listing every table.
    pub(crate) read_only_all: bool,
    /// Registered bulk action handlers, keyed by table then action
    /// name. `delete_selected` is built in and needs no entry. An
    /// action listed in `admin(actions = "...")` with no handler and
    /// no built-in is rejected at request time.
    pub(crate) actions: AdminActionRegistry,
    /// Who may enter and what they may do; see [`super::access::AdminAccess`].
    pub(crate) access: super::access::AdminAccess,
    /// Admin-only tables staff reach by codename; see [`Builder::staff_tables`].
    #[cfg(feature = "admin-staff")]
    pub(crate) staff_tables: HashSet<String>,
    /// The database this admin serves, which decides the models it lists.
    pub(crate) database: AdminDatabase,
    /// The tenancy layer gates every route around this admin, so
    /// `check --deploy` must not call it ungated.
    pub(crate) gated_upstream: bool,
    /// `Some(operator_id)` when the session is an operator
    /// impersonation. Drives the "you are impersonating" banner and
    /// tags audit entries. `None` for a normal login.
    pub(crate) impersonated_by: Option<i64>,
    /// The tenant's slug, for the admin signals; `None` outside a tenant.
    pub(crate) tenant: Option<String>,
    /// The tenant, for custom actions; `None` outside a tenant.
    #[cfg(feature = "tenancy")]
    pub(crate) org: Option<crate::core::tenant::Org>,
    /// URL prefix the admin Router is mounted under, passed to every
    /// template as `{{ admin_prefix }}` so links and form actions
    /// resolve. Default `/__admin`; set another with
    /// `Builder::admin_prefix`. An empty string means the admin
    /// router is the root.
    pub(crate) admin_prefix: String,
    /// Full URL of the self-serve change-password page; the sidebar links
    /// to it as is. `None` with session auth means `{admin_prefix}/account/password`.
    pub(crate) change_password_url: Option<String>,
    /// The tenant console's pending sign-ups page, set only for users who may decide them.
    pub(crate) pending_signups_url: Option<String>,
    /// How long a signed-in session may go without a request; `None` is no limit.
    pub(crate) idle: Option<crate::auth::signed_cookie::IdleLimit>,
    /// The sidebar's "Docs" link, for signed-in users only.
    pub(crate) docs_link: crate::server::DocsLink,
    /// POST target for the sidebar Logout button. `None` makes the
    /// chrome fall back to `{admin_prefix}/logout`, the bare admin's
    /// own route. The tenant admin sets its
    /// `RouteConfig::logout_url`, which the tenancy layer handles
    /// outside the admin prefix.
    pub(crate) logout_url: Option<String>,
    /// URL suffix for the audit-log view, a sibling of
    /// `admin_prefix`. The feed renders at
    /// `<admin_prefix><audit_url>` and the cleanup form at
    /// `<admin_prefix><audit_url>/cleanup`. Templates read it as
    /// `{{ audit_url }}`. Default `/__audit`; the tenancy admin
    /// takes it from `RouteConfig::audit_url`.
    pub(crate) audit_url: String,
    /// URL prefix for the framework's embedded static assets, the
    /// logo and the favicon. Templates read it as
    /// `{{ static_url }}`, for example
    /// `<link rel="icon" href="{{ static_url }}/icon.png">`. Default
    /// `/__static__`; the tenancy admin takes it from
    /// `RouteConfig::static_url`.
    pub(crate) static_url: String,
    /// Tables whose list view skips `SELECT COUNT(*)` and renders a
    /// "Page N" pager instead of "Page N of M". Needed for tables
    /// with millions of rows, where the count takes seconds even
    /// with indexes. `?count=skip` does the same per request.
    pub(crate) skip_count_tables: HashSet<String>,
    /// Most rows a list counts before it shows "N+". See [`Builder::count_cap`].
    pub(crate) count_cap: crate::sql::row_total::CountCap,
    /// Most rows a list scans to run a `"view"` hook. `None`: 10 000.
    pub(crate) view_hook_scan_cap: Option<usize>,
    /// Opt-in session auth. When `Some`, the Builder mounts
    /// `/login` and `/logout` and puts every other admin route
    /// behind a valid signed-cookie session. Set it with
    /// [`Builder::with_session_auth`]. `None` means no session auth.
    pub(crate) session_secret: Option<crate::auth::signed_cookie::SessionSecret>,
    /// The app's own choice, set with [`Builder::secure_cookies`]. `None`
    /// follows the process policy; read it through [`Config::secure_cookies`].
    secure_cookies: Option<bool>,
    /// Hosts the admin builds absolute URLs for (the SSO `redirect_uri`).
    /// `None`: the request's Host. Set it with [`Builder::allowed_hosts`].
    #[cfg_attr(not(feature = "admin-sso"), allow(dead_code))]
    pub(crate) allowed_hosts: Option<crate::middleware::host_validation::AllowedHostsLayer>,
}

impl Config {
    /// The login gate of this admin, for its own routes and
    /// [`Builder::protect`]. `pool` re-reads the user on each request, so a
    /// password change ends the session.
    fn session_gate(
        &self,
        secret: crate::auth::signed_cookie::SessionSecret,
        pool: Pool,
    ) -> super::login_view::SessionGate {
        super::login_view::SessionGate {
            secret: Arc::new(secret),
            login_path: format!("{}/login", self.admin_prefix),
            logout_path: format!("{}/logout", self.admin_prefix),
            static_url: self.static_url.clone(),
            access: self.access.rule(),
            idle: self.idle,
            secure_cookies: self.secure_cookies,
            pool,
        }
    }

    /// Whether the admin cookies carry `Secure`. Asked per request, because
    /// `[security] secure_cookies` may be read after the admin was built.
    pub(crate) fn secure_cookies(&self) -> bool {
        self.secure_cookies
            .unwrap_or_else(crate::auth::signed_cookie::secure_cookies)
    }
}

impl Builder {
    pub fn new(pool: impl Into<Pool>) -> Self {
        let pool = pool.into();
        let mut config = Config::default();
        // Defaults for the three URL knobs. Mount the admin
        // elsewhere with `Builder::admin_prefix(...)`; tenancy
        // admins override all three from `RouteConfig`.
        config.admin_prefix = "/__admin".to_owned();
        config.audit_url = "/__audit".to_owned();
        config.static_url = "/__static__".to_owned();
        config.access =
            super::access::AdminAccess::Rule(super::access::ConsoleAccess::SuperusersOnly);
        let b = Self { pool, config };
        #[cfg(feature = "sso")]
        let b = crate::auth::sso::policy::admin::register_link_actions(b);
        b
    }

    /// The mount prefix `settings` asks for, without a trailing slash:
    /// `admin.url_prefix`, else `routes.admin_url`. Nest the admin router here.
    /// `"/"` gives `""`, the root, which `Cli::nest_with` refuses at boot.
    #[cfg(feature = "config")]
    #[must_use]
    pub fn settings_prefix(settings: &crate::config::Settings) -> Option<&str> {
        settings.admin_prefix()
    }

    /// Build from a parsed [`crate::config::Settings`].
    ///
    /// Order of precedence: the defaults, then the `admin` section,
    /// then the `brand` section, then `routes.admin_url` for the
    /// mount prefix when `admin.url_prefix` is unset. So a deploy can
    /// set `brand.name = "Acme"` once and both the admin and the
    /// operator console use it.
    ///
    /// Builder methods called after this still win. Settings are a
    /// starting point, not a lock.
    #[cfg(feature = "config")]
    pub fn from_settings(pool: impl Into<Pool>, settings: &crate::config::Settings) -> Self {
        let mut builder = Self::new(pool);

        // 1. Admin section: the most specific source.
        let admin = &settings.admin;
        if let Some(t) = admin.title.as_deref() {
            builder = builder.title(t);
        } else if let Some(brand_name) = settings.brand.name.as_deref() {
            // Brand fallback keeps the operator console and the admin
            // chrome in sync without repeating the value.
            builder = builder.title(brand_name);
        }
        if let Some(s) = admin.subtitle.as_deref() {
            builder = builder.subtitle(s);
        } else if let Some(t) = settings.brand.tagline.as_deref() {
            builder = builder.subtitle(t);
        }
        if let Some(url) = admin.logo_url.as_deref() {
            builder = builder.brand_logo_url(url);
        } else if let Some(url) = settings.brand.logo_url.as_deref() {
            builder = builder.brand_logo_url(url);
        }
        if let Some(mode) = admin
            .theme_mode
            .as_deref()
            .or(settings.brand.theme_mode.as_deref())
        {
            builder = builder.theme_mode(mode);
        }
        if let Some(color) = settings.brand.primary_color.as_deref() {
            builder = builder.primary_color(color);
        }

        if let Some(timeout) = admin.session_timeout() {
            builder = builder.idle_timeout(timeout);
        }
        if let Some(link) = &admin.docs_link {
            builder = builder.docs_link(link.clone());
        }

        // 2. URL prefix, else the `Builder::new` default.
        if let Some(prefix) = Self::settings_prefix(settings) {
            builder = builder.admin_prefix(prefix);
        }
        if let Some(audit_url) = settings.routes.audit_url.as_deref() {
            builder = builder.audit_url(audit_url);
        }
        if let Some(static_url) = settings.routes.static_url.as_deref() {
            builder = builder.static_url(static_url);
        }
        if let Some(change_password_url) = settings.routes.change_password_url.as_deref() {
            builder = builder.change_password_url(change_password_url);
        }

        // 3. Visibility and read-only lists.
        if !admin.allowed_tables.is_empty() {
            builder = builder.show_only(admin.allowed_tables.iter().cloned());
        }
        if !admin.read_only_tables.is_empty() {
            builder = builder.read_only(admin.read_only_tables.iter().cloned());
        }

        // 4. Cookie security. Secure by default on the config path;
        //    `security.secure_cookies = false` opts out for local
        //    plain-HTTP work.
        builder = builder.secure_cookies(settings.security.secure_cookies.unwrap_or(true));
        builder = builder.allowed_hosts(&settings.security.allowed_hosts);

        // SSO providers are configured from the admin UI, through the
        // `SsoProvider` model, so there is no settings section here.

        builder
    }

    /// Set whether the admin session cookie carries `Secure`, which
    /// makes it HTTPS-only. `Builder::new` follows
    /// [`crate::auth::signed_cookie::secure_cookies`], `from_settings` defaults to
    /// `true`. Leave it `false` **only** for
    /// local plain-HTTP work: a browser will not send a `Secure`
    /// cookie over HTTP.
    #[must_use]
    pub fn secure_cookies(mut self, secure: bool) -> Self {
        self.config.secure_cookies = Some(secure);
        self
    }

    /// Hosts (`Settings.security.allowed_hosts` patterns) the admin builds
    /// absolute URLs for, such as the SSO `redirect_uri`; another Host is
    /// refused there. An empty list keeps the request's Host.
    /// `from_settings` takes `security.allowed_hosts`.
    #[must_use]
    pub fn allowed_hosts<I, S>(mut self, hosts: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let hosts: Vec<String> = hosts
            .into_iter()
            .map(|h| h.as_ref().trim().to_owned())
            .filter(|h| !h.is_empty())
            .collect();
        self.config.allowed_hosts = (!hosts.is_empty())
            .then(|| crate::middleware::host_validation::AllowedHostsLayer::new(hosts));
        self
    }

    /// URL prefix the admin Router is mounted under. Templates read
    /// it as `{{ admin_prefix }}`, so links and form actions resolve
    /// under any mount path. Default `/__admin`. Pass an empty
    /// string when the admin is the root router. A trailing slash is
    /// stripped.
    #[must_use]
    pub fn admin_prefix(mut self, prefix: impl Into<String>) -> Self {
        let s: String = prefix.into();
        let trimmed = s.trim_end_matches('/').to_owned();
        self.config.admin_prefix = trimmed;
        self
    }

    /// Opt into signed-cookie session auth. `.build()` then:
    ///
    /// 1. Mounts `/login` (GET and POST) and `/logout` (POST).
    /// 2. Wraps every other admin route in middleware that
    ///    redirects an unauthenticated request to `/login`.
    /// 3. Renders the sidebar "Logout" form.
    ///
    /// Credentials live in the `rustango_admin_users` table
    /// ([`crate::admin::AdminUser`]). Create the table with
    /// [`crate::server::AppBuilder::bootstrap`] or a migration, then
    /// your first operator with
    /// `AdminUser::new_with_password(...).insert(pool)`.
    ///
    /// The signing key is a [`crate::auth::signed_cookie::SessionSecret`], the
    /// same primitive `tenancy::session` uses, so a host running
    /// both layers can share one key. The cookie names and payloads
    /// differ, so the two layers never decode each other's cookies.
    ///
    /// ```ignore
    /// use rustango::auth::signed_cookie::SessionSecret;
    ///
    /// let secret = SessionSecret::from_env_or_random();
    /// let admin = rustango::admin::Builder::new(pool)
    ///     .admin_prefix("")
    ///     .with_session_auth(secret)
    ///     .build();
    /// ```
    #[must_use]
    pub fn with_session_auth(mut self, secret: crate::auth::signed_cookie::SessionSecret) -> Self {
        self.config.session_secret = Some(secret);
        self
    }

    /// Sign a user out after `timeout` without a request; zero, the default,
    /// is no limit. The next request goes to the sign-in page, which says
    /// why. A session still ends 8 hours after sign-in. Needs
    /// [`Self::with_session_auth`].
    #[must_use]
    pub fn idle_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.config.idle = crate::auth::signed_cookie::IdleLimit::new(Some(timeout));
        self
    }

    // SSO (`admin-sso`) has no builder method. Providers are
    // configured from the admin UI via the `SsoProvider` model; see
    // `crate::admin::sso_provider`. It still needs
    // `Builder::with_session_auth`, because SSO mints the same
    // signed-cookie session, and it links to an existing
    // `AdminUser.email`.

    /// The sidebar's "Docs" link, which only signed-in users see. The
    /// default is the rustango docs of this version;
    /// [`DocsLink::hidden`](crate::server::DocsLink::hidden) removes it.
    #[must_use]
    pub fn docs_link(mut self, link: crate::server::DocsLink) -> Self {
        self.config.docs_link = link;
        self
    }

    /// URL suffix the audit-log view is mounted at, a sibling of
    /// `admin_prefix`. A trailing slash is stripped. Default
    /// `/__audit`. Tenant admins set it from
    /// [`crate::tenancy::RouteConfig::audit_url`].
    #[must_use]
    pub fn audit_url(mut self, url: impl Into<String>) -> Self {
        let s: String = url.into();
        let trimmed = s.trim_end_matches('/').to_owned();
        self.config.audit_url = trimmed;
        self
    }

    /// URL prefix for the framework's embedded static assets, the
    /// logo and the favicon. Templates use it to build the favicon
    /// `<link>`. Tenant admins set it from
    /// [`crate::tenancy::RouteConfig::static_url`].
    #[must_use]
    pub fn static_url(mut self, url: impl Into<String>) -> Self {
        let s: String = url.into();
        let trimmed = s.trim_end_matches('/').to_owned();
        self.config.static_url = trimmed;
        self
    }

    /// Full URL of the self-serve change-password page, linked as given
    /// (not under the admin prefix) from the sidebar. Tenant admins
    /// set it from
    /// [`crate::tenancy::RouteConfig::change_password_url`].
    #[must_use]
    pub fn change_password_url(mut self, url: impl Into<String>) -> Self {
        self.config.change_password_url = Some(url.into());
        self
    }

    /// Link the pending sign-ups page from the sidebar.
    #[cfg(all(feature = "tenancy", feature = "sso"))]
    #[must_use]
    pub(crate) fn pending_signups_url(mut self, url: String) -> Self {
        self.config.pending_signups_url = Some(url);
        self
    }

    /// Set the sidebar Logout button's POST target. Omit it and the
    /// chrome uses `{admin_prefix}/logout`. Tenant admins set their
    /// `RouteConfig::logout_url`, so the button hits the
    /// tenancy-layer route instead of a path that does not exist.
    #[must_use]
    pub fn logout_url(mut self, url: impl Into<String>) -> Self {
        self.config.logout_url = Some(url.into());
        self
    }

    /// Restrict the admin to these tables. Models not in the list are
    /// hidden from the index and return 404 on direct hits.
    pub fn show_only<I, S>(mut self, tables: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.config.allowed_tables = Some(tables.into_iter().map(Into::into).collect());
        self
    }

    /// Mark these tables read-only. List/detail still render; the edit
    /// form redirects to the detail page; create, update and delete
    /// return 403, and the corresponding buttons are hidden in the HTML.
    pub fn read_only<I, S>(mut self, tables: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.config
            .read_only_tables
            .extend(tables.into_iter().map(Into::into));
        self
    }

    /// Mark **every** table read-only. List and detail views still
    /// render, but every mutating route returns 403 and the write
    /// buttons are hidden. For callers that gate on a runtime flag,
    /// such as the tenancy layer for non-superuser tenant users,
    /// and do not want to list every table per request.
    pub fn read_only_all(mut self) -> Self {
        self.config.read_only_all = true;
        self
    }

    /// Skip the list view's `SELECT COUNT(*)` for these tables. The
    /// pager renders "Page N" instead of "Page N of M". Needed for
    /// tables with millions of rows, where a filtered `COUNT(*)`
    /// takes seconds. These tables also skip the facet and date-bucket
    /// scans: no facets, and the date hierarchy shows its breadcrumb only.
    ///
    /// Any list URL also accepts `?count=skip` or `?count=0` for the
    /// same effect on one request, with no code change.
    ///
    /// ```ignore
    /// admin::Builder::new(pool)
    ///     .skip_count_for(["audit_log", "events"])
    ///     .build()
    /// ```
    pub fn skip_count_for<I, S>(mut self, tables: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.config
            .skip_count_tables
            .extend(tables.into_iter().map(Into::into));
        self
    }

    /// Most rows a list counts (default 10 000). Past it the header shows
    /// "10,000+ rows", the pager has no last page and facets have no counts.
    #[must_use]
    pub fn count_cap(mut self, rows: u64) -> Self {
        self.config.count_cap = crate::sql::row_total::CountCap::new(rows);
        self
    }

    /// Most rows a list view reads to run a `"view"` object-permission
    /// hook (default 10 000). Past it the total, facets and date strip are
    /// withheld rather than count rows the hook denies.
    #[must_use]
    pub fn view_hook_scan_cap(mut self, rows: usize) -> Self {
        self.config.view_hook_scan_cap = Some(rows);
        self
    }

    /// Mark the current session as an operator impersonation.
    /// `chrome_context` then renders a clear banner and an
    /// "End impersonation" button. `TenantAdminBuilder::build()`
    /// sets it from the validated session cookie.
    #[must_use]
    pub fn impersonated_by(mut self, operator_id: i64) -> Self {
        self.config.impersonated_by = Some(operator_id);
        self
    }

    /// The tenant this admin serves, named in its signals and handed to actions.
    #[cfg(feature = "tenancy")]
    #[must_use]
    pub(crate) fn tenant(mut self, org: &crate::core::tenant::Org) -> Self {
        self.config.tenant = Some(org.slug.clone());
        self.config.org = Some(org.clone());
        self
    }

    /// Serve one tenant: list only tenant-scope models.
    /// `TenantAdminBuilder::build()` sets it. On a schema-mode tenant a
    /// registry model would **leak cross-tenant data** through `search_path`.
    /// The last of `tenant_mode` / `registry_mode` called wins.
    #[must_use]
    pub fn tenant_mode(mut self) -> Self {
        self.config.database = AdminDatabase::Tenant;
        self
    }

    /// Serve a tenancy registry: list registry models such as `Org` and
    /// `Operator`. A plain admin is a single-database one and hides them,
    /// because single-database `migrate` never creates their tables.
    /// The last of `tenant_mode` / `registry_mode` called wins.
    #[must_use]
    pub fn registry_mode(mut self) -> Self {
        self.config.database = AdminDatabase::Registry;
        self
    }

    /// Mark this admin as gated by the tenancy layer around it.
    #[cfg(feature = "tenancy")]
    pub(crate) fn gated_upstream(mut self) -> Self {
        self.config.gated_upstream = true;
        self
    }

    /// Set the admin title shown in the sidebar header.
    /// Defaults to `"Rustango Admin"` when not set.
    pub fn title(mut self, title: impl Into<String>) -> Self {
        self.config.title = Some(title.into());
        self
    }

    /// Set the subtitle shown below the title in the sidebar (optional).
    pub fn subtitle(mut self, subtitle: impl Into<String>) -> Self {
        self.config.subtitle = Some(subtitle.into());
        self
    }

    /// Per-tenant brand name (overrides [`Self::title`] for the
    /// sidebar header). Wired by the tenancy admin from
    /// `Org.brand_name` per request.
    #[must_use]
    pub fn brand_name(mut self, name: impl Into<String>) -> Self {
        self.config.brand_name = Some(name.into());
        self
    }

    /// Per-tenant brand tagline. Like [`Self::brand_name`], it
    /// overrides [`Self::subtitle`] when set.
    #[must_use]
    pub fn brand_tagline(mut self, tagline: impl Into<String>) -> Self {
        self.config.brand_tagline = Some(tagline.into());
        self
    }

    /// Public URL of the tenant logo. Rendered as an `<img>` above
    /// the brand name in the sidebar when present.
    #[must_use]
    pub fn brand_logo_url(mut self, url: impl Into<String>) -> Self {
        self.config.brand_logo_url = Some(url.into());
        self
    }

    /// Public URL of the favicon. Unset keeps the bundled icon.
    #[must_use]
    pub fn brand_favicon_url(mut self, url: impl Into<String>) -> Self {
        self.config.brand_favicon_url = Some(url.into());
        self
    }

    /// Theme mode: `"light"`, `"dark"` or `"auto"`. Sets the
    /// `data-theme` attribute on the rendered `<html>` element.
    #[must_use]
    pub fn theme_mode(mut self, mode: impl Into<String>) -> Self {
        self.config.theme_mode = Some(mode.into());
        self
    }

    /// The project's stylesheet, loaded after the built-in theme on every
    /// built-in page (admin, tenant sign-in, operator console, error pages),
    /// so it can override any `--rg-*` token or rule. Process-wide, like
    /// `[theme] css`; the last call wins.
    ///
    /// ```no_run
    /// # fn demo(pool: rustango::sql::Pool) {
    /// // Usually `include_str!("../static/theme.css")`.
    /// let admin = rustango::admin::Builder::new(pool).theme_css(":root { --rg-radius: 4px; }");
    /// # }
    /// ```
    ///
    /// # Panics
    /// When `css` contains `</style`: standalone pages inline it.
    #[must_use]
    pub fn theme_css(self, css: &str) -> Self {
        if let Err(e) = crate::styles::set_override_css(css) {
            panic!("admin::Builder::theme_css: {e}");
        }
        self
    }

    /// Brand colour (`#rgb` / `#rrggbb`) that tints buttons, links and the
    /// active nav item; text on it turns dark when white would be
    /// unreadable. Anything else is ignored with a warning.
    #[must_use]
    pub fn primary_color(mut self, hex: &str) -> Self {
        match crate::styles::brand_css(Some(hex)) {
            Some(css) => self.config.tenant_brand_css = Some(css),
            None => tracing::warn!(
                target: "rustango::admin",
                value = hex,
                "primary_color is not a #rgb or #rrggbb colour; ignored"
            ),
        }
        self
    }

    /// Pre-built per-tenant CSS variable override block. Inlined
    /// inside `<style>:root{ ... }`. Build it via
    /// `crate::tenancy::branding::build_brand_css(&org)`.
    #[must_use]
    pub fn tenant_brand_css(mut self, css: impl Into<String>) -> Self {
        self.config.tenant_brand_css = Some(css.into());
        self
    }

    /// Restrict visible and writable tables to the authenticated user's
    /// effective permission set. Pass the codenames returned by
    /// `rustango::auth::permissions::user_permissions(uid, pool)`.
    ///
    /// * Tables where the user lacks `{table}.view` are hidden from the
    ///   index and return 403 naming that permission on direct hits.
    /// * Tables where the user lacks `{table}.change` are rendered
    ///   read-only (the edit link opens the detail page; save returns 403).
    /// * `{table}.add` gates the create form and create submit.
    /// * `{table}.delete` gates delete submit and `delete_selected`.
    ///
    /// With session auth only superusers sign in, and are then held to
    /// these codenames: superuser-only fields lock. A later
    /// `console_access` call replaces this one.
    pub fn with_user_perms<I: IntoIterator<Item = String>>(mut self, perms: I) -> Self {
        self.config.access = super::access::AdminAccess::Fixed(Arc::new(
            crate::auth::grants::Effective::fixed(perms),
        ));
        self
    }

    /// Who may sign in with session auth: superusers always; with
    /// [`ConsoleAccess::AccessAdmin`](super::access::ConsoleAccess::AccessAdmin)
    /// also admin users holding `auth.access_admin` through the
    /// [`staff`](super::staff) tables, each limited to their codenames.
    /// Default: superusers only. A later `with_user_perms` call replaces this one.
    ///
    /// ```no_run
    /// use rustango::admin::access::ConsoleAccess;
    /// use rustango::auth::signed_cookie::SessionSecret;
    ///
    /// fn admin(pool: rustango::sql::Pool) {
    ///     let _router = rustango::admin::Builder::new(pool)
    ///         .with_session_auth(SessionSecret::from_env_or_random())
    ///         .console_access(ConsoleAccess::AccessAdmin)
    ///         .build();
    /// }
    /// ```
    #[cfg(feature = "admin-staff")]
    pub fn console_access(mut self, rule: super::access::ConsoleAccess) -> Self {
        self.config.access = super::access::AdminAccess::Rule(rule);
        self
    }

    /// Admin-only tables (such as `rustango_admin_users` or the SSO setup)
    /// that staff may reach by codename. Every other admin-only table stays
    /// superuser-only, whatever a role grants.
    #[cfg(feature = "admin-staff")]
    pub fn staff_tables<I, S>(mut self, tables: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.config.staff_tables = tables.into_iter().map(Into::into).collect();
        self
    }

    /// Register a custom bulk action; the handler gets an [`ActionCtx`](super::ActionCtx).
    ///
    /// `model_table` must match the model's `table = "..."`, and
    /// `action_name` **must** also be in that model's
    /// `admin(actions = "...")` allowlist: the attribute is the
    /// allowlist, this is the code that runs.
    ///
    /// The handler writes in the admin's transaction: the action's audit
    /// rows commit with its writes, and an error from either rolls both
    /// back. It needs `{table}.change`, plus `{table}.delete` for
    /// [`ActionPerm::Delete`], and every selected row must pass the
    /// `perm` object hook and the hook named after the action.
    /// A `Delete` action audits and signals as an edit; the handler
    /// does its own deleting.
    pub fn register_action<F>(
        self,
        model_table: &'static str,
        action_name: &'static str,
        perm: ActionPerm,
        handler: F,
    ) -> Self
    where
        F: for<'a> Fn(super::ActionCtx<'a>) -> AdminActionFuture<'a> + Send + Sync + 'static,
    {
        self.insert_action(model_table, action_name, perm, Arc::new(handler))
    }

    pub(crate) fn insert_action(
        mut self,
        model_table: &'static str,
        action_name: &'static str,
        perm: ActionPerm,
        handler: super::ActionFn,
    ) -> Self {
        self.config
            .actions
            .entry(model_table)
            .or_default()
            .insert(action_name, RegisteredAction { handler, perm });
        self
    }

    /// Put this admin's login in front of your own pages: `router` answers
    /// only a signed-in superuser. A visitor without a session goes to the
    /// admin's login page and comes back after it; any other user gets a `403`.
    ///
    /// Build it like the admin itself, with the same prefix and the same secret:
    ///
    /// ```no_run
    /// # use rustango::admin::{AdminSessionSecret, Builder};
    /// # fn guard(pool: rustango::sql::Pool, secret: AdminSessionSecret, pages: axum::Router) {
    /// let pages = Builder::new(pool)
    ///     .admin_prefix("/admin")
    ///     .with_session_auth(secret)
    ///     .protect(pages);
    /// # }
    /// ```
    ///
    /// It guards the routes `router` has now, not ones you add later. It adds no
    /// CSRF check: the HTML views bring one, your own forms need
    /// [`csrf::layer`](crate::forms::csrf::layer).
    ///
    /// # Panics
    /// Without [`Self::with_session_auth`]: there is no login to ask for.
    #[must_use]
    pub fn protect(&self, router: Router) -> Router {
        let secret = self
            .config
            .session_secret
            .clone()
            .expect("admin::Builder::protect needs `with_session_auth`");
        if !router.has_routes() {
            return router;
        }
        let gate = self.config.session_gate(secret, self.pool.clone());
        router.route_layer(axum::middleware::from_fn_with_state(
            gate,
            super::login_view::require_superuser,
        ))
    }

    /// The admin router.
    ///
    /// # Panics
    /// When a model it can add to has `fieldsets` that leave out a NOT NULL
    /// column with no default: its create form could never save. On the
    /// prod tier, for session auth with `ConsoleAccess::AnyActiveUser`.
    pub fn build(mut self) -> Router {
        self.config
            .refuse_open_staff_access(&crate::env::tier_from_env());
        if self.config.ungated() {
            UNGATED_ADMIN_BUILT.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        // A path `static_url` is served by this router, so its links carry the mount.
        let mut assets = Router::new();
        if self.config.static_url.starts_with('/') {
            let icon = format!("{}/icon.png", self.config.static_url);
            assets = assets.route(
                &icon,
                get(|| async { crate::server::welcome::icon_png_response() }),
            );
            for rel in crate::styles::assets::paths() {
                let path = format!("{}/{rel}", self.config.static_url);
                assets = assets.route(
                    &path,
                    get(move || async move {
                        crate::styles::assets::response(rel).unwrap_or_else(|| {
                            axum::response::IntoResponse::into_response(
                                axum::http::StatusCode::NOT_FOUND,
                            )
                        })
                    }),
                );
            }
            self.config.static_url =
                format!("{}{}", self.config.admin_prefix, self.config.static_url);
        }
        let audit_path = self.config.audit_url.clone();
        let session_secret = self.config.session_secret.clone();
        let state = AppState::new(self.pool, Arc::new(self.config), AdminGrant::none());
        let protected = protected_routes(&audit_path, StateSource::Fixed(state.clone()), &|t| {
            state.serves(t)
        });

        // With session auth on, `/login` and `/logout` mount before
        // the auth middleware so they stay reachable. Every other
        // route, including `/account/password`, needs a valid
        // session.
        if let Some(secret) = session_secret {
            crate::auth::account_lockout::mark_login_mounted();
            let gate = state.config.session_gate(secret, state.pool.clone());
            // Account routes sit inside the auth middleware, so they
            // need a valid session like the rest of the admin.
            let protected = protected
                .merge(super::login_view::protected_router(state.clone()))
                // **CSRF protection for every admin mutation.**
                // Without it, create, update, delete, bulk actions
                // and audit cleanup all accept a cross-site POST
                // that rides the session cookie, and audit cleanup
                // lets such a request erase its own trace.
                //
                // **Order matters, and it runs in reverse of how it
                // reads.** `route_layer` applies outermost last, so
                // `CsrfLayer` validates first, then `csrf_context`
                // mints the token that `chrome_context` reads, then
                // `require_session` authenticates. The layer sits
                // outside so it sees `csrf_context`'s cookie and adds
                // no second one.
                .route_layer(axum::middleware::from_fn_with_state(
                    gate,
                    super::login_view::require_session,
                ))
                .route_layer(axum::middleware::from_fn(super::csrf_context::csrf_context))
                .route_layer(crate::forms::csrf::layer());
            // Public login and logout routes, plus the per-provider
            // SSO routes. Providers live in the DB (`SsoProvider`),
            // and the routes mount whenever session auth is on,
            // because SSO mints the same signed-cookie session.
            let public = super::login_view::public_router(state.clone());
            #[cfg(feature = "admin-sso")]
            let public = if state.config.session_secret.is_some() {
                if state.config.allowed_hosts.is_none() {
                    tracing::warn!(
                        target: "rustango::admin::sso",
                        "admin SSO builds its redirect URI from any Host: set security.allowed_hosts"
                    );
                }
                public.merge(super::sso::sso_router(state.clone()))
            } else {
                public
            };
            return crate::http::error_pages::own_pages(assets.merge(public).merge(protected));
        }

        crate::http::error_pages::own_pages(assets.merge(protected))
    }
}

#[cfg(feature = "tenancy")]
impl Builder {
    /// This builder's settings as one request's state, for a
    /// [`per_request_router`].
    pub(crate) fn into_request_state(self) -> RequestState {
        RequestState(AppState::new(
            self.pool,
            Arc::new(self.config),
            AdminGrant::none(),
        ))
    }
}

/// Where the admin's handlers get their [`AppState`]. Handlers extract
/// `AppState` itself, so none can read a state the request did not pick.
#[derive(Clone)]
pub(crate) enum StateSource {
    /// One state for every request: [`Builder::build`].
    Fixed(AppState),
    /// Each request brings its own [`RequestState`]; one without is a 500.
    #[cfg(feature = "tenancy")]
    PerRequest,
}

/// One request's admin state: its pool, user perms and branding.
#[cfg(feature = "tenancy")]
#[derive(Clone)]
pub(crate) struct RequestState(pub(super) AppState);

impl axum::extract::FromRequestParts<StateSource> for AppState {
    type Rejection = AdminError;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        source: &StateSource,
    ) -> Result<Self, AdminError> {
        let base = match source {
            StateSource::Fixed(state) => state.clone(),
            #[cfg(feature = "tenancy")]
            StateSource::PerRequest => parts
                .extensions
                .get::<RequestState>()
                .map(|s| s.0.clone())
                .ok_or_else(|| AdminError::Internal("admin request carries no state".into()))?,
        };
        // The gate or the router put it there; none is a misrouted request.
        let grant = parts
            .extensions
            .get::<AdminGrant>()
            .cloned()
            .ok_or_else(|| AdminError::Internal("admin request carries no access grant".into()))?;
        let state = Self { grant, ..base };
        #[cfg(feature = "_dynmodels")]
        let state = super::runtime::find(state, parts).await?;
        Ok(state)
    }
}

/// Route tables built so far, for the build-once guard.
static ROUTER_BUILDS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[doc(hidden)]
#[must_use]
pub fn __router_builds() -> usize {
    ROUTER_BUILDS.load(std::sync::atomic::Ordering::Relaxed)
}

/// The admin routes for a caller that builds them once and puts a
/// [`RequestState`] in each request.
#[cfg(feature = "tenancy")]
pub(crate) fn per_request_router(audit_url: &str) -> Router {
    // Visibility depends on the request's perms, so every view mounts and
    // checks it per request.
    protected_routes(audit_url, StateSource::PerRequest, &|_| true)
}

/// Every admin route behind the session gate. `mount_view` picks the
/// custom views worth mounting; each still checks access per request.
fn protected_routes(
    audit_path: &str,
    source: StateSource,
    mount_view: &dyn Fn(&str) -> bool,
) -> Router {
    ROUTER_BUILDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    super::helpers::refuse_omitted_required_columns(&|t| {
        mount_view(t)
            && match &source {
                StateSource::Fixed(state) => {
                    !state.config.read_only(t) && state.config.access.may_add(t)
                }
                #[cfg(feature = "tenancy")]
                StateSource::PerRequest => true,
            }
    });
    let audit_cleanup_path = format!("{audit_path}/cleanup");
    let routes = Router::new()
        .route("/", get(views::index))
        .route(audit_path, get(super::audit::audit_log_view))
        .route(
            &audit_cleanup_path,
            post(super::audit::audit_cleanup_submit),
        )
        // In-admin model reference: every registered model.
        .route("/__docs", get(super::docs::docs_view))
        .route(
            "/{table}",
            get(views::table_view).post(views::create_submit),
        )
        .route(
            &format!("/{{table}}/{CREATE_SEGMENT}"),
            get(views::create_form),
        )
        .route("/{table}/__action", post(views::action_submit))
        .route("/{table}/__autocomplete", get(views::autocomplete_view))
        .route(
            "/{table}/{pk}",
            get(views::detail_view).post(views::update_submit),
        )
        .route("/{table}/{pk}/edit", get(views::edit_form))
        .route("/{table}/{pk}/delete", post(views::delete_submit));
    #[cfg(feature = "_dynmodels")]
    let routes = routes.route(
        "/{table}/__data/{*page}",
        axum::routing::any(super::runtime::data_page),
    );
    // Extra routes a model registers for itself. Each inventory
    // entry is checked against the built-in routes, then mounted
    // on the same protected router.
    // The database queue's jobs, fixed beside the audit feed; no model owns them.
    #[cfg(feature = "jobs-postgres")]
    let routes = {
        refuse_jobs_path_clash(mount_view);
        super::jobs_page::routes(routes)
    };
    let routes = mount_custom_views(routes, mount_view);
    // A fixed pool is shared by every tenant: the host's tenant marks nothing here.
    #[cfg(feature = "tenancy")]
    let routes = match &source {
        StateSource::Fixed(_) => routes.layer(axum::middleware::from_fn(mark_global)),
        StateSource::PerRequest => routes,
    };
    routes
        .layer(axum::middleware::from_fn(
            super::notice::scope_request_notice,
        ))
        .layer(axum::middleware::from_fn(
            super::session::scope_request_session,
        ))
        .layer(axum::middleware::from_fn_with_state(
            source.clone(),
            mark_admin_request,
        ))
        .with_state(source)
}

/// Panic when a served model's table is `__jobs`: the Jobs page's path
/// would hide its list.
#[cfg(feature = "jobs-postgres")]
fn refuse_jobs_path_clash(mount_view: &dyn Fn(&str) -> bool) {
    let page = super::jobs_page::PATH.trim_start_matches('/');
    let clash = super::helpers::inventory_entries_dedup_by_table()
        .into_iter()
        .find(|e| e.schema.table.eq_ignore_ascii_case(page) && mount_view(e.schema.table));
    assert!(
        clash.is_none(),
        "admin: model `{}` uses the table `{page}`, which is the path of the Jobs page; rename its table",
        clash.map_or("", |e| e.schema.name)
    );
}

/// Mark a request to the fixed-pool admin as no tenant's.
#[cfg(feature = "tenancy")]
async fn mark_global(
    mut req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    req.extensions_mut()
        .insert(crate::core::tenant::RequestTenant::Global);
    next.run(req).await
}

/// Mark an admin request, and give a fixed-pool admin's request its grant
/// when the router owns it: fixed perms, or no login gate at all. A gated
/// request keeps the grant its gate resolved.
pub(crate) async fn mark_admin_request(
    axum::extract::State(source): axum::extract::State<StateSource>,
    mut req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let users = match &source {
        StateSource::Fixed(state) if state.config.session_secret.is_some() => {
            super::access::AdminRequest::AdminUsers
        }
        _ => super::access::AdminRequest::TenantUsers,
    };
    let owned = match &source {
        StateSource::Fixed(state) => match &state.config.access {
            super::access::AdminAccess::Fixed(held) => Some(AdminGrant::Scoped(Arc::clone(held))),
            super::access::AdminAccess::Rule(_) if state.config.ungated() => {
                Some(AdminGrant::Ungated)
            }
            super::access::AdminAccess::Rule(_) => None,
        },
        // The tenancy layer resolved it.
        #[cfg(feature = "tenancy")]
        StateSource::PerRequest => None,
    };
    if let Some(grant) = owned {
        req.extensions_mut().insert(grant);
    }
    req.extensions_mut().insert(users);
    #[cfg(feature = "_dynmodels")]
    let tenant_schema = super::runtime::tenant_schema(&source, &req);
    #[cfg(feature = "_dynmodels")]
    let served = super::runtime::Served::default();
    #[cfg(feature = "_dynmodels")]
    req.extensions_mut().insert(served.clone());
    let run = super::access::REQUEST_USERS.scope(users, next.run(req));
    #[cfg(feature = "_dynmodels")]
    return served
        .check(crate::sql::schema_alias::in_tenant_schema(tenant_schema, run).await)
        .await;
    #[cfg(not(feature = "_dynmodels"))]
    run.await
}

/// Per-request state: the pool plus the resolved `Config`. It is
/// cloned on every request, which is cheap because `Config` is in
/// an `Arc`.
#[derive(Clone)]
pub(crate) struct AppState {
    pub(crate) pool: Pool,
    pub(crate) config: Arc<Config>,
    /// What this request may do, from its extensions.
    pub(crate) grant: AdminGrant,
    /// The tables an add-on found for this request.
    #[cfg(feature = "_dynmodels")]
    pub(crate) runtime: super::runtime::RuntimeTables,
}

/// The bare admin's login tables: its users and, with `admin-staff`, their grants.
fn admin_login_table(table: &str) -> bool {
    use crate::core::Model as _;
    #[cfg(feature = "admin-staff")]
    if crate::auth::grants::is_grant_table(table)
        == Some(crate::auth::grants::HolderKind::AdminUser)
    {
        return true;
    }
    table == super::user::AdminUser::SCHEMA.table
}

/// Whether codenames decide who sees `schema`: it has permissions, and is
/// not admin-only unless it is a grant table.
fn follows_codenames(schema: &crate::core::ModelSchema) -> bool {
    let admin_only = crate::core::table_policy::table_access(schema.table)
        == Some(crate::core::TableAccess::AdminOnly);
    #[cfg(any(feature = "tenancy", feature = "admin-staff"))]
    let admin_only = admin_only && crate::auth::grants::is_grant_table(schema.table).is_none();
    schema.permissions && !admin_only
}

impl Config {
    /// Every active admin user on prod is too wide a door: refuse to build it.
    fn refuse_open_staff_access(&self, tier: &str) {
        let open = matches!(
            self.access,
            super::access::AdminAccess::Rule(super::access::ConsoleAccess::AnyActiveUser)
        );
        if !open || self.session_secret.is_none() {
            return;
        }
        assert!(
            !crate::env::is_prod_tier(tier),
            "admin::Builder: ConsoleAccess::AnyActiveUser lets every active admin user in; \
             use ConsoleAccess::AccessAdmin on prod"
        );
        tracing::warn!(
            target: "rustango::admin",
            "console access is AnyActiveUser: every active admin user can enter the admin",
        );
    }

    /// Whether an admin-staff login may reach `table`: any table but an
    /// admin-only one, unless it is a staff grant table or `staff_tables` lists it.
    #[cfg(feature = "admin-staff")]
    fn staff_reach(&self, table: &str) -> bool {
        use crate::auth::grants::{is_grant_table, HolderKind};
        crate::core::table_policy::table_access(table) != Some(crate::core::TableAccess::AdminOnly)
            || is_grant_table(table) == Some(HolderKind::AdminUser)
            || self.staff_tables.contains(table)
    }

    /// No login gate in front: no session auth and no tenancy layer.
    pub(crate) fn ungated(&self) -> bool {
        self.session_secret.is_none() && !self.gated_upstream
    }

    /// Read-only for everyone, whatever they hold; grant tables too while an
    /// app source replaces them.
    pub(crate) fn read_only(&self, table: &str) -> bool {
        crate::auth::grants::managed_elsewhere(table)
            || self.read_only_all
            || self.read_only_tables.contains(table)
    }
}

impl AppState {
    pub(crate) fn new(pool: Pool, config: Arc<Config>, grant: AdminGrant) -> Self {
        Self {
            pool,
            config,
            grant,
            #[cfg(feature = "_dynmodels")]
            runtime: super::runtime::RuntimeTables::default(),
        }
    }

    /// What people call `model`: one row, and all of them.
    pub(crate) fn labels(&self, model: &'static crate::core::ModelSchema) -> (String, String) {
        #[cfg(feature = "_dynmodels")]
        if let Some(label) = self.runtime.label(model.table) {
            return (label.to_owned(), label.to_owned());
        }
        let label = model.display_label().to_owned();
        (label, model.display_label_plural().to_owned())
    }

    /// The name of `model` in an error.
    pub(crate) fn name<'a>(&'a self, model: &'static crate::core::ModelSchema) -> &'a str {
        #[cfg(feature = "_dynmodels")]
        if let Some(label) = self.runtime.label(model.table) {
            return label;
        }
        model.name
    }

    /// `model` for a template: `label` and `label_plural` are for headings and
    /// breadcrumbs, `table` for routing.
    pub(crate) fn named(&self, model: &'static crate::core::ModelSchema) -> serde_json::Value {
        let (label, label_plural) = self.labels(model);
        serde_json::json!({
            "name": self.name(model), "table": model.table, "label": label,
            "label_plural": label_plural,
        })
    }

    /// Fields this user may not write on `action`.
    pub(crate) fn locked_fields(
        &self,
        model: &'static crate::core::ModelSchema,
        action: crate::auth::object_permissions::AdminWrite,
    ) -> crate::auth::object_permissions::LockedFields {
        let superuser_only = if super::session::acting_superuser(&self.grant) {
            Vec::new()
        } else {
            crate::auth::object_permissions::superuser_fields(model.table, action)
        };
        crate::auth::object_permissions::LockedFields {
            readonly: super::helpers::admin_config_or_default(model).readonly_fields,
            superuser_only,
            #[cfg(feature = "_dynmodels")]
            hidden_links: self.runtime.hidden_links(model, self),
            #[cfg(not(feature = "_dynmodels"))]
            hidden_links: Vec::new(),
        }
    }

    /// Whether this admin serves `table` to this request: served and
    /// `{table}.view` held. Index, sidebar, routes, custom views and docs
    /// all ask here, so they cannot disagree.
    pub(crate) fn is_visible(&self, table: &str) -> bool {
        self.serves(table) && self.holds(table, "view")
    }

    /// Whether this request holds `{table}.{action}`: an admin-staff login
    /// never holds it on an admin-only table it may not reach.
    fn holds(&self, table: &str, action: &str) -> bool {
        #[cfg(feature = "admin-staff")]
        if self.grant.is_staff() && !self.config.staff_reach(table) {
            return false;
        }
        self.grant.has_on(table, action)
    }

    /// Whether codenames decide if this request sees `schema`: for staff,
    /// a table it may reach; else [`follows_codenames`].
    fn codename_gated(&self, schema: &crate::core::ModelSchema) -> bool {
        #[cfg(feature = "admin-staff")]
        if self.grant.is_staff() {
            return schema.permissions && self.config.staff_reach(schema.table);
        }
        follows_codenames(schema)
    }

    /// Every codename a staff grant written in this admin may name.
    #[cfg(feature = "admin-staff")]
    pub(crate) fn codename_catalog(&self) -> std::collections::BTreeSet<String> {
        let all = super::staff::admin_codenames(|t| self.serves(t));
        #[cfg(feature = "_dynmodels")]
        let all = &all | &self.runtime.codenames(|t| self.serves(t));
        all
    }

    /// No staff grant tables without the feature: nothing to name.
    #[cfg(all(feature = "tenancy", not(feature = "admin-staff")))]
    pub(crate) fn codename_catalog(&self) -> std::collections::BTreeSet<String> {
        std::collections::BTreeSet::new()
    }

    /// The codenames to suggest for a tenant user's grant: of the tables this
    /// request sees, and only those it holds, as it may grant no others.
    #[cfg(feature = "tenancy")]
    fn codename_suggestions(&self) -> std::collections::BTreeSet<String> {
        let sees = |t: &str| self.is_visible(t) && !admin_login_table(t);
        let mut all = super::access::table_codenames(sees);
        #[cfg(feature = "_dynmodels")]
        all.extend(self.runtime.codenames(sees));
        all.extend(
            crate::auth::permissions::reserved_codenames()
                .into_iter()
                .map(|(_, codename, _)| codename),
        );
        all.retain(|c| self.grant.has(c));
        all
    }

    /// The codename field on the form of `table`; `None` off the grant tables.
    #[cfg(any(feature = "tenancy", feature = "admin-staff"))]
    pub(crate) fn codename_input(&self, table: &str) -> Option<super::render::CodenameInput> {
        use super::render::CodenameInput;
        use crate::auth::grants::{is_grant_table, HolderKind};
        Some(match is_grant_table(table)? {
            #[cfg(feature = "tenancy")]
            HolderKind::TenantUser => CodenameInput::Suggest(self.codename_suggestions()),
            #[cfg(feature = "admin-staff")]
            HolderKind::AdminUser => CodenameInput::OneOf(self.codename_catalog()),
        })
    }

    /// Whether `/{table}/{suffix}` has a page for this request: the admin's
    /// own, or a custom view on a table with pages of its own.
    pub(crate) fn has_page(&self, table: &str, suffix: &str) -> bool {
        self.is_visible(table)
            && (crate::core::table_policy::admin_generic(table)
                || super::custom_views::for_table(table).iter().any(|v| {
                    v.suffix.trim_matches('/') == suffix
                        && v.mount_method() == axum::http::Method::GET
                        && self.allows(table, v.required_perm())
                }))
    }

    /// Why `table` is not visible: 403 naming `{table}.view` when the admin
    /// serves it, by codename, to a signed-in user who lacks only that; else 404.
    pub(crate) fn hidden(&self, table: &str) -> AdminError {
        let admitted = self.grant.is_scoped() && super::session::current().is_some();
        match super::helpers::served_entry(table) {
            Some(e) if admitted && self.codename_gated(e.schema) && self.serves(table) => {
                AdminError::MissingPermission {
                    table: e.schema.table.to_owned(),
                    action: "view",
                }
            }
            _ => AdminError::TableNotFound {
                table: table.to_owned(),
            },
        }
    }

    /// Whether this admin serves `table` at all, whoever asks.
    pub(crate) fn serves(&self, table: &str) -> bool {
        // Only tables this database holds.
        if super::helpers::served_entry(table)
            .is_some_and(|e| !self.config.database.holds(e.schema))
        {
            return false;
        }
        if crate::core::table_policy::table_access(table) == Some(crate::core::TableAccess::Never) {
            return false;
        }
        // `rustango_admin_users` (and its staff grants) is the bare admin's
        // credential store, and its table exists only when the host opts into
        // `Builder::with_session_auth`. The derive on `AdminUser`
        // registers it either way, so a tenancy host would see a
        // dead surface in the model index. Hide it instead.
        if self.config.session_secret.is_none() && admin_login_table(table) {
            return false;
        }
        let allowlist_ok = self
            .config
            .allowed_tables
            .as_ref()
            .is_none_or(|allowed| allowed.contains(table));
        allowlist_ok
    }

    /// Why a write to `table` is refused: read-only for everyone, else the
    /// `{table}.{action}` a signed-in user lacks.
    pub(crate) fn write_refused(&self, table: &str, action: &'static str) -> AdminError {
        if self.read_only(table) || !self.grant.is_scoped() {
            return AdminError::ReadOnly {
                table: table.to_owned(),
            };
        }
        AdminError::MissingPermission {
            table: table.to_owned(),
            action,
        }
    }

    /// Read-only for everyone: by the admin's settings, or a runtime table
    /// whose rows come from a query.
    pub(crate) fn read_only(&self, table: &str) -> bool {
        #[cfg(feature = "_dynmodels")]
        if self.runtime.read_only(table) {
            return true;
        }
        self.config.read_only(table)
    }

    /// `true` when the table's edit and update routes are blocked: the
    /// read-only flags, else `{table}.change` not held.
    pub(crate) fn is_read_only(&self, table: &str) -> bool {
        self.read_only(table) || !self.holds(table, "change")
    }

    /// See [`Builder::count_cap`].
    pub(crate) fn count_cap(&self) -> crate::sql::row_total::CountCap {
        self.config.count_cap
    }

    /// See [`Builder::view_hook_scan_cap`].
    pub(crate) fn view_hook_scan_cap(&self) -> usize {
        self.config.view_hook_scan_cap.unwrap_or(10_000)
    }

    /// `true` when [`Builder::skip_count_for`] tagged this table,
    /// so the list view skips `SELECT COUNT(*)` and renders a pager
    /// with no total.
    pub(crate) fn count_skipped_for_table(&self, table: &str) -> bool {
        self.config.skip_count_tables.contains(table)
    }

    /// `true` when the user may create rows in `table`.
    pub(crate) fn can_add(&self, table: &str) -> bool {
        !self.read_only(table) && self.holds(table, "add")
    }

    /// Whether this request may use `perm` on the Jobs page: its codename,
    /// no write in a read-only admin, and only `view` and `manage` for staff.
    /// The admin's table allow list does not apply: it lists model tables.
    #[cfg(feature = "jobs-postgres")]
    pub(crate) fn jobs_may(&self, perm: crate::jobs::admin_ops::JobsPerm) -> bool {
        use crate::jobs::admin_ops::LIVE;
        if perm.writes() && self.config.read_only(LIVE) {
            return false;
        }
        if self.grant.is_staff() && !perm.staff_may() {
            return false;
        }
        self.holds(LIVE, perm.action())
    }

    /// `true` when the user may delete rows from `table`.
    pub(crate) fn can_delete(&self, table: &str) -> bool {
        !self.read_only(table) && self.holds(table, "delete")
    }

    /// `true` when the user holds `{table}.<perm>`: `view`, `change`,
    /// `add` and `delete` follow the flags above; any other codename
    /// needs the perm itself. A full grant holds all.
    pub(crate) fn allows(&self, table: &str, perm: &str) -> bool {
        match perm {
            "view" => self.is_visible(table),
            "change" => !self.is_read_only(table),
            "add" => self.can_add(table),
            "delete" => self.can_delete(table),
            other => self.holds(table, other),
        }
    }

    /// The custom views of `table` this user may open, as `{label, url}`
    /// links: the list's with `pk` `None`, a row's with its key.
    pub(crate) fn view_links(&self, table: &str, pk: Option<&str>) -> Vec<serde_json::Value> {
        let allowed = |v: &super::custom_views::AdminCustomView| {
            (v.perm.is_none() && !self.grant.is_scoped()) || self.allows(table, v.required_perm())
        };
        super::custom_views::view_links(table, pk, &allowed)
            .into_iter()
            .map(|(label, path)| {
                serde_json::json!({
                    "label": label,
                    "url": format!("{}/{table}/{path}", self.config.admin_prefix),
                })
            })
            .collect()
    }

    /// Look up a registered action handler. Returns `None` for the
    /// built-in `delete_selected`, which the caller handles itself,
    /// and for any unregistered name.
    pub(crate) fn action_handler(&self, table: &str, action: &str) -> Option<RegisteredAction> {
        self.config
            .actions
            .get(table)
            .and_then(|m| m.get(action))
            .cloned()
    }
}

/// Mount every registered custom admin view on `router` at
/// `/{table}/{suffix}` with its declared method.
///
/// Skips a view whose suffix collides with a built-in route, and
/// one whose model is not visible to this admin instance.
fn mount_custom_views(
    mut router: Router<StateSource>,
    mount_view: &dyn Fn(&str) -> bool,
) -> Router<StateSource> {
    use axum::extract::Request;
    use axum::http::Method;
    use axum::response::IntoResponse as _;
    use axum::routing::on;
    use axum::routing::MethodFilter;

    for view in inventory::iter::<super::custom_views::AdminCustomView> {
        // Where the generic pages are closed, a view may take their paths.
        let clash = super::custom_views::clash(view.suffix)
            .filter(|_| crate::core::table_policy::admin_generic(view.table));
        match clash {
            Some(super::custom_views::Clash::Reserved) => {
                tracing::warn!(
                    target: "rustango::admin",
                    table = %view.table,
                    suffix = %view.suffix,
                    "custom admin view suffix collides with a built-in admin route — skipping"
                );
                continue;
            }
            Some(super::custom_views::Clash::Shadows(built_in)) => {
                tracing::warn!(
                    target: "rustango::admin",
                    table = %view.table,
                    suffix = %view.suffix,
                    built_in = %built_in,
                    "custom admin view shadows a built-in admin route — skipping; rename its suffix"
                );
                continue;
            }
            None => {}
        }
        // A hidden table, registry ones on a tenant admin included,
        // gets no custom routes either.
        if !mount_view(view.table) {
            tracing::debug!(
                target: "rustango::admin",
                table = %view.table,
                suffix = %view.suffix,
                "custom admin view registered for a table that is not visible to this admin instance — skipping"
            );
            continue;
        }

        let table = view.table;
        let suffix = view.suffix.trim_start_matches('/');
        let path = if suffix.is_empty() {
            format!("/{table}")
        } else {
            format!("/{table}/{suffix}")
        };
        // `view.handler` is a plain fn pointer, so it is Copy.
        let handler = view.handler;
        // A user without the view's perm gets 403 rather than the handler.
        // The method default applies only under `with_user_perms`.
        let perm = view.required_perm();
        let view_perm = view.perm;
        let mounted_handler = move |state: AppState, mut req: Request| async move {
            if !state.is_visible(table) {
                return state.hidden(table).into_response();
            }
            let allowed =
                (view_perm.is_none() && !state.grant.is_scoped()) || state.allows(table, perm);
            if !allowed {
                return AdminError::Forbidden {
                    table: table.to_owned(),
                    action: perm,
                }
                .into_response();
            }
            let pool = state.pool.clone();
            // Past the gate, and only here.
            let ctx = super::frame::AdminViewCtx::admitted(state, table, req.extensions());
            req.extensions_mut().insert(ctx);
            handler(pool, req).await
        };

        // Axum has no `MethodFilter` for the QUERY method, so it
        // goes through the `http_query` shim. Everything else maps
        // to a filter.
        let method = view.mount_method();
        if method != view.method {
            tracing::warn!(
                target: "rustango::admin",
                table = %view.table,
                suffix = %view.suffix,
                method = ?view.method,
                "custom admin view declared with an unsupported HTTP method — defaulting to GET"
            );
        }
        let route = if method.as_str() == "QUERY" {
            crate::http::query_string::query(mounted_handler)
        } else {
            let method_filter = match method {
                Method::POST => MethodFilter::POST,
                Method::PUT => MethodFilter::PUT,
                Method::DELETE => MethodFilter::DELETE,
                Method::PATCH => MethodFilter::PATCH,
                _ => MethodFilter::GET,
            };
            on(method_filter, mounted_handler)
        };

        router = router.route(&path, route);
    }

    router
}

#[cfg(all(test, feature = "postgres"))]
mod scope_filter_tests {
    use super::*;
    use crate::sql::PgPool;
    use std::sync::Arc;

    fn lazy_pg_pool() -> crate::sql::PgPool {
        // A `PgPool` is awkward to build in a unit test. Connect
        // lazily to a URL that does not exist: none of the methods
        // under test touch the pool.
        PgPool::connect_lazy("postgres://_:_@127.0.0.1:1/_unused")
            .expect("connect_lazy never fails")
    }

    fn state_with(database: AdminDatabase) -> AppState {
        let mut cfg = Config::default();
        cfg.database = database;
        AppState::new(
            Pool::Postgres(lazy_pg_pool()),
            Arc::new(cfg),
            AdminGrant::Full,
        )
    }

    /// Codename, read-only and the staff limit each decide; the allow list does not.
    #[cfg(feature = "jobs-postgres")]
    #[tokio::test]
    async fn jobs_page_access_follows_codenames_read_only_and_staff() {
        use crate::auth::grants::Effective;
        use crate::jobs::admin_ops::JobsPerm;
        let all = || JobsPerm::ALL.map(JobsPerm::codename).to_vec();
        let with = |grant: AdminGrant, cfg: Config| {
            AppState::new(Pool::Postgres(lazy_pg_pool()), Arc::new(cfg), grant)
        };
        let shown_only = Config {
            allowed_tables: Some(["post".to_owned()].into_iter().collect()),
            ..Config::default()
        };
        let full = with(AdminGrant::Full, shown_only);
        assert!(JobsPerm::ALL.into_iter().all(|p| full.jobs_may(p)));
        let view = with(
            AdminGrant::Scoped(Arc::new(Effective::fixed(
                ["rustango_jobs.view".to_owned()],
            ))),
            Config::default(),
        );
        assert!(view.jobs_may(JobsPerm::View));
        assert!(!view.jobs_may(JobsPerm::Manage) && !view.jobs_may(JobsPerm::ViewPayload));
        let read_only = with(
            AdminGrant::Full,
            Builder::new(lazy_pg_pool())
                .read_only(["rustango_jobs"])
                .config,
        );
        assert!(read_only.jobs_may(JobsPerm::View) && read_only.jobs_may(JobsPerm::ViewPayload));
        assert!(!read_only.jobs_may(JobsPerm::Manage) && !read_only.jobs_may(JobsPerm::Delete));
        #[cfg(feature = "admin-staff")]
        {
            let staff = with(
                AdminGrant::Staff(Arc::new(Effective::fixed(all()))),
                Config::default(),
            );
            assert!(staff.jobs_may(JobsPerm::View) && staff.jobs_may(JobsPerm::Manage));
            assert!(!staff.jobs_may(JobsPerm::Delete), "staff deleted a job");
            assert!(
                !staff.jobs_may(JobsPerm::ViewPayload),
                "staff read a payload"
            );
            let catalog = super::super::staff::admin_codenames(|_| true);
            assert!(catalog.contains("rustango_jobs.manage"));
            assert!(
                !catalog.contains("rustango_jobs.delete")
                    && !catalog.contains("rustango_jobs.view_payload")
            );
        }
        let _ = all;
    }

    #[tokio::test]
    async fn single_database_admin_hides_registry_only_tables() {
        // Single-database `migrate` never creates them.
        let state = state_with(AdminDatabase::Single);
        #[cfg(feature = "tenancy")]
        assert!(!state.is_visible("rustango_orgs"));
        // Unmanaged and tenant-scope framework tables are there.
        assert!(state.is_visible("rustango_translations"));
        assert!(state.is_visible("rustango_users"));
        // A registry holds its own tables and no tenant ones.
        #[cfg(feature = "tenancy")]
        {
            let registry = state_with(AdminDatabase::Registry);
            assert!(registry.is_visible("rustango_orgs"));
            assert!(!registry.is_visible("rustango_users"));
            // Its password column must be written only sealed.
            assert!(!registry.is_visible("rustango_db_servers"));
            // A purge drops what its rows name.
            assert!(!registry.is_visible("rustango_tenant_databases"));
            assert!(registry.is_visible("rustango_audit_log"));
        }
    }

    #[tokio::test]
    async fn tenant_admin_hides_registry_scoped_models() {
        // A tenant admin must NOT show
        // `#[rustango(scope = "registry")]` models such as Org and
        // Operator. They are not in the tenant pool, and on a
        // schema-mode tenant opening one leaks cross-tenant data
        // through `search_path`.
        let state = state_with(AdminDatabase::Tenant);
        assert!(state.is_visible("rustango_users"));
        #[cfg(feature = "tenancy")]
        assert!(!state.is_visible("rustango_orgs"));
        // `is_visible` is the gate custom views and docs use too.
        assert!(!state.is_visible("rustango_translations"));
    }

    #[tokio::test]
    async fn mode_setters_pick_the_database() {
        let pool = PgPool::connect_lazy("postgres://_:_@127.0.0.1:1/_unused")
            .expect("connect_lazy never fails");
        let builder = || Builder::new(pool.clone());
        assert_eq!(builder().config.database, AdminDatabase::Single);
        assert_eq!(
            builder().tenant_mode().config.database,
            AdminDatabase::Tenant
        );
        assert_eq!(
            builder().registry_mode().config.database,
            AdminDatabase::Registry
        );
    }

    // The derive always registers `rustango_admin_users`, but its
    // table is created only with `with_session_auth`. A host that
    // never opts in must not see it in the model index.
    #[tokio::test]
    async fn admin_users_hidden_when_session_auth_not_configured() {
        let state = state_with(AdminDatabase::Single);
        // The default Config leaves `session_secret` at None, so
        // the table must be hidden.
        assert!(state.config.session_secret.is_none());
        assert!(!state.is_visible("rustango_admin_users"));
        #[cfg(feature = "totp")]
        assert!(!state.is_visible("rustango_admin_totp"));
        // Other tables still show.
        assert!(state.is_visible("rustango_users"));
        assert!(state.is_visible("post"));
    }

    #[tokio::test]
    async fn admin_users_visible_when_session_auth_configured() {
        let mut cfg = Config::default();
        cfg.session_secret = Some(crate::auth::signed_cookie::SessionSecret::from_bytes(
            vec![0u8; 32],
        ));
        let state = AppState::new(
            Pool::Postgres(lazy_pg_pool()),
            Arc::new(cfg),
            AdminGrant::Full,
        );
        assert!(state.is_visible("rustango_admin_users"));
        // Raw TOTP secrets never show in the generic admin.
        #[cfg(feature = "totp")]
        assert!(!state.is_visible("rustango_admin_totp"));
    }

    // `admin_prefix`: the default is `/__admin`, the setter trims a
    // trailing slash, and an empty string means the admin is the
    // root router.

    #[tokio::test]
    async fn admin_prefix_defaults_to_admin_underscore() {
        let pool = lazy_pg_pool();
        let builder = Builder::new(pool);
        assert_eq!(builder.config.admin_prefix, "/__admin");
    }

    /// `count_skipped_for_table` is true for exactly the tagged
    /// tables. Untagged tables stay on the COUNT path.
    #[tokio::test]
    async fn skip_count_for_marks_tables_and_checker_reads_them() {
        let pool = lazy_pg_pool();
        let b = Builder::new(pool).skip_count_for(["audit_log", "events"]);
        let state = AppState::new(
            Pool::Postgres(lazy_pg_pool()),
            Arc::new(b.config),
            AdminGrant::Full,
        );
        assert!(state.count_skipped_for_table("audit_log"));
        assert!(state.count_skipped_for_table("events"));
        assert!(!state.count_skipped_for_table("post"));
        assert!(!state.count_skipped_for_table(""));
    }

    /// Repeated `.skip_count_for(...)` calls union the table sets
    /// instead of replacing them, the same as `read_only`.
    #[tokio::test]
    async fn skip_count_for_unions_across_calls() {
        let pool = lazy_pg_pool();
        let b = Builder::new(pool)
            .skip_count_for(["audit_log"])
            .skip_count_for(["events"]);
        let state = AppState::new(
            Pool::Postgres(lazy_pg_pool()),
            Arc::new(b.config),
            AdminGrant::Full,
        );
        assert!(state.count_skipped_for_table("audit_log"));
        assert!(state.count_skipped_for_table("events"));
    }

    #[tokio::test]
    async fn admin_prefix_setter_strips_trailing_slash() {
        let pool = lazy_pg_pool();
        let b = Builder::new(pool).admin_prefix("/admin/");
        assert_eq!(b.config.admin_prefix, "/admin");
    }

    #[tokio::test]
    async fn admin_prefix_supports_empty_for_root_mount() {
        let pool = lazy_pg_pool();
        let b = Builder::new(pool).admin_prefix("");
        assert_eq!(b.config.admin_prefix, "");
    }

    // Settings should populate every supported knob. Builder calls
    // made after `from_settings` still win.
    #[cfg(feature = "config")]
    #[tokio::test]
    async fn from_settings_applies_admin_section_overrides() {
        use crate::config::{AdminSettings, Settings};
        let mut settings = Settings::default();
        settings.admin = AdminSettings {
            title: Some("Acme Admin".into()),
            subtitle: Some("Tenants".into()),
            logo_url: Some("/assets/acme.png".into()),
            theme_mode: Some("dark".into()),
            url_prefix: Some("/admin".into()),
            allowed_tables: vec!["post".into(), "author".into()],
            read_only_tables: vec!["audit_log".into()],
            docs_link: Some(crate::server::DocsLink::hidden()),
            ..Default::default()
        };
        let b = Builder::from_settings(lazy_pg_pool(), &settings);
        assert_eq!(b.config.docs_link, crate::server::DocsLink::hidden());
        assert_eq!(b.config.idle, None, "off by default");
        for (minutes, limit) in [(0, None), (15, Some(std::time::Duration::from_secs(900)))] {
            settings.admin.session_timeout_minutes = Some(minutes);
            let b = Builder::from_settings(lazy_pg_pool(), &settings);
            let limit = crate::auth::signed_cookie::IdleLimit::new(limit);
            assert_eq!(b.config.idle, limit, "{minutes} minutes");
        }
        assert_eq!(b.config.title.as_deref(), Some("Acme Admin"));
        assert_eq!(b.config.subtitle.as_deref(), Some("Tenants"));
        assert_eq!(b.config.brand_logo_url.as_deref(), Some("/assets/acme.png"));
        assert_eq!(b.config.theme_mode.as_deref(), Some("dark"));
        assert_eq!(b.config.admin_prefix, "/admin");
        let allowed: Vec<String> = b
            .config
            .allowed_tables
            .as_ref()
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default();
        assert!(allowed.contains(&"post".to_string()));
        assert!(allowed.contains(&"author".to_string()));
        assert!(b.config.read_only_tables.contains("audit_log"));
    }

    #[cfg(feature = "config")]
    #[tokio::test]
    async fn from_settings_falls_back_to_brand_section() {
        // With `settings.admin.title` unset, the brand name,
        // tagline and logo_url carry over, so a deploy sets brand
        // once for both the admin and the operator console.
        use crate::config::{BrandSettings, Settings};
        let mut settings = Settings::default();
        settings.brand = BrandSettings {
            name: Some("Acme".into()),
            tagline: Some("Things".into()),
            logo_url: Some("/brand/logo.png".into()),
            theme_mode: Some("light".into()),
            primary_color: Some("#2C6FB0".into()),
            ..Default::default()
        };
        let b = Builder::from_settings(lazy_pg_pool(), &settings);
        assert_eq!(b.config.title.as_deref(), Some("Acme"));
        assert_eq!(b.config.subtitle.as_deref(), Some("Things"));
        assert_eq!(b.config.brand_logo_url.as_deref(), Some("/brand/logo.png"));
        assert_eq!(b.config.theme_mode.as_deref(), Some("light"));
        // The brand colour tints the admin through its one token.
        assert_eq!(
            b.config.tenant_brand_css.as_deref(),
            Some("--rg-brand: #2c6fb0;")
        );
    }

    #[tokio::test]
    async fn builder_new_follows_the_secure_cookie_policy() {
        // The override is a `OnceLock` and nextest gives each test its own
        // process; if something set it first, only assert on a secure policy.
        let ours = crate::auth::signed_cookie::set_secure_cookies(true);
        if ours || crate::auth::signed_cookie::secure_cookies() {
            assert!(Builder::new(lazy_pg_pool()).config.secure_cookies());
        }
        // An explicit call still wins.
        let b = Builder::new(lazy_pg_pool()).secure_cookies(false);
        assert!(!b.config.secure_cookies());
    }

    #[cfg(feature = "config")]
    #[tokio::test]
    async fn from_settings_defaults_secure_cookies_true() {
        // The config path is secure by default. Only an explicit
        // `security.secure_cookies = false` opts out.
        use crate::config::Settings;
        let settings = Settings::default();
        assert!(settings.security.secure_cookies.is_none());
        let b = Builder::from_settings(lazy_pg_pool(), &settings);
        assert!(
            b.config.secure_cookies(),
            "secure by default on config path"
        );

        let mut insecure = Settings::default();
        insecure.security.secure_cookies = Some(false);
        let b = Builder::from_settings(lazy_pg_pool(), &insecure);
        assert!(!b.config.secure_cookies(), "explicit opt-out honored");
    }

    #[cfg(feature = "config")]
    #[tokio::test]
    async fn from_settings_admin_url_prefix_wins_over_routes_section() {
        // `admin.url_prefix` is the more specific knob, so it beats
        // `routes.admin_url` when both are set.
        use crate::config::{AdminSettings, RoutesSettings, Settings};
        let mut settings = Settings::default();
        settings.admin = AdminSettings {
            url_prefix: Some("/custom-admin".into()),
            ..Default::default()
        };
        settings.routes = RoutesSettings {
            admin_url: Some("/admin".into()),
            ..Default::default()
        };
        let b = Builder::from_settings(lazy_pg_pool(), &settings);
        assert_eq!(b.config.admin_prefix, "/custom-admin");
    }
}

#[cfg(test)]
mod access_rule_tests {
    use super::super::access::{AdminAccess, ConsoleAccess};
    use super::Config;

    fn gated(rule: ConsoleAccess) -> Config {
        Config {
            session_secret: Some(crate::auth::signed_cookie::SessionSecret::from_bytes(
                vec![1u8; 32],
            )),
            access: AdminAccess::Rule(rule),
            ..Config::default()
        }
    }

    /// Every active admin user is refused at build on prod; dev only warns.
    #[test]
    fn any_active_user_is_refused_on_prod() {
        let open = gated(ConsoleAccess::AnyActiveUser);
        let built = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            open.refuse_open_staff_access("prod");
        }));
        assert!(built.is_err(), "AnyActiveUser built on prod");
        open.refuse_open_staff_access("dev");
        gated(ConsoleAccess::AccessAdmin).refuse_open_staff_access("prod");
        // No login of its own: the rule admits no one by itself.
        Config {
            session_secret: None,
            ..gated(ConsoleAccess::AnyActiveUser)
        }
        .refuse_open_staff_access("prod");
    }
}
