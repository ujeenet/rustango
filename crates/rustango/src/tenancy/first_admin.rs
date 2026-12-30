//! A new tenant's first admin.
//!
//! Provisioning creates the user as a superuser with a password nobody
//! holds, then hands over a set-password link: mailed when a mailer is
//! set, else shown once to the operator. The link works once (setting a
//! password stamps `password_changed_at`, which ends it), expires, and is
//! bound to this tenant's id. Neither the link nor a password is ever
//! stored, audited or logged.

use std::time::Duration;

use crate::core::Column as _;
use crate::sql::FetcherPool as _;

use super::auth::{NewUser, User};
use super::error::TenancyError;
use super::pools::TenantPools;
use super::session::SessionSecret;
use crate::core::tenant::Org;
use crate::tenancy::TenantDb;

/// `rustango_users.username` is at most this long.
const USERNAME_MAX: usize = 64;

/// The signed part of a link is over this base, not a URL, so a link
/// does not depend on the host, scheme or mount it is served under. The
/// tenant binding comes from the link's scope.
const LINK_BASE: &str = "rustango:set-password";

/// Who the first admin is, checked on construction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FirstAdmin {
    email: String,
    username: String,
}

impl FirstAdmin {
    /// `username` defaults to the email.
    ///
    /// # Errors
    /// An operator-readable reason when the email or username is unusable.
    pub fn new(email: &str, username: Option<&str>) -> Result<Self, String> {
        let email = email.trim();
        if !crate::core::validators::is_email(email) {
            return Err(format!("`{email}` is not a valid email address."));
        }
        let username = username
            .map(str::trim)
            .filter(|u| !u.is_empty())
            .unwrap_or(email);
        if username.chars().count() > USERNAME_MAX {
            return Err(format!(
                "The admin username is longer than {USERNAME_MAX} characters; give a shorter one."
            ));
        }
        if username
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
        {
            return Err("The admin username may not contain spaces.".to_owned());
        }
        Ok(Self {
            email: email.to_owned(),
            username: username.to_owned(),
        })
    }

    #[must_use]
    pub fn email(&self) -> &str {
        &self.email
    }

    #[must_use]
    pub fn username(&self) -> &str {
        &self.username
    }
}

/// The first admin a run created.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct CreatedAdmin {
    /// The tenant's `rustango_users.id`.
    pub user_id: i64,
    pub username: String,
    pub email: String,
    /// How the set-password link went out; `None` until handed over.
    pub handover: Option<Handover>,
    /// The link an app's first admin hook gave; never shown in `Debug`.
    pub(crate) app_link: Option<SetPasswordLink>,
    /// Made by the app's own hook, in its own user table.
    pub(crate) by_app: bool,
}

impl CreatedAdmin {
    /// The admin an app's [`on_first_admin`](super::TenantPools::on_first_admin) hook made.
    pub(crate) fn by_app(admin: &FirstAdmin, app: super::provision_hooks::AppAdmin) -> Self {
        Self {
            user_id: app.user_id.unwrap_or_default(),
            username: admin.username.clone(),
            email: admin.email.clone(),
            handover: None,
            app_link: app.link,
            by_app: true,
        }
    }

    /// Whether the app made this admin in its own user table. Its
    /// `user_id` is then the app's id, or 0 when the app gave none.
    #[must_use]
    pub fn made_by_app(&self) -> bool {
        self.by_app
    }
}

/// A set-password link. No `Display` and a redacted `Debug`, so it
/// reaches only the place that calls [`Self::expose`].
#[derive(Clone)]
pub struct SetPasswordLink(String);

impl SetPasswordLink {
    pub(crate) fn new(link: String) -> Self {
        Self(link)
    }

    /// The link itself. Show it once; never log or store it.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for SetPasswordLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SetPasswordLink([redacted])")
    }
}

/// Headers for a page that shows a link or is reached through one.
/// `same-origin`, not `no-referrer`: under that browsers send
/// `Origin: null` and the CSRF check refuses the page's own forms.
pub(crate) fn guard_link_page(h: &mut axum::http::HeaderMap) {
    use axum::http::{header, HeaderValue};
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("same-origin"),
    );
}

