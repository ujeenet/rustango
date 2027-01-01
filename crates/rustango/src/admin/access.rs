//! Who may enter an admin and what one request may do there: one rule and
//! one resolver for the tenant admin and the bare admin.

use crate::auth::grants;
#[cfg(any(feature = "tenancy", feature = "admin-staff"))]
use crate::auth::grants::Holder;
#[cfg(any(feature = "tenancy", feature = "admin-staff"))]
use std::collections::BTreeSet;
use std::sync::Arc;

use crate::auth::grants::Effective;

/// Reserved codename that lets a non-superuser into an admin. Superusers
/// pass every codename check.
///
/// Downstream crates declare their own admin codenames the same way,
/// `auth.access_<crate>_admin`, seed the row in their migrations and check
/// it with [`crate::auth::decorators::permission_required`].
pub const ACCESS_ADMIN_CODENAME: &str = "auth.access_admin";

/// Who may enter the admin. Operators who open it from the operator
/// console always enter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum ConsoleAccess {
    /// Superusers and holders of `auth.access_admin`.
    #[default]
    AccessAdmin,
    /// Superusers only, whatever their roles grant.
    SuperusersOnly,
    /// Any active user, limited to their table permissions.
    AnyActiveUser,
}

/// The codenames of the tables `serves` admits: each model's permissions
/// and its custom views'.
#[cfg(any(feature = "tenancy", feature = "admin-staff"))]
pub(crate) fn table_codenames(serves: impl Fn(&str) -> bool) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for e in crate::core::inventory::iter::<crate::core::ModelEntry> {
        if serves(e.schema.table) {
            let codenames = grants::model_codenames(e.schema);
            out.extend(codenames.into_iter().map(|(c, _)| c));
        }
    }
    for v in crate::core::inventory::iter::<super::AdminCustomView> {
        if serves(v.table) {
            out.insert(format!("{}.{}", v.table, v.required_perm()));
        }
    }
    out
}

/// What a rule needs to decide for one user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    Enter,
    Refuse,
    /// Enter only while the user holds this codename.
    Needs(&'static str),
}

impl ConsoleAccess {
    /// The rule `require_access_admin(required)` meant.
    #[cfg(feature = "tenancy")]
    #[must_use]
    pub(crate) const fn from_required(required: bool) -> Self {
        if required {
            Self::AccessAdmin
        } else {
            Self::AnyActiveUser
        }
    }

    /// The rule for an active user; the codename read is the caller's.
    #[must_use]
    pub(crate) const fn verdict(self, is_superuser: bool) -> Verdict {
        match (self, is_superuser) {
            (Self::AnyActiveUser, _) | (_, true) => Verdict::Enter,
            (Self::SuperusersOnly, false) => Verdict::Refuse,
            (Self::AccessAdmin, false) => Verdict::Needs(ACCESS_ADMIN_CODENAME),
        }
    }
}

/// What one admin request may do. Every admin request carries one, put in
/// its extensions by the gate or the router; none means no access.
#[derive(Clone, Debug)]
pub(crate) enum AdminGrant {
    /// A superuser or an operator.
    Full,
    /// An admin built without a login gate, marked by its own router.
    Ungated,
    /// These codenames only: a tenant admin's non-superuser, or fixed perms.
    Scoped(Arc<Effective>),
    /// An admin-staff login: these codenames, and no admin-only table but
    /// the staff grant tables and those `staff_tables` lists.
    #[cfg(feature = "admin-staff")]
    Staff(Arc<Effective>),
}

impl AdminGrant {
    /// Holds nothing: the state of a page no gate admitted anyone to.
    pub(crate) fn none() -> Self {
        Self::Scoped(Arc::default())
    }

    /// The codenames held, or `None` when every one is.
    fn held(&self) -> Option<&Effective> {
        match self {
            Self::Full | Self::Ungated => None,
            Self::Scoped(held) => Some(held),
            #[cfg(feature = "admin-staff")]
            Self::Staff(held) => Some(held),
        }
    }

