//! Operator-facing admin console: form login plus a sidebar layout for
//! operator routes.
//!
//! It is kept separate from `rustango-admin` so the operator UI can
//! change without touching the per-tenant admin look.
//!
//! ## Logging
//!
//! Two `tracing` streams. The subscriber the app installs decides the
//! format.
//!
//! **Actions** — one event per mutation, on target [`ACTION_TARGET`]:
//!
//! ```text
//! event=operator_action action=host_add operator_id=1
//!   entity=rustango_orgs entity_id=acme fields=hostname,tenant_slug
//! ```
//!
//! The same function emits the event and writes the audit row, so the
//! log and the durable trail agree. If the row fails to write you get an
//! `ERROR` with `event=operator_action_unrecorded`: the action happened
//! but was not recorded. `fields` lists the *names* that changed, never
//! the values, because logs travel further than the database does.
//!
//! **Requests** — one event per request from [`crate::middleware::access_log`]
//! (method, path, status, duration, IP), with `next` and `token`
//! redacted out of query strings.
//!
//! Filter console activity by target:
//!
//! ```text
//! RUST_LOG=warn,rustango::tenancy::operator_console::action=info
//! ```
//!
//! ## Routes
//!
//! * `GET  /login`               — form HTML
//! * `POST /login`               — verify credentials, set cookie, redirect
//! * `POST /logout`              — clear cookie
//! * `GET  /`                    — welcome page (rustango image + intro)
//! * `GET  /operators`           — list of operators (read-only)
//! * `GET  /orgs`                — list of orgs (read-only)
//! * `GET  /orgs/{slug}/edit`    — edit form (not on a [`OperatorConsole::read_only`] console)
//! * `POST /orgs/{slug}/edit`    — submit edit (not on a [`OperatorConsole::read_only`] console)
//! * `GET  /__static__/rustango.png` — embedded asset
//!
//! Creating tenants and operators still runs through the `Cli` verbs:
//! they do work (CREATE SCHEMA, migrations, password hashing) that does
//! not fit one HTTP form. The edit routes cover the knobs an operator
//! changes live: display name, host pattern, port, path prefix, active
//! flag, and `database_url` for database-mode tenants. Only
//! `database_url` rebuilds a pool — see `org_edit_submit`.
//!
//! ## Wiring
//!
//! ```ignore
//! let console = crate::tenancy::operator_console::OperatorConsole::new(
//!     pools.clone(),
//!     SessionSecret::from_env_or_random(),
//! )
//! .router();
//! let app = axum::Router::new().merge(console);
//! ```

/// Tenant creation from the console, and its progress view.
/// Mounted only with [`OperatorConsole::provisioner`].
mod audit;
mod db_servers;
mod decommission;
pub(in crate::tenancy) mod flash;
mod hosts;
mod migrate;
mod mount;
mod operators;
mod provisioning;
#[cfg(feature = "admin-sso")]
mod sso_shared;
#[cfg(feature = "totp")]
mod totp;

use super::routes::RouteConfig;
use crate::admin::shown;
use crate::api::pagination::PageMark;
use crate::auth::login_throttle::{ClientIp, LoginDoor, LoginRefused, LoginScope};
use crate::auth::{passwords, signed_cookie};
use crate::core::tenant::Org;
use crate::core::Column as _;
use crate::core::{Assignment, ModelSchema, SqlValue, WhereExpr};
use crate::error::body;
use crate::forms::csrf;
use crate::http::api_errors::ApiError;
use crate::http::{cookies, local_path, Form};
use crate::middleware::access_log::AccessLogLayer;
use crate::orm::signals::auth::meta_of;
use crate::server::{welcome, DocsLink};
use crate::tenancy::org_edit::DATABASE_URL_FIELD;
use crate::tenancy::provision::TenantProvisioner;
use crate::tenancy::server::LinkApex;
use crate::tenancy::{registry_audit, server, TenantPoolInvalidator};
use crate::{sql, styles};
use chrono::Utc;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::{env, fmt, io};
// `ConsoleState.registry` is `crate::sql::Pool`, the backend-erasing enum,
// so every query here works on any backend.
use crate::sql::{ExecError, FetcherPool, Pool, PoolTx, UnsavedRow};
use crate::storage::BoxedStorage;
use axum::body::Body;
use axum::extract::{Multipart, Query, State};
use axum::http::{header, Extensions, HeaderMap, HeaderValue, Method, Response, StatusCode, Uri};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Redirect};
use axum::routing::{get, post};
use axum::{Extension, Router};
use serde::Deserialize;
use std::sync::Arc;
use tera::{Context, Tera};

// `session` (HMAC-signed cookies, SessionSecret) lives one level up at
// `tenancy::session` so other callers can reach it too.
pub use super::session::{self, SessionPayload, SessionSecret, SessionSecretError};
use super::session::{COOKIE_NAME, SESSION_IDLE_SECS};

use super::branding::{self, BrandAssetKind};
#[allow(unused_imports)] // referenced only by rustdoc links
use super::pools::TenantPools;
use super::{auth, password, TenancyError, TenantDatabase};

const RUSTANGO_PNG: &[u8] = include_bytes!("../static/rustango.png");

/// Tracing target for operator actions.
///
/// It has its own target so a deployment can route or silence console
/// activity on its own:
/// `RUST_LOG=rustango::tenancy::operator_console::action=info`.
/// Request logs come from [`crate::middleware::access_log`] under a separate
/// `rustango::access_log` target.
pub const ACTION_TARGET: &str = "rustango::tenancy::operator_console::action";

#[derive(Clone)]
struct ConsoleState {
    /// Backend-erasing registry pool, so one code path serves
    /// PG / MySQL / SQLite.
    registry: Pool,
    /// Pool cache. When `Some`, the `/orgs/{slug}/edit` routes are
    /// mounted: rotating `database_url` must drop that org's cached
    /// `TenantPool` so the next request rebuilds against the new URL.
    /// With `None` ([`OperatorConsole::read_only`]) the console is read-only.
    pools: Option<Arc<dyn TenantPoolInvalidator>>,
    /// When `Some`, the console can **create** tenants — see
    /// [`provisioning`]. Kept apart from `pools` because creating a
    /// tenant takes a database URL and connects to it, so a deployment
    /// opts in through [`OperatorConsole::provisioner`] instead of getting
    /// it along with the edit routes.
    provisioner: Option<Arc<dyn TenantProvisioner>>,
    session_secret: Arc<SessionSecret>,
    tera: Arc<Tera>,
    /// Storage for per-tenant brand assets (logo, favicon). Defaults to
    /// `LocalStorage` under `./var/brand`; set `RUSTANGO_BRAND_STORAGE_DIR`
    /// to change it.
    brand_storage: BoxedStorage,
    /// The console's own brand, read from env at boot and put into every
    /// render context so a deployment can rebrand without editing
    /// templates.
    op_brand: Arc<OpBrand>,
    /// Tenant-side session secret. When `Some`, the console exposes
    /// `POST /orgs/{slug}/impersonate`, which mints a tenant-bound
    /// `TenantSessionPayload` with `imp = Some(operator_id)` so an
    /// operator can open the tenant admin without a tenant password.
    /// `Server::Builder::serve` wires it; other mount points use the
    /// `_with_impersonation` constructors.
    tenant_session_secret: Option<Arc<SessionSecret>>,
    /// URL on the tenant admin where impersonation lands the browser to
    /// redeem a signed handoff token. Mirrors
    /// [`super::routes::RouteConfig::impersonation_handoff_url`].
    /// Default `/_impersonation_handoff`.
    tenant_handoff_url: String,
    /// The tenant admin's login path, for the SSO callback URLs shown on
    /// the shared providers page. Default `/login`.
    #[cfg_attr(not(feature = "admin-sso"), allow(dead_code))]
    tenant_login_url: String,
    /// Longest a console session lasts from sign-in, in seconds:
    /// `RouteConfig::operator_session_ttl`, at most `SESSION_TTL_SECS`.
    session_lifetime: i64,
    /// Operator second-factor settings, read from env at boot.
    #[cfg(feature = "totp")]
    totp: Arc<totp::Gate>,
}

/// The bundled logo, served by the console itself.
const DEFAULT_LOGO_URL: &str = "/__static__/rustango.png";

/// One config source's logo choice: `logo_url` beats `logo_path`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum LogoSource {
    Url(String),
    Path(PathBuf),
}

impl LogoSource {
    /// Empty values count as unset.
    fn pick(url: Option<&str>, path: Option<&std::path::Path>) -> Option<Self> {
        let url = url
            .filter(|u| !u.is_empty())
            .map(|u| Self::Url(u.to_owned()));
        url.or_else(|| {
            path.filter(|p| !p.as_os_str().is_empty())
                .map(|p| Self::Path(p.to_owned()))
        })
    }
}

/// The console logo as rendered.
#[derive(Debug, Clone)]
enum OpLogo {
    Builtin,
    Url(String),
    File(Arc<LocalLogo>),
}

impl OpLogo {
    /// Reads a `logo_path` file now; a bad one warns and keeps the bundled logo.
    fn load(source: Option<LogoSource>) -> Self {
        match source {
            None => Self::Builtin,
            Some(LogoSource::Url(u)) => Self::Url(u),
            Some(LogoSource::Path(p)) => match LocalLogo::read(&p) {
                Ok(logo) => Self::File(Arc::new(logo)),
                Err(e) => {
                    tracing::warn!(
                        target: "rustango::tenancy::operator_console",
                        path = %p.display(),
                        error = %e,
                        "brand logo_path not used; the console shows the bundled logo"
                    );
                    Self::Builtin
                }
            },
        }
    }
}

/// A `logo_path` image, read once at boot with the tenant upload checks.
#[derive(Debug)]
struct LocalLogo {
    bytes: axum::body::Bytes,
    content_type: &'static str,
    /// Console route, `/__static__/brand-logo.<ext>`.
    route: String,
    /// Content hash: the `?v=` cache buster and the ETag.
    version: String,
}

impl LocalLogo {
    fn read(path: &std::path::Path) -> Result<Self, branding::BrandError> {
        use sha2::Digest as _;
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let content_type = branding::content_type_for(name)
            .ok_or_else(|| branding::BrandError::UnsupportedContentType(name.to_owned()))?;
        use std::io::Read as _;
        let io = |e: io::Error| crate::storage::StorageError::Io(e.to_string());
        // A FIFO or device would block boot or never end.
        let meta = std::fs::metadata(path).map_err(io)?;
        if !meta.is_file() {
            return Err(io(io::Error::other("not a regular file")).into());
        }
        branding::check_brand_size(usize::try_from(meta.len()).unwrap_or(usize::MAX))?;
        // Bounded: the file may grow after the size check.
        let cap = branding::max_brand_bytes() as u64 + 1;
        let mut bytes = Vec::new();
        std::fs::File::open(path)
            .map_err(io)?
            .take(cap)
            .read_to_end(&mut bytes)
            .map_err(io)?;
        branding::check_brand_size(bytes.len())?;
        let digest = sha2::Sha256::digest(&bytes);
        let version = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        Ok(Self {
            bytes: bytes.into(),
            content_type,
            route: format!("/__static__/brand-logo.{}", ext.to_ascii_lowercase()),
            version,
        })
    }

    /// The `<img src>`: the route plus the content hash, so a new file
    /// busts the year-long cache.
    fn src(&self) -> String {
        format!("{}?v={}", self.route, self.version)
    }

    fn response(&self, headers: &HeaderMap) -> Response<Body> {
        let etag = format!("\"{}\"", self.version);
        let fresh = headers
            .get(header::IF_NONE_MATCH)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|inm| crate::middleware::etag::if_none_match(inm, &etag));
        let builder = Response::builder()
            .header(header::CACHE_CONTROL, "public, max-age=31536000, immutable")
            .header(header::ETAG, etag);
        if fresh {
            return builder
                .status(StatusCode::NOT_MODIFIED)
                .body(Body::empty())
                .expect("response builds");
        }
        builder
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, self.content_type)
            .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
            .body(Body::from(self.bytes.clone()))
            .expect("response builds")
    }
}

/// Operator console branding, resolved once at boot. Per-tenant
/// branding lives on `Org` instead.
///
/// Highest priority first:
/// 1. `RUSTANGO_OPERATOR_*` env vars
/// 2. `[brand]` in `config/<env>_settings.toml`
/// 3. Hardcoded defaults
///
/// The logo comes from the highest source that sets one; within it
/// `logo_url` beats `logo_path`.
#[derive(Debug, Clone)]
struct OpBrand {
    name: String,
    tagline: Option<String>,
    logo: OpLogo,
    primary_color: Option<String>,
    theme_mode: String,
    docs_link: DocsLink,
}

impl OpBrand {
    /// Hardcoded fallback values applied first.
    fn defaults() -> Self {
        Self {
            name: "Rustango".to_owned(),
            tagline: None,
            logo: OpLogo::Builtin,
            primary_color: None,
            theme_mode: "auto".to_owned(),
            docs_link: DocsLink::default(),
        }
    }

    /// Resolve console branding: defaults, then `Settings.brand` from
    /// TOML, then env vars, so an env override needs no config push.
    /// A missing config file is skipped without error.
    fn from_env() -> Self {
        let mut out = Self::defaults();
        #[allow(unused_mut)]
        let mut toml_logo = None;
        #[cfg(feature = "config")]
        match crate::config::in_use() {
            Ok(s) => {
                Self::apply_brand_settings(&mut out, &s.brand);
                toml_logo =
                    LogoSource::pick(s.brand.logo_url.as_deref(), s.brand.logo_path.as_deref());
            }
            Err(e) if e.is_missing_config() => {}
            // A broken config should say so, not silently drop the brand.
            Err(e) => warn_config_error(&e),
        }
        Self::apply_env_overrides(&mut out);
        let env = |k: &str| env::var(k).ok();
        let env_logo = LogoSource::pick(
            env("RUSTANGO_OPERATOR_LOGO_URL").as_deref(),
            env("RUSTANGO_OPERATOR_LOGO_PATH")
                .map(PathBuf::from)
                .as_deref(),
        );
        out.logo = OpLogo::load(env_logo.or(toml_logo));
        out
    }

    #[cfg(feature = "config")]
    fn apply_brand_settings(out: &mut Self, b: &crate::config::BrandSettings) {
        if let Some(n) = b.name.as_deref().filter(|s| !s.is_empty()) {
            out.name = n.to_owned();
        }
        if let Some(t) = b.tagline.as_deref().filter(|s| !s.is_empty()) {
            out.tagline = Some(t.to_owned());
        }
        if let Some(hex) = b
            .primary_color
            .as_deref()
            .and_then(branding::validate_hex_color)
        {
            out.primary_color = Some(hex);
        }
        if let Some(mode) = b
            .theme_mode
            .as_deref()
            .and_then(branding::validate_theme_mode)
        {
            out.theme_mode = mode.to_owned();
        }
    }