/// How a first admin got their set-password link.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum Handover {
    /// Mailed to this address.
    Mailed { to: String },
    /// No mailer: give this to the admin.
    Link(SetPasswordLink),
    /// The mail failed; give this to the admin instead.
    MailFailed(SetPasswordLink),
    /// The app made the admin and gave no link: it hands over itself.
    ByApp,
}

impl Handover {
    /// The link the operator must pass on, if it was not mailed.
    #[must_use]
    pub fn link(&self) -> Option<&SetPasswordLink> {
        match self {
            Self::Mailed { .. } | Self::ByApp => None,
            Self::Link(l) | Self::MailFailed(l) => Some(l),
        }
    }
}

/// How a deployment hands a first admin their set-password link.
///
/// The key is derived from the tenant session secret, so the tenant admin
/// that redeems the link must run with the same one.
#[derive(Clone)]
pub struct FirstAdminHandover {
    key: [u8; 32],
    set_password_path: String,
    ttl: Duration,
    apex: super::server::LinkApex,
    #[cfg(feature = "email")]
    mail: Option<Mail>,
}

#[cfg(feature = "email")]
#[derive(Clone)]
struct Mail {
    mailer: crate::email::BoxedMailer,
    from: String,
}

impl std::fmt::Debug for FirstAdminHandover {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FirstAdminHandover")
            .field("set_password_path", &self.set_password_path)
            .field("ttl", &self.ttl)
            .field("mails", &self.mails())
            .finish_non_exhaustive()
    }
}

impl FirstAdminHandover {
    /// Links last three days by default.
    pub const DEFAULT_TTL: Duration = Duration::from_secs(72 * 60 * 60);

    /// Sign links with `tenant_secret`, the tenant admin's session secret.
    #[must_use]
    pub fn new(tenant_secret: &SessionSecret) -> Self {
        Self {
            key: link_key(tenant_secret),
            set_password_path: super::routes::RouteConfig::default().change_password_url,
            ttl: Self::DEFAULT_TTL,
            apex: super::server::LinkApex::default(),
            #[cfg(feature = "email")]
            mail: None,
        }
    }

    /// Link to this apex, the one the server dispatches on.
    #[must_use]
    pub(crate) fn apex(mut self, apex: super::server::LinkApex) -> Self {
        self.apex = apex;
        self
    }

    /// The tenant admin's change-password path, if not the default.
    #[must_use]
    pub fn set_password_path(mut self, path: impl Into<String>) -> Self {
        self.set_password_path = path.into();
        self
    }

    #[must_use]
    pub fn ttl(mut self, ttl: Duration) -> Self {
        self.ttl = ttl;
        self
    }

    /// Mail links from `from` instead of returning them.
    #[cfg(feature = "email")]
    #[must_use]
    pub fn mailer(mut self, mailer: crate::email::BoxedMailer, from: impl Into<String>) -> Self {
        self.mail = Some(Mail {
            mailer,
            from: from.into(),
        });
        self
    }

    /// Whether links are mailed rather than handed back.
    #[must_use]
    pub fn mails(&self) -> bool {
        #[cfg(feature = "email")]
        {
            self.mail.is_some()
        }
        #[cfg(not(feature = "email"))]
        {
            false
        }
    }

    /// Hours a link stays valid, for the text around it.
    #[must_use]
    pub fn ttl_hours(&self) -> u64 {
        self.ttl.as_secs() / 3600
    }

    /// How long a link stays valid, for the text around it: "72 hours",
    /// "30 minutes".
    pub(crate) fn valid_for(&self) -> String {
        let minutes = self.ttl.as_secs() / 60;
        let (n, unit) = if minutes >= 60 && minutes % 60 == 0 {
            (minutes / 60, "hour")
        } else {
            (minutes, "minute")
        };
        format!("{n} {unit}{}", if n == 1 { "" } else { "s" })
    }

