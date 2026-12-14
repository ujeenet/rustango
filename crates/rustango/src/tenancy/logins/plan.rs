//! The one place that decides what a tenant login may reach.
// The emitters and `LoginAdmin` read the plan next.
#![cfg_attr(not(test), allow(dead_code))]

pub use crate::sql::server::Rights;
use crate::sql::server::{Login, SiblingName};

use super::{LoginScope, TenantAuth};

/// Who migrates the tenant: its own login, or a separate migrator.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Migrates {
    TenantLogin,
    Migrator(Login),
}

/// A per-tenant sibling this tenant has claimed.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct OwnSibling(SiblingName);

impl OwnSibling {
    /// Only the sibling-claims code knows a claim is this tenant's.
    pub(crate) fn claimed(name: SiblingName) -> Self {
        Self(name)
    }

    #[must_use]
    pub fn name(&self) -> &str {
        self.0.as_str()
    }
}

/// A sibling every tenant shares: read-only for each.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SharedSibling(SiblingName);

impl SharedSibling {
    pub(crate) fn shared(name: SiblingName) -> Self {
        Self(name)
    }

    #[must_use]
    pub fn name(&self) -> &str {
        self.0.as_str()
    }
}

/// What a grant is on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GrantOn {
    /// The tenant's own schema or database.
    Own(LoginScope),
    Sibling(SiblingName),
}

/// One grant of a plan. Built only in this file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Grant {
    on: GrantOn,
    rights: Rights,
}

impl Grant {
    pub(crate) fn on(&self) -> &GrantOn {
        &self.on
    }

    pub(crate) fn rights(&self) -> Rights {
        self.rights
    }
}

/// Every grant a tenant login gets, and nothing else.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct GrantPlan {
    grants: Vec<Grant>,
    migrates: Migrates,
}

impl GrantPlan {
    /// The plan of a tenant with a login of its own; `None` for the
    /// registry, shared, stored and file logins, which get no grants.
    pub(crate) fn for_tenant(
        auth: &TenantAuth,
        own: &[OwnSibling],
        shared: &[SharedSibling],
        migrates: Migrates,
    ) -> Option<Self> {
        let scope = match auth {
            TenantAuth::Schema(scope) | TenantAuth::Derived(scope) => scope,
            _ => return None,
        };
        let mine = match migrates {
            Migrates::TenantLogin => Rights::Migrate,
            _ => Rights::Rows,
        };
        let mut grants = vec![Grant {
            on: GrantOn::Own(scope.clone()),
            rights: mine,
        }];
        grants.extend(own.iter().map(|s| Grant {
            on: GrantOn::Sibling(s.0.clone()),
            rights: mine,
        }));
        // Shared data is read-only to every tenant, whoever migrates.
        grants.extend(shared.iter().map(|s| Grant {
            on: GrantOn::Sibling(s.0.clone()),
            rights: Rights::Read,
        }));
        Some(Self { grants, migrates })
    }

    pub(crate) fn grants(&self) -> &[Grant] {
        &self.grants
    }

    #[must_use]
    pub fn migrates(&self) -> &Migrates {
        &self.migrates
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql::server::LoginName;

    fn sib(s: &str) -> SiblingName {
        SiblingName::new(s).unwrap()
    }

    #[test]
    fn a_shared_sibling_is_read_only() {
        let auth = TenantAuth::Schema(LoginScope::schema("app", "acme").unwrap());
        let migrator = Migrates::Migrator(Login::new(LoginName::new("mig").unwrap()));
        for migrates in [Migrates::TenantLogin, migrator] {
            let plan = GrantPlan::for_tenant(
                &auth,
                &[OwnSibling::claimed(sib("acme_dw"))],
                &[SharedSibling::shared(sib("geo"))],
                migrates.clone(),
            )
            .unwrap();
            let mine = if migrates == Migrates::TenantLogin {
                Rights::Migrate
            } else {
                Rights::Rows
            };
            let got: Vec<(GrantOn, Rights)> = plan
                .grants()
                .iter()
                .map(|g| (g.on().clone(), g.rights()))
                .collect();
            assert_eq!(
                got,
                vec![
                    (
                        GrantOn::Own(LoginScope::schema("app", "acme").unwrap()),
                        mine
                    ),
                    (GrantOn::Sibling(sib("acme_dw")), mine),
                    (GrantOn::Sibling(sib("geo")), Rights::Read),
                ]
            );
            assert_eq!(plan.migrates(), &migrates);
        }
    }

    #[test]
    fn logins_not_ours_get_no_plan() {
        for auth in [
            TenantAuth::Registry,
            TenantAuth::File,
            TenantAuth::Shared { user: "app".into() },
            TenantAuth::Stored {
                login: LoginName::new("acme").unwrap(),
            },
        ] {
            assert!(GrantPlan::for_tenant(&auth, &[], &[], Migrates::TenantLogin).is_none());
        }
    }
}