    fn apply_env_overrides(out: &mut Self) {
        if let Ok(v) = env::var("RUSTANGO_OPERATOR_BRAND_NAME") {
            if !v.is_empty() {
                out.name = v;
            }
        }
        if let Ok(v) = env::var("RUSTANGO_OPERATOR_TAGLINE") {
            if !v.is_empty() {
                out.tagline = Some(v);
            }
        }
        if let Some(hex) = env::var("RUSTANGO_OPERATOR_PRIMARY_COLOR")
            .ok()
            .as_deref()
            .and_then(branding::validate_hex_color)
        {
            out.primary_color = Some(hex);
        }
        if let Some(mode) = env::var("RUSTANGO_OPERATOR_THEME_MODE")
            .ok()
            .as_deref()
            .and_then(branding::validate_theme_mode)
        {
            out.theme_mode = mode.to_owned();
        }
    }
}

/// The signed-in operator's id; an unsaved row is a `500`, never operator `0`.
fn operator_id(op: &auth::Operator) -> Result<i64, Response<Body>> {
    op.id.require().map_err(unsaved_response)
}

/// A `500` for a row read before it was saved.
fn unsaved_response(e: UnsavedRow) -> Response<Body> {
    server_error("row was never saved", &e)
}

/// A logged `500` whose body withholds the cause.
fn server_error(context: &str, e: &dyn fmt::Display) -> Response<Body> {
    let body = body::server_error_body(context, e);
    (StatusCode::INTERNAL_SERVER_ERROR, body).into_response()
}

/// A failed registry call: a `503` when it is busy or away, else a logged `500`.
fn registry_fault<E>(context: &str, e: &E) -> Response<Body>
where
    E: crate::sql::RetryError + fmt::Display,
{
    ApiError::page_fault(context, e)
}

/// `e`'s own text when the operator can act on it, else `what` with the cause
/// logged and withheld.
fn explained(context: &str, slug: &str, what: &str, e: &TenancyError) -> String {
    e.user_facing()
        .unwrap_or_else(|| withheld(context, slug, what, e))
}

/// Operator text for a failure whose cause is logged, not shown.
/// The log line names the org, so the operator can find it.
fn withheld(context: &str, slug: &str, what: &str, e: &dyn fmt::Display) -> String {
    withheld_in(
        &tracing::error_span!(target: "rustango::tenancy::operator_console", "operator_console", org = %slug),
        context,
        what,
        e,
    )
}

/// [`withheld`] logged under `span`, for a failure that is not about one org.
pub(crate) fn withheld_in(
    span: &tracing::Span,
    context: &str,
    what: &str,
    e: &dyn fmt::Display,
) -> String {
    let body = span.in_scope(|| body::server_error_body(context, e));
    format!("{what} ({body})")
}

/// The operator console, configured: build with [`OperatorConsole::new`],
/// mount [`OperatorConsole::router`] at the apex host, at the root or
/// nested under a path prefix.
///
/// ```ignore
/// let console = OperatorConsole::new(pools.clone(), SessionSecret::from_env_or_random())
///     .provisioner(provisioner)
///     .impersonation(tenant_session_secret, "/_impersonation_handoff")
///     .router();
/// ```
///
/// ## Authorization
///
/// Any operator who can reach the console can use every route it mounts.
/// There is no per-operator permission model; what the console is built
/// with *is* the authorization: [`Self::read_only`] mounts no edit routes,
/// the default edits org config, and [`Self::provisioner`] also creates
/// tenants.
#[must_use]
pub struct OperatorConsole {
    registry: Pool,
    pools: Arc<dyn TenantPoolInvalidator>,
    edit: bool,
    provisioner: Option<Arc<dyn TenantProvisioner>>,
    secret: SessionSecret,
    brand_storage: BoxedStorage,
    tenant_session_secret: Option<SessionSecret>,
    routes: RouteConfig,
}

impl OperatorConsole {
    /// A console on `pools`' registry, signing operator sessions with
    /// `secret`. It edits org config (display name, host pattern, port,
    /// path prefix, active flag, `database_url`); `pools` evicts a cached
    /// pool when `database_url` changes, so a fixed URL needs no redeploy.
    pub fn new<DB: crate::tenancy::TenantDb>(
        pools: Arc<TenantPools<DB>>,
        secret: SessionSecret,
    ) -> Self {
        Self {
            registry: pools.registry_pool(),
            pools,
            edit: true,
            provisioner: None,
            secret,
            brand_storage: branding::default_brand_storage(),
            tenant_session_secret: None,
            routes: RouteConfig::default(),
        }
    }

    /// Mount no route that changes an org: lists, audit log and the
    /// operator's own account only. Impersonation needs the edit routes,
    /// so it is off too.
    pub fn read_only(mut self) -> Self {
        self.edit = false;
        self
    }

    /// Also mount the routes that **create** tenants: `GET`/`POST
    /// /orgs/new`, `POST /orgs/test-connection` and the provisioning run
    /// view with its SSE stream. Opt-in, because creating a tenant takes a
    /// database URL from a form and connects to it. Build `provisioner`
    /// with [`crate::tenancy::provision::Provisioner::new`].
    pub fn provisioner(mut self, provisioner: Arc<dyn TenantProvisioner>) -> Self {
        self.provisioner = Some(provisioner);
        self
    }

    /// Let an operator enter a tenant admin as its superuser.
    /// `tenant_session_secret` must be the one the tenant admin uses, or the
    /// handoff token will not verify. The console mints a signed token and
    /// redirects to `<sub>.<apex><handoff_url>?token=<...>`, where the tenant
    /// admin redeems it; no cookie is set on the console's origin.
    pub fn impersonation(
        mut self,
        tenant_session_secret: SessionSecret,
        handoff_url: impl Into<String>,
    ) -> Self {
        self.tenant_session_secret = Some(tenant_session_secret);
        self.routes.impersonation_handoff_url = handoff_url.into();
        self
    }

    /// Store brand uploads in `storage` instead of
    /// [`branding::default_brand_storage`]: `S3Storage` (AWS, R2, B2,
    /// MinIO), a `LocalStorage` behind a CDN, or your own `Storage`. When it
    /// returns a URL from `Storage::url`, `<img src>` points straight at it;
    /// otherwise `/__brand__/{slug}/{filename}` serves the file.
    pub fn brand_storage(mut self, storage: BoxedStorage) -> Self {
        self.brand_storage = storage;
        self
    }

    /// Where the sidebar's "Docs" link goes; the default is the rustango
    /// docs of this version. `server::Builder` takes it from
    /// [`RouteConfig::docs_link`](super::routes::RouteConfig::docs_link).
    pub fn docs_link(mut self, link: DocsLink) -> Self {
        self.routes.docs_link = link;
        self
    }

    /// The tenant login URL, operator session lifetime and docs link of `routes`.
    pub(crate) fn routes(mut self, routes: &RouteConfig) -> Self {
        self.routes.docs_link = routes.docs_link.clone();
        self.routes.login_url = routes.login_url.clone();
        self.routes.operator_session_ttl = routes.operator_session_ttl;
        self
    }

    /// The console's router, with its own access log.
    pub fn router(self) -> Router {
        use crate::middleware::access_log::AccessLogRouterExt as _;
        self.router_unlogged().access_log(access_log_layer())
    }

    /// [`Self::router`] without its access log, for `server::Builder` when
    /// it mounts observability itself; one line per request.
    pub(crate) fn router_unlogged(self) -> Router {
        router_unlogged(
            self.registry,
            self.edit.then_some(self.pools),
            self.provisioner,
            self.secret,
            self.brand_storage,
            self.tenant_session_secret,
            self.routes,
        )
    }
}

/// The console's own access log. `next` is redacted because the login
/// bounce carries the attempted URL, `token` for the impersonation handoff.
pub(crate) fn access_log_layer() -> AccessLogLayer {
    AccessLogLayer::new()
        .redact_additional("next")
        .redact_additional("token")
}

/// The operator console's templates, by name.
pub(crate) const OPERATOR_TEMPLATES: &[(&str, &str)] = &[
    styles::THEME_HEAD,
    styles::THEME_TOKENS,
    // The sign-in layout and icons the admin uses.
    (
        "_auth_base.html",
        include_str!("../../admin/templates/_auth_base.html"),
    ),
    (
        "_icons.html",
        include_str!("../../admin/templates/_icons.html"),
    ),
    // One entry's changes, as the admin shows them.
    (
        "_audit_changes.html",
        include_str!("../../admin/templates/_audit_changes.html"),
    ),
    (
        "_op_styles.html",
        include_str!("../templates/_op_styles.html"),
    ),
    (
        "_op_pager.html",
        include_str!("../templates/_op_pager.html"),
    ),
    (
        "_theme_toggle.html",
        include_str!("../../admin/templates/_theme_toggle.html"),
    ),
    (
        "_password_field.html",
        include_str!("../../admin/templates/_password_field.html"),
    ),
    (
        "_login_error.html",
        include_str!("../../admin/templates/_login_error.html"),
    ),
    (
        "_totp_attrs.html",
        include_str!("../../admin/templates/_totp_attrs.html"),
    ),
    (
        "_op_messages.html",
        include_str!("../templates/_op_messages.html"),
    ),
    (
        "_op_db_server_rows.html",
        include_str!("../templates/_op_db_server_rows.html"),
    ),
    (
        "op_layout.html",
        include_str!("../templates/op_layout.html"),
    ),
    ("op_login.html", include_str!("../templates/op_login.html")),
    (
        "op_welcome.html",
        include_str!("../templates/op_welcome.html"),
    ),
    (
        "op_operators.html",
        include_str!("../templates/op_operators.html"),
    ),
    ("op_orgs.html", include_str!("../templates/op_orgs.html")),
    (
        "op_orgs_edit.html",
        include_str!("../templates/op_orgs_edit.html"),
    ),
    (
        "op_org_hosts.html",
        include_str!("../templates/op_org_hosts.html"),
    ),
    (
        "op_change_password.html",
        include_str!("../templates/op_change_password.html"),
    ),
    (
        "op_sso_shared.html",
        include_str!("../templates/op_sso_shared.html"),
    ),
    (
        "op_sso_shared_edit.html",
        include_str!("../templates/op_sso_shared_edit.html"),
    ),
    (
        "_op_sso_shared_form.html",
        include_str!("../templates/_op_sso_shared_form.html"),
    ),
    (
        "op_orgs_new.html",
        include_str!("../templates/op_orgs_new.html"),
    ),
    (
        "op_provision_run.html",
        include_str!("../templates/op_provision_run.html"),
    ),
    (
        "op_provision_runs.html",
        include_str!("../templates/op_provision_runs.html"),
    ),
    ("op_audit.html", include_str!("../templates/op_audit.html")),
    (
        "op_db_servers.html",
        include_str!("../templates/op_db_servers.html"),
    ),
    (
        "op_db_server_edit.html",
        include_str!("../templates/op_db_server_edit.html"),
    ),
    (
        "op_login_totp.html",
        include_str!("../templates/op_login_totp.html"),
    ),
    ("op_totp.html", include_str!("../templates/op_totp.html")),
];

/// The operator console's bundled templates.
pub(crate) fn operator_tera() -> Tera {
    crate::templates::extensions::builtin_html_tera(OPERATOR_TEMPLATES.iter().copied())
        .expect("operator-console templates parse")
}

