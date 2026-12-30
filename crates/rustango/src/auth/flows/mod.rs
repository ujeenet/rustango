//! Pre-built auth flows — password reset + email verification.
//!
//! Lightweight helpers that compose the existing `signed_url` + `email`
//! layers into the canonical signed-token-via-email pattern. You wire the
//! routes / templates yourself; these handle the token generation +
//! verification cycle.
//!
//! ## Password reset flow
//!
//! 1. User requests a reset → call [`PasswordReset::issue`] with their
//!    email + a callback URL → emit the email yourself with the returned URL.
//! 2. User clicks link → axum handler parses the URL → call
//!    [`PasswordReset::verify`] → if Ok, render the "set new password" form.
//! 3. User submits form → validate + write new hashed password to DB.
//!
//! ```ignore
//! use rustango::auth::flows::{AuthFlowError, LinkScope, PasswordReset};
//! use std::time::Duration;
//!
//! let secret: &[u8] = b"32-byte-app-secret-...";
//! // The request's tenant; confirm checks the same scope.
//! let scope = LinkScope::from(&tenant);
//!
//! // Step 1: issue
//! let url = PasswordReset::issue(
//!     &scope,
//!     "https://app.example.com/auth/reset",
//!     user_id,
//!     secret,
//!     Duration::from_secs(3600),
//! );
//! mailer.send(&Email::new()
//!     .to(&user.email)
//!     .subject("Reset your password")
//!     .body(&format!("Click here: {url}"))
//! ).await?;
//!
//! // Step 2: verify (in the callback handler)
//! match PasswordReset::verify(&scope, &incoming_url, secret) {
//!     Ok(user_id) => { /* render form to capture new password */ }
//!     Err(AuthFlowError::Expired) => { /* "link expired, request a new one" */ }
//!     Err(_) => { /* tampered or malformed */ }
//! }
//! ```
//!
//! ## Email verification flow
//!
//! Same pattern with [`EmailVerification`] — issue the URL after signup,
//! verify on the callback, mark the user's `email_verified_at` column.
//!
//! [`EmailVerification`]: crate::auth::flows::EmailVerification
//! [`PasswordReset::issue`]: crate::auth::flows::PasswordReset::issue
//! [`PasswordReset::verify`]: crate::auth::flows::PasswordReset::verify

use std::time::Duration;

use crate::crypto::signed_url::{sign, verify, SignedUrlError};
use crate::sql::Pool;

/// Errors from auth-flow helpers.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum AuthFlowError {
    #[error("token is missing or malformed")]
    Malformed,
    #[error("token signature does not match")]
    InvalidSignature,
    #[error("token has expired")]
    Expired,
    #[error("token is for the wrong purpose ({0})")]
    WrongPurpose(String),
    /// `confirm_password_reset` rejected the new password — too
    /// short, too common, or otherwise out-of-spec. Message is the
    /// validator's complaint, suitable for surfacing to the user.
    #[error("password rejected: {0}")]
    WeakPassword(String),
    /// The database failed; the link is not used up. Log the text, do not
    /// show it. [`DatabaseFault::is_try_later`] tells a `503` from a `500`.
    #[error("database error: {0}")]
    Database(DatabaseFault),
    /// The token was already redeemed (audit N1). Returned by the
    /// `verify_single_use` variants when the signature has been seen
    /// before within its lifetime — defeats replay of a leaked
    /// magic-link / reset link.
    #[error("token already used")]
    AlreadyUsed,
    /// The link was issued for another tenant or audience.
    #[error("token is for another scope")]
    WrongScope,
    /// The tenant's SSO rules let this user sign in only through SSO.
    #[error("password sign-in is turned off for this account")]
    PasswordLoginDisabled,
}

/// A database failure in an auth flow: its text, and whether a later try can work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabaseFault {
    message: String,
    try_later: bool,
}

impl DatabaseFault {
    /// Whether the database was busy or away: answer `503` with `Retry-After`.
    #[must_use]
    pub fn is_try_later(&self) -> bool {
        self.try_later
    }

    /// The framework's answer: that `503`, else a logged `500`.
    #[cfg(feature = "_axum")]
    pub(crate) fn answer(&self, context: &str) -> crate::http::api_errors::ApiError {
        use crate::http::api_errors::ApiError;
        if self.try_later {
            return ApiError::outage(context, self);
        }
        ApiError::logged(axum::http::StatusCode::INTERNAL_SERVER_ERROR, context, self)
    }
}

impl std::fmt::Display for DatabaseFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl From<&crate::sql::ExecError> for DatabaseFault {
    fn from(e: &crate::sql::ExecError) -> Self {
        Self {
            message: e.to_string(),
            try_later: e.is_transient() || e.is_lock_wait() || e.is_outage(),
        }
    }
}

impl From<String> for DatabaseFault {
    fn from(message: String) -> Self {
        Self {
            message,
            try_later: false,
        }
    }
}

impl From<crate::sql::ExecError> for AuthFlowError {
    fn from(e: crate::sql::ExecError) -> Self {
        Self::Database(DatabaseFault::from(&e))
    }
}

/// Who a link is for: one tenant, or an app-chosen audience. Signed into
/// the link and required again on redeem, so a link from one tenant cannot
/// act on the same user id in another.
///
/// A multi-tenant app takes it from the request's tenant
/// (`LinkScope::from(&tenant)`, a `Tenant` or `TenantScope`) and confirms
/// with [`LinkTarget::from`] the same `&tenant`. [`Self::audience`] is for
/// single-database apps only and needs a [`SingleDb`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkScope(Option<String>);

impl LinkScope {
    /// Query param holding the scope.
    const PARAM: &'static str = "scope";

    /// Scope a link to an opaque audience, e.g. `"app"`, in an app with one
    /// user database. Never equal to a tenant scope.
    ///
    /// ```no_run
    /// # fn f(pool: &rustango::sql::Pool) {
    /// use rustango::auth::flows::{LinkScope, SingleDb};
    /// let scope = LinkScope::audience(SingleDb::new(pool), "app");
    /// # }
    /// ```
    ///
    /// Without the marker it does not compile, so a tenant handler cannot
    /// verify an unbound link:
    ///
    /// ```compile_fail,E0061
    /// let scope = rustango::auth::flows::LinkScope::audience("app");
    /// ```
    #[must_use]
    pub fn audience(_db: SingleDb<'_>, audience: &str) -> Self {
        Self::unbound(audience)
    }

    /// The audience scope itself; public callers reach it through a `SingleDb`.
    fn unbound(audience: &str) -> Self {
        Self(Some(format!("aud:{audience}")))
    }

    /// The unsigned link: `base` plus `query` and the scope, before any
    /// `#fragment` and joined to a query `base` already has.
    fn link(&self, base: &str, query: &str) -> String {
        let (path, fragment) = base.find('#').map_or((base, ""), |i| base.split_at(i));
        let path = path.trim_end_matches(['?', '&']);
        let joiner = if path.contains('?') { '&' } else { '?' };
        let scope = url_encode(self.0.as_deref().unwrap_or(""));
        format!("{path}{joiner}{query}&{}={scope}{fragment}", Self::PARAM)
    }

    /// The link's scope must be this one; a link without one, or an unbound
    /// scope, is refused.
    fn check(&self, url: &str) -> Result<(), AuthFlowError> {
        match (extract_query(url, Self::PARAM), self.0.as_deref()) {
            (Some(s), Some(own)) if s == own => Ok(()),
            _ => Err(AuthFlowError::WrongScope),
        }
    }
}