    /// Issue `admin`'s link and mail it, or hand it back. `request_host`
    /// is the caller's `Host`, the last fallback for the tenant's port.
    ///
    /// # Errors
    /// [`TenancyError::Validation`] when no resolver routes `org` (no
    /// host or path prefix), so the link would be dead.
    pub async fn hand_over(
        &self,
        org: &Org,
        admin: &CreatedAdmin,
        request_host: Option<&str>,
    ) -> Result<Handover, TenancyError> {
        // An app's admin gets the app's link, or none.
        let link = match (&admin.app_link, admin.by_app) {
            (Some(link), _) => link.clone(),
            (None, true) => return Ok(Handover::ByApp),
            (None, false) => self.link(org, admin.user_id, request_host)?,
        };
        #[cfg(feature = "email")]
        if let Some(mail) = &self.mail {
            return match mail
                .mailer
                .send(&self.email(org, admin, &mail.from, &link))
                .await
            {
                Ok(()) => Ok(Handover::Mailed {
                    to: admin.email.clone(),
                }),
                Err(e) => {
                    tracing::warn!(
                        target: "rustango::tenancy::first_admin",
                        slug = %org.slug,
                        error = %e,
                        "could not mail the first admin's set-password link"
                    );
                    Ok(Handover::MailFailed(link))
                }
            };
        }
        Ok(Handover::Link(link))
    }

    /// Fill in `outcome`'s first admin handover, if it has one.
    pub async fn hand_over_outcome(
        &self,
        registry: &crate::sql::Pool,
        outcome: &mut super::provision::ProvisionOutcome,
        request_host: Option<&str>,
    ) -> Result<(), TenancyError> {
        let Some(admin) = outcome.first_admin.as_mut() else {
            return Ok(());
        };
        let org = Org::objects()
            .where_(Org::id.eq(outcome.org_id))
            .fetch(registry)
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| TenancyError::Validation(format!("no tenant `{}`", outcome.slug)))?;
        admin.handover = Some(self.hand_over(&org, admin, request_host).await?);
        Ok(())
    }

    fn link(
        &self,
        org: &Org,
        user_id: i64,
        request_host: Option<&str>,
    ) -> Result<SetPasswordLink, TenancyError> {
        let signed = crate::auth::flows::PasswordReset::issue(
            &crate::auth::flows::LinkScope::from(org),
            LINK_BASE,
            user_id,
            &self.key,
            self.ttl,
        );
        let query = signed.split_once('?').map_or("", |(_, q)| q);
        let page =
            super::server::tenant_link(org, &self.set_password_path, request_host, &self.apex)?;
        Ok(SetPasswordLink(format!("{page}?{query}")))
    }

    #[cfg(feature = "email")]
    fn email(
        &self,
        org: &Org,
        admin: &CreatedAdmin,
        from: &str,
        link: &SetPasswordLink,
    ) -> crate::email::Email {
        // No CR/LF from a tenant name may reach a mail header.
        let name: String = org
            .brand_label()
            .chars()
            .filter(|c| !c.is_control())
            .collect();
        let field = super::login_field();
        let sign_in_as = match field {
            crate::auth::login_field::LoginField::Username => &admin.username,
            #[cfg(feature = "sso")]
            crate::auth::login_field::LoginField::Email => &admin.email,
        };
        crate::email::Email::new()
            .to(admin.email.clone())
            .from(from)
            .subject(format!("Set your password for {name}"))
            .body(format!(
                "An administrator account was created for you on {name}.\n\n\
                 {}: {sign_in_as}\n\n\
                 Set your password here. The link works once and expires in {}:\n\
                 {}\n",
                field.label(),
                self.valid_for(),
                link.expose(),
            ))
    }
}

/// The key links are signed with: derived, so a link is never a valid MAC
/// of a session cookie or anything else signed with the same secret.
pub(crate) fn link_key(secret: &SessionSecret) -> [u8; 32] {
    crate::auth::signed_cookie::sign(secret, b"rustango-set-password-link-v1")
}

/// Whether a request query carries a set-password link.
pub(crate) fn is_link_query(query: &str) -> bool {
    query.split('&').any(|p| p == "purpose=pwreset")
        && query.split('&').any(|p| p.starts_with("signature="))
}

/// The signed form of a link whose query is `query`.
pub(crate) fn signed_link(query: &str) -> String {
    format!("{LINK_BASE}?{query}")
}