#[allow(clippy::too_many_arguments)]
fn router_unlogged(
    registry: Pool,
    pools: Option<Arc<dyn TenantPoolInvalidator>>,
    provisioner: Option<Arc<dyn TenantProvisioner>>,
    secret: SessionSecret,
    brand_storage: BoxedStorage,
    tenant_session_secret: Option<SessionSecret>,
    routes: RouteConfig,
) -> Router {
    let tera = operator_tera();
    let edit_enabled = pools.is_some();
    let impersonation_enabled = tenant_session_secret.is_some() && pools.is_some();
    let provisioning_enabled = provisioner.is_some();
    let state = ConsoleState {
        registry,
        pools,
        provisioner,
        session_secret: Arc::new(secret),
        tera: Arc::new(tera),
        brand_storage,
        op_brand: Arc::new(OpBrand {
            docs_link: routes.docs_link,
            ..OpBrand::from_env()
        }),
        tenant_session_secret: tenant_session_secret.map(Arc::new),
        tenant_handoff_url: routes.impersonation_handoff_url,
        tenant_login_url: routes.login_url,
        session_lifetime: session::lifetime_secs(routes.operator_session_ttl),
        #[cfg(feature = "totp")]
        totp: Arc::new(totp::Gate::from_env()),
    };

    // Public routes (login + static asset + brand asset) skip the
    // auth gate. Brand assets are public images and need to be
    // reachable from un-authenticated tenant pages.
    let public = Router::new()
        .route(at("/login"), get(login_form).post(login_submit))
        .route(at("/logout"), post(logout));
    // The code step after the password; only the pending cookie reaches it.
    #[cfg(feature = "totp")]
    let public = public.route(
        at("/login/totp"),
        get(totp::code_form).post(totp::code_submit),
    );
    // Cacheable GET-only assets stay outside the CSRF layers, so no
    // shared cache stores a `Set-Cookie` with them.
    let mut assets = Router::new()
        .route(at("/__static__/rustango.png"), get(static_rustango_png))
        .route(
            at("/__static__/icon.png"),
            get(|| async { welcome::icon_png_response() }),
        )
        // Browsers ask for it whatever the page links; the admin's icon.
        .route(
            at("/favicon.ico"),
            get(|| async { welcome::icon_png_response() }),
        )
        .route(
            at(&format!(
                "{}/{{slug}}/{{filename}}",
                branding::CONSOLE_BRAND_URL
            )),
            get(serve_brand_asset),
        );
    // The shared theme and its fonts.
    for rel in crate::styles::assets::paths() {
        assets = assets.route(
            at(&format!("/__static__/{rel}")),
            get(move || async move {
                crate::styles::assets::response(rel)
                    .unwrap_or_else(|| StatusCode::NOT_FOUND.into_response())
            }),
        );
    }
    if let OpLogo::File(logo) = &state.op_brand.logo {
        let served = logo.clone();
        assets = assets.route(
            at(&logo.route),
            get(move |h: HeaderMap| async move { served.response(&h) }),
        );
    }

    // Authenticated routes: the middleware injects an `Extension<auth::Operator>`.
    let mut private = Router::new()
        .route(at("/"), get(welcome))
        .route(at("/operators"), get(operators::operators_list))
        .route(at("/orgs"), get(orgs_list))
        // Read-only, so it is not behind the edit gate: a read-only
        // console is exactly where "what happened?" still needs
        // answering, and every operator can already see everything the
        // log describes.
        .route(at("/audit"), get(audit::audit_list))
        .route(
            at("/change-password"),
            get(change_password_form).post(change_password_submit),
        );
    #[cfg(feature = "totp")]
    {
        private = private
            .route(
                at("/account/totp"),
                get(totp::account_form).post(totp::account_confirm),
            )
            .route(
                at("/account/totp/disable"),
                get(post_only_redirect).post(totp::account_disable),
            );
    }
    // Registry-wide shared SSO providers (admin-sso): every operator sees
    // the list; changing it needs an editable console.
    #[cfg(feature = "admin-sso")]
    {
        private = private.route(at("/sso-shared"), get(sso_shared::list));
        if edit_enabled {
            private = private
                .route(at("/sso-shared"), post(sso_shared::create))
                .route(
                    at("/sso-shared/{id}/edit"),
                    get(sso_shared::edit_form).post(sso_shared::edit_submit),
                )
                .route(at("/sso-shared/{id}/delete"), post(sso_shared::delete))
                .route(
                    at("/sso-shared/{id}/email-link"),
                    post(sso_shared::set_email_link),
                );
        }
    }
    #[cfg(feature = "totp")]
    if edit_enabled {
        private = private.route(
            at("/operators/{id}/reset-totp"),
            get(post_only_redirect).post(operators::operator_reset_totp),
        );
    }
    if edit_enabled {
        private = private
            // Who can sign in to this console. `edit_enabled` is really
            // the switch between a read-only console and one that can
            // change things, and creating an operator is a change.
            .route(at("/operators"), post(operators::operator_create))
            // Open every tenant pool up front, e.g. after a deploy or a
            // credential rotation. Gated on pools, not the provisioner:
            // warming needs no migrations directory.
            .route(
                at("/orgs/prewarm"),
                get(post_only_redirect).post(prewarm_pools),
            )
            .route(
                at("/operators/{id}/active"),
                get(post_only_redirect).post(operators::operator_set_active),
            )
            .route(
                at("/operators/{id}/reset-password"),
                get(post_only_redirect).post(operators::operator_reset_password),
            )
            .route(
                at("/orgs/{slug}/edit"),
                get(org_edit_form).post(org_edit_submit),
            )
            // POST takes the multipart upload; GET bounces back to the
            // edit form so a manual URL hit does not 405.
            .route(at("/orgs/{slug}/edit/branding"), branding_route())
            // Taking a tenant out of service. Behind the edit gate:
            // `purge` is the most destructive thing this console can
            // do, and a read-only console must not offer it.
            .route(
                at("/orgs/{slug}/deactivate"),
                get(post_only_redirect).post(decommission::deactivate),
            )
            .route(
                at("/orgs/{slug}/purge"),
                get(post_only_redirect).post(decommission::purge),
            )
            // Probing an existing tenant, as opposed to the create
            // form's probe of a URL being typed.
            .route(
                at("/orgs/{slug}/test-connection"),
                post(provisioning::test_tenant_connection),
            )
            // Extra hostnames a tenant answers on. Binding a hostname
            // changes which tenant serves that traffic, so it sits
            // behind the edit gate too. Three routes, not one submit,
            // because each acts on a single row.
            .route(at("/orgs/{slug}/hosts"), get(hosts::org_hosts_view))
            .route(
                at("/orgs/{slug}/hosts/add"),
                get(post_only_redirect).post(hosts::org_hosts_add),
            )
            .route(
                at("/orgs/{slug}/hosts/remove"),
                get(post_only_redirect).post(hosts::org_hosts_remove),
            )
            .route(
                at("/orgs/{slug}/hosts/toggle"),
                get(post_only_redirect).post(hosts::org_hosts_toggle),
            );
    }
    if provisioning_enabled {
        // Creating a tenant, and watching it happen. Mounted only when
        // the deployment supplied a provisioner, because this takes a
        // database URL and connects to it.
        private = private
            .route(
                at("/orgs/new"),
                get(provisioning::org_new_form).post(provisioning::org_new_submit),
            )
            .route(
                at("/orgs/test-connection"),
                post(provisioning::test_connection),
            )
            // Servers tenant databases are made on: same capability.
            .route(
                at("/db-servers"),
                get(db_servers::list).post(db_servers::create),
            )
            .route(
                at("/db-servers/{name}/edit"),
                get(db_servers::edit_form).post(db_servers::edit_submit),
            )
            .route(at("/db-servers/{name}/delete"), post(db_servers::delete))
            .route(at("/db-servers/{name}/test"), post(db_servers::test))
            // Migrations ride with provisioning: both need the
            // provisioner's migrations directory and its registry URL.
            .route(
                at("/orgs/migrate"),
                get(post_only_redirect).post(migrate::migrate_all),
            )
            .route(
                at("/orgs/{slug}/migrate"),
                get(post_only_redirect).post(migrate::migrate_one),
            )
            .route(
                at("/orgs/{slug}/setup"),
                get(post_only_redirect).post(provisioning::rerun_setup),
            )
            // The index has to come before the `{run_id}` route it
            // shares a prefix with, and be a distinct path: a run id is
            // numeric, so `/orgs/provision` cannot be confused for one.
            .route(
                at("/orgs/provision"),
                get(provisioning::provision_runs_index),
            )
            .route(
                at("/orgs/provision/{run_id}"),
                get(provisioning::provision_run_view),
            )
            .route(
                at("/orgs/provision/{run_id}/stream"),
                get(provisioning::provision_run_stream),
            )
            .route(
                at("/orgs/provision/{run_id}/resume"),
                get(post_only_redirect).post(provisioning::provision_resume),
            );
    }
    if impersonation_enabled {
        // Operator-as-superuser tenant admin login: mint a handoff
        // token and redirect to the tenant admin. Every mint writes an
        // audit row, so a session traces back to an operator id.
        // GET bounces back, as with branding above.
        private = private.route(
            at("/orgs/{slug}/impersonate"),
            get(post_only_redirect).post(org_impersonate),
        );
    }
    let private = private.route_layer(middleware::from_fn_with_state(
        state.clone(),
        require_session,
    ));

    // CSRF on every console POST, login included: a tenant
    // subdomain is same-site with the apex, so `SameSite=Lax` does not
    // stop it. The layer checks token and Origin first; inside it,
    // `csrf_context` mints the token `render` puts in each form and sets
    // its cookie, so the layer sees it set and adds no second one.
    // Origin is the check that stops a tenant host: it can plant the
    // cookie, and so knows the token.
    let console = public
        .merge(private)
        .route_layer(middleware::from_fn(
            crate::admin::csrf_context::csrf_context,
        ))
        .route_layer(csrf::layer())
        .route_layer(middleware::from_fn_with_state(state.clone(), flash::layer))
        // Console pages show tenants, operators and tokens: never stored.
        .route_layer(middleware::map_response(
            |mut resp: Response<Body>| async move {
                crate::http::vary::mark_no_store(resp.headers_mut());
                resp
            },
        ))
        .merge(assets)
        .with_state(state)
        .layer(middleware::from_fn(mount::layer));
    crate::http::error_pages::own_pages(console)
}

/// First path segments the console serves. Every console route is
/// registered through [`at`], and a tenant prefix is checked against the
/// same list, since the console wins that segment on the apex.
pub(crate) const CONSOLE_SEGMENTS: &[&str] = &[
    "",
    "login",
    "logout",
    "__static__",
    "__brand__",
    "favicon.ico",
    "operators",
    "orgs",
    "audit",
    "change-password",
    "account",
    "sso-shared",
    "db-servers",
];

/// The console route at `path`, whose first segment must be in [`CONSOLE_SEGMENTS`].
fn at(path: &str) -> &str {
    let first = path.trim_start_matches('/').split('/').next().unwrap_or("");
    assert!(
        CONSOLE_SEGMENTS.contains(&first),
        "console route `{path}`: add `{first}` to CONSOLE_SEGMENTS"
    );
    path
}

/// Rows per page, for every list the console renders. One number for
/// all of them, so a deployment with three tenants and one with
/// thousands behave the same way.
pub(super) const PAGE_SIZE: usize = 50;

/// One page of a console list.
///
/// A thin adapter over [`crate::api::pagination::Paginator`]: it counts the
/// rows, asks the paginator for the page, and flattens the result into
/// template context.
///
/// Use it instead of doing the arithmetic per view. A huge `?page=`
/// overflows a naive `(page - 1) * size`; `Paginator::get_page` clamps
/// instead.
pub(super) struct Paged {
    pub(super) offset: i64,
    pub(super) limit: i64,
    number: usize,
    total: usize,
    num_pages: usize,
    has_previous: bool,
    has_next: bool,
    marks: Vec<Value>,
}

impl Paged {
    /// From a total the caller already knows — a filtered count, say.
    pub(super) fn from_total(total: i64, requested: Option<i64>) -> Self {
        let total = usize::try_from(total).unwrap_or(0);
        let paginator = crate::api::pagination::Paginator::new(total, PAGE_SIZE);
        // `get_page` clamps rather than erroring: a page number out of
        // range is a stale link, not something to show a 500 for.
        let page = paginator.get_page(requested.unwrap_or(1));
        let marks = paginator
            .get_elided_page_range(page.number, 3, 2)
            .into_iter()
            .map(|mark| match mark {
                PageMark::Number(n) => json!({"number": n}),
                PageMark::Ellipsis => json!({"ellipsis": true}),
            })
            .collect();
        Self {
            offset: i64::try_from(page.offset()).unwrap_or(i64::MAX),
            limit: i64::try_from(page.limit()).unwrap_or(i64::MAX),
            number: page.number,
            total,
            num_pages: paginator.num_pages(),
            has_previous: page.has_previous(),
            has_next: page.has_next(),
            marks,
        }
    }

    /// Counting the model's rows first, for the lists with no filter.
    pub(super) async fn of_model(
        pool: &Pool,
        model: &'static ModelSchema,
        requested: Option<i64>,
    ) -> Result<Self, ExecError> {
        let total = count_where(pool, model, WhereExpr::default()).await?;
        Ok(Self::from_total(total, requested))
    }

    /// What `_op_pager.html` needs.
    ///
    /// Key names match `template_views::ListView`'s so one partial
    /// renders both. `base` is the path the links point at; `suffix`
    /// carries active filters so paging does not drop them.
    pub(super) fn inject(&self, ctx: &mut Context, base: &str, suffix: &str) {
        ctx.insert("page", &self.number);
        ctx.insert("total_pages", &self.num_pages);
        ctx.insert("total", &self.total);
        ctx.insert("has_prev", &self.has_previous);
        ctx.insert("has_next", &self.has_next);
        ctx.insert("page_marks", &self.marks);
        ctx.insert("pager_base", base);
        ctx.insert("query_suffix", suffix);
    }
}

/// Which nav entry to highlight for a path.
///
/// Only the generic-view path needs this; the hand-written handlers
/// set `section` themselves.
#[cfg(feature = "template_views")]
fn nav_section(path: &str) -> &'static str {
    match path.split('/').nth(1).unwrap_or("") {
        "orgs" => "orgs",
        "operators" => "operators",
        "audit" => "audit",
        "sso-shared" => "sso",
        "change-password" => "change_password",
        _ => "home",
    }
}

/// `SELECT COUNT(*)` over one model, optionally filtered.
///
/// Separate from [`Paged`] because a list view sometimes needs a count
/// that is *not* its page count — the operator list pages its rows but
/// still has to know how many operators are active in total, which a
/// page of rows cannot tell it.
pub(super) async fn count_where(
    pool: &Pool,
    model: &'static ModelSchema,
    where_clause: WhereExpr,
) -> Result<i64, ExecError> {
    let count = crate::core::CountQuery::new(model, where_clause);
    sql::count_rows_pool(&count, pool).await
}

/// The `?page=` parameter, for the list views that take nothing else.
#[derive(Deserialize)]
pub(super) struct PageQuery {
    #[serde(default)]
    pub(super) page: Option<i64>,
}

/// A page plus the outcome of whatever redirected here.
#[derive(Deserialize)]
pub(super) struct ListQuery {
    #[serde(default)]
    pub(super) page: Option<i64>,
    #[serde(default)]
    pub(super) error: Option<String>,
    #[serde(default)]
    pub(super) notice: Option<String>,
}

/// Render a template, or return a 500 that names it.
///
/// Prefer this to `.unwrap_or_default()`, which turns a template error
/// into a blank `200` with no clue what went wrong.
fn render(state: &ConsoleState, template: &str, ctx: &Context) -> Response<Body> {
    // Every console form posts this back; `csrf::layer()` checks it.
    let mut ctx = ctx.clone();
    ctx.insert(
        "csp_nonce",
        &crate::middleware::csp_nonce::current().unwrap_or_default(),
    );
    // The `/db-servers` routes mount with the provisioner.
    ctx.insert("nav_db_servers", &state.provisioner.is_some());
    // The shared theme, served under the console's own static path.
    let static_url = mount::MountPrefix::current().url("/__static__");
    for (k, v) in crate::styles::linked_vars(&static_url) {
        ctx.insert(k, &v);
    }
    ctx.insert("static_url", &static_url);
    if !ctx.contains_key("login_facts") {
        ctx.insert("login_facts", &Vec::<Value>::new());
    }
    // `csrf_token` is for scripts that send `X-CSRF-Token`.
    if let Some(token) = crate::admin::session::current_csrf_token() {
        ctx.insert("csrf_input", &csrf::csrf_input_html(&token));
        ctx.insert("csrf_token", &token);
    }
    match state.tera.render(template, &ctx) {
        Ok(html) => Html(html).into_response(),
        Err(e) => {
            let mut detail = e.to_string();
            let mut source = std::error::Error::source(&e);
            while let Some(s) = source {
                detail.push_str(": ");
                detail.push_str(&s.to_string());
                source = s.source();
            }
            server_error(
                "operator_console::render",
                &format!("could not render {template}: {detail}"),
            )
        }
    }
}

/// Put the console branding keys into a render context. Doing it in
/// one place keeps `op_layout.html` and `op_login.html` in sync.
fn inject_op_brand(ctx: &mut Context, brand: &OpBrand) {
    // Show the "Shared SSO" nav entry only when the admin-sso feature is
    // compiled in (its routes exist only then).
    ctx.insert("sso_console", &cfg!(feature = "admin-sso"));
    ctx.insert("totp_console", &cfg!(feature = "totp"));
    // Templates prefix every console link with it.
    let prefix = mount::MountPrefix::current();
    ctx.insert("console_prefix", prefix.as_str());
    ctx.insert("console_home", &prefix.url("/"));
    ctx.insert("brand_name", &brand.name);
    ctx.insert("brand_tagline", &brand.tagline);
    // A configured logo URL is the deployment's own; only ours moves.
    let logo_url = match &brand.logo {
        OpLogo::Builtin => prefix.url(DEFAULT_LOGO_URL),
        OpLogo::File(logo) => prefix.url(&logo.src()),
        OpLogo::Url(u) => u.clone(),
    };
    ctx.insert("brand_logo_url", &logo_url);
    ctx.insert("theme_mode", &brand.theme_mode);
    // Only `op_layout.html`, the signed-in shell, shows it.
    ctx.insert("docs_url", &brand.docs_link.url());
    ctx.insert(
        "brand_css",
        &branding::build_op_brand_css(brand.primary_color.as_deref()),
    );
}

// ----------------------------- session middleware

