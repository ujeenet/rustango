//! Tenant-admin SSO — multi-provider OpenID Connect / social OAuth login
//! (`admin-sso` feature).
//!
//! Reuses the shared handshake core in [`crate::admin::sso`]
//! ([`build_provider`](crate::auth::sso::build_provider), flow sealing) and mints the tenant session
//! (`rustango_tenant_session`) for the tenant user linked to the IdP
//! subject ([`crate::auth::sso::link`]). Sign-up follows the provider's `signup_mode` (default closed).
//!
//! Providers are rows, managed from the admin UI: each tenant's own
//! [`crate::admin::sso_provider::SsoProvider`] table (per-tenant, granular)
//! merged with the registry-wide [`SharedSsoProvider`] set (operator-defined,
//! offered to all tenants). On a slug clash the tenant's row wins. Each
//! provider's client secret is stored encrypted (`Cast<EncryptedString>`)
//! and decrypted only at login. `{login}/sso/{slug}` starts the handshake
//! for one provider.

use crate::auth::sso::link::{LinkSource, ProviderKey};
use crate::auth::sso::policy::{
    EffectivePolicy, LoginPage, LoginPages, PolicyError, SharedOverride, TenantSettings,
};
use crate::auth::sso::provider::{load_rows, lookup_row, resolve_row, Lookup, ResolvedProvider};
use crate::auth::sso::{ProviderButton, SsoError, SsoProvider};
use crate::core::tenant::TenantSlug;
use crate::query::QuerySet;
use crate::sql::{Auto, Pool};

use crate::auth::sso::policy::{
    admit, refuse, AdmitRequest, Admitted, Denied, Identity, Refusal, RefusalContext, Surface,
};

// The tenant admin's own SSO login.
#[cfg(feature = "admin-sso")]
use crate::auth::sso::link::signal_refused;
#[cfg(feature = "admin-sso")]
use crate::auth::sso::{
    build_provider_for, finish_handshake, open_flow, seal_flow, CallbackParams, FlowPurpose,
    FlowScope, NoCode, SSO_FLOW_COOKIE,
};
#[cfg(feature = "admin-sso")]
use crate::orm::signals::auth::{
    meta_from_parts, send_user_login_failed, AuthFailureReason, UserLoginFailedContext,
};
#[cfg(feature = "admin-sso")]
use axum::{
    http::{header, request::Parts, HeaderValue},
    response::{IntoResponse, Redirect, Response},
};

/// The auth-signal `source` for a tenant console SSO sign-in.
#[cfg(feature = "admin-sso")]
const SIGNAL_SOURCE: &str = super::console_access::SSO_SIGNAL_SOURCE;

/// The `?sso_error=` of every refused sign-in: the rule stays server-side.
pub(crate) const REFUSED: &str = "nouser";
/// The `?sso_error=` of a sign-in the console's access rule refused.
#[cfg(feature = "admin-sso")]
const NO_ACCESS: &str = "no_access";

/// The `?sso_error=` of a sign-up that waits for approval.
pub(crate) const PENDING: &str = "pending";

/// SSO start params: where to land after sign-in, sealed into the flow.
#[cfg(feature = "admin-sso")]
#[derive(serde::Deserialize, Default)]
struct BeginParams {
    next: Option<String>,
}

#[cfg(feature = "admin-sso")]
use super::console_access::{ConsoleAccess, ConsoleRefused, ConsoleSignIn};
#[cfg(feature = "admin-sso")]
use super::impersonation_handoff::JtiBlacklist;
#[cfg(feature = "admin-sso")]
use super::member_auth;
#[cfg(feature = "admin-sso")]
use super::routes::RouteConfig;
#[cfg(feature = "admin-sso")]
use super::tenant_console::SessionSecret;
#[cfg(feature = "admin-sso")]
use crate::core::tenant::Org;

