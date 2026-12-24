//! Whose grants, and what they hold: the one reader both admins and every
//! permission check share.
//!
//! Grants are read once per request ([`RequestPerms`]) and never cached
//! across requests. A future cross-request cache must key on
//! `(Holder, PoolId)` and drop on grant writes.

/// What a holder may do, for every codename at once.
#[derive(Debug, Default)]
pub(crate) struct Effective {
    superuser: bool,
    /// Byte-sorted, each once, whichever store they came from.
    codenames: Vec<String>,
}

impl Effective {
    fn new(superuser: bool, mut codenames: Vec<String>) -> Self {
        codenames.sort_unstable();
        codenames.dedup();
        Self {
            superuser,
            codenames,
        }
    }

    /// A fixed codename set for a non-superuser.
    pub(crate) fn fixed(codenames: impl IntoIterator<Item = String>) -> Self {
        Self::new(false, codenames.into_iter().collect())
    }

    /// Whether `codename` is held; a superuser holds every one.
    pub(crate) fn has(&self, codename: &str) -> bool {
        self.superuser || self.codenames.iter().any(|c| c == codename)
    }

    /// Whether the holder is an active superuser.
    #[cfg(any(feature = "tenancy", feature = "admin-staff"))]
    pub(crate) fn is_superuser(&self) -> bool {
        self.superuser
    }

    /// The codenames held outright, a superuser's included.
    pub(crate) fn codenames(&self) -> &[String] {
        &self.codenames
    }

    /// The flag and codenames, for a serializer's caller context.
    #[cfg(all(feature = "serializer", feature = "tenancy"))]
    pub(crate) fn parts(&self) -> (bool, &[String]) {
        (self.superuser, &self.codenames)
    }
}

/// The permissions model `s` declares, as `(codename, display name)`: none
/// when it opts out, `default_permissions` narrowing the four actions, then its extras.
#[cfg(any(feature = "tenancy", feature = "admin-staff"))]
pub(crate) fn model_codenames(s: &crate::core::ModelSchema) -> Vec<(String, String)> {
    if !s.permissions {
        return Vec::new();
    }
    let actions = [
        ("add", "Can add"),
        ("change", "Can change"),
        ("delete", "Can delete"),
        ("view", "Can view"),
    ];
    let crud = actions
        .into_iter()
        .filter(|(a, _)| s.default_permissions.is_empty() || s.default_permissions.contains(a))
        .map(|(a, verb)| (format!("{}.{a}", s.table), format!("{verb} {}", s.name)));
    let extra = s
        .extra_permissions
        .iter()
        .map(|(c, display)| (format!("{}.{c}", s.table), (*display).to_owned()));
    crud.chain(extra).collect()
}

#[cfg(feature = "tenancy")]
mod source;
#[cfg(all(feature = "tenancy", feature = "_dynmodels"))]
pub(crate) use source::has_app_source;
#[cfg(feature = "tenancy")]
pub use source::{
    set_grant_source, GrantQuery, GrantSource, GrantSourceError, PermissionSource,
    PermissionSourceError,
};

#[cfg(any(feature = "tenancy", feature = "admin-staff"))]
pub use read::HolderKind;
#[cfg(any(feature = "tenancy", feature = "admin-staff"))]
pub(crate) use read::{
    all_grant_tables, is_grant_table, replaced, Holder, ReadError, RequestPerms,
};

/// Whether an app source manages `table`'s grants: the admin keeps it read-only.
pub(crate) fn managed_elsewhere(table: &str) -> bool {
    #[cfg(feature = "tenancy")]
    {
        is_grant_table(table).is_some_and(replaced)
    }
    #[cfg(not(feature = "tenancy"))]
    {
        let _ = table;
        false
    }
}

/// Whether an app source replaces tenant users' grant tables.
pub(crate) fn tenant_grants_replaced() -> bool {
    #[cfg(feature = "tenancy")]
    {
        replaced(HolderKind::TenantUser)
    }
    #[cfg(not(feature = "tenancy"))]
    {
        false
    }
}

#[cfg(any(feature = "tenancy", feature = "admin-staff"))]
mod guard;
#[cfg(any(feature = "tenancy", feature = "admin-staff"))]
pub use guard::GrantRefusal;
#[cfg(feature = "tenancy")]
pub(crate) use guard::{check_grants, GrantChange};
#[cfg(any(feature = "tenancy", feature = "admin-staff"))]
pub(crate) use guard::{only_managed, Acting, AdminGrantWrite, By, GrantCheckError, NamedRole};

#[cfg(any(feature = "tenancy", feature = "admin-staff"))]
mod read {
    use super::Effective;
    use crate::core::{Model as _, ModelSchema, UserId};