    /// Whether `codename` is held.
    pub(crate) fn has(&self, codename: &str) -> bool {
        self.held().is_none_or(|h| h.has(codename))
    }

    /// Whether `{table}.{action}` is held; builds the codename only when scoped.
    pub(crate) fn has_on(&self, table: &str, action: &str) -> bool {
        self.held()
            .is_none_or(|h| h.has(&format!("{table}.{action}")))
    }

    /// The codenames held, or `None` when every one is.
    pub(crate) fn codenames(&self) -> Option<&[String]> {
        self.held().map(Effective::codenames)
    }

    /// Held to codenames: not a superuser, operator or ungated admin.
    pub(crate) fn is_scoped(&self) -> bool {
        self.held().is_some()
    }

    /// An admin-staff login, kept off admin-only tables.
    #[cfg(feature = "admin-staff")]
    pub(crate) fn is_staff(&self) -> bool {
        matches!(self, Self::Staff(_))
    }

    /// No admin-staff logins without the feature.
    #[cfg(not(feature = "admin-staff"))]
    pub(crate) const fn is_staff(&self) -> bool {
        false
    }
}

/// How the bare admin decides what a signed-in user may do. The later
/// builder call (`with_user_perms` or `console_access`) replaces the earlier.
#[derive(Clone, Debug)]
pub(crate) enum AdminAccess {
    /// The rule and each user's own grants (staff need `admin-staff`).
    Rule(ConsoleAccess),
    /// One codename set for every request (`with_user_perms`); the gate
    /// still admits only superusers.
    Fixed(Arc<Effective>),
}

/// The strictest rule; `Builder::new` sets it explicitly too.
impl Default for AdminAccess {
    fn default() -> Self {
        Self::Rule(ConsoleAccess::SuperusersOnly)
    }
}

impl AdminAccess {
    /// Whether anyone this admin admits may add to `table`: fixed perms
    /// decide, a rule admits superusers.
    pub(crate) fn may_add(&self, table: &str) -> bool {
        match self {
            Self::Rule(_) => true,
            Self::Fixed(held) => held.has(&format!("{table}.add")),
        }
    }

    /// The rule the login gate applies.
    pub(crate) fn rule(&self) -> ConsoleAccess {
        match self {
            Self::Rule(rule) => *rule,
            Self::Fixed(_) => ConsoleAccess::SuperusersOnly,
        }
    }
}

/// Marks a request the admin router serves, so [`AdminGrant`] is read there
/// and a missing one means no access; says which table its sessions name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AdminRequest {
    /// The bare admin's own login: `rustango_admin_users` rows.
    AdminUsers,
    /// No login of its own: a tenant admin's users, or an ungated admin.
    TenantUsers,
}

tokio::task_local! {
    /// The request's [`AdminRequest`], so its error pages know whose grants apply.
    pub(crate) static REQUEST_USERS: AdminRequest;
}

/// Whether the current admin request's users take grants from an app source
/// that replaces the framework tables; admin-staff logins never do.
pub(crate) fn grants_from_source() -> bool {
    REQUEST_USERS
        .try_with(|u| *u == AdminRequest::TenantUsers)
        .unwrap_or(false)
        && grants::tenant_grants_replaced()
}

/// Who a session says is signed in, after the live row check.
#[derive(Clone, Copy, Debug)]
pub(crate) enum SignedIn {
    Superuser,
    #[cfg(feature = "tenancy")]
    Operator,
    /// A non-superuser, held to the rule and their own grants.
    #[cfg(any(feature = "tenancy", feature = "admin-staff"))]
    Staff(Holder),
}