/// A registry-wide SSO provider offered to **every** tenant — the shared
/// counterpart of the per-tenant [`crate::admin::sso_provider::SsoProvider`].
///
/// An operator defines a provider once (in the operator console) and it
/// appears on every tenant's login page. Same fields as the per-tenant
/// model; `scope = "registry"` puts the table in the registry database and
/// hides it from tenant admins (only operators manage the shared set). When
/// a tenant configures a provider with the same `slug`, the tenant's row
/// takes precedence on that tenant's login page.
#[derive(crate::Model, Debug, Clone)]
#[rustango(
    table = "rustango_shared_sso_providers",
    app = "tenancy",
    access = "admin_only",
    scope = "registry",
    admin(
        list_display = "slug, label, kind, enabled, sort_order",
        ordering = "sort_order",
        readonly_fields = "created_at, updated_at",
        formfield_overrides = "client_secret: password",
    )
)]
#[non_exhaustive]
pub struct SharedSsoProvider {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 64, unique)]
    #[rustango(
        help_text = "Short id in this provider's URLs, e.g. `google`: the IdP sends users back to `<login>/sso/<slug>/callback`. Unique; a new slug means a new callback URL at the IdP."
    )]
    #[rustango(verbose_name = "Slug")]
    pub slug: String,
    #[rustango(max_length = 150)]
    #[rustango(help_text = "Text on the sign-in button, e.g. `Sign in with Google`.")]
    #[rustango(verbose_name = "Button label")]
    pub label: String,
    #[rustango(max_length = 32)]
    #[rustango(
        help_text = "`google`, `microsoft`, `github`, `gitlab` or `discord` for a built-in provider, or `oidc` for any other OpenID Connect provider (then fill in the issuer URL)."
    )]
    #[rustango(verbose_name = "Provider kind")]
    pub kind: String,
    #[rustango(max_length = 255)]
    #[rustango(
        help_text = "Only for `oidc`: the issuer URL, e.g. `https://<org>.okta.com` or `https://<host>/realms/<realm>`. The endpoints are read from `<issuer>/.well-known/openid-configuration`; for Microsoft Entra ID use the `microsoft` kind."
    )]
    #[rustango(verbose_name = "Issuer URL")]
    pub issuer_url: Option<String>,
    #[rustango(max_length = 255)]
    #[rustango(
        help_text = "Client ID (application ID) from your identity provider's app registration."
    )]
    #[rustango(verbose_name = "Client ID")]
    pub client_id: String,
    /// The OAuth2 client secret, **encrypted at rest** (see
    /// [`crate::admin::sso_provider::SsoProvider::client_secret`]).
    #[rustango(max_length = 1024)]
    #[rustango(
        help_text = "Client secret from the same app registration. Stored encrypted with `RUSTANGO_SECRET_KEY`."
    )]
    #[rustango(verbose_name = "Client secret")]
    pub client_secret: crate::orm::casts::Cast<crate::orm::casts::EncryptedString>,
    #[rustango(default = "true")]
    #[rustango(help_text = "Show this provider's button on the sign-in page.")]
    #[rustango(verbose_name = "Enabled")]
    pub enabled: bool,
    #[rustango(default = "0")]
    #[rustango(help_text = "Button order on the sign-in page; lower numbers come first.")]
    #[rustango(verbose_name = "Sort order")]
    pub sort_order: i32,
    #[rustango(max_length = 255)]
    #[rustango(
        help_text = "OAuth scopes, space separated, e.g. `openid email profile`. Empty: the kind's default scopes."
    )]
    #[rustango(verbose_name = "Scopes")]
    pub scopes: Option<String>,
    /// See [`SsoProvider::allow_email_link`].
    #[rustango(default = "false")]
    #[rustango(
        help_text = "Security: in every tenant, link a first-time sign-in to the existing account with the same verified email; that account's password stops working, its sessions end, its API keys are deleted and its agent keys are turned off. Never a superuser or a user with any role or permission."
    )]
    #[rustango(verbose_name = "Allow email linking")]
    pub allow_email_link: bool,
    // The access policy: see the same fields on `SsoProvider`.
    #[rustango(max_length = 2000)]
    #[rustango(
        help_text = "Security: only users whose verified email is in these domains may sign in. Comma or newline list: `client.org` is that domain only, `*.client.org` its subdomains only. Empty: any domain."
    )]
    #[rustango(verbose_name = "Allowed email domains")]
    pub allowed_email_domains: Option<String>,
    #[rustango(max_length = 2000)]
    #[rustango(
        help_text = "Users with an email in these domains never sign in, even if the allowed list has them. Same format as the allowed list."
    )]
    #[rustango(verbose_name = "Blocked email domains")]
    pub blocked_email_domains: Option<String>,
    #[rustango(max_length = 1000)]
    #[rustango(
        help_text = "Microsoft Entra directory (tenant) IDs allowed to sign in, comma separated, read from a verified id_token. Empty: any Entra directory can sign in through a `microsoft` provider."
    )]
    #[rustango(verbose_name = "Allowed Microsoft directories")]
    pub allowed_idp_tenants: Option<String>,
    #[rustango(max_length = 1000)]
    #[rustango(
        help_text = "Google Workspace domains (the `hd` claim) allowed to sign in, comma separated, e.g. `client.org`."
    )]
    #[rustango(verbose_name = "Allowed Google Workspace domains")]
    pub allowed_hosted_domains: Option<String>,
    #[rustango(default = "'{}'")]
    #[rustango(
        help_text = "JSON object of claims a sign-in must carry, each holding one of its values: `{\"roles\": [\"App.User\"]}`. `{}`: no claim is required."
    )]
    #[rustango(verbose_name = "Required claims")]
    pub required_claims: serde_json::Value,
    #[rustango(
        max_length = 16,
        choices = "closed:Closed, invite_only:Invite only, allowlist:Allowlist, open:Open"
    )]
    #[rustango(
        help_text = "Security: who gets a new account at first sign-in: `closed` (no one), `invite_only` (an invite for the email), `allowlist` (an invite for the email or its domain) or `open` (anyone the sign-in rules let in). Empty: the sign-in page's default."
    )]
    #[rustango(verbose_name = "Sign-up mode")]
    pub signup_mode: Option<String>,
    /// `required`: a new account waits, inactive, until approved.
    #[rustango(max_length = 16, choices = "none:No approval, required:Required")]
    #[rustango(
        help_text = "Security: `required` keeps an SSO sign-up inactive, with its roles held, until someone with `sso.approve_signup` approves it. Empty: no approval."
    )]
    #[rustango(verbose_name = "Sign-up approval")]
    pub signup_approval: Option<String>,
    #[rustango(max_length = 1000)]
    #[rustango(
        help_text = "Tenant roles a new user gets, comma separated, e.g. `Viewer`. An invite with roles replaces them."
    )]
    #[rustango(verbose_name = "Default roles")]
    pub default_roles: Option<String>,
    #[rustango(default = "'{}'")]
    #[rustango(
        help_text = "JSON object from an IdP group or app role to tenant roles: `{\"Admins\": \"Editor\"}` or `{\"Admins\": [\"Editor\", \"Viewer\"]}`."
    )]
    #[rustango(verbose_name = "Role map")]
    pub role_map: serde_json::Value,
    #[rustango(max_length = 255)]
    #[rustango(help_text = "Claims the role map reads, comma separated. Empty: `groups,roles`.")]
    #[rustango(verbose_name = "Role claims")]
    pub role_claims: Option<String>,
    #[rustango(default = "false")]
    #[rustango(
        help_text = "Apply the role map at every sign-in, not only the first. Only roles named in the role map are added or removed."
    )]
    #[rustango(verbose_name = "Sync roles at every sign-in")]
    pub sync_roles_on_login: bool,
    #[rustango(
        max_length = 24,
        default = "'email_local'",
        choices = "email_local:Email local part, email:Email, preferred_username:Preferred username"
    )]
    #[rustango(
        help_text = "Where a new user's username comes from: the email's local part, the whole email, or the IdP's `preferred_username` (falls back to the local part)."
    )]
    #[rustango(verbose_name = "Username from")]
    pub username_from: String,
    #[rustango(
        max_length = 16,
        default = "'suffix'",
        choices = "suffix:Add a suffix, refuse:Refuse"
    )]
    #[rustango(
        help_text = "What happens when that username is taken: add a short suffix, or refuse the sign-up."
    )]
    #[rustango(verbose_name = "When the username is taken")]
    pub username_clash: String,
    #[rustango(default = "false")]
    #[rustango(
        help_text = "Update the user's name and email from the IdP at every sign-in. Never for a superuser."
    )]
    #[rustango(verbose_name = "Sync name and email")]
    pub sync_profile: bool,
    #[rustango(default = "false")]
    #[rustango(
        help_text = "Security: with email linking on, also link users who hold any role or permission. A superuser is never linked by email."
    )]
    #[rustango(verbose_name = "Allow email linking for staff")]
    pub allow_email_link_staff: bool,
    #[rustango(default = "false")]
    #[rustango(
        help_text = "Users linked through this provider may not sign in with a password, even while the provider is off."
    )]
    #[rustango(verbose_name = "Sign-in only through SSO")]
    pub sso_only: bool,
    #[rustango(
        help_text = "After this many days without use, `sso-deactivate-idle` turns off the users this provider signed up who cannot use a password: SSO only here, or password login off for the tenant. Empty: never."
    )]
    #[rustango(verbose_name = "Deactivate after idle days")]
    pub auto_deactivate_after_days: Option<i32>,
    #[rustango(
        help_text = "Longest session, in seconds, after a sign-in through this provider. Empty: the normal session length."
    )]
    #[rustango(verbose_name = "Session length (seconds)")]
    pub session_ttl_secs: Option<i64>,
    #[rustango(
        help_text = "Longest session, in seconds, for a superuser who signs in through this provider. Empty: the normal session length."
    )]
    #[rustango(verbose_name = "Superuser session length (seconds)")]
    pub superuser_session_ttl_secs: Option<i64>,
    #[rustango(max_length = 255)]
    #[rustango(
        help_text = "Sign-in pages that offer this provider, comma separated: `tenant_admin` (the tenant admin login), `member` (the member login) or a name your app uses. A tenant's override can narrow it. Empty: every page."
    )]
    #[rustango(verbose_name = "Sign-in pages")]
    pub pages: Option<String>,
    #[rustango(default = "false")]
    #[rustango(
        help_text = "Send every tenant's sign-in through the one central SSO host (`[tenancy] sso_central_host`), so the IdP needs only `https://<central host>/sso/<slug>/callback`."
    )]
    #[rustango(verbose_name = "Central callback")]
    pub central_callback: bool,
    #[rustango(auto_now_add)]
    #[rustango(help_text = "When the row was created. Set by the database.")]
    #[rustango(verbose_name = "Created at")]
    pub created_at: Auto<chrono::DateTime<chrono::Utc>>,
    #[rustango(auto_now)]
    #[rustango(help_text = "When the row last changed. Set on every save.")]
    #[rustango(verbose_name = "Updated at")]
    pub updated_at: Auto<chrono::DateTime<chrono::Utc>>,
}