/// Create `admin` as a superuser of `org` with a password nobody holds.
///
/// A resumed run reuses the superuser an earlier run made for the same
/// admin; any other existing superuser refuses, so a resume never adds one.
pub(crate) async fn create<DB: TenantDb>(
    pools: &TenantPools<DB>,
    org: &Org,
    admin: &FirstAdmin,
) -> Result<CreatedAdmin, TenancyError> {
    let pool = pools.operator_pool_dyn(org).await?.0;
    let taken: Vec<User> = User::objects()
        .where_(User::username.eq(admin.username.clone()))
        .limit(1)
        .fetch(&pool)
        .await?;
    if let Some(user) = taken.into_iter().next() {
        if !is_same_admin(&user, admin) {
            return Err(TenancyError::Validation(format!(
                "the tenant already has a user `{}`",
                admin.username
            )));
        }
        return Ok(CreatedAdmin {
            user_id: user.id.require()?,
            username: user.username,
            email: admin.email.clone(),
            handover: None,
            app_link: None,
            by_app: false,
        });
    }
    let superusers: Vec<User> = User::objects()
        .where_(User::is_superuser.eq(true))
        .limit(1)
        .fetch(&pool)
        .await?;
    if !superusers.is_empty() {
        return Err(TenancyError::Validation(
            "the tenant already has a superuser; a first admin cannot be added".to_owned(),
        ));
    }
    // Generated and dropped here: the admin sets their own through the link.
    let unusable = super::password::hash_async(&super::password::generate(32)).await?;
    let user = NewUser {
        username: &admin.username,
        password_hash: unusable,
        is_superuser: true,
        email: Some(&admin.email),
    }
    .insert(&pool)
    .await?;
    let created = CreatedAdmin {
        user_id: user.id.require()?,
        username: admin.username.clone(),
        email: admin.email.clone(),
        handover: None,
        app_link: None,
        by_app: false,
    };
    audit(&pools.registry_pool(), org, &created).await;
    Ok(created)
}

/// `user` is the superuser an earlier run made for `admin`.
fn is_same_admin(user: &User, admin: &FirstAdmin) -> bool {
    let email_matches = user
        .email
        .as_deref()
        .is_some_and(|e| e.eq_ignore_ascii_case(&admin.email));
    user.is_superuser && user.active && email_matches
}

/// Record the creation in the registry's audit log. Never the link.
/// An app's admin is logged against the tenant: it is not a `rustango_users` row.
pub(crate) async fn audit(registry: &crate::sql::Pool, org: &Org, admin: &CreatedAdmin) {
    let (table, source) = if admin.by_app {
        ("rustango_orgs", "provision:app_first_admin")
    } else {
        ("rustango_users", "provision:first_admin")
    };
    let entry = crate::orm::audit::PendingEntry::new(
        table,
        format!("{}:{}", org.slug, admin.user_id),
        crate::orm::audit::AuditOp::Create,
        crate::orm::audit::AuditSource::Custom(source.to_owned()),
        serde_json::json!({
            "tenant_slug": org.slug,
            "username": admin.username,
            "is_superuser": true,
            "made_by_app": admin.by_app,
        }),
    );
    if let Err(e) = crate::orm::audit::emit_one(registry, &entry).await {
        tracing::error!(
            target: "rustango::tenancy::first_admin",
            slug = %org.slug,
            error = %e,
            "the first admin's creation was NOT written to the audit log"
        );
    }
}

