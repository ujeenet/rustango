//! `core::table_policy` checked against the framework's own models, which
//! live above the ORM.

mod credential_tests {
    use crate::core::table_policy::assert_no_credentials;

    fn refusal(f: impl FnOnce()) -> String {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
            .err()
            .and_then(|e| e.downcast_ref::<String>().cloned())
            .unwrap_or_default()
    }

    /// A tenant user's hash and an org's database URL are credentials.
    #[test]
    fn user_hash_and_org_url_are_credentials_and_refused() {
        use crate::core::Model as _;
        let user = crate::auth::User::SCHEMA;
        let org = crate::core::tenant::Org::SCHEMA;
        assert!(user.field("password_hash").unwrap().is_credential());
        assert!(org.field("database_url").unwrap().is_credential());
        assert!(
            refusal(|| assert_no_credentials(user, "t", ["id", "password_hash"]))
                .contains("password_hash")
        );
        assert!(
            refusal(|| assert_no_credentials(org, "t", ["database_url"])).contains("database_url")
        );
        assert_no_credentials(user, "t", ["id", "username", "email"]);
    }
}

mod tests {
    use crate::core::table_policy::table_access;
    use crate::core::TableAccess;

    /// A generic view over these would mint a password hash or raise an agent's rights.
    #[test]
    fn identity_and_grant_tables_are_admin_only() {
        for t in [
            "rustango_operators",
            "rustango_admin_users",
            "rustango_api_keys",
            "rustango_permissions",
            "rustango_roles",
            "rustango_role_permissions",
            "rustango_user_roles",
            "rustango_user_permissions",
            #[cfg(feature = "mcp")]
            "rustango_agent_grants",
            #[cfg(feature = "mcp")]
            "rustango_agents",
            #[cfg(feature = "mcp")]
            "rustango_agent_skills",
            #[cfg(feature = "mcp")]
            "rustango_agent_skill_tools",
            #[cfg(feature = "mcp")]
            "rustango_agent_skill_permissions",
            #[cfg(feature = "mcp")]
            "rustango_agent_skill_resources",
        ] {
            assert_eq!(table_access(t), Some(TableAccess::AdminOnly), "{t}");
        }
    }

    /// The tables the old hand-kept lists named keep their level.
    #[test]
    fn listed_tables_keep_their_level() {
        use crate::core::Model;
        let mut expect = vec![
            (
                <crate::tenancy::DbServer as Model>::SCHEMA,
                TableAccess::Never,
            ),
            (
                <crate::tenancy::TenantDatabase as Model>::SCHEMA,
                TableAccess::Never,
            ),
            (
                <crate::tenancy::Operator as Model>::SCHEMA,
                TableAccess::AdminOnly,
            ),
            (
                <crate::tenancy::auth_backends::ApiKey as Model>::SCHEMA,
                TableAccess::AdminOnly,
            ),
            (
                <crate::tenancy::UsedJti as Model>::SCHEMA,
                TableAccess::Never,
            ),
        ];
        #[cfg(feature = "admin")]
        expect.push((
            <crate::admin::user::AdminUser as Model>::SCHEMA,
            TableAccess::AdminOnly,
        ));
        #[cfg(all(feature = "admin", feature = "totp"))]
        expect.push((
            <crate::admin::totp_store::AdminTotp as Model>::SCHEMA,
            TableAccess::Never,
        ));
        #[cfg(feature = "totp")]
        expect.push((
            <crate::tenancy::OperatorTotp as Model>::SCHEMA,
            TableAccess::Never,
        ));
        #[cfg(feature = "passkey")]
        expect.push((
            <crate::auth::passkey::WebauthnCredential as Model>::SCHEMA,
            TableAccess::Never,
        ));
        #[cfg(feature = "mcp")]
        expect.extend([
            (
                <crate::tenancy::Agent as Model>::SCHEMA,
                TableAccess::AdminOnly,
            ),
            (
                <crate::tenancy::AgentGrant as Model>::SCHEMA,
                TableAccess::AdminOnly,
            ),
        ]);
        #[cfg(feature = "sso")]
        expect.extend([
            (
                <crate::auth::sso::SsoProvider as Model>::SCHEMA,
                TableAccess::AdminOnly,
            ),
            (
                <crate::auth::sso::SsoLink as Model>::SCHEMA,
                TableAccess::AdminOnly,
            ),
            (
                <crate::auth::sso::policy::SsoInvite as Model>::SCHEMA,
                TableAccess::AdminOnly,
            ),
            (
                <crate::auth::sso::policy::SsoSharedOverride as Model>::SCHEMA,
                TableAccess::AdminOnly,
            ),
            (
                <crate::auth::sso::policy::SsoTenantPolicy as Model>::SCHEMA,
                TableAccess::AdminOnly,
            ),
            (
                <crate::auth::sso::policy::SsoLandingRule as Model>::SCHEMA,
                TableAccess::AdminOnly,
            ),
        ]);
        #[cfg(feature = "admin-sso")]
        expect.push((
            <crate::tenancy::sso::SharedSsoProvider as Model>::SCHEMA,
            TableAccess::AdminOnly,
        ));
        for (schema, level) in expect {
            assert_eq!(table_access(schema.table), Some(level), "{}", schema.table);
        }
    }

    /// SQLite and MySQL fold table-name case, so the lookup does too.
    #[test]
    fn table_lookup_ignores_case() {
        assert_eq!(
            table_access("Rustango_Operators"),
            Some(TableAccess::AdminOnly)
        );
    }

    /// A table no model registers has no declared level.
    #[test]
    fn an_unknown_table_has_no_level() {
        assert_eq!(table_access("no_such_table_anywhere"), None);
    }
}