impl SharedSsoProvider {
    /// An unsaved, enabled provider labelled `slug`; every policy field at
    /// its column default.
    #[must_use]
    pub fn new(
        slug: impl Into<String>,
        kind: impl Into<String>,
        client_id: impl Into<String>,
        client_secret: impl Into<String>,
    ) -> Self {
        let slug = slug.into();
        Self {
            id: Auto::Unset,
            label: slug.clone(),
            slug,
            kind: kind.into(),
            issuer_url: None,
            client_id: client_id.into(),
            client_secret: crate::orm::casts::Cast::new(client_secret.into()),
            enabled: true,
            sort_order: 0,
            scopes: None,
            allow_email_link: false,
            allowed_email_domains: None,
            blocked_email_domains: None,
            allowed_idp_tenants: None,
            allowed_hosted_domains: None,
            required_claims: serde_json::json!({}),
            signup_mode: None,
            signup_approval: None,
            default_roles: None,
            role_map: serde_json::json!({}),
            role_claims: None,
            sync_roles_on_login: false,
            username_from: "email_local".into(),
            username_clash: "suffix".into(),
            sync_profile: false,
            allow_email_link_staff: false,
            sso_only: false,
            central_callback: false,
            auto_deactivate_after_days: None,
            session_ttl_secs: None,
            superuser_session_ttl_secs: None,
            pages: None,
            created_at: Auto::Unset,
            updated_at: Auto::Unset,
        }
    }
}

inventory::submit! {
    crate::admin::derived_fields::AdminDerivedField {
        table: "rustango_shared_sso_providers",
        derive: crate::auth::sso::policy::admin_normalise,
    }
}

// A shared row decides sign-in for every tenant.
crate::auth::object_permissions::register_framework_object_permission!(
    "rustango_shared_sso_providers",
    "add",
    crate::auth::object_permissions::superuser_only
);
crate::auth::object_permissions::register_framework_object_permission!(
    "rustango_shared_sso_providers",
    "change",
    crate::auth::object_permissions::superuser_only
);
crate::auth::object_permissions::register_framework_object_permission!(
    "rustango_shared_sso_providers",
    "delete",
    crate::auth::object_permissions::superuser_only
);
crate::auth::object_permissions::register_framework_object_permission!(
    "rustango_shared_sso_providers",
    "view",
    crate::auth::object_permissions::superuser_only
);

/// One provider resolved for a tenant sign-in: the row, its link key, the
/// pages it is offered on and the policy the sign-in runs under (the
/// provider, a tenant override of a shared provider, the tenant settings).
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct TenantProvider {
    /// The row, with its decrypted secret: server side only.
    pub resolved: ResolvedProvider,
    pub key: ProviderKey,
    /// The pages it is offered on, after a tenant override.
    pub pages: LoginPages,
    /// Before a surface's default sign-up mode: see
    /// [`EffectivePolicy::default_signup`].
    pub policy: EffectivePolicy,
    /// A shared row the tenant has an override row for.
    pub(crate) overridden: bool,
}

impl TenantProvider {
    /// For a member page: a shared row the tenant has no override row for
    /// never links by email.
    pub(crate) fn for_member(mut self) -> Self {
        if self.key.source() == LinkSource::Shared && !self.overridden {
            self.policy = self.policy.without_email_link();
        }
        self
    }
}

/// One tenant sign-in for [`admit_on`].
pub(crate) struct AdmitOn<'a> {
    pub org: &'a crate::core::tenant::Org,
    pub pool: &'a Pool,
    pub surface: Surface,
    /// The auth-signal `source`, e.g. `tenant_admin_sso`.
    pub signal_source: &'static str,
    pub slug: &'a str,
    pub key: &'a ProviderKey,
    pub policy: &'a EffectivePolicy,
    pub identity: &'a Identity,
    pub parts: &'a axum::http::request::Parts,
}

/// Why [`admit_on`] let nobody in.
pub(crate) enum NotAdmitted {
    /// A new account waits for approval; not audited as a refusal.
    Pending,
    /// A sign-in rule refused; already audited and signalled.
    Refused,
    /// Storage or another failure; logged.
    Failed,
}

/// Admit an IdP identity into a tenant: link, sign up or refuse. The core
/// every tenant callback shares, the central one too; a refusal is audited
/// and signalled here.
pub(crate) async fn admit_on(a: AdmitOn<'_>) -> Result<Admitted, NotAdmitted> {
    // The sign-up hooks see the tenant.
    let tenant = TenantSlug::of(a.org);
    let mut request =
        AdmitRequest::new(a.pool, a.surface, a.key, a.policy, a.identity).provider(a.slug);
    if let Some(t) = &tenant {
        request = request.tenant(t);
    }
    match admit(request, &super::member_auth::TenantAccounts(a.pool)).await {
        Ok(admitted) => Ok(admitted),
        Err(Denied::Refused(Refusal::PendingApproval)) => Err(NotAdmitted::Pending),
        Err(Denied::Refused(r)) => {
            let ctx = RefusalContext {
                pool: a.pool,
                surface: a.surface,
                signal_source: a.signal_source,
                provider: a.slug,
                key: a.key,
                identity: a.identity,
                tenant: Some(a.org.slug.clone()),
                extensions: &a.parts.extensions,
                headers: &a.parts.headers,
                path: a.parts.uri.path(),
            };
            refuse(&ctx, &r).await;
            Err(NotAdmitted::Refused)
        }
        Err(e) => {
            tracing::error!(target: "rustango::tenancy::sso", tenant = %a.org.slug, slug = a.slug, "sso sign-in failed: {e}");
            Err(NotAdmitted::Failed)
        }
    }
}

/// Enabled providers for this tenant: its own [`SsoProvider`] rows merged
/// with the registry-wide [`SharedSsoProvider`] rows, sorted by
/// `sort_order`. The tenant's row wins on a slug clash, a disabled one too,
/// so a tenant can hide a shared provider. With `page`, only providers
/// offered there, after the tenant's [`SsoSharedOverride`] narrowed a shared
/// row's pages. `registry_pool = None`: the tenant's own rows only. Each
/// button links to `{login_base}/sso/{slug}`.
///
/// [`SsoSharedOverride`]: crate::auth::sso::policy::SsoSharedOverride
///
/// # Errors
/// A provider table could not be read: no partial list, so a tenant row
/// that hides a shared one is never skipped.
pub async fn list_providers(
    tenant_pool: &Pool,
    registry_pool: Option<&Pool>,
    page: Option<LoginPage>,
    login_base: &str,
) -> Result<Vec<ProviderButton>, crate::sql::ExecError> {
    let login_base = login_base.trim_end_matches('/');
    let tenant = load_rows(QuerySet::<SsoProvider>::new(), tenant_pool).await?;
    let shared = match registry_pool {
        Some(r) => load_rows(QuerySet::<SharedSsoProvider>::new(), r).await?,
        None => Vec::new(),
    };
    let tenant = tenant.into_iter().map(|r| (r, LinkSource::Tenant));
    let shared = shared.into_iter().map(|r| (r, LinkSource::Shared));
    let mut out = Vec::new();
    for (row, source) in merge(tenant, shared, |(r, _)| (&r.slug, r.sort_order, r.enabled)) {
        if let Some(page) = page {
            if !offered_on(tenant_pool, &row, source, page).await {
                continue;
            }
        }
        let url = format!("{login_base}/sso/{}", row.slug);
        out.push(ProviderButton::new(row.slug, row.label, url));
    }
    Ok(out)
}