/// A tenant's scope. The org id is in it, so a slug freed by a purge and
/// taken again does not accept the old tenant's links. An org with no id
/// gets a scope that verifies no link.
#[cfg(feature = "tenancy")]
impl From<&crate::core::tenant::Org> for LinkScope {
    fn from(org: &crate::core::tenant::Org) -> Self {
        Self(
            crate::core::tenant::TenantSlug::of(org)
                .map(|t| format!("{}:{}", crate::cache::TENANT_PREFIX, t.namespace())),
        )
    }
}

#[cfg(feature = "tenancy")]
impl<DB: crate::tenancy::TenantDb> From<&crate::tenancy::extractors::Tenant<DB>> for LinkScope {
    fn from(tenant: &crate::tenancy::extractors::Tenant<DB>) -> Self {
        Self::from(&tenant.org)
    }
}

#[cfg(feature = "tenancy")]
impl From<&crate::tenancy::extractors::TenantScope> for LinkScope {
    fn from(tenant: &crate::tenancy::extractors::TenantScope) -> Self {
        Self::from(&tenant.org)
    }
}

/// The pool a confirm writes to, with the scope its links must carry.
/// From `&Tenant` both come from one value, so they cannot disagree.
#[cfg(feature = "passwords")]
pub struct LinkTarget<'a> {
    pool: &'a Pool,
    scope: LinkScope,
    /// The tenancy registry, so SSO rules of shared providers can be read.
    registry: Option<&'a Pool>,
}

/// The user pool of an app with one user database. Only [`Self::new`] makes
/// one, so a tenant pool never becomes an audience target by accident.
#[derive(Debug, Clone, Copy)]
pub struct SingleDb<'a>(
    // Read only by `LinkTarget`, which needs `passwords`.
    #[cfg_attr(not(feature = "passwords"), allow(dead_code))] &'a crate::sql::Pool,
);

impl<'a> SingleDb<'a> {
    /// Mark `pool` as the app's only user database. Never call it with a
    /// tenant pool: use `LinkScope::from(&tenant)` and `LinkTarget::from(&tenant)` there.
    #[must_use]
    pub fn new(pool: &'a Pool) -> Self {
        Self(pool)
    }
}

#[cfg(feature = "passwords")]
impl<'a> LinkTarget<'a> {
    /// A single-database app's user pool and its audience.
    ///
    /// ```no_run
    /// # fn f(pool: &rustango::sql::Pool) {
    /// use rustango::auth::flows::{LinkTarget, SingleDb};
    /// let target = LinkTarget::audience(SingleDb::new(pool), "app");
    /// # }
    /// ```
    ///
    /// A bare pool is refused, so a tenant pool cannot slip in:
    ///
    /// ```compile_fail,E0308
    /// # fn f(pool: &rustango::sql::Pool) {
    /// let target = rustango::auth::flows::LinkTarget::audience(pool, "app");
    /// # }
    /// ```
    #[must_use]
    pub fn audience(db: SingleDb<'a>, audience: &str) -> Self {
        Self {
            pool: db.0,
            scope: LinkScope::audience(db, audience),
            registry: None,
        }
    }

    /// The tenancy registry: a reset then reads shared SSO providers'
    /// rules. Without it a user linked through one is refused a reset.
    #[must_use]
    pub fn with_registry(mut self, registry: &'a Pool) -> Self {
        self.registry = Some(registry);
        self
    }
}

#[cfg(all(feature = "passwords", feature = "tenancy", feature = "admin"))]
impl<'a> LinkTarget<'a> {
    /// `org`'s user pool and scope, for a caller holding the org itself.
    pub(crate) fn tenant(pool: &'a Pool, org: &crate::core::tenant::Org) -> Self {
        Self {
            pool,
            scope: LinkScope::from(org),
            registry: None,
        }
    }
}

#[cfg(all(feature = "passwords", feature = "tenancy"))]
impl<'a, DB: crate::tenancy::TenantDb> From<&'a crate::tenancy::extractors::Tenant<DB>>
    for LinkTarget<'a>
{
    fn from(tenant: &'a crate::tenancy::extractors::Tenant<DB>) -> Self {
        Self {
            pool: tenant.pool(),
            scope: LinkScope::from(tenant),
            registry: None,
        }
    }
}

/// A [`crate::tenancy::extractors::TenantScope`] handler's target: its pool and scope.
#[cfg(all(feature = "passwords", feature = "tenancy"))]
impl<'a> From<&'a crate::tenancy::extractors::TenantScope> for LinkTarget<'a> {
    fn from(tenant: &'a crate::tenancy::extractors::TenantScope) -> Self {
        Self {
            pool: tenant.pool(),
            scope: LinkScope::from(tenant),
            registry: None,
        }
    }
}

/// Verify the signature, purpose and scope of a link.
fn check_link(
    url: &str,
    purpose: &str,
    scope: &LinkScope,
    secret: &[u8],
) -> Result<(), AuthFlowError> {
    verify(url, secret)?;
    let found = extract_query(url, "purpose").ok_or(AuthFlowError::Malformed)?;
    if found != purpose {
        return Err(AuthFlowError::WrongPurpose(found));
    }
    scope.check(url)
}

impl From<SignedUrlError> for AuthFlowError {
    fn from(e: SignedUrlError) -> Self {
        match e {
            SignedUrlError::MissingSignature | SignedUrlError::MalformedSignature => {
                Self::Malformed
            }
            SignedUrlError::InvalidSignature => Self::InvalidSignature,
            SignedUrlError::Expired => Self::Expired,
        }
    }
}

// ------------------------------------------------------------------ Password reset

/// Password reset flow helpers.
pub struct PasswordReset;

impl PasswordReset {
    const PURPOSE: &'static str = "pwreset";

    /// Build a signed reset URL valid for `ttl`. `base_url` should be your
    /// public callback (e.g. `"https://app.example.com/auth/reset"`).
    /// `user_id` is encoded as a query param so the verifier can identify
    /// the account. The signed issue time lets a password change since end
    /// the link. `scope` names the tenant whose pool will redeem it.
    #[must_use]
    pub fn issue(
        scope: &LinkScope,
        base_url: &str,
        user_id: i64,
        secret: &[u8],
        ttl: Duration,
    ) -> String {
        let query = format!(
            "user_id={}&purpose={}&{}={}",
            user_id,
            Self::PURPOSE,
            Self::ISSUED_AT,
            chrono::Utc::now().timestamp_micros(),
        );
        sign(&scope.link(base_url, &query), secret, Some(ttl))
    }

    /// Query param holding the issue time, unix microseconds.
    const ISSUED_AT: &'static str = "iat";

    /// [`Self::verify`] plus the link's issue time; `Expired` for a link
    /// minted before it carried one.
    #[cfg(feature = "passwords")]
    pub(crate) fn verify_issued(
        scope: &LinkScope,
        url: &str,
        secret: &[u8],
    ) -> Result<(i64, i64), AuthFlowError> {
        let user_id = Self::verify(scope, url, secret)?;
        let iat = extract_query(url, Self::ISSUED_AT)
            .and_then(|s| s.parse::<i64>().ok())
            .ok_or(AuthFlowError::Expired)?;
        Ok((user_id, iat))
    }