async fn require_session(
    State(state): State<ConsoleState>,
    headers: HeaderMap,
    uri: Uri,
    mut req: axum::http::Request<Body>,
    next: Next,
) -> Response<Body> {
    // A 303 back from login turns the original POST into a GET, which
    // then 405s on POST-only routes. Trim `next` down to the parent GET
    // URL first. Unsaved form data is lost either way, but the operator
    // does not land on a 405 page.
    let method = req.method().clone();
    let raw_next = uri.path_and_query().map(|p| p.as_str()).unwrap_or("/");
    let safe_next = sanitize_next_for_method(&method, raw_next);
    match active_session(&state, &headers).await {
        Ok(None) => redirect_to_login(&safe_next).into_response(),
        Ok(Some((op, payload))) => {
            // Chrome for `op_layout.html`, so a generic view mounted
            // here renders with the console layout. Gated because
            // `tenancy` does not depend on `template_views`.
            #[cfg(feature = "template_views")]
            {
                let mut chrome = Context::new();
                inject_op_brand(&mut chrome, &state.op_brand);
                chrome.insert("operator_username", &op.username);
                chrome.insert("section", &nav_section(uri.path()));
                chrome.insert("edit_enabled", &state.pools.is_some());
                chrome.insert("provisioning_enabled", &state.provisioner.is_some());
                req.extensions_mut()
                    .insert(crate::templates::views::ExtraContext(chrome));
            }
            req.extensions_mut().insert(op);
            let mut resp = next.run(req).await;
            // Activity slides the idle deadline, unless the handler set
            // its own cookie (a password change): the last one wins.
            if let Some(renewed) = payload
                .renewed_within(state.session_lifetime)
                .filter(|_| !signed_cookie::sets_cookie(resp.headers(), COOKIE_NAME))
            {
                resp.headers_mut().append(
                    header::SET_COOKIE,
                    session_cookie(&state.session_secret, &renewed),
                );
            }
            resp
        }
        Err(e) => registry_fault("operator_console: registry lookup", &e),
    }
}

/// GET handler for POST-only routes: a bare GET lands on the page the form
/// is on, instead of on a 405.
async fn post_only_redirect(uri: Uri) -> Redirect {
    Redirect::to(&page_of(uri.path()))
}

/// Open a pool for every active database-mode tenant.
///
/// Run it after a deploy, a registry restart or a credential rotation.
/// It moves the connect cost off the first request to each tenant, and
/// it shows an unreachable tenant before a user finds it.
async fn prewarm_pools(
    State(state): State<ConsoleState>,
    Extension(op): Extension<auth::Operator>,
) -> Response<Body> {
    let Some(pools) = state.pools.as_ref() else {
        return orgs_notice("pool management is not available on this console", true);
    };
    let report = match pools.prewarm().await {
        Ok(r) => r,
        Err(e) => {
            let msg = withheld_in(
                &tracing::error_span!(target: "rustango::tenancy::operator_console", "operator_console", operator = %op.username),
                "operator_console::prewarm",
                "Pre-warm failed",
                &e,
            );
            return orgs_notice(&msg, true);
        }
    };

    let mut detail = Map::new();
    detail.insert("action".into(), json!("pools.prewarm"));
    detail.insert("warmed".into(), json!(report.warmed));
    detail.insert("failed".into(), json!(report.failed));
    emit_registry_audit(
        &state.registry,
        "rustango_orgs",
        "*",
        &op,
        "prewarm",
        detail,
    )
    .await;

    // A failure here is per-tenant and already logged by the pool layer;
    // say how many so the operator knows to go looking.
    let mut msg = format!(
        "warmed {} of {} active database-mode tenant(s)",
        report.warmed, report.total_active
    );
    if report.failed > 0 {
        msg.push_str(&format!(" — {} failed, see the logs", report.failed));
    }
    if report.skipped_cap > 0 {
        msg.push_str(&format!(
            " — {} skipped, the pool cache is at its cap",
            report.skipped_cap
        ));
    }
    orgs_notice(&msg, report.failed > 0)
}

/// PRG back to the tenant list with a message.
fn orgs_notice(msg: &str, is_error: bool) -> Response<Body> {
    let msg = if is_error {
        flash::Flash::Error(msg)
    } else {
        flash::Flash::Notice(msg)
    };
    flash::redirect("/orgs", msg)
}

/// The page whose form posts to `path`, one that answers GET; the welcome
/// page for a path not known here.
fn page_of(path: &str) -> String {
    let path = path.split('?').next().unwrap_or(path);
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    match parts.as_slice() {
        ["orgs", "new" | "test-connection"] => "/orgs/new".to_owned(),
        ["orgs", "provision", run, ..] => format!("/orgs/provision/{run}"),
        // `/orgs/prewarm` and `/orgs/migrate`: buttons on the list.
        ["orgs"] | ["orgs", _] => "/orgs".to_owned(),
        ["orgs", slug, "hosts", ..] => format!("/orgs/{slug}/hosts"),
        ["orgs", slug, ..] => format!("/orgs/{slug}/edit"),
        ["operators", ..] => "/operators".to_owned(),
        ["account", ..] => "/account/totp".to_owned(),
        ["change-password"] => "/change-password".to_owned(),
        [list @ ("sso-shared" | "db-servers"), row, "edit"] => format!("/{list}/{row}/edit"),
        [list @ ("sso-shared" | "db-servers"), ..] => format!("/{list}"),
        _ => "/".to_owned(),
    }
}

/// The `next` that brings a signed-out operator back: the page they asked
/// for, or the one their form is on.
fn sanitize_next_for_method(method: &Method, path: &str) -> String {
    local_path::wanted_page(method, path).map_or_else(|| page_of(path), str::to_owned)
}

/// A page of this console a sign-in may come back to.
fn operator_next(next: Option<&str>) -> Option<String> {
    local_path::login_next(next, "/login", "/logout")
}

fn redirect_to_login(next_path: &str) -> Response<Body> {
    let next = operator_next(Some(next_path)).unwrap_or_else(|| "/".to_owned());
    let location = format!("/login?next={}", urlencoding_lite(&next));
    Redirect::to(&location).into_response()
}

// ----------------------------- /login

#[derive(Deserialize)]
struct LoginQuery {
    #[serde(default)]
    next: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

async fn login_form(
    State(state): State<ConsoleState>,
    Query(q): Query<LoginQuery>,
    apex: Option<Extension<LinkApex>>,
    headers: HeaderMap,
) -> Response<Body> {
    let mut ctx = Context::new();
    inject_op_brand(&mut ctx, &state.op_brand);
    // A tenant user on the apex is told where to sign in. Static: it
    // never says whether an account exists anywhere.
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok());
    let apex = apex.map(|Extension(a)| a).unwrap_or_default().get();
    ctx.insert(
        "tenant_apex",
        &format!("{apex}{}", server::tenant_port_suffix(None, host)),
    );
    ctx.insert("next", &q.next.unwrap_or_else(|| "/".into()));
    // Only beside the refusal: a fresh sign-in starts empty.
    let username = q
        .error
        .as_ref()
        .and_then(|_| flash::kept_username(&headers));
    ctx.insert("username", &username);
    ctx.insert("error", &q.error);
    render(&state, "op_login.html", &ctx)
}

#[derive(Deserialize)]
struct LoginSubmit {
    username: String,
    password: String,
    #[serde(default)]
    next: Option<String>,
}

/// The operator sign-in's door. Operators live in the registry, outside any tenant.
fn login_door(uri: &Uri, extensions: &Extensions, headers: &HeaderMap) -> LoginDoor {
    LoginDoor {
        source: "operator",
        request: meta_of(uri, extensions, headers),
        tenant: None,
    }
}

async fn login_submit(
    State(state): State<ConsoleState>,
    ip: ClientIp,
    uri: Uri,
    extensions: Extensions,
    headers: HeaderMap,
    Form(form): Form<LoginSubmit>,
) -> Response<Body> {
    use crate::orm::signals::auth::AuthFailureReason;
    let door = login_door(&uri, &extensions, &headers);
    let next = sanitize_next(form.next.as_deref());

    // Rate limits and the account lock, before the lookup.
    let scope = LoginScope::Operator;
    let mut attempt = match door.begin(&scope, &ip, &form.username).await {
        Ok(a) => a,
        Err(refused) => return refused,
    };
    let found = match auth::find_operator(&state.registry, &form.username).await {
        Ok(op) => op,
        Err(e) => {
            return registry_fault("operator_console: login", &e);
        }
    };
    if let Some(op) = &found {
        let stored = &op.username;
        if let Err(refused) = door.resolve(&mut attempt, &form.username, stored).await {
            return refused;
        }
    }

    let verified = match auth::check_operator_password(found, &form.password).await {
        Ok(Some(op)) => op,
        Ok(None) => {
            attempt.failed().await;
            door.failed(&form.username, AuthFailureReason::InvalidCredentials)
                .await;
            let to = format!("/login?next={}", urlencoding_lite(&next));
            let resp = flash::redirect(&to, flash::Flash::Error("Invalid credentials"));
            return flash::keep_username(resp, &form.username, "/");
        }
        Err(TenancyError::Busy) => return LoginRefused::Busy.into_response(),
        Err(e) => {
            return registry_fault("operator_console: login", &e);
        }
    };
    // An enrolled operator, or any under a required policy, owes a code:
    // the password alone sets only the short-lived pending cookie.
    #[cfg(feature = "totp")]
    match totp::owed(&state, &verified).await {
        Ok(totp::Owed::Nothing) => {}
        Ok(_) => {
            attempt.prompted().await;
            return totp::challenge(&state, &verified, &next);
        }
        // Fail closed: an unreadable device is not "no second factor".
        Err(e) => {
            return ApiError::page_outage("operator sign-in: two-factor device", e);
        }
    }
    let principal = verified.complete(&state.registry).await;
    attempt.succeeded().await;
    start_session(&state, &principal, &next, door.request).await
}