/// Whether a merged row is offered on `page`. A shared row's pages are
/// narrowed by the tenant's override; one that cannot be read hides it.
async fn offered_on(
    tenant_pool: &Pool,
    row: &crate::auth::sso::provider::ProviderRow,
    source: LinkSource,
    page: LoginPage,
) -> bool {
    if !row.pages.serves(page) {
        return false;
    }
    if source != LinkSource::Shared {
        return true;
    }
    let key = ProviderKey::for_row(source, row.id, &row.kind, row.issuer_url.as_deref());
    match SharedOverride::peek(tenant_pool, &key, &row.slug).await {
        Ok(Some(ov)) => ov.pages.serves(page),
        Ok(None) => true,
        Err(e) => {
            tracing::error!(target: "rustango::tenancy::sso", slug = %row.slug, "shared override unreadable, provider hidden: {e}");
            false
        }
    }
}

/// Resolve one provider for a tenant sign-in: the tenant's own row first,
/// then the shared set (as [`list_providers`] merges them), with the policy
/// it runs under. `Ok(None)`: no enabled row, the tenant's row is disabled,
/// or the provider is not offered on `page`. Binds an unbound tenant
/// override of a shared row, as a sign-in does.
///
/// # Errors
/// [`SsoError::Config`] on a DB error, [`SsoError::Secret`] when the stored
/// secret cannot be decrypted.
pub async fn resolve_provider(
    tenant_pool: &Pool,
    registry_pool: Option<&Pool>,
    slug: &str,
    page: Option<LoginPage>,
    redirect_uri: String,
) -> Result<Option<TenantProvider>, SsoError> {
    let page = page.map(LoginPage::as_str);
    resolve_on_page(tenant_pool, registry_pool, slug, page, redirect_uri).await
}

/// [`resolve_provider`] for a page named in a signed token.
pub(crate) async fn resolve_on_page(
    tenant_pool: &Pool,
    registry_pool: Option<&Pool>,
    slug: &str,
    page: Option<&str>,
    redirect_uri: String,
) -> Result<Option<TenantProvider>, SsoError> {
    let Some((resolved, key)) =
        resolve_by_slug(tenant_pool, registry_pool, slug, redirect_uri).await?
    else {
        return Ok(None);
    };
    let ov = match key.source() {
        LinkSource::Shared => Some(SharedOverride::load(tenant_pool, &key, slug).await),
        _ => None,
    };
    let overridden = matches!(ov, Some(Ok(Some(_))));
    let pages = match &ov {
        Some(Ok(Some(o))) => resolved.pages.narrow(&o.pages),
        _ => resolved.pages.clone(),
    };
    if page.is_some_and(|p| !pages.serves_name(p)) {
        return Ok(None);
    }
    let settings = TenantSettings::load(tenant_pool).await;
    let policy = tenant_policy(&resolved, ov, &settings);
    Ok(Some(TenantProvider {
        resolved,
        key,
        pages,
        policy,
        overridden,
    }))
}

/// Enabled providers for this tenant's admin login page ([`list_providers`]
/// on the `tenant_admin` page). Each button links to
/// `{login_url}/sso/{slug}`. DB errors degrade to an empty list.
#[cfg(feature = "admin-sso")]
pub(crate) async fn list_enabled(
    tenant_pool: &Pool,
    registry_pool: &Pool,
    routes: &RouteConfig,
) -> Vec<ProviderButton> {
    list_providers(
        tenant_pool,
        Some(registry_pool),
        Some(LoginPage::TENANT_ADMIN),
        &routes.login_url,
    )
    .await
    .unwrap_or_else(|e| {
        tracing::error!(target: "rustango::tenancy::sso", "provider list: {e}");
        Vec::new()
    })
}

/// Pure merge: tenant rows first (they **win** on a slug clash, a disabled
/// one too), then the shared set; disabled rows dropped; sorted by
/// `sort_order`, ties in input order. `key`: `(slug, sort_order, enabled)`.
fn merge<T>(
    tenant: impl IntoIterator<Item = T>,
    shared: impl IntoIterator<Item = T>,
    key: impl Fn(&T) -> (&str, i32, bool),
) -> Vec<T> {
    let mut seen = std::collections::HashSet::new();
    let mut out: Vec<T> = Vec::new();
    for item in tenant.into_iter().chain(shared) {
        let (slug, _, enabled) = key(&item);
        if seen.insert(slug.to_owned()) && enabled {
            out.push(item);
        }
    }
    out.sort_by_key(|t| key(t).1);
    out
}

/// Resolve one provider by `slug` — the tenant's own table first, then the
/// registry-wide shared set — with its link key. `Ok(None)` when no enabled
/// row matches, or the tenant's own row for the slug is disabled.
async fn resolve_by_slug(
    tenant_pool: &Pool,
    registry_pool: Option<&Pool>,
    slug: &str,
    redirect_uri: String,
) -> Result<Option<(ResolvedProvider, ProviderKey)>, SsoError> {
    match lookup_row::<SsoProvider>(tenant_pool, slug, redirect_uri.clone()).await? {
        Lookup::Enabled(p) => {
            let key = p.key(LinkSource::Tenant);
            return Ok(Some((*p, key)));
        }
        // The tenant's row wins even when disabled: never the shared one.
        Lookup::Disabled => return Ok(None),
        Lookup::Missing => {}
    }
    let Some(registry_pool) = registry_pool else {
        return Ok(None);
    };
    Ok(
        resolve_row::<SharedSsoProvider>(registry_pool, slug, redirect_uri)
            .await?
            .map(|p| {
                let key = p.key(LinkSource::Shared);
                (p, key)
            }),
    )
}

/// The policy a tenant sign-in through `cfg` runs under: the provider, a
/// tenant override of a shared provider (`ov`, loaded for a shared row
/// only), then the tenant's settings. An unreadable override or settings
/// row refuses.
fn tenant_policy(
    cfg: &ResolvedProvider,
    ov: Option<Result<Option<SharedOverride>, PolicyError>>,
    settings: &Result<TenantSettings, PolicyError>,
) -> EffectivePolicy {
    let mut policy = cfg.effective_policy();
    if let Some(ov) = ov {
        policy = policy.shared_override(ov);
    }
    match settings {
        Ok(s) => policy.tenant(s),
        Err(e) => policy.tighten(Err(e.clone())),
    }
}

#[cfg(feature = "admin-sso")]
/// Derive the absolute per-provider callback URL for this tenant from the
/// request — tenants are host-based, so the redirect_uri is per-host +
/// per-slug: `{origin}{login_url}/sso/{slug}/callback`, on
/// [`external_origin`](crate::middleware::real_ip::external_origin).
fn derive_redirect(parts: &Parts, routes: &RouteConfig, slug: &str) -> Option<String> {
    let origin =
        crate::middleware::real_ip::external_origin(&parts.headers, &parts.extensions, &parts.uri)?;
    Some(format!(
        "{origin}{}",
        callback_path(&routes.login_url, slug)
    ))
}