/// Issue a fresh set-password link for an existing tenant user.
///
/// # Errors
/// No such user, or a driver failure.
pub async fn hand_over_user<DB: TenantDb>(
    pools: &TenantPools<DB>,
    org: &Org,
    username: &str,
    handover: &FirstAdminHandover,
) -> Result<Handover, TenancyError> {
    let pool = pools.operator_pool_dyn(org).await?.0;
    let user = User::objects()
        .where_(User::username.eq(username.to_owned()))
        .fetch(&pool)
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| {
            TenancyError::Validation(format!("no user `{username}` in tenant `{}`", org.slug))
        })?;
    if !user.active {
        // The link would set a password nobody can sign in with.
        return Err(TenancyError::Validation(format!(
            "user `{username}` is inactive; activate it first"
        )));
    }
    // Rows an older build made without `sso` have no email.
    let email = match &user.email {
        Some(e) => e.clone(),
        None if crate::core::validators::is_email(&user.username) => user.username.clone(),
        None => String::new(),
    };
    let admin = CreatedAdmin {
        user_id: user.id.require()?,
        username: user.username,
        email,
        handover: None,
        app_link: None,
        by_app: false,
    };
    if admin.email.is_empty() && handover.mails() {
        // Nowhere to mail it: hand it back.
        return Ok(Handover::Link(handover.link(org, admin.user_id, None)?));
    }
    handover.hand_over(org, &admin, None).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secret() -> SessionSecret {
        SessionSecret::from_bytes(vec![9; 32])
    }

    fn org(id: i64) -> Org {
        crate::testkit::org_with(|o| {
            o.id = crate::sql::Auto::from(id);
            o.slug = "acme".into();
            o.host_pattern = Some("acme.localhost".into());
        })
    }

    /// Half an hour is not "0 hours".
    #[test]
    fn the_validity_text_names_minutes_too() {
        for (secs, text) in [
            (1800, "30 minutes"),
            (3600, "1 hour"),
            (5400, "90 minutes"),
            (72 * 3600, "72 hours"),
        ] {
            let ttl = std::time::Duration::from_secs(secs);
            let handover = FirstAdminHandover::new(&secret()).ttl(ttl);
            assert_eq!(handover.valid_for(), text);
        }
    }

    #[test]
    fn the_username_defaults_to_the_email_and_bad_input_is_refused() {
        let a = FirstAdmin::new(" ann@acme.test ", None).unwrap();
        assert_eq!(
            (a.email(), a.username()),
            ("ann@acme.test", "ann@acme.test")
        );
        let b = FirstAdmin::new("ann@acme.test", Some("ann")).unwrap();
        assert_eq!(b.username(), "ann");
        assert!(FirstAdmin::new("not-an-email", None).is_err());
        assert!(FirstAdmin::new("ann@acme.test", Some("a b")).is_err());
        assert!(FirstAdmin::new("ann@acme.test", Some(&"x".repeat(65))).is_err());
    }

    #[test]
    fn a_link_never_prints() {
        let link = SetPasswordLink("https://acme.test/change-password?signature=s".into());
        let shown = format!("{:?} {:?}", link, Handover::Link(link.clone()));
        assert!(!shown.contains("signature"), "{shown}");
        let h = FirstAdminHandover::new(&secret());
        assert!(!format!("{h:?}").contains("key"));
    }

    #[cfg(feature = "email")]
    #[test]
    fn a_tenant_name_cannot_break_the_subject() {
        let mut tenant = org(7);
        tenant.display_name = "Acme\r\nBcc: eve@evil.test".into();
        let admin = CreatedAdmin {
            user_id: 1,
            username: "ann".into(),
            email: "ann@acme.test".into(),
            handover: None,
            app_link: None,
            by_app: false,
        };
        let h = FirstAdminHandover::new(&secret());
        let mail = h.email(
            &tenant,
            &admin,
            "ops@acme.test",
            &h.link(&tenant, 1, None).unwrap(),
        );
        assert!(!mail.subject.contains(['\r', '\n']), "{:?}", mail.subject);
    }

    /// The link's query, re-based, verifies for its own tenant only.
    #[test]
    fn a_link_verifies_for_its_tenant_and_no_other() {
        let tenant = org(7);
        let h = FirstAdminHandover::new(&secret());
        let link = h.link(&tenant, 42, None).unwrap();
        let query = link.expose().split_once('?').unwrap().1;
        assert!(
            link.expose().contains("/change-password?"),
            "{}",
            link.expose()
        );
        assert!(is_link_query(query));
        let key = link_key(&secret());
        let scope = crate::auth::flows::LinkScope::from(&tenant);
        assert_eq!(
            crate::auth::flows::PasswordReset::verify(&scope, &signed_link(query), &key),
            Ok(42)
        );
        // Same slug, new id: a purged and re-created tenant.
        let other = crate::auth::flows::LinkScope::from(&org(8));
        assert!(
            crate::auth::flows::PasswordReset::verify(&other, &signed_link(query), &key).is_err()
        );
        let wrong = link_key(&SessionSecret::from_bytes(vec![1; 32]));
        assert!(
            crate::auth::flows::PasswordReset::verify(&scope, &signed_link(query), &wrong).is_err()
        );
    }
}