/// Sign `op` in: the session cookie, a redirect to `next` and the signal.
/// Only a sign-in with every factor passed reaches this.
async fn start_session(
    state: &ConsoleState,
    op: &auth::Operator,
    next: &str,
    meta: crate::orm::signals::auth::AuthRequestMeta,
) -> Response<Body> {
    use crate::orm::signals::auth::{send_user_logged_in, UserLoggedInContext};
    let oid = match operator_id(op) {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let mut resp = Redirect::to(next).into_response();
    resp.headers_mut()
        .append(header::SET_COOKIE, new_session_cookie(state, oid, op));
    send_user_logged_in(UserLoggedInContext {
        source: "operator",
        user_id: oid,
        username: op.username.clone(),
        // Operator principals are uniformly "superuser-equivalent" at
        // the framework boundary — they're the people minting tenant
        // sessions. There's no separate flag on the Operator row.
        is_superuser: true,
        request: meta,
        // Operators live in the registry, outside any tenant.
        tenant: None,
    })
    .await;
    resp
}

async fn logout(
    State(state): State<ConsoleState>,
    uri: Uri,
    extensions: Extensions,
    headers: HeaderMap,
) -> Response<Body> {
    use crate::orm::signals::auth::{send_user_logged_out, UserLoggedOutContext};
    // For the signal; a dead cookie still names its operator's id.
    let oid = decode_operator_session(&headers, &state.session_secret);
    let mut username = None;
    let meta = meta_of(&uri, &extensions, &headers);
    // End the operator's sessions everywhere, impersonation ones included.
    let revoked = match live_session(&state, &headers).await {
        Ok(Some((op, payload))) => match operator_id(&op) {
            Ok(id) => {
                username = Some(op.username);
                signed_cookie::revoke_sessions::<auth::Operator>(
                    &state.registry,
                    id,
                    op.sessions_revoked_at,
                    payload.iat,
                )
                .await
            }
            Err(resp) => return resp,
        },
        Ok(None) => Ok(()),
        // Never report a logout that did not happen.
        Err(e) => Err(e),
    };
    if let Err(e) = revoked {
        return registry_fault("operator_console: logout", &e);
    }
    let mut resp = Redirect::to("/login").into_response();
    resp.headers_mut().append(
        header::SET_COOKIE,
        signed_cookie::console_cookie(COOKIE_NAME, "", "/", 0),
    );
    send_user_logged_out(UserLoggedOutContext {
        source: "operator",
        user_id: oid,
        username,
        request: meta,
        // Operators live in the registry, outside any tenant.
        tenant: None,
    })
    .await;
    resp
}

/// A new session cookie for `op`, bound to its current hash.
fn new_session_cookie(state: &ConsoleState, id: i64, op: &auth::Operator) -> HeaderValue {
    let mut payload = SessionPayload::new(
        id,
        SESSION_IDLE_SECS.min(state.session_lifetime),
        session::PasswordFingerprint::of(&state.session_secret, &op.password_hash),
    );
    payload.iat = signed_cookie::issued_at(op.sessions_revoked_at);
    session_cookie(&state.session_secret, &payload)
}

/// The `Set-Cookie` for `payload`; the browser drops it at the idle deadline.
fn session_cookie(secret: &SessionSecret, payload: &SessionPayload) -> HeaderValue {
    let left = payload.exp - Utc::now().timestamp();
    let value = session::encode(secret, payload);
    signed_cookie::console_cookie(COOKIE_NAME, &value, "/", left)
}

/// The signed-in, active operator: the check every console request and
/// each poll of a long-lived stream runs.
async fn active_session(
    state: &ConsoleState,
    headers: &HeaderMap,
) -> Result<Option<(auth::Operator, SessionPayload)>, ExecError> {
    Ok(live_session(state, headers)
        .await?
        .filter(|(op, _)| op.active))
}

/// The operator and payload behind a still-valid session cookie, so a
/// stale cookie cannot end the newer sessions. `Err` when the lookup fails.
async fn live_session(
    state: &ConsoleState,
    headers: &HeaderMap,
) -> Result<Option<(auth::Operator, SessionPayload)>, ExecError> {
    let Some(payload) = cookies::cookie_from_headers(headers, COOKIE_NAME)
        .and_then(|val| session::decode(&state.session_secret, val).ok())
        .filter(|p| !p.outlived(state.session_lifetime, Utc::now().timestamp()))
    else {
        return Ok(None);
    };
    let op = auth::Operator::objects()
        .where_(auth::Operator::id.eq(payload.oid))
        .fetch(&state.registry)
        .await?
        .into_iter()
        .next();
    Ok(op
        .filter(|op| {
            session::session_survives(
                &state.session_secret,
                &payload.pwf,
                payload.iat,
                &op.password_hash,
                op.password_changed_at,
                op.sessions_revoked_at,
            )
        })
        .map(|op| (op, payload)))
}

/// Best-effort: decode the operator session cookie to recover the
/// operator id for audit signals. `None` on any error.
fn decode_operator_session(headers: &HeaderMap, secret: &SessionSecret) -> Option<i64> {
    let val = cookies::cookie_from_headers(headers, COOKIE_NAME)?;
    session::decode(secret, val).ok().map(|p| p.oid)
}

// ----------------------------- views

/// `GET /change-password` — render the operator self-serve
/// change-password form. Lives behind
/// `require_session` so unauthenticated requests bounce to login.
async fn change_password_form(
    State(state): State<ConsoleState>,
    Extension(op): Extension<auth::Operator>,
    messages: Option<Extension<flash::Messages>>,
) -> Response<Body> {
    // What the flash check verified, not a second parse of the query.
    let messages = messages.map(|Extension(m)| m).unwrap_or_default();
    let mut ctx = Context::new();
    inject_op_brand(&mut ctx, &state.op_brand);
    ctx.insert("section", "change_password");
    ctx.insert("operator_username", &op.username);
    ctx.insert(
        "password_min_length",
        &crate::auth::password_validators::BUILTIN_FORM_MIN_LENGTH,
    );
    ctx.insert("error", &messages.error);
    ctx.insert("success", &messages.ok);
    render(&state, "op_change_password.html", &ctx)
}

#[derive(serde::Deserialize)]
struct OpChangePasswordForm {
    current_password: String,
    new_password: String,
    #[serde(default)]
    confirm_password: String,
}

/// `POST /change-password`: check the current password, hash the new
/// one, save it and bump `password_changed_at`. Other sessions end; this
/// one gets a cookie bound to the new hash.
async fn change_password_submit(
    State(state): State<ConsoleState>,
    Extension(op): Extension<auth::Operator>,
    ip: ClientIp,
    Form(form): Form<OpChangePasswordForm>,
) -> Response<Body> {
    fn redir(msg: flash::Flash<'_>) -> Response<Body> {
        flash::redirect("/change-password", msg)
    }
    let redir_err = |msg: &str| redir(flash::Flash::Error(msg));

    if let Err(msg) = password::check_change(
        &form.current_password,
        &form.new_password,
        &form.confirm_password,
    ) {
        return redir_err(&msg);
    }

    let Ok(op_id) = op.id.require() else {
        return redir_err("Session is missing an operator id; please log in again.");
    };

    // `op` from the extension is a snapshot taken in `require_session`;
    // verify against the live hash.
    let mut op_row: auth::Operator = match auth::Operator::objects()
        .where_(auth::Operator::id.eq(op_id))
        .fetch(&state.registry)
        .await
    {
        Ok(rows) => match rows.into_iter().next() {
            Some(r) => r,
            None => {
                return redir_err("Your account no longer exists; please log in again.");
            }
        },
        Err(e) => {
            return registry_fault("operator_console: change-password lookup", &e);
        }
    };
    let (current, stored) = (&form.current_password, &op_row.password_hash);
    let model = <auth::Operator as crate::core::Model>::SCHEMA;
    let verify = passwords::verify_current(current, stored, model, op_id);
    let ok = match crate::auth::login_throttle::shared()
        .verify_current_password(&LoginScope::Operator, &ip, &op_row.username, verify)
        .await
    {
        Ok(ok) => ok,
        Err(refused) => return refused.into_response(),
    };
    if !ok {
        return redir_err("Current password did not match.");
    }
    let new_hash = match password::hash_async(&form.new_password).await {
        Ok(h) => h,
        Err(TenancyError::Busy) => {
            return LoginRefused::Busy.into_response();
        }
        Err(e) => {
            return redir_err(&withheld_in(
                &tracing::error_span!(target: "rustango::tenancy::operator_console", "operator_console", operator = %op.username),
                "operator_console::change_password",
                "Could not hash the password",
                &e,
            ));
        }
    };
    match passwords::store_password_change(
        &state.registry,
        <auth::Operator as crate::core::Model>::SCHEMA,
        &op_row.id,
        &op_row.password_hash,
        &new_hash,
    )
    .await
    {
        Ok(true) => {}
        Ok(false) => return redir_err("Your password changed meanwhile; please try again."),
        Err(e) => {
            return registry_fault("operator_console: change-password update", &e);
        }
    }
    emit_registry_audit(
        &state.registry,
        "rustango_operators",
        &op_id.to_string(),
        &op_row,
        "change_password",
        Map::new(),
    )
    .await;
    op_row.password_hash = new_hash;
    let mut resp = redir(flash::Flash::Ok("Password updated"));
    resp.headers_mut().append(
        header::SET_COOKIE,
        new_session_cookie(&state, op_id, &op_row),
    );
    resp
}

async fn welcome(
    State(state): State<ConsoleState>,
    Extension(op): Extension<auth::Operator>,
) -> Response<Body> {
    let mut ctx = Context::new();
    inject_op_brand(&mut ctx, &state.op_brand);
    ctx.insert("section", "home");
    ctx.insert("operator_username", &op.username);
    render(&state, "op_welcome.html", &ctx)
}

async fn orgs_list(
    State(state): State<ConsoleState>,
    Extension(op): Extension<auth::Operator>,
    Query(q): Query<ListQuery>,
) -> Response<Body> {
    // Paged: this fetched every tenant, which is fine for the three a
    // demo has and not for the thousands a real registry holds.
    // Ordered so the page boundaries are stable between requests — an
    // unordered `LIMIT` may hand back the same row on two pages.
    use crate::core::Model as _;
    let paged = match Paged::of_model(&state.registry, Org::SCHEMA, q.page).await {
        Ok(p) => p,
        Err(e) => return registry_fault("operator_console", &e),
    };
    let page = Org::objects()
        .order_by(&[("slug", false)])
        .limit(paged.limit)
        .offset(paged.offset);
    // A row with a bad stored value is listed apart, raw, so it can be fixed.
    let (rows, bad) = match Org::fetch_reporting(page, &state.registry).await {
        Ok(r) => r,
        Err(e) => return registry_fault("operator_console", &e),
    };
    let bad_view: Vec<_> = bad
        .iter()
        .map(|b| json!({ "slug": b.slug, "column": b.column, "value": b.value }))
        .collect();
    let view: Vec<_> = rows
        .into_iter()
        .map(|o| {
            json!({
                "slug": o.slug,
                "display_name": o.display_name,
                "storage_mode": o.storage_mode,
                "backend_kind": o.backend_kind,
                "host_pattern": o.host_pattern,
                "active": o.active,
                "created_at": o.created_at.format("%Y-%m-%d %H:%M UTC").to_string(),
            })
        })
        .collect();
    let mut ctx = Context::new();
    inject_op_brand(&mut ctx, &state.op_brand);
    ctx.insert("section", "orgs");
    ctx.insert("operator_username", &op.username);
    ctx.insert("orgs", &view);
    ctx.insert("bad_orgs", &bad_view);
    let maintenance = state
        .pools
        .as_ref()
        .map(|p| p.tenants_in_maintenance())
        .unwrap_or_default();
    ctx.insert("maintenance", &maintenance);
    ctx.insert("edit_enabled", &state.pools.is_some());
    // Drives the "New tenant" button.
    ctx.insert("provisioning_enabled", &state.provisioner.is_some());
    ctx.insert("error", &q.error);
    ctx.insert("notice", &q.notice);
    paged.inject(&mut ctx, "/orgs", "");
    render(&state, "op_orgs.html", &ctx)
}

// ----------------------------- /orgs/{slug}/edit
//
// Built on the admin form pipeline:
// [`crate::admin::render::render_input`] for the `<input>` HTML,
// [`crate::admin::render::render_value_for_input`] for the prefill, and
// [`crate::forms::collect_values`] to parse the submit against
// `Org::SCHEMA` with per-field checks.
//
// Three things are specific to this form: the lock list below,
// `database_url` masking, and calling [`TenantPools::invalidate`] when
// `database_url` changes so the next request rebuilds the pool.

/// `Org` fields that are display-only on the edit form.
///
/// `logo_path` and `favicon_path` come from the upload sub-form
/// instead. `backend_kind` is locked because switching backends would
/// leave the tenant's data on the old driver; use the
/// `migrate-tenant-storage` verb for that.
const LOCKED_ORG_FIELDS: &[&str] = &[
    "id",
    "slug",
    "storage_mode",
    "backend_kind",
    "schema_name",
    "created_at",
    // Raised only by `ensure-tenant-roles`: it picks the login's password.
    "login_generation",
    "logo_path",
    "favicon_path",
];

/// The edit form's note on the stored `database_url`: an `env://` name is
/// shown, a sealed or literal value never is.
fn database_url_hint(stored: &str) -> String {
    let current = if stored.is_empty() {
        "no value set".to_owned()
    } else {
        format!("current: {}", super::secrets::shown_reference(stored))
    };
    format!("{current} — leave blank to keep current; new value evicts the cached pool")
}

#[derive(Deserialize, Default)]
struct OrgEditQuery {
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    notice: Option<String>,
}

async fn org_edit_form(
    State(state): State<ConsoleState>,
    crate::http::Path(slug): crate::http::Path<String>,
    Extension(op): Extension<auth::Operator>,
    Query(q): Query<OrgEditQuery>,
) -> Response<Body> {
    use crate::admin::render;
    use crate::core::Model as _;

    // Fetch via the ORM (bi-dialect) instead of `SELECT *` + PgRow.
    let rows: Vec<Org> = match Org::objects()
        .where_(Org::slug.eq(slug.clone()))
        .fetch(&state.registry)
        .await
    {
        Ok(r) => r,
        Err(e) => return registry_fault("operator_console", &e),
    };
    let Some(org_row) = rows.into_iter().next() else {
        return (StatusCode::NOT_FOUND, format!("org `{slug}` not found")).into_response();
    };
    // Serialize once to a JSON object so the per-field renderer can
    // read each column by name without us hand-rolling a per-field
    // match. Backend-agnostic — no PgRow.
    let row_json = serde_json::to_value(&org_row).unwrap_or_else(|_| json!({}));

    // Build per-field render contexts. Iterating `Org::SCHEMA.fields`
    // means new columns added to Org show up automatically — the
    // template doesn't need a manual update.
    let mut editable_rows: Vec<Value> = Vec::new();
    let mut locked_rows: Vec<Value> = Vec::new();
    for field in Org::SCHEMA.scalar_fields() {
        let prefill = render::render_value_for_input_json(&row_json, field);
        if LOCKED_ORG_FIELDS.contains(&field.name) {
            locked_rows.push(json!({
                "name": field.name,
                "label": field.display_label(),
                "help": field.help_text,
                "value": prefill,
            }));
            continue;
        }
        // database_url: mask the prefill, supply a placeholder, and
        // surface the secret-reference shape separately.
        let (input_html, helper) = if field.name == DATABASE_URL_FIELD {
            // A one-line masked field: the URL can carry a password.
            (
                render::render_secret_input(field, false, false),
                Some(database_url_hint(&prefill)),
            )
        } else {
            let mark = shown::hidden_input(Org::SCHEMA, field, &prefill, "", None);
            let input = render::render_input(field, &prefill, false);
            (input + &mark, None::<String>)
        };
        editable_rows.push(json!({
            "name": field.name,
            "label": field.display_label(),
            "help": field.help_text,
            "input": input_html,
            "helper": helper,
        }));
    }

    // Pull current logo / favicon paths off the org row.
    let logo_path: Option<String> = org_row.logo_path.clone();
    let favicon_path: Option<String> = org_row.favicon_path.clone();
    // The brand fallback is a console route; a storage URL is not.
    let prefix = mount::MountPrefix::current();
    let console_url = |u: String| {
        if u.starts_with(branding::CONSOLE_BRAND_URL) {
            prefix.url(&u)
        } else {
            u
        }
    };
    let logo_url = branding::brand_asset_url(&slug, logo_path.as_deref(), &state.brand_storage)
        .map(console_url);
    let favicon_url =
        branding::brand_asset_url(&slug, favicon_path.as_deref(), &state.brand_storage)
            .map(console_url);

    let mut ctx = Context::new();
    inject_op_brand(&mut ctx, &state.op_brand);
    ctx.insert("section", "orgs");
    ctx.insert("operator_username", &op.username);
    ctx.insert("slug", &slug);
    // Drives the "Run migrations" button: migrations ride with the
    // provisioner, which owns the migrations directory.
    ctx.insert("provisioning_enabled", &state.provisioner.is_some());
    let resume_run = if state.provisioner.is_some() {
        provisioning::resumable(&state.registry, &slug).await
    } else {
        None
    };
    ctx.insert(
        "has_setup",
        &state.provisioner.as_ref().is_some_and(|p| p.has_setup()),
    );
    ctx.insert(
        "status_lines",
        &provisioning::status_lines(&state, &slug).await,
    );
    let app_databases: Vec<Value> = if state.provisioner.is_some() {
        TenantDatabase::app_databases(&state.registry, &org_row)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|r| {
                json!({
                    "server_name": r.server_name,
                    "database_name": r.database_name,
                    "created": r.created,
                })
            })
            .collect()
    } else {
        Vec::new()
    };
    ctx.insert("app_databases", &app_databases);
    ctx.insert("resume_run", &resume_run);
    // A database the console made on a saved server. No password in it.
    let managed = if state.provisioner.is_some() {
        TenantDatabase::of_org(&state.registry, &org_row)
            .await
            .ok()
            .flatten()
    } else {
        None
    };
    ctx.insert(
        "managed",
        &managed.map(|r| {
            json!({
                "server_name": r.server_name,
                "database_name": r.database_name,
                "login_name": r.login_name,
                "created": r.created,
            })
        }),
    );
    ctx.insert("editable_rows", &editable_rows);
    ctx.insert("locked_rows", &locked_rows);
    ctx.insert("logo_url", &logo_url);
    ctx.insert("favicon_url", &favicon_url);
    ctx.insert("error", &q.error);
    ctx.insert("notice", &q.notice);
    // Show the "Open admin as superuser →"
    // form only when the operator console was wired with a
    // tenant session secret (i.e. via `OperatorConsole::impersonation`).
    // An inactive tenant refuses impersonation, so no button for it.
    ctx.insert(
        "impersonate_enabled",
        &(state.tenant_session_secret.is_some() && org_row.active),
    );
    render(&state, "op_orgs_edit.html", &ctx)
}

/// `POST /orgs/{slug}/edit`: parse the form with
/// [`crate::forms::collect_values`] and write the columns it supplied
/// through [`crate::tenancy::org_edit::apply_values`].
///
/// Two side effects: changing `database_url` calls
/// [`TenantPools::invalidate`] so the next request rebuilds the pool,
/// and `active = false` makes the resolver return 404 for that tenant.
async fn org_edit_submit(
    State(state): State<ConsoleState>,
    crate::http::Path(slug): crate::http::Path<String>,
    Extension(op): Extension<auth::Operator>,
    Form(mut form): Form,
) -> Response<Body> {
    use crate::core::Model as _;

    let pools = state
        .pools
        .as_ref()
        .expect("edit routes only mounted when pools is Some");

    // A blank `database_url` means "keep the current one". Drop it from
    // the form and add it to the skip list, or `collect_values` reads
    // the missing field as NULL and wipes the stored URL.
    let database_url_supplied = form
        .get(DATABASE_URL_FIELD)
        .is_some_and(|s| !s.trim().is_empty());
    if !database_url_supplied {
        form.remove(DATABASE_URL_FIELD);
    }
    let mut skip: Vec<&str> = LOCKED_ORG_FIELDS.to_vec();
    if !database_url_supplied {
        skip.push(DATABASE_URL_FIELD);
    }
    // Left as shown: another operator's edit meanwhile stays.
    let org = Org::SCHEMA;
    let untouched = |f: &&'static crate::core::FieldSchema| shown::untouched(org, f, &form);
    skip.extend(org.scalar_fields().filter(untouched).map(|f| f.name));
    // An unticked checkbox is absent from the form; `collect_values`
    // reads it as `false` for a NOT NULL bool (`active`), NULL if nullable.

    let collected = match crate::forms::collect_values(Org::SCHEMA, &form, &skip) {
        Ok(v) => v,
        Err(e) => return redirect_with_error(&slug, &e.to_string()),
    };
    if collected.is_empty() {
        if shown::marked(org, &form) {
            return redirect_with_notice(&slug, "nothing to change");
        }
        return redirect_with_error(&slug, "no editable fields supplied");
    }

    // The CLI's write path, so the console runs the same routing
    // validators and host-clash check.
    let secrets = pools.tenant_secrets();
    let applied =
        match crate::tenancy::org_edit::apply_values(&state.registry, &secrets, &slug, collected)
            .await
        {
            Ok(a) => a,
            Err(e) => {
                let msg = explained("operator_console::org_edit", &slug, "Could not save", &e);
                return redirect_with_error(&slug, &msg);
            }
        };
    let database_url_changed = applied.database_url_rotated;

    if database_url_changed {
        pools.invalidate(&slug).await;
    }

    emit_op_audit(&state.registry, &slug, &op, "edit", applied.audit_detail()).await;

    let notice = if database_url_changed {
        format!(
            "updated `{slug}` (this server switched now; others within {} s)",
            crate::tenancy::resolver::CACHE_TTL.as_secs()
        )
    } else {
        format!("updated `{slug}`")
    };
    redirect_with_notice(&slug, &notice)
}