#[cfg(feature = "admin-sso")]
/// The IdP callback path for `slug` under the tenant login path.
pub(crate) fn callback_path(login_url: &str, slug: &str) -> String {
    format!("{login_url}/sso/{slug}/callback")
}

#[cfg(feature = "admin-sso")]
/// The login page's text for `?sso_error=`: a fixed message for a known
/// code only, and after a refusal the tenant's own access-denied note.
pub(crate) async fn login_notice(
    tenant_pool: &Pool,
    query: Option<&str>,
) -> Option<(&'static str, Option<String>)> {
    let code = query?
        .split('&')
        .find_map(|p| p.strip_prefix("sso_error="))?;
    let notice = match code {
        REFUSED => "You can't sign in with this account. Ask your administrator for access.",
        NO_ACCESS => super::console_access::NO_ACCESS,
        "denied" => "The sign-in was cancelled.",
        "expired" | "callback" | "handshake" => "The sign-in did not finish. Please try again.",
        "config" | "disabled" => "This sign-in option is not available right now.",
        PENDING => "Your account is waiting for approval. You can sign in once it is approved.",
        _ => return None,
    };
    let note = if code == REFUSED || code == NO_ACCESS {
        super::console_access::denied_note(tenant_pool).await
    } else {
        None
    };
    Some((notice, note))
}

#[cfg(feature = "admin-sso")]
/// Set on the login page's automatic redirect; while it lives the page
/// shows instead, so a session that does not stick cannot loop.
pub(crate) const AUTO_COOKIE: &str = "rustango_sso_auto";

#[cfg(feature = "admin-sso")]
/// The [`AUTO_COOKIE`] header value under `cookie_path`, for 60 seconds.
pub(crate) fn auto_cookie(cookie_path: &str) -> String {
    format!(
        "{AUTO_COOKIE}=1; Path={cookie_path}; HttpOnly; SameSite=Lax; Max-Age=60{}",
        secure_suffix()
    )
}

#[cfg(feature = "admin-sso")]
/// Where the login page sends a visitor straight away: the tenant's
/// default provider, or the only one when the password form is hidden.
/// Never with `?local=1`, after an SSO error or with a flash message, so a
/// refused sign-in does not loop. `shown`: a flash message or a recent
/// automatic redirect.
pub(crate) fn auto_redirect(
    settings: &TenantSettings,
    providers: &[ProviderButton],
    query: Option<&str>,
    shown: bool,
) -> Option<String> {
    let pairs: Vec<&str> = query.unwrap_or("").split('&').collect();
    if shown
        || pairs
            .iter()
            .any(|p| *p == "local=1" || p.starts_with("sso_error="))
    {
        return None;
    }
    let pick = match &settings.default_provider {
        Some(slug) => providers.iter().find(|b| &b.slug == slug),
        None if !settings.shows_password_form(false) && providers.len() == 1 => providers.first(),
        None => None,
    };
    pick.map(|b| b.login_url.clone())
}

#[cfg(feature = "admin-sso")]
fn login_error(routes: &RouteConfig, code: &str) -> Response {
    Redirect::to(&format!("{}?sso_error={code}", routes.login_url)).into_response()
}

#[cfg(feature = "admin-sso")]
/// `"; Secure"`, empty on a named development tier so local-HTTP SSO
/// works — the framework's session-cookie posture (audit H2), same as
/// the tenant login cookie.
fn secure_suffix() -> &'static str {
    if crate::auth::signed_cookie::secure_cookies() {
        "; Secure"
    } else {
        ""
    }
}

#[cfg(feature = "admin-sso")]
/// The tenant console's flow cookie under `cookie_path`: `__Host-` on the
/// tenant's own host over HTTPS, the plain name under a path prefix.
fn flow_cookie(cookie_path: &str) -> crate::auth::sso::FlowCookie<'_> {
    crate::auth::sso::FlowCookie::new(
        SSO_FLOW_COOKIE,
        cookie_path,
        crate::auth::signed_cookie::secure_cookies(),
    )
}

#[cfg(feature = "admin-sso")]
fn set_cookie(resp: &mut Response, value: &str) {
    if let Ok(v) = HeaderValue::from_str(value) {
        resp.headers_mut().append(header::SET_COOKIE, v);
    }
}

#[cfg(feature = "admin-sso")]
/// `GET {login_url}/sso/{slug}` — start the tenant handshake for one
/// provider (tenant-owned or shared).
pub(super) async fn tenant_sso_begin(
    org: &Org,
    slug: &str,
    secret: &SessionSecret,
    tenant_pool: &Pool,
    registry_pool: &Pool,
    routes: &RouteConfig,
    cookie_path: &str,
    parts: &Parts,
) -> Response {
    let scope = crate::auth::sso::policy::org_throttle_scope(org);
    if let Err(refused) =
        crate::auth::sso::policy::throttle_check(&scope, &parts.extensions, &parts.headers).await
    {
        return refused;
    }
    let Some(redirect_uri) = derive_redirect(parts, routes, slug) else {
        return login_error(routes, "config");
    };
    let surface = Some(LoginPage::TENANT_ADMIN);
    let found = match resolve_provider(
        tenant_pool,
        Some(registry_pool),
        slug,
        surface,
        redirect_uri,
    )
    .await
    {
        Ok(Some(c)) => c,
        Ok(None) => return login_error(routes, "disabled"),
        Err(e) => {
            tracing::error!(target: "rustango::tenancy::sso", "begin resolve: {e}");
            return login_error(routes, "config");
        }
    };
    let params: BeginParams =
        serde_urlencoded::from_str(parts.uri.query().unwrap_or("")).unwrap_or_default();
    let next = super::admin::tenant_next(params.next.as_deref(), routes, cookie_path);
    use super::sso_central::{self as central, Purpose};
    match central::uses_central(registry_pool, found.key.source(), found.resolved.id).await {
        Ok(false) => {}
        Ok(true) => {
            return central::begin(central::Begin {
                org,
                slug,
                row: found.resolved.id,
                purpose: Purpose::TenantAdmin,
                page: LoginPage::TENANT_ADMIN.as_str(),
                login_path: routes.login_url.clone(),
                open_signup: false,
                shared: true,
                ttl_cap: super::admin::route_ttl(routes),
                next,
                secret,
                parts,
            })
            .unwrap_or_else(|why| login_error(routes, why.code(Purpose::TenantAdmin)));
        }
        Err(()) => return login_error(routes, "config"),
    }
    let provider = match build_provider_for(&found.resolved.sso, found.key.source()).await {
        Ok(p) => p,
        Err(e) => {
            tracing::error!(target: "rustango::tenancy::sso", "begin build: {e}");
            return login_error(routes, "config");
        }
    };
    let Some(tenant) = TenantSlug::of(org) else {
        return login_error(routes, "config");
    };
    let (url, mut flow) = provider.begin();
    flow.next = next;
    let sealed = seal_flow(
        &flow,
        FlowScope::for_tenant(FlowPurpose::TenantAdmin, &tenant, slug),
        secret.key(),
    );
    let mut resp = Redirect::to(&url).into_response();
    set_cookie(&mut resp, &flow_cookie(cookie_path).set(&sealed, 600));
    resp
}