    /// Verify a reset URL issued for `scope`. On success returns the
    /// `user_id` extracted from the URL — caller writes the new password
    /// against this id.
    ///
    /// # Errors
    /// [`AuthFlowError`] variants describe the failure mode.
    pub fn verify(scope: &LinkScope, url: &str, secret: &[u8]) -> Result<i64, AuthFlowError> {
        check_link(url, Self::PURPOSE, scope, secret)?;
        let user_id_str = extract_query(url, "user_id").ok_or(AuthFlowError::Malformed)?;
        user_id_str
            .parse::<i64>()
            .map_err(|_| AuthFlowError::Malformed)
    }

    /// Like [`Self::verify`] but enforces **single use** (audit N1):
    /// records the token as consumed in `cache` so a replay returns
    /// [`AuthFlowError::AlreadyUsed`]. Prefer this for reset links, or
    /// enforce single-use yourself by deleting the reset record after a
    /// successful password change.
    ///
    /// # Errors
    /// As [`Self::verify`], plus [`AuthFlowError::AlreadyUsed`].
    #[cfg(feature = "cache")]
    pub async fn verify_single_use(
        scope: &LinkScope,
        url: &str,
        secret: &[u8],
        cache: &std::sync::Arc<dyn crate::cache::Cache>,
    ) -> Result<i64, AuthFlowError> {
        let user_id = Self::verify(scope, url, secret)?;
        consume_single_use(url, cache).await?;
        Ok(user_id)
    }
}

/// Finish a password reset: verify the reset URL, validate the new
/// password, hash it, and update the named user row. Returns the
/// `user_id` on success.
///
/// Sensible defaults:
/// - `user_table` = `"rustango_users"`
/// - `pk_column` = `"id"`
/// - `password_column` = `"password_hash"`
///
/// The new password must pass [`crate::auth::passwords::strength_score`] —
/// the same policy `docs/auth-passwords.md` documents, so a password
/// refused at registration can no longer be set by resetting.
///
/// The link works only while `password_changed_at` is older than it, so
/// any password change, this reset included, ends every older link.
///
/// Sessions carry a fingerprint of the password hash, so the new
/// hash ends every session issued before the reset, an attacker's
/// included. It also stamps `password_changed_at` as a record.
///
/// Pairs with [`PasswordReset::issue`] — issue the URL, email it,
/// and call this helper from your POST `/password-reset/confirm`
/// endpoint to land the new password. Pass `&tenant` as `target` in a
/// multi-tenant app; a link issued for another scope is refused.
///
/// # Errors
/// - [`AuthFlowError`] from `PasswordReset::verify` (Malformed,
///   InvalidSignature, Expired, WrongPurpose, WrongScope).
/// - [`AuthFlowError::Expired`] too when the password changed since the link.
/// - [`AuthFlowError::WeakPassword`] when the password fails the policy.
/// - [`AuthFlowError::Database`] for SQL / driver failures.
#[cfg(feature = "passwords")]
pub async fn confirm_password_reset(
    target: impl Into<LinkTarget<'_>>,
    url: &str,
    new_password: &str,
    secret: &[u8],
) -> Result<i64, AuthFlowError> {
    ReadyReset::check(target.into(), url, new_password, secret, None)
        .await?
        .write()
        .await
}

/// As [`confirm_password_reset`] but writes the new hash into a
/// caller-named table / columns. Use when the user model lives in a
/// custom table (e.g. tenant `app_users`) rather than the framework's
/// default `rustango_users`.
///
/// **Writes only the password column.** Framework sessions end on the new
/// hash; a session check your app writes itself must compare the hash too,
/// or stamp its own column in the same transaction.
///
/// SSO rules (`sso_only`, `password_login`) apply only when `user_table` is
/// the tenant or bare-admin user table; any other table is not checked.
///
/// # Errors
/// Same shape as [`confirm_password_reset`]; [`AuthFlowError::Expired`] also
/// when the table has no row for the user.
#[cfg(feature = "passwords")]
#[allow(clippy::too_many_arguments)]
pub async fn confirm_password_reset_into(
    target: impl Into<LinkTarget<'_>>,
    url: &str,
    new_password: &str,
    secret: &[u8],
    user_table: &str,
    pk_column: &str,
    password_column: &str,
) -> Result<i64, AuthFlowError> {
    let table = ResetTable {
        name: user_table,
        pk: pk_column,
        password: password_column,
    };
    ReadyReset::check(target.into(), url, new_password, secret, Some(table))
        .await?
        .write()
        .await
}

/// As [`confirm_password_reset`] but the link is **single-use**: the
/// token is recorded in `cache` and a replay returns
/// [`AuthFlowError::AlreadyUsed`].
///
/// `docs/auth-flows.md` recommends single-use for reset links; this is
/// the helper that can honour it. Without it a leaked copy of the reset
/// email is a working account takeover for the rest of the TTL, *after*
/// the legitimate user has completed their reset.
///
/// The link is used up only once the new password is ready to store: a
/// rejected password, a busy server or a failed database keeps it.
///
/// # Errors
/// As [`confirm_password_reset`], plus [`AuthFlowError::AlreadyUsed`].
#[cfg(all(feature = "passwords", feature = "cache"))]
pub async fn confirm_password_reset_single_use(
    target: impl Into<LinkTarget<'_>>,
    url: &str,
    new_password: &str,
    secret: &[u8],
    cache: &std::sync::Arc<dyn crate::cache::Cache>,
) -> Result<i64, AuthFlowError> {
    ReadyReset::check(target.into(), url, new_password, secret, None)
        .await?
        .write_once(url, cache)
        .await
}

/// As [`confirm_password_reset_single_use`] but writes into a
/// caller-named table / columns. SSO rules apply as in
/// [`confirm_password_reset_into`].
///
/// # Errors
/// Same shape as [`confirm_password_reset_single_use`].
#[cfg(all(feature = "passwords", feature = "cache"))]
#[allow(clippy::too_many_arguments)]
pub async fn confirm_password_reset_single_use_into(
    target: impl Into<LinkTarget<'_>>,
    url: &str,
    new_password: &str,
    secret: &[u8],
    cache: &std::sync::Arc<dyn crate::cache::Cache>,
    user_table: &str,
    pk_column: &str,
    password_column: &str,
) -> Result<i64, AuthFlowError> {
    let table = ResetTable {
        name: user_table,
        pk: pk_column,
        password: password_column,
    };
    ReadyReset::check(target.into(), url, new_password, secret, Some(table))
        .await?
        .write_once(url, cache)
        .await
}

/// A caller-named table a reset writes into.
#[cfg(feature = "passwords")]
struct ResetTable<'a> {
    name: &'a str,
    pk: &'a str,
    password: &'a str,
}

/// Where [`ReadyReset`] writes.
#[cfg(feature = "passwords")]
enum ResetInto<'a> {
    /// `rustango_users`: also stamps `password_changed_at`, so older sessions
    /// end, and lands only while the password is unchanged since the link.
    Users(Rotation),
    /// Only the password column: the table may have no stamp.
    Table(ResetTable<'a>),
}

/// A reset with everything checked and the new password hashed: what can be
/// refused or busy comes before a single-use link is spent.
#[cfg(feature = "passwords")]
struct ReadyReset<'a> {
    pool: &'a Pool,
    user_id: i64,
    hash: String,
    into: ResetInto<'a>,
}