fn redirect_with_notice(slug: &str, msg: &str) -> Response<Body> {
    flash::redirect(
        &format!("/orgs/{}/edit", urlencoding_lite(slug)),
        flash::Flash::Notice(msg),
    )
}

/// The tenant a form names, or the way back for one that is gone.
async fn tenant_or_back(state: &ConsoleState, slug: &str) -> Result<Org, Response<Body>> {
    match Org::by_slug(&state.registry, slug).await {
        Ok(Some(org)) => Ok(org),
        Ok(None) => Err(no_tenant(slug)),
        Err(e) => {
            tracing::warn!(target: "rustango::tenancy::operator_console", error = %e, "org lookup failed");
            Err(redirect_with_error(
                slug,
                "could not read the tenant; try again",
            ))
        }
    }
}

fn no_tenant(slug: &str) -> Response<Body> {
    flash::redirect("/orgs", flash::Flash::Error(&format!("no tenant `{slug}`")))
}

fn redirect_with_error(slug: &str, msg: &str) -> Response<Body> {
    flash::redirect(
        &format!("/orgs/{}/edit", urlencoding_lite(slug)),
        flash::Flash::Error(msg),
    )
}

/// Write one audit row for an operator action on `rustango_orgs`. The
/// changes blob always holds `tenant_slug` and `operator_id`; add more
/// keys through `extra`. A write failure is logged, never fatal.
///
/// `source` reads `operator:<id>:<verb>`, so a later search can tell
/// operator activity from tenant-user activity.
async fn emit_op_audit(
    registry: &Pool,
    slug: &str,
    operator: &auth::Operator,
    verb: &str,
    extra: Map<String, Value>,
) {
    let changes = registry_audit::tenant_detail(slug, extra);
    emit_registry_audit(registry, "rustango_orgs", slug, operator, verb, changes).await;
}

/// The same trail for an action whose subject is not a tenant, so the
/// entity column names the real table. [`emit_op_audit`] is the
/// `rustango_orgs` shorthand over this.
async fn emit_registry_audit(
    registry: &Pool,
    entity_table: &'static str,
    entity_pk: &str,
    operator: &auth::Operator,
    verb: &str,
    extra: Map<String, Value>,
) {
    if let Err(e) =
        record_registry_audit(registry, entity_table, entity_pk, operator, verb, extra).await
    {
        tracing::error!(
            target: ACTION_TARGET,
            event = "operator_action_unrecorded",
            action = verb,
            entity = entity_table,
            entity_id = entity_pk,
            error = %e,
            "operator action was NOT written to the audit log",
        );
    }
}

/// [`emit_registry_audit`] that refuses an operator never saved, rather
/// than record the action under operator `0`.
async fn record_registry_audit(
    registry: &Pool,
    entity_table: &'static str,
    entity_pk: &str,
    operator: &auth::Operator,
    verb: &str,
    extra: Map<String, Value>,
) -> Result<(), UnsavedRow> {
    let operator_id = operator.id.require()?;
    // Log the action here, not at each call site, so the log and the
    // audit trail always cover the same actions. Field *names* only:
    // logging the whole blob would leak a credential the day a caller
    // puts a value in it.
    let fields: Vec<&str> = extra.keys().map(String::as_str).collect();
    tracing::info!(
        target: ACTION_TARGET,
        event = "operator_action",
        action = verb,
        operator_id,
        entity = entity_table,
        entity_id = entity_pk,
        fields = fields.join(","),
        "operator action",
    );

    let door = registry_audit::Door::Operator(operator_id);
    let written = registry_audit::record(registry, door, entity_table, entity_pk, verb, extra);
    if let Err(e) = written.await {
        // The action happened but was not recorded. Loud on purpose: a
        // trail with a silent hole in it is worse than a short one.
        tracing::error!(
            target: ACTION_TARGET,
            event = "operator_action_unrecorded",
            action = verb,
            operator_id,
            entity = entity_table,
            entity_id = entity_pk,
            error = %e,
            "operator action was NOT written to the audit log",
        );
    }
    Ok(())
}

/// The logo and favicon form. Its body may hold both files at the brand cap;
/// the default limit would refuse them first.
fn branding_route() -> axum::routing::MethodRouter<ConsoleState> {
    let limit = branding::max_brand_bytes()
        .saturating_mul(2)
        .saturating_add(64 * 1024);
    get(post_only_redirect)
        .post(org_edit_branding)
        .layer(axum::extract::DefaultBodyLimit::max(limit))
}

/// The tenant `slug`, its row locked until the transaction ends.
async fn lock_org(
    registry: &Pool,
    slug: &str,
) -> Result<Option<(PoolTx<'static>, Org)>, TenancyError> {
    use crate::sql::FetcherTx as _;
    let mut tx = sql::own_claim_transaction(registry).await?;
    let org = Org::objects()
        .where_(Org::slug.eq(slug.to_owned()))
        .select_for_update()
        .silent_on_sqlite()
        .fetch_tx(&mut tx)
        .await?
        .into_iter()
        .next();
    Ok(org.map(|org| (tx, org)))
}

/// Delete the files of the `uploaded` kinds that the row does not name. Read
/// again: a later upload may name another file by now.
async fn prune_branding(
    state: &ConsoleState,
    slug: &str,
    uploaded: &[(BrandAssetKind, &'static str, String)],
) -> Result<(), TenancyError> {
    let Some((tx, org)) = lock_org(&state.registry, slug).await? else {
        return Ok(());
    };
    for (kind, _, _) in uploaded {
        let named = match kind {
            BrandAssetKind::Logo => &org.logo_path,
            BrandAssetKind::Favicon => &org.favicon_path,
        };
        if let Some(kept) = named {
            branding::prune_brand_asset(slug, *kind, kept, &state.brand_storage)
                .await
                .map_err(|e| TenancyError::Validation(e.to_string()))?;
        }
    }
    tx.rollback().await?;
    Ok(())
}

// ----------------------------- /orgs/{slug}/edit/branding (multipart)
//
// The main edit form is url-encoded and posts the org's scalar config.
// Uploads need multipart, so they get their own sub-form.
// `branding::save_brand_asset` checks each part's content type and
// size. Once the file is stored we update `Org.{logo,favicon}_path`.
async fn org_edit_branding(
    State(state): State<ConsoleState>,
    crate::http::Path(slug): crate::http::Path<String>,
    Extension(op): Extension<auth::Operator>,
    mut mp: Multipart,
) -> Response<Body> {
    // Purged since the page was opened: no file may be stored for it.
    if let Err(back) = tenant_or_back(&state, &slug).await {
        return back;
    }
    let mut uploads: Vec<(BrandAssetKind, Vec<u8>, Option<String>)> = Vec::new();
    // Body limit or a cut-off upload: the client's doing, not a 500.
    let rejected = |e: axum::extract::multipart::MultipartError| {
        tracing::warn!(
            target: "rustango::error",
            context = "operator_console::branding",
            org = %slug,
            error = %e,
            "rejected upload"
        );
        redirect_with_error(&slug, "upload too large or incomplete")
    };
    loop {
        let field = match mp.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(e) => return rejected(e),
        };
        let name = field.name().map(str::to_owned);
        let kind = match name.as_deref() {
            Some("logo") => BrandAssetKind::Logo,
            Some("favicon") => BrandAssetKind::Favicon,
            _ => continue,
        };
        let content_type = field.content_type().map(str::to_owned);
        // An empty file part means "user didn't choose a file" — skip
        // without touching the column. Browsers send the part with
        // a filename of "" and zero bytes when the input is empty.
        let bytes = match field.bytes().await {
            Ok(b) if b.is_empty() => continue,
            Ok(b) => b.to_vec(),
            Err(e) => return rejected(e),
        };
        uploads.push((kind, bytes, content_type));
    }
    if uploads.is_empty() {
        return redirect_with_error(&slug, "no file chosen");
    }
    let unsaved = |e: &TenancyError| {
        let context = "operator_console::branding";
        redirect_with_error(
            &slug,
            &withheld(context, &slug, "Could not save the branding", e),
        )
    };
    // The files have fixed names, so uploads for one tenant take turns: each
    // holds the row while it writes files, and again while it deletes them.
    let mut tx = match lock_org(&state.registry, &slug).await {
        Ok(Some((tx, _))) => tx,
        Ok(None) => return no_tenant(&slug),
        Err(e) => return unsaved(&e),
    };
    let mut updates: Vec<(BrandAssetKind, &'static str, String)> = Vec::new();
    for (kind, bytes, content_type) in &uploads {
        let saved = branding::save_brand_asset(
            &slug,
            *kind,
            bytes,
            content_type.as_deref(),
            &state.brand_storage,
        );
        match saved.await {
            Ok(filename) => {
                let column = match kind {
                    BrandAssetKind::Logo => "logo_path",
                    BrandAssetKind::Favicon => "favicon_path",
                };
                updates.push((*kind, column, filename));
            }
            Err(branding::BrandError::TooLarge { actual, max }) => {
                return redirect_with_error(
                    &slug,
                    &format!("file too large: {actual} bytes (max {max})"),
                );
            }
            Err(branding::BrandError::UnsupportedContentType(ct)) => {
                return redirect_with_error(
                    &slug,
                    &format!("unsupported file type `{ct}` — use PNG/JPEG/WebP/ICO"),
                );
            }
            Err(e) => {
                return redirect_with_error(
                    &slug,
                    &withheld("operator_console::branding", &slug, "Upload failed", &e),
                );
            }
        }
    }
    // Apply all updates via the ORM's `UpdateQuery` so the SQL is
    // compiled with the right dialect (PG `$N` vs MySQL/SQLite `?`)
    // and identifier quoting per backend.
    use crate::core::Model as _;
    let assignments: Vec<Assignment> = updates
        .iter()
        .map(|(_, col, v)| Assignment {
            column: *col,
            value: SqlValue::String(v.clone()).into(),
        })
        .collect();
    let update_q = crate::core::UpdateQuery {
        model: Org::SCHEMA,
        set: assignments,
        where_clause: WhereExpr::and_predicates(vec![crate::core::Filter {
            column: "slug",
            op: crate::core::Op::Eq,
            value: SqlValue::String(slug.clone()),
        }]),
        table_lock_wait: None,
    };
    if let Err(e) = sql::update_tx(&update_q, &mut tx).await {
        return unsaved(&e.into());
    }
    if let Err(e) = tx.commit().await {
        return unsaved(&e.into());
    }
    // Only now does no column name the old file.
    if let Err(e) = prune_branding(&state, &slug, &updates).await {
        tracing::warn!(target: "rustango::tenancy::operator_console", slug = %slug, error = %e, "stale brand file not deleted");
    }
    // Branding lives on the `Org` row that resolution caches, so an
    // upload without this leaves the previous logo rendering until the
    // entry expires.
    super::invalidate_org_cache();

    // Audit row — branding uploads touch the public-facing surface
    // of a tenant; operators iterating during onboarding leave a
    // breadcrumb trail. Records which assets landed (`logo`,
    // `favicon`) without the binary blob.
    let assets: Vec<String> = updates
        .iter()
        .map(|(_, col, _)| match *col {
            "logo_path" => "logo".to_owned(),
            "favicon_path" => "favicon".to_owned(),
            other => other.to_owned(),
        })
        .collect();
    let mut detail = Map::new();
    detail.insert("action".into(), Value::String("org.branding.upload".into()));
    detail.insert("assets".into(), json!(assets));
    emit_op_audit(&state.registry, &slug, &op, "branding", detail).await;

    let notice = format!("uploaded {} brand asset(s) for `{slug}`", updates.len());
    flash::redirect(
        &format!("/orgs/{}/edit", urlencoding_lite(&slug)),
        flash::Flash::Notice(&notice),
    )
}

/// `GET /__brand__/{slug}/{filename}` — public asset serve. Validates
/// the slug + filename via the branding module, reads bytes from the
/// brand storage, returns with the correct `Content-Type` and a
/// short cache TTL (operators may iterate during onboarding).
async fn serve_brand_asset(
    State(state): State<ConsoleState>,
    crate::http::Path((slug, filename)): crate::http::Path<(String, String)>,
) -> Response<Body> {
    branding::brand_asset_response(
        &slug,
        &filename,
        &state.brand_storage,
        "operator_console::brand_asset",
    )
    .await
}

// ----------------------------- static asset

async fn static_rustango_png() -> Response<Body> {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "image/png")
        .header(header::CACHE_CONTROL, "public, max-age=86400")
        .body(Body::from(RUSTANGO_PNG))
        .expect("response builds")
}

// ----------------------------- helpers

/// A model's field labels and help texts as `label` / `help` maps, so a
/// console form reads the same schema text as the admin.
pub(super) fn insert_field_text(ctx: &mut Context, schema: &'static ModelSchema) {
    insert_field_text_as(ctx, "", schema);
}

/// [`insert_field_text`] under `{prefix}_label` / `{prefix}_help`, for a
/// form that also shows another model's fields. Every field has a key, so a
/// field without help renders empty rather than failing the page.
pub(super) fn insert_field_text_as(ctx: &mut Context, prefix: &str, schema: &'static ModelSchema) {
    let help: BTreeMap<&str, &str> = schema
        .fields
        .iter()
        .map(|f| (f.name, f.help_text.unwrap_or_default()))
        .collect();
    let label: BTreeMap<&str, &str> = schema
        .fields
        .iter()
        .map(|f| (f.name, f.display_label()))
        .collect();
    let key = |k: &str| {
        if prefix.is_empty() {
            k.to_owned()
        } else {
            format!("{prefix}_{k}")
        }
    };
    ctx.insert(key("help"), &help);
    ctx.insert(key("label"), &label);
}

// The crate's one query-value encoder; it also escapes `/`.
use crate::http::url_codec::url_encode as urlencoding_lite;

/// Check a caller-supplied `?next=` before it reaches `Location`.
///
/// Only same-origin relative paths pass, so a post-login redirect
/// cannot be pointed at another site. The check itself lives in
/// [`crate::http::local_path::login_next`]. Message keys are dropped, so
/// `next` cannot carry text onto the page.
fn sanitize_next(next: Option<&str>) -> String {
    operator_next(next).map_or_else(|| "/".to_owned(), flash::strip_from_next)
}

// ============================================================== /orgs/{slug}/impersonate
//
// Behind the "Open admin as superuser" button on `/orgs/{slug}/edit`.
// The console mints a short-lived signed `HandoffPayload` and redirects
// to `<sub>.<apex><handoff_url>?token=<...>`. The tenant admin redeems
// the token and sets a host-scoped cookie, which browsers accept even
// on `localhost`.
//
// A banner and audit rows on both ends keep impersonation visible.

async fn org_impersonate(
    State(state): State<ConsoleState>,
    Extension(op): Extension<auth::Operator>,
    apex: Option<Extension<LinkApex>>,
    headers: HeaderMap,
    crate::http::Path(slug): crate::http::Path<String>,
) -> Response<Body> {
    let Some(tenant_secret) = state.tenant_session_secret.clone() else {
        // Unreachable: the route is mounted only with a secret.
        return (StatusCode::SERVICE_UNAVAILABLE, "impersonation disabled").into_response();
    };
    // Look up the org so we can refuse an inactive tenant and give the
    // audit row the right context.
    let org = match tenant_or_back(&state, &slug).await {
        Ok(org) => org,
        Err(back) => return back,
    };
    if !org.active {
        return redirect_with_error(
            &slug,
            "this tenant is inactive; activate it before opening its admin",
        );
    }
    let operator_id = match operator_id(&op) {
        Ok(id) => id,
        Err(resp) => return resp,
    };

    // Mint the short-lived URL handoff token. Includes a random
    // single-use `jti` and the slug, both checked at redemption.
    use super::impersonation_handoff as handoff;
    let Some(tenant) = crate::core::tenant::TenantSlug::of(&org) else {
        return redirect_with_error(&slug, "the tenant row has no id");
    };
    let mut payload = handoff::HandoffPayload::new(
        operator_id,
        &tenant,
        handoff::HANDOFF_TTL_SECS,
        handoff::PasswordFingerprint::of(&tenant_secret, &op.password_hash),
    );
    payload.iat = signed_cookie::issued_at(op.sessions_revoked_at);
    let token = handoff::mint(&tenant_secret, &payload);

    // Build the redirect: tenant host, the handoff path, and the token.
    // The token is base64url (`URL_SAFE_NO_PAD`) + a single `.` —
    // every character is already URL-safe, so no escaping needed.
    let handoff = match server::tenant_link(
        &org,
        &state.tenant_handoff_url,
        headers.get(header::HOST).and_then(|v| v.to_str().ok()),
        &apex.map(|Extension(a)| a).unwrap_or_default(),
    ) {
        Ok(link) => link,
        Err(e) => {
            return redirect_with_error(&slug, &e.user_facing().unwrap_or_default());
        }
    };
    // Audit row on the operator side. The tenant admin writes its own
    // when an impersonated session first makes a change.
    let mut detail = Map::new();
    detail.insert("action".into(), Value::String("impersonate.start".into()));
    emit_op_audit(&state.registry, &slug, &op, "impersonating", detail).await;

    let redirect_to = format!("{handoff}?token={token}");

    let mut resp = Redirect::to(&redirect_to).into_response();
    // The token in the URL is single-use + short-lived, but
    // `Referrer-Policy: no-referrer` keeps it from leaking to
    // any third-party resource the destination page loads.
    resp.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    tracing::info!(
        target: "rustango::tenancy::operator_console",
        slug = %slug,
        operator_id,
        ttl_secs = handoff::HANDOFF_TTL_SECS,
        // Not the token: it is a live login until redeemed.
        handoff = %handoff,
        "minted impersonation handoff token",
    );
    resp
}

/// Names only where the config broke; the error text can quote a secret.
#[cfg(feature = "config")]
fn warn_config_error(e: &crate::config::ConfigError) {
    tracing::warn!(
        target: "rustango::tenancy::operator_console",
        at = %e.location(),
        "the config does not load; console branding uses defaults"
    );
}

#[cfg(all(test, feature = "config", feature = "runtime"))]
mod config_warn_tests {
    use std::fs;

    #[test]
    fn a_broken_config_logs_its_line_not_its_text() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::create_dir(dir.path().join("config")).unwrap();
        fs::write(
            dir.path().join("config/default.toml"),
            "[database]\nurl = \"postgres://app:s3cret@db/app\n",
        )
        .unwrap();
        let err = crate::config::Settings::load_from(&dir.path().join("config"), "dev")
            .expect_err("unterminated string");
        let out = crate::testkit::CaptureWriter::default();
        let sub = tracing_subscriber::fmt()
            .with_writer(out.clone())
            .with_ansi(false)
            .finish();
        tracing::subscriber::with_default(sub, || super::warn_config_error(&err));
        let logged = out.contents();
        assert!(!logged.contains("s3cret"), "{logged}");
        assert!(logged.contains("line 2"), "{logged}");
    }
}

