//! The one place that decides what a tenant login may reach.

// Only Postgres schema mode builds plans until database mode does.
#![cfg_attr(not(feature = "postgres"), allow(dead_code))]

use crate::sql::logins::{At, Grant, GrantTarget};
pub use crate::sql::server::Rights;
use crate::sql::server::{Login, LoginScope, SiblingName};

use super::TenantAuth;

/// Who migrates the tenant: its own login, or a separate migrator.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub(crate) enum Migrates {
    #[cfg_attr(not(test), allow(dead_code))] // database mode uses it next
    TenantLogin,
    #[cfg_attr(not(test), allow(dead_code))] // database mode uses it next
    Migrator(Login),
    /// Schema mode: the registry login owns and migrates every schema.
    Registry,
}

/// A per-tenant sibling this tenant has claimed.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub(crate) struct OwnSibling(SiblingName);

impl OwnSibling {
    /// Only the sibling-claims code knows a claim is this tenant's.
    pub(crate) fn claimed(name: SiblingName) -> Self {
        Self(name)
    }
}

/// A sibling every tenant shares: read-only for each.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub(crate) struct SharedSibling(SiblingName);

impl SharedSibling {
    pub(crate) fn shared(name: SiblingName) -> Self {
        Self(name)
    }
}

/// Every grant a tenant login gets, and nothing else.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub(crate) struct GrantPlan {
    scope: LoginScope,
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
        let sibling = |name: &SiblingName| GrantTarget::Sibling {
            name: name.clone(),
            home: At::home_of(scope),
        };
        let mut grants = vec![Grant::new(GrantTarget::Own(scope.clone()), mine)];
        grants.extend(own.iter().map(|s| Grant::new(sibling(&s.0), mine)));
        // Shared data is read-only to every tenant, whoever migrates.
        grants.extend(
            shared
                .iter()
                .map(|s| Grant::new(sibling(&s.0), Rights::Read)),
        );
        Some(Self {
            scope: scope.clone(),
            grants,
            migrates,
        })
    }

    /// Schema mode: `USAGE` on the schemas holding extensions on the
    /// tenant's `search_path`, so their types and operators resolve.
    #[must_use]
    pub(crate) fn with_extension_schemas(mut self, schemas: &[String]) -> Self {
        if self.scope.schema_parts().is_some() {
            self.grants.extend(
                schemas
                    .iter()
                    .map(|s| Grant::new(GrantTarget::ExtensionSchema(s.clone()), Rights::Read)),
            );
        }
        self
    }

    /// The databases the app's setup made for the tenant: its login
    /// migrates them as it does its own.
    #[must_use]
    pub(crate) fn with_app_databases(
        mut self,
        scopes: impl IntoIterator<Item = LoginScope>,
    ) -> Self {
        self.grants.extend(
            scopes
                .into_iter()
                .map(|s| Grant::new(GrantTarget::Own(s), Rights::Migrate)),
        );
        self
    }

    /// The tenant's own scope: its first grant.
    pub(crate) fn scope(&self) -> &LoginScope {
        &self.scope
    }

    /// What the login gets on its own scope: `Migrate` unless a migrator runs.
    pub(crate) fn own_rights(&self) -> Rights {
        self.grants[0].rights
    }

    pub(crate) fn grants(&self) -> &[Grant] {
        &self.grants
    }

    #[must_use]
    #[cfg_attr(not(test), allow(dead_code))] // database mode uses it next
    pub(crate) fn migrates(&self) -> &Migrates {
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
            let got: Vec<(GrantTarget, Rights)> = plan
                .grants()
                .iter()
                .map(|g| (g.on.clone(), g.rights))
                .collect();
            let sibling = |s| GrantTarget::Sibling {
                name: sib(s),
                home: At::Server,
            };
            assert_eq!(
                got,
                vec![
                    (
                        GrantTarget::Own(LoginScope::schema("app", "acme").unwrap()),
                        mine
                    ),
                    (sibling("acme_dw"), mine),
                    (sibling("geo"), Rights::Read),
                ]
            );
            assert_eq!(plan.migrates(), &migrates);
        }
    }

    /// Schema mode: the registry migrates, so the login keeps rows only.
    #[test]
    fn a_registry_migrated_tenant_gets_rows() {
        let auth = TenantAuth::Schema(LoginScope::schema("app", "acme").unwrap());
        let plan = GrantPlan::for_tenant(&auth, &[], &[], Migrates::Registry)
            .unwrap()
            .with_extension_schemas(&["extensions".into()]);
        assert_eq!(plan.own_rights(), Rights::Rows);
        assert_eq!(
            plan.grants()[1],
            Grant::new(
                GrantTarget::ExtensionSchema("extensions".into()),
                Rights::Read
            )
        );
    }

    #[test]
    fn logins_not_ours_get_no_plan() {
        for auth in [
            TenantAuth::Registry,
            TenantAuth::File,
            TenantAuth::Shared {
                user: Some("app".into()),
            },
            TenantAuth::Stored {
                login: LoginName::new("acme").unwrap(),
            },
        ] {
            assert!(GrantPlan::for_tenant(&auth, &[], &[], Migrates::TenantLogin).is_none());
        }
    }
}