#[cfg(feature = "passwords")]
impl<'a> ReadyReset<'a> {
    async fn check(
        target: LinkTarget<'a>,
        url: &str,
        new_password: &str,
        secret: &[u8],
        table: Option<ResetTable<'a>>,
    ) -> Result<Self, AuthFlowError> {
        let LinkTarget {
            pool,
            scope,
            registry,
        } = target;
        let (user_id, into) = match table {
            None => {
                let (id, iat) = PasswordReset::verify_issued(&scope, url, secret)?;
                (id, ResetInto::Users(Rotation::since(iat)))
            }
            Some(t) => {
                let id = PasswordReset::verify(&scope, url, secret)?;
                (id, ResetInto::Table(t))
            }
        };
        check_password_strength(new_password)?;
        let table = match &into {
            ResetInto::Users(_) => RESET_USERS.table,
            ResetInto::Table(t) => t.name,
        };
        sso_allows_password_into(pool, registry, user_id, table).await?;
        let hash = crate::auth::passwords::hash_async(new_password)
            .await
            .map_err(|e| {
                AuthFlowError::Database(DatabaseFault {
                    message: e.to_string(),
                    try_later: matches!(e, crate::auth::passwords::PasswordError::Busy),
                })
            })?;
        Ok(Self {
            pool,
            user_id,
            hash,
            into,
        })
    }

    /// [`Self::write`] for a single-use link. A write the database failed
    /// gives the link back.
    #[cfg(feature = "cache")]
    async fn write_once(
        self,
        url: &str,
        cache: &std::sync::Arc<dyn crate::cache::Cache>,
    ) -> Result<i64, AuthFlowError> {
        let used = consume_single_use(url, cache).await?;
        let written = self.write().await;
        if matches!(written, Err(AuthFlowError::Database(_))) {
            used.give_back().await;
        }
        written
    }

    /// Store the hash. `Expired` when no row took it: the user is gone, or
    /// the password changed since the link.
    async fn write(self) -> Result<i64, AuthFlowError> {
        let Self {
            pool,
            user_id,
            hash,
            into,
        } = self;
        let written = match into {
            ResetInto::Users(rotation) => {
                rotate_user_password(pool, user_id, hash, &rotation).await?
            }
            ResetInto::Table(t) => {
                // Raw: the table and columns are caller-named, so there is no model.
                let dialect = pool.dialect();
                let sql = format!(
                    "UPDATE {} SET {} = {} WHERE {} = {}",
                    dialect.quote_ident(t.name),
                    dialect.quote_ident(t.password),
                    dialect.placeholder(1),
                    dialect.quote_ident(t.pk),
                    dialect.placeholder(2),
                );
                let args = vec![
                    crate::core::SqlValue::String(hash),
                    crate::core::SqlValue::I64(user_id),
                ];
                crate::sql::raw_execute_pool(&sql, args, pool).await?
            }
        };
        if written == 0 {
            return Err(AuthFlowError::Expired);
        }
        Ok(user_id)
    }
}

/// A tenant user an SSO rule keeps off passwords gets no reset either.
#[cfg(all(feature = "passwords", feature = "sso", feature = "tenancy"))]
async fn sso_allows_password(
    pool: &Pool,
    registry: Option<&Pool>,
    user_id: i64,
) -> Result<(), AuthFlowError> {
    use crate::sql::FetcherPool as _;
    let found = crate::auth::User::objects()
        .filter("id", user_id)
        .fetch(pool)
        .await?;
    if let Some(user) = found.first() {
        if !crate::auth::sso::lifecycle::password_rules(pool, registry, user).await? {
            return Err(AuthFlowError::PasswordLoginDisabled);
        }
    }
    Ok(())
}

/// Refuse a reset the SSO rules forbid. Only the tenant and bare-admin user
/// tables carry such rules.
#[cfg(feature = "passwords")]
#[allow(unused_variables)]
async fn sso_allows_password_into(
    pool: &Pool,
    registry: Option<&Pool>,
    user_id: i64,
    user_table: &str,
) -> Result<(), AuthFlowError> {
    #[cfg(all(feature = "sso", feature = "tenancy"))]
    if user_table == <crate::auth::User as crate::core::Model>::SCHEMA.table {
        return sso_allows_password(pool, registry, user_id).await;
    }
    #[cfg(all(feature = "sso", feature = "admin"))]
    if user_table == <crate::admin::AdminUser as crate::core::Model>::SCHEMA.table {
        use crate::sql::FetcherPool as _;
        let found = crate::admin::AdminUser::objects()
            .filter("id", user_id)
            .fetch(pool)
            .await?;
        if let Some(user) = found.first() {
            if !crate::auth::sso::lifecycle::admin_password_rules(pool, user_id, user.is_superuser)
                .await?
            {
                return Err(AuthFlowError::PasswordLoginDisabled);
            }
        }
    }
    Ok(())
}

/// The framework's one password policy, shared with the CLI and the forms.
#[cfg(feature = "passwords")]
fn check_password_strength(new_password: &str) -> Result<(), AuthFlowError> {
    crate::auth::password_validators::check_builtin_form_password(new_password)
        .map_err(|e| AuthFlowError::WeakPassword(e.message))
}

/// `password_changed_at`, stamped by a reset and compared with the link's
/// issue time. Only `rustango_users` is known to have it.
#[cfg(feature = "passwords")]
struct Rotation {
    /// Unix microseconds, so a link asked for just after a change still works.
    link_issued_at: i64,
}

#[cfg(feature = "passwords")]
impl Rotation {
    const COLUMN: &'static str = "password_changed_at";

    fn since(link_issued_at: i64) -> Self {
        Self { link_issued_at }
    }

    fn issued(&self) -> Result<chrono::DateTime<chrono::Utc>, AuthFlowError> {
        chrono::DateTime::from_timestamp_micros(self.link_issued_at).ok_or(AuthFlowError::Malformed)
    }
}

/// The `rustango_users` columns a reset writes. Built by hand so the
/// UPDATE goes through the ORM in builds without `tenancy`'s `User`.
#[cfg(feature = "passwords")]
static RESET_USERS: crate::core::ModelSchema = {
    use crate::core::{FieldSchema, FieldType};
    const FIELDS: &[FieldSchema] = &[
        {
            let mut f = FieldSchema::new("id", "id", FieldType::I64);
            f.primary_key = true;
            f
        },
        FieldSchema::new("password_hash", "password_hash", FieldType::String),
        {
            let mut f = FieldSchema::new(Rotation::COLUMN, Rotation::COLUMN, FieldType::DateTime);
            f.nullable = true;
            f
        },
    ];
    let mut s = crate::core::ModelSchema::new("User", "rustango_users");
    s.fields = FIELDS;
    s
};

/// Store `hash` and stamp the rotation, only while the password is
/// unchanged since the link. Rows written.
#[cfg(feature = "passwords")]
async fn rotate_user_password(
    pool: &Pool,
    user_id: i64,
    hash: String,
    rotation: &Rotation,
) -> Result<u64, AuthFlowError> {
    use crate::core::{Assignment, SqlValue, UpdateQuery};
    use crate::query::Q;
    let since = rotation.issued()?;
    let query = UpdateQuery {
        model: &RESET_USERS,
        set: vec![
            Assignment::new("password_hash", SqlValue::String(hash)),
            Assignment::new(Rotation::COLUMN, SqlValue::DateTime(chrono::Utc::now())),
        ],
        where_clause: (Q::eq("id", user_id)
            & (Q::is_null(Rotation::COLUMN) | Q::lt(Rotation::COLUMN, since)))
        .into(),
        table_lock_wait: None,
    };
    crate::sql::update_pool(&query, pool)
        .await
        .map_err(AuthFlowError::from)
}

// ------------------------------------------------------------------ Email verification

/// Email verification flow helpers.
pub struct EmailVerification;