    /// Whose grants. Carries its tables, so a holder is never read against
    /// another's. Read only on the pool its user table lives on.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub(crate) enum Holder {
        /// A `rustango_users` row, on a tenant's (or the single) database.
        #[cfg(feature = "tenancy")]
        TenantUser(UserId),
        /// A `rustango_admin_users` row, on the bare admin's database.
        #[cfg(feature = "admin-staff")]
        AdminUser(UserId),
    }

    /// Which kind of user a grant read is for.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    #[non_exhaustive]
    pub enum HolderKind {
        /// A `rustango_users` row of a tenant's (or the single) database.
        #[cfg(feature = "tenancy")]
        TenantUser,
        /// A `rustango_admin_users` row of the bare admin's database.
        #[cfg(feature = "admin-staff")]
        AdminUser,
    }

    /// The five tables one holder kind's grants live in.
    pub(crate) struct GrantTables {
        users: &'static ModelSchema,
        roles: &'static ModelSchema,
        role_perms: &'static ModelSchema,
        user_roles: &'static ModelSchema,
        user_perms: &'static ModelSchema,
    }

    #[cfg(feature = "tenancy")]
    static TENANT_USER_TABLES: GrantTables = GrantTables {
        users: crate::auth::user::User::SCHEMA,
        roles: crate::auth::permissions::Role::SCHEMA,
        role_perms: crate::auth::permissions::RolePermission::SCHEMA,
        user_roles: crate::auth::permissions::UserRole::SCHEMA,
        user_perms: crate::auth::permissions::UserPermission::SCHEMA,
    };

    #[cfg(feature = "admin-staff")]
    static ADMIN_USER_TABLES: GrantTables = GrantTables {
        users: crate::admin::AdminUser::SCHEMA,
        roles: crate::admin::staff::AdminRole::SCHEMA,
        role_perms: crate::admin::staff::AdminRolePermission::SCHEMA,
        user_roles: crate::admin::staff::AdminUserRole::SCHEMA,
        user_perms: crate::admin::staff::AdminUserPermission::SCHEMA,
    };

    impl HolderKind {
        /// Every compiled holder kind.
        pub(crate) const ALL: &'static [Self] = &[
            #[cfg(feature = "tenancy")]
            Self::TenantUser,
            #[cfg(feature = "admin-staff")]
            Self::AdminUser,
        ];

        pub(crate) fn tables(self) -> &'static GrantTables {
            match self {
                #[cfg(feature = "tenancy")]
                Self::TenantUser => &TENANT_USER_TABLES,
                #[cfg(feature = "admin-staff")]
                Self::AdminUser => &ADMIN_USER_TABLES,
            }
        }
    }

    impl GrantTables {
        pub(crate) fn roles(&self) -> &'static ModelSchema {
            self.roles
        }

        pub(crate) fn role_perms(&self) -> &'static ModelSchema {
            self.role_perms
        }

        pub(crate) fn user_roles(&self) -> &'static ModelSchema {
            self.user_roles
        }

        pub(crate) fn user_perms(&self) -> &'static ModelSchema {
            self.user_perms
        }

        /// The models that say who holds what, referencing ones first:
        /// per-user grants, memberships, role grants and roles.
        pub(crate) fn grant_models(&self) -> [&'static ModelSchema; 4] {
            [
                self.user_perms,
                self.user_roles,
                self.role_perms,
                self.roles,
            ]
        }

        /// The tables of [`Self::grant_models`].
        pub(crate) fn grant_tables(&self) -> [&'static str; 4] {
            self.grant_models().map(|m| m.table)
        }
    }

    impl Holder {
        pub(crate) fn kind(self) -> HolderKind {
            match self {
                #[cfg(feature = "tenancy")]
                Self::TenantUser(_) => HolderKind::TenantUser,
                #[cfg(feature = "admin-staff")]
                Self::AdminUser(_) => HolderKind::AdminUser,
            }
        }

        pub(crate) fn id(self) -> UserId {
            match self {
                #[cfg(feature = "tenancy")]
                Self::TenantUser(id) => id,
                #[cfg(feature = "admin-staff")]
                Self::AdminUser(id) => id,
            }
        }
    }

    /// The holder kind whose grants `table` stores, if it is a grant table.
    pub(crate) fn is_grant_table(table: &str) -> Option<HolderKind> {
        HolderKind::ALL
            .iter()
            .copied()
            .find(|k| k.tables().grant_tables().contains(&table))
    }

    /// Whether an app source replaces `kind`'s framework grant tables, so
    /// they are refused on write and read as empty. Peeks without fixing the
    /// mode: building an admin before the source is set locks nothing in.
    pub(crate) fn replaced(kind: HolderKind) -> bool {
        #[cfg(feature = "tenancy")]
        {
            super::source::peek().is_some_and(|m| m.replaces(kind))
        }
        #[cfg(not(feature = "tenancy"))]
        {
            let _ = kind;
            false
        }
    }

    /// A grant read that failed: the database, or the app's source.
    #[derive(Debug, thiserror::Error)]
    pub(crate) enum ReadError {
        #[error(transparent)]
        Exec(#[from] crate::sql::ExecError),
        #[cfg(feature = "tenancy")]
        #[error(transparent)]
        Source(crate::tenancy::TenancyError),
    }

    #[cfg(feature = "tenancy")]
    impl From<ReadError> for crate::tenancy::TenancyError {
        fn from(e: ReadError) -> Self {
            match e {
                ReadError::Exec(e) => e.into(),
                ReadError::Source(e) => e,
            }
        }
    }

    /// Every compiled holder kind's grant tables.
    pub(crate) fn all_grant_tables() -> impl Iterator<Item = &'static str> {
        HolderKind::ALL
            .iter()
            .flat_map(|k| k.tables().grant_tables())
    }

    /// The statement's rows, split: no holder row means inactive or gone.
    #[derive(Default)]
    struct Rows {
        active: bool,
        superuser: bool,
        granted: Vec<String>,
        denied: std::collections::HashSet<String>,
    }

    impl Rows {
        /// Codenames compare here, exactly: in SQL, MySQL's collation would
        /// fold case for a denial.
        fn of(rows: Vec<(Option<String>, bool)>) -> Self {
            let mut out = Self::default();
            for (codename, flag) in rows {
                match codename {
                    None => (out.active, out.superuser) = (true, flag),
                    Some(c) if flag => out.granted.push(c),
                    Some(c) => {
                        out.denied.insert(c);
                    }
                }
            }
            out
        }

        /// `codenames` less this holder's framework denials.
        fn allowed(&self, mut codenames: Vec<String>) -> Vec<String> {
            codenames.retain(|c| !self.denied.contains(c));
            codenames
        }

        /// The framework grants and `extra`, less the framework denials;
        /// nothing for an inactive holder.
        fn framework_effective(mut self, mut extra: Vec<String>) -> Effective {
            if !self.active {
                return Effective::default();
            }
            extra.append(&mut self.granted);
            Effective::new(self.superuser, self.allowed(extra))
        }
    }

    impl Effective {
        /// What `holder` holds on `pool`, from the process's grant source: the
        /// framework tables, the app's source, or both. The source is asked
        /// only for an active holder, and never decides superuser.
        pub(crate) async fn read(
            holder: Holder,
            pool: &crate::sql::Pool,
        ) -> Result<Self, ReadError> {
            // Fixes the mode on the first read, active holder or not.
            #[cfg(feature = "tenancy")]
            let mode = super::source::mode();
            let rows = Rows::of(Self::rows(holder, pool).await?);
            if !rows.active {
                return Ok(Self::default());
            }
            #[cfg(feature = "tenancy")]
            if let Some((source, replace)) = mode.source_for(holder.kind()) {
                let q = super::GrantQuery::new(holder.id(), holder.kind(), pool);
                let from = source.codenames(&q).await.map_err(ReadError::Source)?;
                if replace {
                    return Ok(Self::new(rows.superuser, from));
                }
                return Ok(rows.framework_effective(from));
            }
            Ok(rows.framework_effective(Vec::new()))
        }

        /// The framework tables on `exec` and `extra`, the source's codenames
        /// read before: for a check inside a transaction, where a source cannot be asked.
        pub(crate) async fn read_tables<'c, E: crate::sql::SqlExecutor<'c>>(
            holder: Holder,
            exec: E,
            extra: Vec<String>,
        ) -> Result<Self, crate::sql::ExecError> {
            Ok(Rows::of(Self::rows(holder, exec).await?).framework_effective(extra))
        }

        /// What a source that joins the framework tables grants an active
        /// `holder` on `pool`; nothing, and no read, in any other mode.
        pub(crate) async fn source_codenames(
            holder: Holder,
            pool: &crate::sql::Pool,
        ) -> Result<Vec<String>, ReadError> {
            #[cfg(feature = "tenancy")]
            if let Some((source, false)) = super::source::mode().source_for(holder.kind()) {
                if !Rows::of(Self::rows(holder, pool).await?).active {
                    return Ok(Vec::new());
                }
                let q = super::GrantQuery::new(holder.id(), holder.kind(), pool);
                return source.codenames(&q).await.map_err(ReadError::Source);
            }
            let _ = (holder, pool);
            Ok(Vec::new())
        }

        /// One statement: the active holder's row, its role grants and its
        /// per-user rows.
        async fn rows<'c, E: crate::sql::SqlExecutor<'c>>(
            holder: Holder,
            exec: E,
        ) -> Result<Vec<(Option<String>, bool)>, crate::sql::ExecError> {
            use crate::core::SqlValue;
            // Raw SQL because the ORM's `union_all` combines one model, and this reads three tables in one round trip.
            let t = holder.kind().tables();
            let dialect = exec.dialect();
            let users_t = dialect.quote_ident(t.users.table);
            let user_perms_t = dialect.quote_ident(t.user_perms.table);
            let user_roles_t = dialect.quote_ident(t.user_roles.table);
            let role_perms_t = dialect.quote_ident(t.role_perms.table);
            let [p1, p2, p3] = [1, 2, 3].map(|n| dialect.placeholder(n));
            let true_lit = dialect.bool_literal(true);
            let sql = format!(
                "SELECT NULL AS codename, u.is_superuser AS flag FROM {users_t} u \
                 WHERE u.id = {p1} AND u.active = {true_lit} \
                 UNION ALL \
                 SELECT rp.codename, {true_lit} FROM {user_roles_t} ur \
                 JOIN {role_perms_t} rp ON rp.role_id = ur.role_id \
                 WHERE ur.user_id = {p2} \
                 UNION ALL \
                 SELECT codename, granted FROM {user_perms_t} WHERE user_id = {p3}"
            );
            let uid_v = SqlValue::I64(holder.id().get());
            let binds = crate::sql::BindParams::check(dialect, vec![uid_v.clone(); 3])
                .map_err(crate::sql::ExecError::from)?;
            crate::sql::run_on(exec, &sql, binds, decode_effective_row).await
        }
    }

    /// `(codename, flag)`; MySQL and SQLite store the flag as an integer.
    fn decode_effective_row(
        row: crate::sql::RowRef<'_>,
    ) -> Result<(Option<String>, bool), crate::sql::sqlx::Error> {
        use crate::sql::sqlx::Row as _;
        Ok(match row {
            #[cfg(feature = "postgres")]
            crate::sql::RowRef::Postgres(r) => (r.try_get("codename")?, r.try_get("flag")?),
            #[cfg(feature = "mysql")]
            crate::sql::RowRef::Mysql(r) => {
                (r.try_get("codename")?, r.try_get::<i64, _>("flag")? != 0)
            }
            #[cfg(feature = "sqlite")]
            crate::sql::RowRef::Sqlite(r) => {
                (r.try_get("codename")?, r.try_get::<i64, _>("flag")? != 0)
            }
        })
    }

    type Cached = (Holder, crate::sql::PoolId, std::sync::Arc<Effective>);

    /// The caller's [`Effective`] permissions, read once per request: a
    /// request extension, so nothing outlives the request or crosses tenants.
    /// Keyed by holder and pool, so a check on another database reads afresh.
    #[derive(Clone, Default)]
    pub(crate) struct RequestPerms(std::sync::Arc<std::sync::Mutex<Vec<Cached>>>);

    impl RequestPerms {
        /// The request's cache, put into `ext` when missing.
        pub(crate) fn install(ext: &mut axum::http::Extensions) -> Self {
            if let Some(cache) = ext.get::<Self>() {
                return cache.clone();
            }
            let cache = Self::default();
            ext.insert(cache.clone());
            cache
        }

        /// The request's cache, or one for this check alone when no gate installed it.
        #[cfg_attr(not(feature = "tenancy"), allow(dead_code))]
        pub(crate) fn of(ext: &axum::http::Extensions) -> Self {
            ext.get::<Self>().cloned().unwrap_or_default()
        }

        /// `holder`'s permissions on `pool`, read on first use.
        pub(crate) async fn get(
            &self,
            holder: Holder,
            pool: &crate::sql::Pool,
        ) -> Result<std::sync::Arc<Effective>, ReadError> {
            if let Some(held) = self.cached(holder, pool) {
                return Ok(held);
            }
            let held = std::sync::Arc::new(Effective::read(holder, pool).await?);
            self.lock()
                .push((holder, crate::sql::PoolId::of(pool), held.clone()));
            Ok(held)
        }

        fn cached(
            &self,
            holder: Holder,
            pool: &crate::sql::Pool,
        ) -> Option<std::sync::Arc<Effective>> {
            self.lock()
                .iter()
                .find(|(h, p, _)| *h == holder && p.is(pool))
                .map(|(_, _, held)| held.clone())
        }

        fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Cached>> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// Every holder kind's four grant tables are recognised, and only those.
        #[test]
        fn each_holders_grant_tables_are_recognised() {
            assert_eq!(all_grant_tables().count(), 4 * HolderKind::ALL.len());
            for &kind in HolderKind::ALL {
                for t in kind.tables().grant_tables() {
                    assert_eq!(is_grant_table(t), Some(kind), "{t}");
                }
                assert_eq!(is_grant_table(kind.tables().users.table), None);
            }
            assert_eq!(is_grant_table("rustango_permissions"), None);
        }
    }
}