#[cfg(all(test, feature = "sqlite"))]
mod flash_tests {
    use super::{OperatorConsole, SessionSecret};
    use crate::sql::Pool;
    use crate::tenancy::TenantPools;
    use axum::body;
    use axum::body::Body;
    use axum::http::{header, Request};
    use std::sync::Arc;
    use tower::ServiceExt as _;

    async fn login_page(query: &str) -> String {
        let pool = Pool::connect("sqlite::memory:").await.unwrap();
        let pools = TenantPools::new(pool.as_sqlite().unwrap().clone());
        let app = OperatorConsole::new(Arc::new(pools), SessionSecret::from_bytes(vec![3; 32]))
            .read_only()
            .router();
        let req = Request::get(format!("/login?{query}"))
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let body = body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        String::from_utf8_lossy(&body).into_owned()
    }

    /// Console pages are never stored by a browser or a shared cache.
    #[tokio::test]
    async fn console_pages_are_no_store() {
        let pool = Pool::connect("sqlite::memory:").await.unwrap();
        let pools = TenantPools::new(pool.as_sqlite().unwrap().clone());
        let app = OperatorConsole::new(Arc::new(pools), SessionSecret::from_bytes(vec![3; 32]))
            .read_only()
            .router();
        for path in ["/login", "/orgs"] {
            let req = Request::get(path).body(Body::empty()).unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            let cc = resp.headers()[header::CACHE_CONTROL].to_str().unwrap();
            assert!(
                cc.contains("no-store") && cc.contains("private"),
                "{path}: {cc}"
            );
            let vary = resp.headers()[header::VARY].to_str().unwrap();
            assert!(vary.contains("Cookie"), "{path}: {vary}");
        }
    }

    /// A link cannot put its own text on the console login page.
    #[tokio::test]
    async fn the_login_page_drops_an_unsigned_error() {
        let page = login_page("error=Call+0800+PHISH+now").await;
        assert!(page.contains("<form"), "{page}");
        assert!(!page.contains("PHISH"), "{page}");
    }