impl EmailVerification {
    const PURPOSE: &'static str = "verify_email";

    /// Build a signed verification URL valid for `ttl` (typically 24h+).
    /// Encodes both `user_id` and `email` so the verifier can confirm the
    /// user hasn't changed their email between issuance and click.
    #[must_use]
    pub fn issue(
        scope: &LinkScope,
        base_url: &str,
        user_id: i64,
        email: &str,
        secret: &[u8],
        ttl: Duration,
    ) -> String {
        let query = format!(
            "user_id={}&email={}&purpose={}",
            user_id,
            url_encode(email),
            Self::PURPOSE,
        );
        sign(&scope.link(base_url, &query), secret, Some(ttl))
    }

    /// Verify the URL and return the `(user_id, email)` it was issued for.
    /// Caller compares email against the user's current email to detect
    /// stale verification links.
    ///
    /// # Errors
    /// As [`PasswordReset::verify`].
    pub fn verify(
        scope: &LinkScope,
        url: &str,
        secret: &[u8],
    ) -> Result<(i64, String), AuthFlowError> {
        check_link(url, Self::PURPOSE, scope, secret)?;
        let user_id_str = extract_query(url, "user_id").ok_or(AuthFlowError::Malformed)?;
        let user_id = user_id_str
            .parse::<i64>()
            .map_err(|_| AuthFlowError::Malformed)?;
        let email = extract_query(url, "email").ok_or(AuthFlowError::Malformed)?;
        Ok((user_id, email))
    }

    /// Like [`Self::verify`] but enforces **single use** (audit N1) via
    /// `cache` — a replay returns [`AuthFlowError::AlreadyUsed`].
    ///
    /// # Errors
    /// As [`Self::verify`], plus [`AuthFlowError::AlreadyUsed`].
    #[cfg(feature = "cache")]
    pub async fn verify_single_use(
        scope: &LinkScope,
        url: &str,
        secret: &[u8],
        cache: &std::sync::Arc<dyn crate::cache::Cache>,
    ) -> Result<(i64, String), AuthFlowError> {
        let out = Self::verify(scope, url, secret)?;
        consume_single_use(url, cache).await?;
        Ok(out)
    }
}

// ------------------------------------------------------------------ Magic-link login

/// Magic-link login flow — passwordless authentication via emailed URL.
pub struct MagicLink;

impl MagicLink {
    const PURPOSE: &'static str = "magic_link";

    /// Build a signed login URL valid for `ttl` (typically 10–30 minutes).
    /// `email` identifies the user — the verifier uses it to look up the
    /// account and issue a session.
    #[must_use]
    pub fn issue(
        scope: &LinkScope,
        base_url: &str,
        email: &str,
        secret: &[u8],
        ttl: Duration,
    ) -> String {
        let query = format!("email={}&purpose={}", url_encode(email), Self::PURPOSE);
        sign(&scope.link(base_url, &query), secret, Some(ttl))
    }

    /// Verify the URL and return the email it was issued for.
    ///
    /// **This is NOT single-use** — the signature is valid until its TTL
    /// expires, so a leaked link (Referer header, browser history, proxy
    /// logs) can be replayed to log in repeatedly. For passwordless login
    /// use [`Self::verify_single_use`] (or otherwise burn the token after
    /// first use). Audit N1.
    ///
    /// # Errors
    /// As [`PasswordReset::verify`].
    pub fn verify(scope: &LinkScope, url: &str, secret: &[u8]) -> Result<String, AuthFlowError> {
        check_link(url, Self::PURPOSE, scope, secret)?;
        extract_query(url, "email").ok_or(AuthFlowError::Malformed)
    }

    /// Like [`Self::verify`] but enforces **single use** (audit N1):
    /// the magic link can be redeemed only once — a replay returns
    /// [`AuthFlowError::AlreadyUsed`]. Strongly recommended for
    /// passwordless login, where `verify` alone leaves a replay window.
    ///
    /// # Errors
    /// As [`Self::verify`], plus [`AuthFlowError::AlreadyUsed`].
    #[cfg(feature = "cache")]
    pub async fn verify_single_use(
        scope: &LinkScope,
        url: &str,
        secret: &[u8],
        cache: &std::sync::Arc<dyn crate::cache::Cache>,
    ) -> Result<String, AuthFlowError> {
        let email = Self::verify(scope, url, secret)?;
        consume_single_use(url, cache).await?;
        Ok(email)
    }
}

// ------------------------------------------------------------------ Helpers

fn extract_query(url: &str, key: &str) -> Option<String> {
    let url = url.split_once('#').map_or(url, |(u, _)| u);
    let query = url.split_once('?')?.1;
    for pair in query.split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        let k = url_decode(k);
        if k == key {
            return Some(url_decode(v));
        }
    }
    None
}

/// Mark a (already-verified) signed-URL token as consumed so it can't be
/// replayed (audit N1). Keys the token's `signature` in the cache for its
/// remaining lifetime; a repeat within that window returns
/// [`AuthFlowError::AlreadyUsed`].
///
/// One atomic `add`, so of two concurrent redemptions one wins.
/// Fails closed: a cache error, or a cache that stores nothing, refuses.
#[cfg(feature = "cache")]
async fn consume_single_use(
    url: &str,
    cache: &std::sync::Arc<dyn crate::cache::Cache>,
) -> Result<UsedLink, AuthFlowError> {
    let sig = extract_query(url, "signature").ok_or(AuthFlowError::Malformed)?;
    let cache = crate::cache::unobserved(cache.clone());
    if cache.stores_nothing() {
        tracing::error!(
            target: "rustango::auth_flows",
            "single-use token refused: the cache keeps nothing (`NullCache`); use a shared cache"
        );
        return Err(AuthFlowError::AlreadyUsed);
    }
    crate::cache::note_cache(crate::cache::SecurityStore::OneTimeLink, cache.as_ref());
    let key = format!("authflow_used:{sig}");
    match cache.add(&key, "1", Some(single_use_ttl(url))).await {
        Ok(true) => Ok(UsedLink { cache, key }),
        Ok(false) => Err(AuthFlowError::AlreadyUsed),
        Err(e) => {
            tracing::error!(target: "rustango::auth_flows", error = %e, "single-use token refused: cache failed");
            Err(AuthFlowError::AlreadyUsed)
        }
    }
}

/// The marker of a link just used up.
#[cfg(feature = "cache")]
struct UsedLink {
    #[cfg_attr(not(feature = "passwords"), allow(dead_code))]
    cache: crate::cache::BoxedCache,
    #[cfg_attr(not(feature = "passwords"), allow(dead_code))]
    key: String,
}

#[cfg(all(feature = "passwords", feature = "cache"))]
impl UsedLink {
    /// The link did nothing, so it works again.
    async fn give_back(self) {
        if let Err(e) = self.cache.delete(&self.key).await {
            tracing::error!(target: "rustango::auth_flows", error = %e, "a link that changed nothing stays used up");
        }
    }
}

/// Remaining lifetime of the token from its `expires` param (unix secs),
/// plus a margin: a replica whose clock runs behind still takes the link.
/// Falls back to 1h when `expires` is absent/unparseable/in the past.
#[cfg(feature = "cache")]
fn single_use_ttl(url: &str) -> Duration {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    extract_query(url, "expires")
        .and_then(|s| s.parse::<u64>().ok())
        .map(|exp| Duration::from_secs(exp.saturating_sub(now)))
        .filter(|d| !d.is_zero())
        .unwrap_or(Duration::from_secs(3600))
        .saturating_add(Duration::from_secs(
            crate::auth::jti_store::SKEW_MARGIN_SECS.unsigned_abs(),
        ))
}