#[cfg(feature = "admin-sso")]
/// `GET {login_url}/sso/{slug}/callback` — finish the handshake, sign in
/// the linked tenant user, mint the tenant session.
pub(super) async fn tenant_sso_callback(
    org: &Org,
    slug: &str,
    secret: &SessionSecret,
    rule: ConsoleAccess,
    tenant_pool: &Pool,
    registry_pool: &Pool,
    routes: &RouteConfig,
    cookie_path: &str,
    parts: &Parts,
) -> Response {
    let params: CallbackParams =
        serde_urlencoded::from_str(parts.uri.query().unwrap_or("")).unwrap_or_default();
    let (code, cb_state) = match params.code_and_state(slug) {
        Ok(got) => got,
        Err(NoCode::Denied) => return login_error(routes, "denied"),
        Err(NoCode::Incomplete) => return login_error(routes, "callback"),
    };
    let Some(sealed) = flow_cookie(cookie_path).read(&parts.headers) else {
        return login_error(routes, "expired");
    };
    let Some(tenant) = TenantSlug::of(org) else {
        return login_error(routes, "config");
    };
    let flow = match open_flow(
        sealed,
        FlowScope::for_tenant(FlowPurpose::TenantAdmin, &tenant, slug),
        secret.key(),
    ) {
        Ok(f) => f,
        Err(_) => return login_error(routes, "expired"),
    };
    let scope = crate::auth::sso::policy::org_throttle_scope(org);
    let door = login_door(org, SIGNAL_SOURCE, parts);
    let attempt = match crate::auth::sso::policy::throttle_begin(
        &scope,
        &door,
        &parts.extensions,
        &parts.headers,
    )
    .await
    {
        Ok(a) => a,
        Err(refused) => return refused,
    };
    // Claimed only past the throttle, so a throttled callback can be retried.
    if !crate::auth::sso::claim_flow(&flow) {
        return login_error(routes, "expired");
    }
    let Some(redirect_uri) = derive_redirect(parts, routes, slug) else {
        return login_error(routes, "config");
    };
    let surface = Some(LoginPage::TENANT_ADMIN);
    let found = match resolve_provider(
        tenant_pool,
        Some(registry_pool),
        slug,
        surface,
        redirect_uri,
    )
    .await
    {
        Ok(Some(c)) => c,
        Ok(None) => return login_error(routes, "disabled"),
        Err(e) => {
            tracing::error!(target: "rustango::tenancy::sso", "callback resolve: {e}");
            return login_error(routes, "config");
        }
    };
    let key = &found.key;
    let provider = match build_provider_for(&found.resolved.sso, key.source()).await {
        Ok(p) => p,
        Err(e) => {
            tracing::error!(target: "rustango::tenancy::sso", "callback build: {e}");
            return login_error(routes, "config");
        }
    };
    let handshake = finish_handshake(&provider, &flow, &code, &cb_state, attempt, &door).await;
    let (identity, attempt) = match handshake {
        Ok(done) => done,
        Err(e) => {
            tracing::warn!(target: "rustango::tenancy::sso", "handshake: {e}");
            return login_error(routes, "handshake");
        }
    };
    let normalized = &identity.profile;
    let meta = || meta_from_parts(&parts.extensions, &parts.headers, Some(parts.uri.path()));
    let policy = found.policy;
    let admitted = admit_on(AdmitOn {
        org,
        pool: tenant_pool,
        surface: Surface::TenantAdmin,
        signal_source: SIGNAL_SOURCE,
        slug,
        key,
        policy: &policy,
        identity: &identity,
        parts,
    })
    .await;
    let uid = match admitted {
        Ok(a) => a.user_id,
        // A finished sign-in that waits for approval: not a failed login.
        Err(NotAdmitted::Pending) => {
            attempt.prompted().await;
            return login_error(routes, PENDING);
        }
        Err(NotAdmitted::Refused) => {
            attempt.failed().await;
            return login_error(routes, REFUSED);
        }
        Err(NotAdmitted::Failed) => return login_error(routes, "config"),
    };
    let user = match member_auth::admitted_user(tenant_pool, uid).await {
        Ok(Some(user)) => user,
        Ok(None) => return login_error(routes, REFUSED),
        Err(()) => return login_error(routes, "config"),
    };
    if !user.active {
        signal_refused(
            SIGNAL_SOURCE,
            normalized,
            AuthFailureReason::Inactive,
            meta(),
            Some(org.slug.clone()),
        )
        .await;
        return login_error(routes, REFUSED);
    }

    // An explicit `next` wins; then the landing rules, on the scoped identity.
    let scoped = policy.scope(&identity);
    let landing = tenant_landing(
        flow.next.as_deref(),
        tenant_pool,
        org,
        uid,
        Some(&scoped),
        routes,
        cookie_path,
    )
    .await;
    let refusal = RefusalContext {
        pool: tenant_pool,
        surface: Surface::TenantAdmin,
        signal_source: SIGNAL_SOURCE,
        provider: slug,
        key,
        identity: &identity,
        tenant: Some(org.slug.clone()),
        extensions: &parts.extensions,
        headers: &parts.headers,
        path: parts.uri.path(),
    };
    let mut resp = finish_admin_sso(
        AdminFinish {
            org,
            tenant: &tenant,
            secret,
            rule,
            pool: tenant_pool,
            routes,
            cookie_path,
            user: &user,
            ttl: policy.session_ttl(super::admin::route_ttl(routes), user.is_superuser),
            landing,
            parts,
            provider: slug,
            refusal: RefusalWho::Identity(&refusal),
        },
        attempt,
    )
    .await;
    for c in flow_cookie(cookie_path).clear() {
        set_cookie(&mut resp, &c);
    }
    resp
}

#[cfg(feature = "admin-sso")]
/// `GET {login_url}/sso/{slug}/handoff` — finish a sign-in the central SSO
/// host ran: check the hand-back, then the console finish.
#[allow(clippy::too_many_arguments)]
pub(super) async fn tenant_sso_handoff(
    org: &Org,
    slug: &str,
    secret: &SessionSecret,
    spent: &JtiBlacklist,
    rule: ConsoleAccess,
    tenant_pool: &Pool,
    registry_pool: &Pool,
    routes: &RouteConfig,
    cookie_path: &str,
    parts: &Parts,
) -> Response {
    use super::sso_central as central;
    let params: central::HandoffParams =
        serde_urlencoded::from_str(parts.uri.query().unwrap_or("")).unwrap_or_default();
    let mut resp = match (params.sso_error, params.t) {
        (Some(code), _) => login_error(routes, known_error(&code)),
        (None, None) => login_error(routes, "expired"),
        (None, Some(token)) => {
            let scope = crate::auth::sso::policy::org_throttle_scope(org);
            let door = login_door(org, SIGNAL_SOURCE, parts);
            let begun = crate::auth::sso::policy::throttle_begin(
                &scope,
                &door,
                &parts.extensions,
                &parts.headers,
            )
            .await;
            let attempt = match begun {
                Ok(a) => a,
                // The token and the bind cookie stay, so the browser can retry.
                Err(mut refused) => {
                    super::sso_handoff::no_leak(refused.headers_mut());
                    return refused;
                }
            };
            handoff_session(
                org,
                slug,
                secret,
                spent,
                rule,
                tenant_pool,
                registry_pool,
                routes,
                cookie_path,
                parts,
                &token,
                attempt,
            )
            .await
        }
    };
    for c in central::clear_bind_cookie() {
        set_cookie(&mut resp, &c);
    }
    super::sso_handoff::no_leak(resp.headers_mut());
    resp
}