/// Why [`resolve`] kept a user out.
#[derive(Debug, thiserror::Error)]
pub(crate) enum AccessRefused {
    /// `missing` names the codename that would let them in, if one would.
    #[error("no admin access")]
    NoAccess { missing: Option<&'static str> },
    /// The grant read failed: refused, never let in.
    #[cfg(any(feature = "tenancy", feature = "admin-staff"))]
    #[error("admin access unreadable: {0}")]
    Unavailable(#[source] crate::auth::grants::ReadError),
}

impl AccessRefused {
    /// The refusal for a user the rule asks nothing more of.
    pub(crate) fn by_rule(rule: ConsoleAccess) -> Self {
        Self::NoAccess {
            missing: match rule.verdict(false) {
                Verdict::Needs(c) => Some(c),
                Verdict::Enter | Verdict::Refuse => None,
            },
        }
    }

    /// What the 403 page says, in both admins.
    pub(crate) fn message(&self) -> String {
        match self {
            Self::NoAccess { missing: Some(c) } => format!(
                "Your account has no access to the admin. Ask an administrator for the {c} permission."
            ),
            Self::NoAccess { missing: None } => {
                "Your account has no access to the admin: only superusers can use it.".to_owned()
            }
            #[cfg(any(feature = "tenancy", feature = "admin-staff"))]
            Self::Unavailable(_) => "Admin access could not be checked. Try again.".to_owned(),
        }
    }
}

/// The one resolver: once per request in both admins and once per sign-in.
/// A superuser or operator gets [`AdminGrant::Full`] without a read; anyone
/// else is read once through the request's [`RequestPerms`](crate::auth::grants::RequestPerms).
#[cfg_attr(
    not(any(feature = "tenancy", feature = "admin-staff")),
    allow(unused_variables)
)]
pub(crate) async fn resolve(
    rule: ConsoleAccess,
    who: SignedIn,
    ext: &mut axum::http::Extensions,
    pool: &crate::sql::Pool,
) -> Result<AdminGrant, AccessRefused> {
    match who {
        SignedIn::Superuser => Ok(AdminGrant::Full),
        #[cfg(feature = "tenancy")]
        SignedIn::Operator => Ok(AdminGrant::Full),
        #[cfg(any(feature = "tenancy", feature = "admin-staff"))]
        SignedIn::Staff(holder) => {
            let needs = match rule.verdict(false) {
                Verdict::Refuse => return Err(AccessRefused::by_rule(rule)),
                Verdict::Enter => None,
                Verdict::Needs(c) => Some(c),
            };
            let held = crate::auth::grants::RequestPerms::install(ext)
                .get(holder, pool)
                .await
                .map_err(AccessRefused::Unavailable)?;
            match (needs, holder) {
                (Some(c), _) if !held.has(c) => Err(AccessRefused::NoAccess { missing: Some(c) }),
                #[cfg(feature = "admin-staff")]
                (_, Holder::AdminUser(_)) => Ok(AdminGrant::Staff(held)),
                #[cfg(feature = "tenancy")]
                (_, Holder::TenantUser(_)) => Ok(AdminGrant::Scoped(held)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_rule_decides_once() {
        use ConsoleAccess::*;
        assert_eq!(
            AccessAdmin.verdict(false),
            Verdict::Needs(ACCESS_ADMIN_CODENAME)
        );
        assert_eq!(AccessAdmin.verdict(true), Verdict::Enter);
        assert_eq!(SuperusersOnly.verdict(false), Verdict::Refuse);
        assert_eq!(SuperusersOnly.verdict(true), Verdict::Enter);
        assert_eq!(AnyActiveUser.verdict(false), Verdict::Enter);
        #[cfg(feature = "tenancy")]
        {
            assert_eq!(ConsoleAccess::from_required(true), AccessAdmin);
            assert_eq!(ConsoleAccess::from_required(false), AnyActiveUser);
        }
    }

    /// The refusal names the codename only when one would let the user in.
    #[test]
    fn a_refusal_names_what_is_missing() {
        let named = AccessRefused::by_rule(ConsoleAccess::AccessAdmin).message();
        assert!(
            named.contains("the auth.access_admin permission"),
            "{named}"
        );
        let strict = AccessRefused::by_rule(ConsoleAccess::SuperusersOnly).message();
        assert!(strict.contains("only superusers"), "{strict}");
    }
}