// Was byte-identical to `crate::http::url_codec::url_encode`
// (RFC 3986 unreserved set — the right alphabet for OAuth-style
// `?next=...` redirect targets). Route through the canonical codec.
// Percent-decoder consolidated into [`crate::http::url_codec`] — see the
// note in [`crate::crypto::signed_url`]. Re-imported under the `url_decode`
// name to keep the local call sites unchanged.
use crate::http::url_codec::{url_decode, url_encode};

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &[u8] = b"my-test-secret";

    fn scope() -> LinkScope {
        LinkScope::unbound("acme")
    }

    /// The used marker outlives the link by the clock margin, so a replica
    /// whose clock runs behind still sees it.
    #[cfg(feature = "cache")]
    #[test]
    fn the_used_marker_outlives_the_link() {
        let ttl = Duration::from_secs(600);
        let url = MagicLink::issue(&scope(), "https://x/in", "a@b.c", SECRET, ttl);
        assert!(single_use_ttl(&url) >= ttl + Duration::from_secs(290));
    }

    /// The hand-built schema must match the `User` model it stands in for.
    #[cfg(all(feature = "passwords", feature = "tenancy"))]
    #[test]
    fn reset_users_schema_matches_the_user_model() {
        use crate::core::Model as _;
        let user = crate::auth::User::SCHEMA;
        assert_eq!(RESET_USERS.table, user.table);
        for f in RESET_USERS.fields {
            let u = user.field_by_column(f.column).expect(f.column);
            assert_eq!((f.ty, f.nullable), (u.ty, u.nullable), "{}", f.column);
        }
    }

    // -------------------------------- Password reset

    #[test]
    fn password_reset_issue_and_verify_roundtrip() {
        let url = PasswordReset::issue(
            &scope(),
            "https://app.example.com/reset",
            42,
            SECRET,
            Duration::from_secs(3600),
        );
        let user_id = PasswordReset::verify(&scope(), &url, SECRET).unwrap();
        assert_eq!(user_id, 42);
    }

    /// A base URL with its own query or a `#fragment` still gives a live link:
    /// the query joins with `&`, and the server, which never sees the
    /// fragment, verifies what the browser sends.
    #[test]
    fn links_keep_the_base_query_and_fragment() {
        let ttl = Duration::from_secs(600);
        for base in [
            "https://app.example.com/reset?lang=en",
            "https://app.example.com/reset?next=/x&",
            "https://app.example.com/reset#/spa",
            "https://app.example.com/reset?lang=en#/spa?x=1",
        ] {
            let reset = PasswordReset::issue(&scope(), base, 42, SECRET, ttl);
            let verify = EmailVerification::issue(&scope(), base, 42, "a@b.c", SECRET, ttl);
            let magic = MagicLink::issue(&scope(), base, "a@b.c", SECRET, ttl);
            for url in [&reset, &verify, &magic] {
                let sent = url.split_once('#').map_or(url.as_str(), |(u, _)| u);
                if let Some((_, frag)) = base.split_once('#') {
                    assert!(url.ends_with(&format!("#{frag}")), "{url}");
                }
                if base.contains("lang=en") {
                    assert_eq!(extract_query(sent, "lang").as_deref(), Some("en"), "{url}");
                }
                assert_eq!(
                    PasswordReset::verify(&scope(), sent, SECRET).is_ok(),
                    url == &reset
                );
            }
            assert_eq!(
                PasswordReset::verify(&scope(), &reset, SECRET),
                Ok(42),
                "{reset}"
            );
            assert_eq!(
                EmailVerification::verify(&scope(), &verify, SECRET),
                Ok((42, "a@b.c".to_owned())),
                "{verify}"
            );
            let sent = magic.split_once('#').map_or(magic.as_str(), |(u, _)| u);
            assert_eq!(
                MagicLink::verify(&scope(), sent, SECRET).as_deref(),
                Ok("a@b.c")
            );
        }
    }

    /// Every link kind is refused outside the scope it was issued for.
    #[test]
    fn links_are_refused_in_another_scope() {
        let other = LinkScope::unbound("globex");
        let ttl = Duration::from_secs(600);
        let reset = PasswordReset::issue(&scope(), "https://x/r", 1, SECRET, ttl);
        let verify = EmailVerification::issue(&scope(), "https://x/v", 1, "a@x.com", SECRET, ttl);
        let magic = MagicLink::issue(&scope(), "https://x/l", "a@x.com", SECRET, ttl);
        assert_eq!(
            PasswordReset::verify(&other, &reset, SECRET),
            Err(AuthFlowError::WrongScope)
        );
        assert_eq!(
            EmailVerification::verify(&other, &verify, SECRET),
            Err(AuthFlowError::WrongScope)
        );
        assert_eq!(
            MagicLink::verify(&other, &magic, SECRET),
            Err(AuthFlowError::WrongScope)
        );
    }

    /// The scope is signed: rewriting it breaks the signature.
    #[test]
    fn a_rewritten_scope_fails_the_signature() {
        let url =
            PasswordReset::issue(&scope(), "https://x/r", 1, SECRET, Duration::from_secs(600));
        let forged = url.replace("aud%3Aacme", "aud%3Aglobex");
        assert_ne!(forged, url);
        let r = PasswordReset::verify(&LinkScope::unbound("globex"), &forged, SECRET);
        assert_eq!(r, Err(AuthFlowError::InvalidSignature));
    }

    #[cfg(feature = "tenancy")]
    fn org(slug: &str, id: i64) -> crate::core::tenant::Org {
        crate::testkit::org_with(|o| {
            o.id = crate::sql::Auto::Set(id);
            o.slug = slug.into();
        })
    }

    /// A tenant scope names the org id, so a slug reused after a
    /// purge, or an audience of the same name, does not match.
    #[cfg(all(feature = "tenancy", feature = "testkit"))]
    #[test]
    fn a_tenant_scope_is_its_org_not_its_slug() {
        let old = LinkScope::from(&org("acme", 1));
        let url = PasswordReset::issue(&old, "https://x/r", 1, SECRET, Duration::from_secs(600));
        for other in [LinkScope::from(&org("acme", 2)), LinkScope::unbound("acme")] {
            assert_eq!(
                PasswordReset::verify(&other, &url, SECRET),
                Err(AuthFlowError::WrongScope)
            );
        }
        assert_eq!(PasswordReset::verify(&old, &url, SECRET), Ok(1));
    }

    /// Every verify scoped to tenant A refuses tenant B's link for the same
    /// user id or email.
    #[cfg(all(feature = "tenancy", feature = "testkit"))]
    #[tokio::test]
    async fn every_verify_refuses_another_tenants_link() {
        let (a, b) = (LinkScope::from(&org("a", 1)), LinkScope::from(&org("b", 2)));
        let ttl = Duration::from_secs(600);
        let reset = PasswordReset::issue(&b, "https://b/r", 1, SECRET, ttl);
        let email = EmailVerification::issue(&b, "https://b/v", 1, "x@y.z", SECRET, ttl);
        let magic = MagicLink::issue(&b, "https://b/m", "x@y.z", SECRET, ttl);
        let wrong = Err(AuthFlowError::WrongScope);
        assert_eq!(PasswordReset::verify(&a, &reset, SECRET), wrong);
        assert_eq!(
            EmailVerification::verify(&a, &email, SECRET).map(|_| 0),
            wrong
        );
        assert_eq!(MagicLink::verify(&a, &magic, SECRET).map(|_| 0), wrong);
        #[cfg(feature = "cache")]
        {
            let cache: std::sync::Arc<dyn crate::cache::Cache> =
                std::sync::Arc::new(crate::cache::InMemoryCache::new());
            let r = PasswordReset::verify_single_use(&a, &reset, SECRET, &cache).await;
            assert_eq!(r, wrong);
            let r = EmailVerification::verify_single_use(&a, &email, SECRET, &cache).await;
            assert_eq!(r.map(|_| 0), wrong);
            let r = MagicLink::verify_single_use(&a, &magic, SECRET, &cache).await;
            assert_eq!(r.map(|_| 0), wrong);
        }
        assert_eq!(PasswordReset::verify(&b, &reset, SECRET), Ok(1));
        assert!(MagicLink::verify(&b, &magic, SECRET).is_ok());
    }

    /// An org with no id verifies no link, not even one minted for it.
    #[cfg(all(feature = "tenancy", feature = "testkit"))]
    #[test]
    fn an_org_without_an_id_verifies_no_link() {
        let unbound = LinkScope::from(&crate::testkit::org());
        let url =
            PasswordReset::issue(&unbound, "https://x/r", 1, SECRET, Duration::from_secs(600));
        assert_eq!(
            PasswordReset::verify(&unbound, &url, SECRET),
            Err(AuthFlowError::WrongScope)
        );
    }

    /// Confirm through `&Tenant` takes pool and scope from one
    /// value: its own links reset, another tenant's are refused.
    #[cfg(all(feature = "tenancy", feature = "sqlite", feature = "testkit"))]
    #[tokio::test]
    async fn confirm_through_a_tenant_checks_its_scope() {
        let sq = crate::sql::SqlitePool::connect("sqlite::memory:")
            .await
            .unwrap();
        let pool = crate::sql::Pool::from(sq.clone());
        crate::testkit::create_tables_for::<crate::auth::User>(&pool)
            .await
            .unwrap();
        let mut u = crate::auth::User {
            username: "ada".into(),
            password_hash: "OLD".into(),
            ..crate::testkit::user()
        };
        u.insert(&pool).await.unwrap();
        let id = *u.id.get().unwrap();
        let tenant = crate::tenancy::extractors::Tenant::for_test_sqlite(org("b", 2), sq);
        let ttl = Duration::from_secs(600);
        let strong = crate::testkit::secrets::password("new");
        let strong = strong.as_str();

        let foreign = PasswordReset::issue(
            &LinkScope::from(&org("x", 1)),
            "https://x/r",
            id,
            SECRET,
            ttl,
        );
        let r = confirm_password_reset(&tenant, &foreign, strong, SECRET).await;
        assert_eq!(r, Err(AuthFlowError::WrongScope));

        let own = PasswordReset::issue(&LinkScope::from(&tenant), "https://b/r", id, SECRET, ttl);
        assert_eq!(
            confirm_password_reset(&tenant, &own, strong, SECRET).await,
            Ok(id)
        );
    }

    /// A `TenantScope` handler confirms with its own pool and scope, so it
    /// never needs `LinkTarget::audience` on a tenant pool.
    #[cfg(all(feature = "tenancy", feature = "sqlite", feature = "testkit"))]
    #[tokio::test]
    async fn confirm_through_a_tenant_scope_checks_its_scope() {
        let sq = crate::sql::SqlitePool::connect("sqlite::memory:")
            .await
            .unwrap();
        let pool = crate::sql::Pool::from(sq.clone());
        crate::testkit::create_tables_for::<crate::auth::User>(&pool)
            .await
            .unwrap();
        let mut u = crate::auth::User {
            username: "ada".into(),
            password_hash: "OLD".into(),
            ..crate::testkit::user()
        };
        u.insert(&pool).await.unwrap();
        let id = *u.id.get().unwrap();
        let scope = crate::tenancy::extractors::TenantScope::for_test(org("b", 2), pool);
        let ttl = Duration::from_secs(600);
        let strong = crate::testkit::secrets::password("new");
        let strong = strong.as_str();

        let audience =
            PasswordReset::issue(&LinkScope::unbound("app"), "https://b/r", id, SECRET, ttl);
        let r = confirm_password_reset(&scope, &audience, strong, SECRET).await;
        assert_eq!(r, Err(AuthFlowError::WrongScope));

        let own = PasswordReset::issue(&LinkScope::from(&scope), "https://b/r", id, SECRET, ttl);
        assert_eq!(
            confirm_password_reset(&scope, &own, strong, SECRET).await,
            Ok(id)
        );
    }

    /// A signed link minted before scopes existed is refused.
    #[test]
    fn an_unscoped_link_is_refused() {
        let url = sign(
            "https://x/r?user_id=1&purpose=pwreset&iat=1",
            SECRET,
            Some(Duration::from_secs(60)),
        );
        let r = PasswordReset::verify(&scope(), &url, SECRET);
        assert_eq!(r, Err(AuthFlowError::WrongScope));
    }

    #[test]
    fn password_reset_wrong_secret_fails() {
        let url = PasswordReset::issue(
            &scope(),
            "https://x/r",
            42,
            SECRET,
            Duration::from_secs(3600),
        );
        let r = PasswordReset::verify(&scope(), &url, b"different");
        assert_eq!(r.unwrap_err(), AuthFlowError::InvalidSignature);
    }

    #[test]
    fn password_reset_tampered_user_id_fails() {
        let url = PasswordReset::issue(
            &scope(),
            "https://x/r",
            42,
            SECRET,
            Duration::from_secs(3600),
        );
        let tampered = url.replace("user_id=42", "user_id=99");
        let r = PasswordReset::verify(&scope(), &tampered, SECRET);
        assert_eq!(r.unwrap_err(), AuthFlowError::InvalidSignature);
    }

    #[test]
    fn password_reset_rejects_email_verification_token() {
        // Same URL shape but issued for a different purpose
        let url = EmailVerification::issue(
            &scope(),
            "https://x/r",
            42,
            "alice@x.com",
            SECRET,
            Duration::from_secs(3600),
        );
        let r = PasswordReset::verify(&scope(), &url, SECRET);
        assert!(matches!(r, Err(AuthFlowError::WrongPurpose(_))));
    }

    // -------------------------------- Email verification

    #[test]
    fn email_verification_roundtrip() {
        let url = EmailVerification::issue(
            &scope(),
            "https://x/v",
            42,
            "alice@example.com",
            SECRET,
            Duration::from_secs(86_400),
        );
        let (uid, email) = EmailVerification::verify(&scope(), &url, SECRET).unwrap();
        assert_eq!(uid, 42);
        assert_eq!(email, "alice@example.com");
    }

    #[test]
    fn email_verification_handles_special_chars() {
        let url = EmailVerification::issue(
            &scope(),
            "https://x/v",
            42,
            "a+b@example.com",
            SECRET,
            Duration::from_secs(86_400),
        );
        let (_, email) = EmailVerification::verify(&scope(), &url, SECRET).unwrap();
        assert_eq!(email, "a+b@example.com");
    }

    #[test]
    fn email_verification_rejects_password_reset_token() {
        let url = PasswordReset::issue(
            &scope(),
            "https://x/v",
            42,
            SECRET,
            Duration::from_secs(3600),
        );
        let r = EmailVerification::verify(&scope(), &url, SECRET);
        assert!(matches!(r, Err(AuthFlowError::WrongPurpose(_))));
    }

    // -------------------------------- Magic link

    #[test]
    fn magic_link_roundtrip() {
        let url = MagicLink::issue(
            &scope(),
            "https://x/login",
            "alice@example.com",
            SECRET,
            Duration::from_secs(900),
        );
        let email = MagicLink::verify(&scope(), &url, SECRET).unwrap();
        assert_eq!(email, "alice@example.com");
    }

    #[test]
    fn magic_link_rejects_password_reset_token() {
        let url = PasswordReset::issue(
            &scope(),
            "https://x/r",
            42,
            SECRET,
            Duration::from_secs(3600),
        );
        let r = MagicLink::verify(&scope(), &url, SECRET);
        assert!(matches!(r, Err(AuthFlowError::WrongPurpose(_))));
    }

    #[cfg(feature = "cache")]
    #[tokio::test]
    async fn magic_link_single_use_rejects_replay() {
        use crate::cache::InMemoryCache;
        let cache: std::sync::Arc<dyn crate::cache::Cache> =
            std::sync::Arc::new(InMemoryCache::new());
        let url = MagicLink::issue(
            &scope(),
            "https://x/login",
            "alice@example.com",
            SECRET,
            Duration::from_secs(900),
        );
        // First redemption succeeds.
        let email = MagicLink::verify_single_use(&scope(), &url, SECRET, &cache)
            .await
            .unwrap();
        assert_eq!(email, "alice@example.com");
        // Audit N1 — replaying the same link is rejected.
        let replay = MagicLink::verify_single_use(&scope(), &url, SECRET, &cache).await;
        assert!(
            matches!(replay, Err(AuthFlowError::AlreadyUsed)),
            "{replay:?}"
        );
        // A *different* link (fresh signature) is unaffected.
        let other = MagicLink::issue(
            &scope(),
            "https://x/login",
            "bob@example.com",
            SECRET,
            Duration::from_secs(900),
        );
        assert!(
            MagicLink::verify_single_use(&scope(), &other, SECRET, &cache)
                .await
                .is_ok()
        );
    }

    #[cfg(feature = "cache")]
    fn link() -> String {
        MagicLink::issue(
            &scope(),
            "https://x/login",
            "alice@example.com",
            SECRET,
            Duration::from_secs(900),
        )
    }

    /// `InMemoryCache` whose `exists` waits until two callers are inside it.
    #[cfg(feature = "cache")]
    struct Racy(crate::cache::InMemoryCache, tokio::sync::Barrier);

    #[cfg(feature = "cache")]
    #[async_trait::async_trait]
    impl crate::cache::Cache for Racy {
        async fn touch(
            &self,
            _: &str,
            _: Option<std::time::Duration>,
        ) -> Result<bool, crate::cache::CacheError> {
            Ok(false)
        }
        async fn get(&self, k: &str) -> Result<Option<String>, crate::cache::CacheError> {
            self.0.get(k).await
        }
        async fn set(
            &self,
            k: &str,
            v: &str,
            t: Option<Duration>,
        ) -> Result<(), crate::cache::CacheError> {
            self.0.set(k, v, t).await
        }
        async fn delete(&self, k: &str) -> Result<(), crate::cache::CacheError> {
            self.0.delete(k).await
        }
        async fn exists(&self, k: &str) -> Result<bool, crate::cache::CacheError> {
            let seen = self.0.exists(k).await;
            self.1.wait().await;
            seen
        }
        async fn clear(&self) -> Result<(), crate::cache::CacheError> {
            self.0.clear().await
        }
        async fn add(
            &self,
            k: &str,
            v: &str,
            t: Option<Duration>,
        ) -> Result<bool, crate::cache::CacheError> {
            self.0.add(k, v, t).await
        }
    }

    /// Two simultaneous redemptions of one link: exactly one wins.
    #[cfg(feature = "cache")]
    #[tokio::test]
    async fn concurrent_redemptions_of_one_link_yield_one() {
        let cache: std::sync::Arc<dyn crate::cache::Cache> = std::sync::Arc::new(Racy(
            crate::cache::InMemoryCache::new(),
            tokio::sync::Barrier::new(2),
        ));
        let (url, scope) = (link(), scope());
        let (a, b) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                MagicLink::verify_single_use(&scope, &url, SECRET, &cache),
                MagicLink::verify_single_use(&scope, &url, SECRET, &cache),
            )
        })
        .await
        .expect("no deadlock");
        assert_eq!(u8::from(a.is_ok()) + u8::from(b.is_ok()), 1, "{a:?} {b:?}");
    }

    /// A cache that keeps nothing cannot enforce single use, so it refuses.
    #[cfg(feature = "cache")]
    #[tokio::test]
    async fn a_null_cache_refuses_single_use() {
        let cache: std::sync::Arc<dyn crate::cache::Cache> =
            std::sync::Arc::new(crate::cache::NullCache);
        let r = MagicLink::verify_single_use(&scope(), &link(), SECRET, &cache).await;
        assert_eq!(r, Err(AuthFlowError::AlreadyUsed));
    }

    /// Accepts reads, fails every write.
    #[cfg(feature = "cache")]
    struct WriteFails;

    #[cfg(feature = "cache")]
    #[async_trait::async_trait]
    impl crate::cache::Cache for WriteFails {
        async fn touch(
            &self,
            _: &str,
            _: Option<std::time::Duration>,
        ) -> Result<bool, crate::cache::CacheError> {
            Ok(false)
        }
        async fn get(&self, _: &str) -> Result<Option<String>, crate::cache::CacheError> {
            Ok(None)
        }
        async fn set(
            &self,
            _: &str,
            _: &str,
            _: Option<Duration>,
        ) -> Result<(), crate::cache::CacheError> {
            Err(crate::cache::CacheError::Connection("down".into()))
        }
        async fn delete(&self, _: &str) -> Result<(), crate::cache::CacheError> {
            Ok(())
        }
        async fn exists(&self, _: &str) -> Result<bool, crate::cache::CacheError> {
            Ok(false)
        }
        async fn clear(&self) -> Result<(), crate::cache::CacheError> {
            Ok(())
        }
    }

    /// A failed marker write would leave the link reusable, so it refuses.
    #[cfg(feature = "cache")]
    #[tokio::test]
    async fn a_failed_marker_write_refuses() {
        let cache: std::sync::Arc<dyn crate::cache::Cache> = std::sync::Arc::new(WriteFails);
        let r = MagicLink::verify_single_use(&scope(), &link(), SECRET, &cache).await;
        assert_eq!(r, Err(AuthFlowError::AlreadyUsed));
    }

    // -------------------------------- query string handling

    #[test]
    fn extract_query_picks_right_param() {
        let url = "https://x/path?a=1&b=2&c=3";
        assert_eq!(extract_query(url, "b"), Some("2".to_owned()));
        assert_eq!(extract_query(url, "missing"), None);
    }

    #[test]
    fn extract_query_handles_url_encoded_value() {
        let url = "https://x/path?email=alice%40x.com";
        assert_eq!(extract_query(url, "email"), Some("alice@x.com".to_owned()));
    }

    #[test]
    fn missing_purpose_param_treated_as_malformed() {
        // Hand-crafted signed URL without purpose
        let url = sign(
            "https://x/r?user_id=42",
            SECRET,
            Some(Duration::from_secs(60)),
        );
        let r = PasswordReset::verify(&scope(), &url, SECRET);
        assert_eq!(r.unwrap_err(), AuthFlowError::Malformed);
    }
}