#[cfg(feature = "admin-sso")]
/// A `?sso_error=` the login page knows, else `expired`: the code comes
/// from the URL, so nothing else is echoed.
fn known_error(code: &str) -> &'static str {
    [
        "denied",
        "expired",
        "callback",
        "handshake",
        "config",
        "disabled",
        REFUSED,
        PENDING,
    ]
    .into_iter()
    .find(|k| *k == code)
    .unwrap_or("expired")
}

#[cfg(feature = "admin-sso")]
#[allow(clippy::too_many_arguments)]
async fn handoff_session(
    org: &Org,
    slug: &str,
    secret: &SessionSecret,
    spent: &JtiBlacklist,
    rule: ConsoleAccess,
    tenant_pool: &Pool,
    registry_pool: &Pool,
    routes: &RouteConfig,
    cookie_path: &str,
    parts: &Parts,
    token: &str,
    attempt: crate::auth::login_throttle::LoginAttempt,
) -> Response {
    use super::sso_central::{self as central, Purpose};
    let Some(tenant) = TenantSlug::of(org) else {
        return login_error(routes, "config");
    };
    let expect = central::Expect {
        purpose: Purpose::TenantAdmin,
        page: LoginPage::TENANT_ADMIN.as_str(),
        login_path: &routes.login_url,
        slug,
        tenant: &tenant,
    };
    let handed = match central::redeem_finish(parts, token, &expect, secret, spent, tenant_pool)
        .await
    {
        Ok(h) => h,
        Err(super::impersonation_handoff::HandoffError::StoreUnavailable) => {
            return login_error(routes, "config")
        }
        Err(e) => {
            tracing::warn!(target: "rustango::tenancy::sso", tenant = %org.slug, slug, "SSO hand-back refused: {e}");
            return login_error(routes, "expired");
        }
    };
    // Still the same shared row on this page.
    let key = match resolve_provider(
        tenant_pool,
        Some(registry_pool),
        slug,
        Some(LoginPage::TENANT_ADMIN),
        String::new(),
    )
    .await
    {
        Ok(Some(f)) if f.key.source() == LinkSource::Shared && f.resolved.id == handed.row => f.key,
        Ok(_) => return login_error(routes, "disabled"),
        Err(_) => return login_error(routes, "config"),
    };
    let Some(uid) = handed.user.id.get().copied() else {
        return login_error(routes, REFUSED);
    };
    let landing = tenant_landing(
        handed.next.as_deref(),
        tenant_pool,
        org,
        uid,
        None,
        routes,
        cookie_path,
    )
    .await;
    finish_admin_sso(
        AdminFinish {
            org,
            tenant: &tenant,
            secret,
            rule,
            pool: tenant_pool,
            routes,
            cookie_path,
            user: &handed.user,
            ttl: handed.ttl,
            landing,
            parts,
            provider: slug,
            refusal: RefusalWho::Linked(&key),
        },
        attempt,
    )
    .await
}

/// The door of an SSO sign-in to `org`.
pub(super) fn login_door(
    org: &crate::core::tenant::Org,
    source: &'static str,
    parts: &axum::http::request::Parts,
) -> crate::auth::login_throttle::LoginDoor {
    crate::auth::login_throttle::LoginDoor {
        source,
        request: crate::orm::signals::auth::meta_from_parts(
            &parts.extensions,
            &parts.headers,
            Some(parts.uri.path()),
        ),
        tenant: Some(org.slug.clone()),
    }
}

#[cfg(feature = "admin-sso")]
/// Where a tenant admin SSO sign-in lands: a checked `next`, else the
/// landing rules, else the admin index.
pub(super) async fn tenant_landing(
    next: Option<&str>,
    pool: &Pool,
    org: &Org,
    uid: i64,
    scoped: Option<&Identity>,
    routes: &RouteConfig,
    cookie_path: &str,
) -> String {
    match super::admin::tenant_next(next, routes, cookie_path) {
        Some(next) => next,
        None => super::admin::rule_landing(pool, org, uid, scoped, routes, cookie_path)
            .await
            .unwrap_or_else(|| routes.admin_url.clone()),
    }
}

#[cfg(feature = "admin-sso")]
/// A tenant admin SSO sign-in the IdP and the sign-in rules admitted.
struct AdminFinish<'a> {
    org: &'a Org,
    tenant: &'a TenantSlug,
    secret: &'a SessionSecret,
    rule: ConsoleAccess,
    pool: &'a Pool,
    routes: &'a RouteConfig,
    cookie_path: &'a str,
    user: &'a crate::auth::User,
    ttl: i64,
    landing: String,
    parts: &'a Parts,
    /// The provider slug the sign-in came through.
    provider: &'a str,
    /// Who a console-access refusal is audited as.
    refusal: RefusalWho<'a>,
}

#[cfg(feature = "admin-sso")]
/// The identity a console-access refusal is audited as.
enum RefusalWho<'a> {
    /// The callback's own IdP identity.
    Identity(&'a RefusalContext<'a>),
    /// After the IdP step: the user's link through this provider.
    Linked(&'a ProviderKey),
}

#[cfg(feature = "admin-sso")]
/// The console finish for both SSO paths: access rule, then the session.
async fn finish_admin_sso(
    f: AdminFinish<'_>,
    attempt: crate::auth::login_throttle::LoginAttempt,
) -> Response {
    let meta = || {
        meta_from_parts(
            &f.parts.extensions,
            &f.parts.headers,
            Some(f.parts.uri.path()),
        )
    };
    let signed_in = super::console_access::finish_tenant_admin(
        ConsoleSignIn {
            org: f.org,
            tenant: f.tenant,
            secret: f.secret,
            pool: f.pool,
            routes: f.routes,
            cookie_path: f.cookie_path,
            rule: f.rule,
            ttl_secs: f.ttl,
            user: f.user,
            upgrade: None,
            landing: f.landing,
            via: super::console_access::Via::Sso {
                provider: f.provider.to_owned(),
            },
            request: meta(),
        },
        attempt,
    )
    .await;
    match signed_in {
        Ok(resp) => resp,
        Err(ConsoleRefused::NoAccess) => match f.refusal {
            RefusalWho::Identity(ctx) => {
                refuse(ctx, &Refusal::NoConsoleAccess).await;
                login_error(f.routes, NO_ACCESS)
            }
            RefusalWho::Linked(key) => {
                refuse_console_linked(
                    f.pool,
                    f.org,
                    f.user,
                    f.provider,
                    Some(key),
                    f.parts,
                    f.routes,
                )
                .await
            }
        },
        Err(e) => {
            tracing::error!(target: "rustango::tenancy::sso", tenant = %f.org.slug, "console sign-in: {e}");
            login_error(f.routes, REFUSED)
        }
    }
}

