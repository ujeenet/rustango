//! Who may enter an admin and what one request may do there: one rule and
//! one resolver for the tenant admin and the bare admin.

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
    /// These codenames only: a signed-in non-superuser, or fixed perms.
    Scoped(Arc<Effective>),
}

impl AdminGrant {
    /// Holds nothing: the state of a page no gate admitted anyone to.
    pub(crate) fn none() -> Self {
        Self::Scoped(Arc::default())
    }

    /// Whether `codename` is held.
    pub(crate) fn has(&self, codename: &str) -> bool {
        match self {
            Self::Full | Self::Ungated => true,
            Self::Scoped(held) => held.has(codename),
        }
    }

    /// Whether `{table}.{action}` is held; builds the codename only when scoped.
    pub(crate) fn has_on(&self, table: &str, action: &str) -> bool {
        match self {
            Self::Full | Self::Ungated => true,
            Self::Scoped(held) => held.has(&format!("{table}.{action}")),
        }
    }

    /// The codenames held, or `None` when every one is.
    pub(crate) fn codenames(&self) -> Option<&[String]> {
        match self {
            Self::Full | Self::Ungated => None,
            Self::Scoped(held) => Some(held.codenames()),
        }
    }

    pub(crate) fn is_scoped(&self) -> bool {
        matches!(self, Self::Scoped(_))
    }
}

/// How the bare admin decides what a signed-in user may do.
#[derive(Clone, Debug)]
pub(crate) enum AdminAccess {
    /// The rule and each user's own grants.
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
/// and a missing one means no access.
#[derive(Clone, Copy, Debug)]
pub(crate) struct AdminRequest;

/// Who a session says is signed in, after the live row check.
#[derive(Clone, Copy, Debug)]
pub(crate) enum SignedIn {
    Superuser,
    #[cfg(feature = "tenancy")]
    Operator,
    /// A non-superuser, held to the rule and their own grants.
    #[cfg(feature = "tenancy")]
    Staff(crate::auth::grants::Holder),
}

/// Why [`resolve`] kept a user out.
#[derive(Debug, thiserror::Error)]
pub(crate) enum AccessRefused {
    /// `missing` names the codename that would let them in, if one would.
    #[error("no admin access")]
    NoAccess { missing: Option<&'static str> },
    /// The grant read failed: refused, never let in.
    #[cfg(feature = "tenancy")]
    #[error("admin access unreadable: {0}")]
    Unavailable(#[source] crate::tenancy::TenancyError),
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
                "Your account has no access to the admin. Ask an administrator for the `{c}` permission."
            ),
            Self::NoAccess { missing: None } => {
                "Your account has no access to the admin: only superusers can use it.".to_owned()
            }
            #[cfg(feature = "tenancy")]
            Self::Unavailable(_) => "Admin access could not be checked. Try again.".to_owned(),
        }
    }
}

/// The one resolver: once per request in both admins and once per sign-in.
/// A superuser or operator gets [`AdminGrant::Full`] without a read; anyone
/// else is read once through the request's [`RequestPerms`](crate::auth::grants::RequestPerms).
#[cfg_attr(not(feature = "tenancy"), allow(unused_variables))]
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
        #[cfg(feature = "tenancy")]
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
            match needs {
                Some(c) if !held.has(c) => Err(AccessRefused::NoAccess { missing: Some(c) }),
                _ => Ok(AdminGrant::Scoped(held)),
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
        assert!(named.contains("`auth.access_admin`"), "{named}");
        let strict = AccessRefused::by_rule(ConsoleAccess::SuperusersOnly).message();
        assert!(strict.contains("only superusers"), "{strict}");
    }
}