    /// A refused sign-in keeps the username, in a cookie and not in the URL,
    /// and only beside its message.
    #[tokio::test]
    async fn a_refused_login_keeps_the_username() {
        use super::flash;
        use axum::http::HeaderMap;
        let secret = SessionSecret::from_bytes(vec![3; 32]);
        let refused = flash::Flash::Error("Invalid credentials");
        let resp = flash::Signer::operator(&secret).redirect("/login", refused);
        let to = resp.headers()[header::LOCATION]
            .to_str()
            .unwrap()
            .to_owned();
        let resp = flash::keep_username(resp, "zoé;x", "/");
        assert_eq!(resp.headers()[header::LOCATION], to.as_str());
        let cookie = resp.headers()[header::SET_COOKIE].to_str().unwrap();
        assert!(cookie.contains("HttpOnly"), "{cookie}");
        let mut sent = HeaderMap::new();
        let pair = cookie.split(';').next().unwrap();
        sent.insert(header::COOKIE, pair.parse().unwrap());
        assert_eq!(flash::kept_username(&sent).as_deref(), Some("zoé;x"));
        let long = flash::keep_username(
            flash::redirect("/login", flash::Flash::Error("x")),
            &"a".repeat(300),
            "/",
        );
        assert!(long.headers().get(header::SET_COOKIE).is_none());

        let pool = Pool::connect("sqlite::memory:").await.unwrap();
        let pools = TenantPools::new(pool.as_sqlite().unwrap().clone());
        let app = OperatorConsole::new(Arc::new(pools), secret)
            .read_only()
            .router();
        for (uri, shown) in [(to.as_str(), true), ("/login", false)] {
            let req = Request::get(uri)
                .header(header::COOKIE, pair)
                .body(Body::empty())
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            let body = body::to_bytes(resp.into_body(), 1 << 20).await;
            let page = String::from_utf8_lossy(&body.unwrap()).into_owned();
            assert_eq!(page.contains(r#"value="zoé;x""#), shown, "{uri}: {page}");
        }
    }

    /// A tenant user who lands on the apex is told to use the site's own host.
    #[tokio::test]
    async fn the_login_page_points_tenant_users_to_their_host() {
        let pool = Pool::connect("sqlite::memory:").await.unwrap();
        let pools = TenantPools::new(pool.as_sqlite().unwrap().clone());
        let app = OperatorConsole::new(Arc::new(pools), SessionSecret::from_bytes(vec![3; 32]))
            .read_only()
            .router()
            .layer(axum::Extension(crate::tenancy::server::LinkApex::new(
                "apps.test",
            )));
        let req = Request::get("/login")
            .header(header::HOST, "apps.test:8080")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let body = body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        let page = String::from_utf8_lossy(&body);
        // No tagline configured: the default subtitle names the console.
        assert!(
            page.contains(r#"<p class="lead sub">Operator console</p>"#),
            "{page}"
        );
        assert!(
            page.contains("<code>your-site.apps.test:8080</code>"),
            "{page}"
        );
    }
}

#[cfg(all(test, feature = "runtime"))]
mod withheld_tests {
    #[test]
    fn the_withheld_log_line_names_the_org() {
        let out = crate::testkit::CaptureWriter::default();
        let sub = tracing_subscriber::fmt()
            .with_writer(out.clone())
            .with_ansi(false)
            .finish();
        tracing::subscriber::with_default(sub, || {
            super::withheld("ctx", "acme-org", "Upload failed", &"disk full")
        });
        let logged = out.contents();
        assert!(logged.contains("disk full"), "{logged}");
        assert!(logged.contains("org=acme-org"), "{logged}");
    }
}

#[cfg(test)]
mod field_text_tests {
    /// The first-admin email row takes `User.email`'s label in every build.
    #[test]
    fn the_email_label_renders_in_every_build() {
        let mut ctx = tera::Context::new();
        super::insert_field_text_as(
            &mut ctx,
            "user",
            <crate::auth::User as crate::core::Model>::SCHEMA,
        );
        let line = r#"{{ user_label.email | default(value="Email") }}"#;
        let out = tera::Tera::one_off(line, &ctx, false).expect("renders");
        assert_eq!(out, "Email");
        let bare = tera::Tera::one_off("{{ user_label.email }}", &ctx, false);
        assert_eq!(bare.expect("the column is in every build"), "Email");
    }
}

#[cfg(test)]
mod database_url_hint_tests {
    use super::database_url_hint;

    /// The hint follows the resolver's schemes: `env://` shown, `enc:` and
    /// every other value masked.
    #[test]
    fn only_an_env_reference_is_shown() {
        assert!(database_url_hint("env://ACME_DB").contains("current: env://ACME_DB"));
        let sealed = database_url_hint("enc:v1:QUJDREVG");
        assert!(
            sealed.contains("<encrypted>") && !sealed.contains("QUJD"),
            "{sealed}"
        );
        for hidden in ["env:ACME_DB", "vault:secret/acme", "postgres://u:pw@h/db"] {
            let hint = database_url_hint(hidden);
            assert!(!hint.contains(hidden), "{hint}");
        }
        assert!(database_url_hint("").contains("no value set"));
    }
}

#[cfg(test)]
mod handoff_port_tests {
    use crate::tenancy::server::{
        port_suffix_from as handoff_port_suffix, tenant_path_prefix as handoff_prefix,
    };

    #[test]
    fn only_a_valid_path_prefix_reaches_the_handoff_url() {
        assert_eq!(handoff_prefix(Some("/acme/")), "/acme");
        assert_eq!(handoff_prefix(None), "");
        for bad in ["//evil.example", "/a/b", "acme", "/a?b", "/@evil"] {
            assert_eq!(handoff_prefix(Some(bad)), "", "`{bad}`");
        }
    }

    #[test]
    fn a_port_routed_org_lands_on_its_own_port() {
        let env = Some("9000".to_owned());
        assert_eq!(
            handoff_port_suffix(Some(8443), env.clone(), Some("ops:8080")),
            ":8443"
        );
        assert_eq!(handoff_port_suffix(None, env, Some("ops:8080")), ":9000");
        assert_eq!(handoff_port_suffix(None, None, Some("ops:8080")), ":8080");
        assert_eq!(handoff_port_suffix(Some(443), None, Some("ops:8080")), "");
        // A non-digit "port" cannot smuggle another host into the URL.
        for bad in ["ops:@evil.com", "[::1]:@evil.com", "ops:1@evil.com:2"] {
            assert_eq!(handoff_port_suffix(None, None, Some(bad)), "", "{bad}");
        }
        // An IPv6 host's colons are not a port.
        assert_eq!(handoff_port_suffix(None, None, Some("[::1]")), "");
        assert_eq!(handoff_port_suffix(None, None, Some("[::1]:8080")), ":8080");
    }
}

/// These exercise `sanitize_next` — the function the login
/// handler actually calls, whose result reaches `Redirect::to` — and
/// not the public `urls::url_has_allowed_host_and_scheme` helper,
/// which this codebase never calls and which the original fix went
/// into.
#[cfg(test)]
mod sanitize_next_tests {
    use super::sanitize_next;

    #[test]
    fn a_backslash_the_browser_rewrites_is_refused() {
        // Each reaches the network as protocol-relative `//evil…`
        // after the browser's `\` → `/` rewrite (WHATWG URL 4.4),
        // while starting with `/` in the source text.
        for hostile in [
            "/\\evil.example/x",
            "/\\\\evil.example/x",
            "\\/evil.example/x",
            "/%5Cevil.example/x",
        ] {
            assert_eq!(
                sanitize_next(Some(hostile)),
                "/",
                "`{hostile}` must not reach Location",
            );
        }
    }

    #[test]
    fn the_classic_shapes_are_still_refused() {
        for hostile in [
            "//evil.example/x",
            "https://evil.example",
            "javascript:1",
            // The browser strips TAB, CR and LF while parsing a URL
            // (WHATWG URL 4.1), so each of these leaves as the
            // protocol-relative `//evil.example`.
            "/\x09/evil.example/x",
            "/\x0d/evil.example/x",
            "/\x0a/evil.example/x",
        ] {
            assert_eq!(sanitize_next(Some(hostile)), "/", "{hostile}");
        }
        assert_eq!(sanitize_next(None), "/");
    }

    #[test]
    fn an_ordinary_path_still_survives() {
        // The control: tightening must not send every operator to `/`
        // after login, which would pass the assertions above.
        for ok in ["/orgs", "/orgs/acme/edit", "/orgs?page=2&q=a"] {
            assert_eq!(sanitize_next(Some(ok)), ok, "{ok} should survive");
        }
    }

    /// `/logout` answers only POST; `/logout-help` is a page like any other.
    #[test]
    fn a_sign_in_never_lands_on_login_or_logout() {
        for loops in ["/logout", "/login?next=%2F", "/login/totp"] {
            assert_eq!(sanitize_next(Some(loops)), "/", "{loops}");
        }
        assert_eq!(sanitize_next(Some("/logout-help")), "/logout-help");
    }
}

#[cfg(test)]
mod redirect_to_login_tests {
    use super::redirect_to_login;

    /// `next` is fully encoded and decodes back to the path it came from.
    #[test]
    fn next_round_trips_through_the_location() {
        let resp = redirect_to_login("/orgs/acme edit?tab=1&x=2");
        let loc = resp.headers()[axum::http::header::LOCATION]
            .to_str()
            .unwrap();
        assert_eq!(loc, "/login?next=%2Forgs%2Facme%20edit%3Ftab%3D1%26x%3D2");
        let next = loc.strip_prefix("/login?next=").unwrap();
        assert_eq!(
            crate::http::url_codec::url_decode(next),
            "/orgs/acme edit?tab=1&x=2"
        );
    }
}

#[cfg(test)]
mod sanitize_next_method_tests {
    use super::sanitize_next_for_method;
    use axum::http::Method;

    // Guard against the regression that made
    // a POST → /login?next=… → POST chain land on a 405.

    #[test]
    fn get_passes_through_unchanged() {
        assert_eq!(
            sanitize_next_for_method(&Method::GET, "/orgs/acme/edit"),
            "/orgs/acme/edit"
        );
        assert_eq!(
            sanitize_next_for_method(&Method::HEAD, "/anywhere"),
            "/anywhere"
        );
    }

    #[test]
    fn post_to_branding_rewrites_to_parent_edit() {
        assert_eq!(
            sanitize_next_for_method(&Method::POST, "/orgs/acme/edit/branding"),
            "/orgs/acme/edit"
        );
    }

    #[test]
    fn post_to_impersonate_rewrites_to_parent_edit() {
        assert_eq!(
            sanitize_next_for_method(&Method::POST, "/orgs/acme/impersonate"),
            "/orgs/acme/edit"
        );
    }

    #[test]
    fn post_to_edit_rewrites_to_get_edit_form() {
        assert_eq!(
            sanitize_next_for_method(&Method::POST, "/orgs/acme/edit"),
            "/orgs/acme/edit"
        );
    }

    /// Every POST-only route lands on the page its form is on.
    #[test]
    fn a_form_route_leads_back_to_its_page() {
        for (post, page) in [
            ("/orgs/prewarm", "/orgs"),
            ("/orgs/migrate", "/orgs"),
            ("/orgs/new", "/orgs/new"),
            ("/orgs/test-connection", "/orgs/new"),
            ("/orgs/provision/7/resume", "/orgs/provision/7"),
            ("/orgs/acme/hosts/add", "/orgs/acme/hosts"),
            ("/orgs/acme/hosts/toggle", "/orgs/acme/hosts"),
            ("/orgs/acme/purge", "/orgs/acme/edit"),
            ("/orgs/acme/setup", "/orgs/acme/edit"),
            ("/operators", "/operators"),
            ("/operators/3/reset-password", "/operators"),
            ("/account/totp/disable", "/account/totp"),
            ("/change-password", "/change-password"),
            ("/sso-shared/2/edit", "/sso-shared/2/edit"),
            ("/sso-shared/2/email-link", "/sso-shared"),
            ("/db-servers/main/edit", "/db-servers/main/edit"),
            ("/db-servers/main/delete", "/db-servers"),
        ] {
            assert_eq!(super::page_of(post), page, "{post}");
            assert_eq!(sanitize_next_for_method(&Method::POST, post), page);
        }
    }

    #[test]
    fn unknown_post_path_falls_back_to_root() {
        assert_eq!(
            sanitize_next_for_method(&Method::POST, "/some/random/post"),
            "/"
        );
    }

    #[test]
    fn query_string_dropped_from_rewrite_target() {
        // Operator submitted a form with extra query — we don't
        // try to preserve it across the rewrite. The point is
        // that they land on a GET-able page, not that we
        // re-execute the form.
        assert_eq!(
            sanitize_next_for_method(&Method::POST, "/orgs/acme/impersonate?return=foo"),
            "/orgs/acme/edit"
        );
    }
}

#[cfg(test)]
mod opbrand_tests {
    use super::{LocalLogo, OpBrand};
    #[cfg(feature = "config")]
    use crate::config::BrandSettings;
    use std::fs;

    /// Hardcoded fallback values when nothing is configured.
    #[test]
    fn defaults_match_documented_values() {
        let b = OpBrand::defaults();
        assert_eq!(b.name, "Rustango");
        assert_eq!(b.theme_mode, "auto");
        assert!(b.tagline.is_none());
        assert!(b.primary_color.is_none());
        assert!(matches!(b.logo, super::OpLogo::Builtin));
    }

    /// Within one source `logo_url` wins; empty values count as unset.
    #[test]
    fn logo_source_pick_prefers_the_url() {
        use super::LogoSource;
        use std::path::Path;
        let url = LogoSource::Url("https://cdn.example/l.png".into());
        let file = LogoSource::Path("logo.png".into());
        let pick = |u, p: Option<&str>| LogoSource::pick(u, p.map(Path::new));
        assert_eq!(
            pick(Some("https://cdn.example/l.png"), Some("logo.png")),
            Some(url)
        );
        assert_eq!(pick(Some(""), Some("logo.png")), Some(file));
        assert_eq!(pick(None, Some("")), None);
    }

    /// The upload's type check applies: SVG is refused, PNG is served
    /// under a content-hashed URL.
    #[test]
    fn local_logo_reads_with_the_upload_checks() {
        let dir = tempfile::tempdir().unwrap();
        let svg = dir.path().join("l.svg");
        fs::write(&svg, b"<svg/>").unwrap();
        assert!(LocalLogo::read(&svg).is_err());
        let png = dir.path().join("L.PNG");
        fs::write(&png, b"png-bytes").unwrap();
        let logo = LocalLogo::read(&png).unwrap();
        assert_eq!(logo.content_type, "image/png");
        assert_eq!(logo.route, "/__static__/brand-logo.png");
        assert!(logo.src().starts_with("/__static__/brand-logo.png?v="));
    }

    /// Only a regular file is read: a FIFO or device would block boot.
    #[test]
    fn local_logo_refuses_a_non_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        let not_a_file = dir.path().join("logo.png");
        fs::create_dir(&not_a_file).unwrap();
        assert!(LocalLogo::read(&not_a_file).is_err());
    }

    /// A matching `If-None-Match` gets a bodiless 304 with the same ETag.
    #[test]
    fn local_logo_answers_if_none_match() {
        use axum::http::{header, HeaderMap, StatusCode};
        let dir = tempfile::tempdir().unwrap();
        let png = dir.path().join("l.png");
        fs::write(&png, b"png-bytes").unwrap();
        let logo = LocalLogo::read(&png).unwrap();
        let fresh = logo.response(&HeaderMap::new());
        assert_eq!(fresh.status(), StatusCode::OK);
        let etag = fresh.headers()[header::ETAG].clone();
        let mut h = HeaderMap::new();
        h.insert(header::IF_NONE_MATCH, etag.clone());
        let cached = logo.response(&h);
        assert_eq!(cached.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(cached.headers()[header::ETAG], etag);
        h.insert(header::IF_NONE_MATCH, "\"stale\"".parse().unwrap());
        assert_eq!(logo.response(&h).status(), StatusCode::OK);
    }

    /// `BrandSettings` overrides the defaults — but the function
    /// stays pure (no env reads), so the test doesn't need to
    /// poke `std::env::set_var` (forbidden by workspace lint).
    #[cfg(feature = "config")]
    #[test]
    fn apply_brand_settings_overrides_defaults() {
        let mut b = OpBrand::defaults();
        let mut s = BrandSettings::default();
        s.name = Some("Acme Operator".into());
        s.tagline = Some("(prod)".into());
        s.primary_color = Some("#ff8800".into());
        s.theme_mode = Some("dark".into());
        OpBrand::apply_brand_settings(&mut b, &s);
        assert_eq!(b.name, "Acme Operator");
        assert_eq!(b.tagline.as_deref(), Some("(prod)"));
        assert_eq!(b.primary_color.as_deref(), Some("#ff8800"));
        assert_eq!(b.theme_mode, "dark");
    }

    /// Empty strings in TOML don't override (different from
    /// "explicitly absent" — a user typing `name = ""` almost
    /// certainly meant the default, not the empty string).
    #[cfg(feature = "config")]
    #[test]
    fn apply_brand_settings_empty_strings_skip() {
        let mut b = OpBrand::defaults();
        let original = b.name.clone();
        let mut s = BrandSettings::default();
        s.name = Some(String::new());
        OpBrand::apply_brand_settings(&mut b, &s);
        assert_eq!(b.name, original);
    }

    /// Invalid hex colors are dropped, not propagated. Matches the
    /// older `from_env` behavior — bad input falls through to
    /// the default.
    #[cfg(feature = "config")]
    #[test]
    fn apply_brand_settings_rejects_bad_hex() {
        let mut b = OpBrand::defaults();
        let mut s = BrandSettings::default();
        s.primary_color = Some("not-a-color".into());
        OpBrand::apply_brand_settings(&mut b, &s);
        assert!(b.primary_color.is_none());
    }

    /// Invalid theme_mode values are dropped — the validator
    /// only accepts `auto` / `light` / `dark`.
    #[cfg(feature = "config")]
    #[test]
    fn apply_brand_settings_rejects_bad_theme_mode() {
        let mut b = OpBrand::defaults();
        let original = b.theme_mode.clone();
        let mut s = BrandSettings::default();
        s.theme_mode = Some("midnight".into());
        OpBrand::apply_brand_settings(&mut b, &s);
        assert_eq!(b.theme_mode, original);
    }
}

#[cfg(all(test, feature = "sqlite"))]
mod session_lifetime_tests {
    use super::*;
    use std::time::Duration;
    use tower::ServiceExt as _;

    /// `operator_session_ttl` ends a console session that many seconds
    /// after sign-in, though its idle deadline has not passed.
    #[tokio::test]
    async fn the_operator_session_ttl_caps_a_console_session() {
        let pool = Pool::connect("sqlite::memory:").await.unwrap();
        crate::testkit::create_tables_for::<auth::Operator>(&pool)
            .await
            .unwrap();
        let mut op = auth::Operator {
            id: crate::sql::Auto::default(),
            username: "op".into(),
            password_hash: "$hash".into(),
            active: true,
            created_at: Utc::now(),
            password_changed_at: None,
            sessions_revoked_at: None,
        };
        op.insert(&pool).await.unwrap();
        let secret = SessionSecret::from_bytes(b"operator-console-ttl-secret-32b!".to_vec());
        let pools = Arc::new(TenantPools::new(pool.as_sqlite().unwrap().clone()));
        let mut routes = crate::tenancy::RouteConfig::default();
        routes.operator_session_ttl = Duration::from_secs(60);
        let app = OperatorConsole::new(pools, secret.clone())
            .read_only()
            .routes(&routes)
            .router_unlogged();
        let now = Utc::now().timestamp();
        let status = |signed_in_ago: i64| {
            let payload = SessionPayload {
                oid: op.id.get().copied().unwrap(),
                exp: now + 600,
                iat: now - signed_in_ago,
                pwf: session::PasswordFingerprint::of(&secret, &op.password_hash),
            };
            let req = axum::http::Request::get("/change-password")
                .header(
                    header::COOKIE,
                    format!("{COOKIE_NAME}={}", session::encode(&secret, &payload)),
                )
                .body(Body::empty())
                .unwrap();
            let app = app.clone();
            async move { app.oneshot(req).await.unwrap().status() }
        };
        assert_eq!(status(10).await, StatusCode::OK);
        assert!(status(120).await.is_redirection(), "outlived the 60 s ttl");
    }

    /// A renewal never moves the deadline past the configured lifetime.
    #[test]
    fn renewal_stays_inside_the_lifetime() {
        let now = Utc::now().timestamp();
        let p = SessionPayload {
            oid: 1,
            // An older cookie's far deadline.
            exp: now + 600,
            iat: now - 50,
            pwf: session::PasswordFingerprint::of(
                &SessionSecret::from_bytes(b"operator-console-ttl-secret-32b!".to_vec()),
                "$h",
            ),
        };
        let renewed = p.renewed_within(60).expect("stale");
        assert!(
            renewed.exp <= p.iat + 60,
            "{} > {}",
            renewed.exp,
            p.iat + 60
        );
        assert_eq!(
            session::lifetime_secs(Duration::from_secs(7 * 86_400)),
            12 * 3600
        );
    }
}

#[cfg(all(test, feature = "sqlite", feature = "testkit"))]
mod unsaved_operator_tests {
    use super::*;
    use crate::orm::audit::AuditLog;
    use crate::sql::Auto;

    fn operator(id: Auto<i64>) -> auth::Operator {
        auth::Operator {
            id,
            username: "ghost".into(),
            password_hash: "x".into(),
            active: true,
            created_at: Utc::now(),
            password_changed_at: None,
            sessions_revoked_at: None,
        }
    }

    async fn audit_rows(pool: &Pool) -> usize {
        use crate::sql::FetcherPool as _;
        AuditLog::objects().fetch(pool).await.unwrap().len()
    }

    /// An operator never saved must not leave an audit row for operator 0.
    #[tokio::test]
    async fn an_unsaved_operator_writes_no_audit_row() {
        let pool = Pool::connect("sqlite::memory:").await.unwrap();
        crate::testkit::create_tables_for::<AuditLog>(&pool)
            .await
            .unwrap();
        let r = record_registry_audit(
            &pool,
            "rustango_orgs",
            "acme",
            &operator(Auto::Unset),
            "edit",
            Map::new(),
        )
        .await;
        assert!(matches!(r, Err(UnsavedRow { .. })), "{r:?}");
        assert_eq!(audit_rows(&pool).await, 0);

        record_registry_audit(
            &pool,
            "rustango_orgs",
            "acme",
            &operator(Auto::Set(3)),
            "edit",
            Map::new(),
        )
        .await
        .unwrap();
        assert_eq!(audit_rows(&pool).await, 1);
    }

    #[test]
    fn an_unsaved_operator_is_a_500_not_operator_zero() {
        let resp = operator_id(&operator(Auto::Unset)).expect_err("unsaved");
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(operator_id(&operator(Auto::Set(3))).ok(), Some(3));
    }
}