#[cfg(feature = "admin-sso")]
/// Refuse console access after the IdP step (central hand-back, code step),
/// audited as the callback's refusal with the user's link through `key`.
pub(super) async fn refuse_console_linked(
    pool: &Pool,
    org: &Org,
    user: &crate::auth::User,
    provider: &str,
    key: Option<&ProviderKey>,
    parts: &Parts,
    routes: &RouteConfig,
) -> Response {
    let subject = match (key, user.id.get()) {
        (Some(key), Some(&uid)) => crate::auth::sso::link::subject_of(pool, key, uid)
            .await
            .unwrap_or_else(|e| {
                tracing::error!(target: "rustango::tenancy::sso", tenant = %org.slug, "SSO link unreadable: {e}");
                None
            }),
        _ => None,
    };
    match (key, subject) {
        (Some(key), Some(subject)) => {
            let identity =
                Identity::from_profile(crate::auth::oauth2::NormalizedUser::new(provider, subject));
            let ctx = RefusalContext {
                pool,
                surface: Surface::TenantAdmin,
                signal_source: SIGNAL_SOURCE,
                provider,
                key,
                identity: &identity,
                tenant: Some(org.slug.clone()),
                extensions: &parts.extensions,
                headers: &parts.headers,
                path: parts.uri.path(),
            };
            refuse(&ctx, &Refusal::NoConsoleAccess).await;
        }
        // The provider or the link is gone since the IdP step: by username.
        _ => {
            send_user_login_failed(
                UserLoginFailedContext::new(
                    SIGNAL_SOURCE,
                    Some(user.username.clone()),
                    AuthFailureReason::NoAccess,
                    meta_from_parts(&parts.extensions, &parts.headers, Some(parts.uri.path())),
                )
                .with_tenant(Some(org.slug.clone())),
            )
            .await;
        }
    }
    login_error(routes, NO_ACCESS)
}

#[cfg(all(test, feature = "admin-sso"))]
mod tests {
    use super::ProviderButton;

    /// The merge as the tenant login page renders it.
    fn merge_provider_buttons(
        login_base: &str,
        tenant: Vec<(String, String, i32, bool)>,
        shared: Vec<(String, String, i32, bool)>,
    ) -> Vec<ProviderButton> {
        super::merge(tenant, shared, |r| (r.0.as_str(), r.2, r.3))
            .into_iter()
            .map(|(slug, label, _, _)| {
                let url = format!("{login_base}/sso/{slug}");
                ProviderButton::new(slug, label, url)
            })
            .collect()
    }

    fn row(slug: &str, label: &str, sort: i32, enabled: bool) -> (String, String, i32, bool) {
        (slug.into(), label.into(), sort, enabled)
    }

    #[test]
    fn tenant_wins_on_slug_clash_and_result_is_sorted() {
        let buttons = merge_provider_buttons(
            "/login",
            // tenant: a clashing "corp" (wins), a disabled one (dropped)
            vec![
                row("corp", "Tenant Corp", 1, true),
                row("off", "Off", 0, false),
            ],
            // shared: same "corp" (loses), a shared-only "global"
            vec![
                row("corp", "Shared Corp", 0, true),
                row("global", "Global", 5, true),
            ],
        );
        let view: Vec<_> = buttons
            .iter()
            .map(|b| (b.slug.as_str(), b.label.as_str(), b.login_url.as_str()))
            .collect();
        assert_eq!(
            view,
            vec![
                ("corp", "Tenant Corp", "/login/sso/corp"), // tenant label wins, sort=1
                ("global", "Global", "/login/sso/global"),  // shared-only, sort=5
            ]
        );
    }

    /// A disabled tenant row still hides the shared provider with its slug.
    #[test]
    fn a_disabled_tenant_row_hides_the_shared_one() {
        let buttons = merge_provider_buttons(
            "/login",
            vec![row("corp", "Tenant Corp", 0, false)],
            vec![row("corp", "Shared Corp", 0, true)],
        );
        assert!(buttons.is_empty(), "{:?}", buttons.len());
    }

    /// The default provider, or the only one with the password form
    /// hidden; never with `?local=1`, an SSO error or a flash.
    #[test]
    fn auto_redirect_picks_and_never_loops() {
        use crate::auth::sso::policy::{PasswordLogin, TenantSettings};
        let one = merge_provider_buttons("/login", vec![row("corp", "C", 0, true)], vec![]);
        let two = merge_provider_buttons(
            "/login",
            vec![row("corp", "C", 0, true), row("b", "B", 1, true)],
            vec![],
        );
        let on = TenantSettings::default();
        let off = TenantSettings {
            password_login: PasswordLogin::SuperusersOnly,
            ..TenantSettings::default()
        };
        let default = TenantSettings {
            default_provider: Some("corp".into()),
            ..TenantSettings::default()
        };
        let go = |s: &TenantSettings, p: &[super::ProviderButton], q: Option<&str>, f| {
            super::auto_redirect(s, p, q, f)
        };
        assert_eq!(go(&on, &one, None, false), None);
        assert_eq!(
            go(&off, &one, None, false).as_deref(),
            Some("/login/sso/corp")
        );
        assert_eq!(go(&off, &two, None, false), None);
        assert_eq!(
            go(&default, &two, None, false).as_deref(),
            Some("/login/sso/corp")
        );
        for q in ["local=1", "sso_error=nouser", "next=/x&local=1"] {
            assert_eq!(go(&default, &two, Some(q), false), None, "{q}");
        }
        assert_eq!(go(&default, &two, None, true), None);
    }

    /// Only a superuser adds, changes, deletes or views a shared provider in the admin.
    #[test]
    fn shared_providers_are_superuser_only_in_the_admin() {
        use crate::auth::object_permissions::is_allowed;
        let parts = |scoped: bool| {
            let mut p = axum::http::Request::builder()
                .body(())
                .unwrap()
                .into_parts()
                .0;
            p.extensions
                .insert(crate::admin::access::AdminRequest::TenantUsers);
            p.extensions.insert(if scoped {
                crate::admin::access::AdminGrant::none()
            } else {
                crate::admin::access::AdminGrant::Ungated
            });
            p
        };
        for action in ["add", "change", "delete", "view"] {
            let t = "rustango_shared_sso_providers";
            assert!(!is_allowed(t, action, &parts(true), None), "{action}");
            assert!(is_allowed(t, action, &parts(false), None), "{action}");
        }
    }

    #[test]
    fn shared_only_when_no_tenant_providers() {
        let buttons =
            merge_provider_buttons("/admin/login", vec![], vec![row("okta", "Okta", 0, true)]);
        assert_eq!(buttons.len(), 1);
        assert_eq!(buttons[0].login_url, "/admin/login/sso/okta");
    }

    /// The `redirect_uri` never takes userinfo from the Host.
    #[test]
    fn derive_redirect_refuses_a_host_with_userinfo() {
        let routes = super::RouteConfig::default();
        let parts = |host: &str| {
            axum::http::Request::builder()
                .header("host", host)
                .body(())
                .unwrap()
                .into_parts()
                .0
        };
        assert!(super::derive_redirect(&parts("good.com:1@evil.com:2"), &routes, "g").is_none());
        assert!(super::derive_redirect(&parts("good.com@evil.com"), &routes, "g").is_none());
        let ok = super::derive_redirect(&parts("good.com:8443"), &routes, "g").unwrap();
        assert!(ok.starts_with("https://good.com:8443/"), "{ok}");
        let local = super::derive_redirect(&parts("acme.localhost:8000"), &routes, "g").unwrap();
        assert!(local.starts_with("http://acme.localhost:8000/"), "{local}");
    }
}
