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
    #[cfg(feature = "tenancy")]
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

#[cfg(feature = "tenancy")]
pub use read::HolderKind;
#[cfg(feature = "tenancy")]
pub(crate) use read::{all_grant_tables, is_grant_table, managed_elsewhere, Holder, RequestPerms};

#[cfg(feature = "tenancy")]
mod source;
#[cfg(feature = "tenancy")]
pub(crate) use source::mode;
#[cfg(feature = "tenancy")]
pub use source::{
    set_grant_source, GrantQuery, GrantSource, GrantSourceError, PermissionSource,
    PermissionSourceError,
};

#[cfg(feature = "tenancy")]
mod read {
    use super::Effective;
    use crate::core::{Model as _, ModelSchema, UserId};

    /// Whose grants. Carries its tables, so a holder is never read against
    /// another's. Read only on the pool its user table lives on.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub(crate) enum Holder {
        /// A `rustango_users` row, on a tenant's (or the single) database.
        TenantUser(UserId),
    }

    /// Which kind of user a grant read is for.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    #[non_exhaustive]
    pub enum HolderKind {
        /// A `rustango_users` row of a tenant's (or the single) database.
        TenantUser,
    }

    /// The five tables one holder kind's grants live in.
    pub(crate) struct GrantTables {
        users: &'static ModelSchema,
        roles: &'static ModelSchema,
        role_perms: &'static ModelSchema,
        user_roles: &'static ModelSchema,
        user_perms: &'static ModelSchema,
    }

    static TENANT_USER_TABLES: GrantTables = GrantTables {
        users: crate::auth::user::User::SCHEMA,
        roles: crate::auth::permissions::Role::SCHEMA,
        role_perms: crate::auth::permissions::RolePermission::SCHEMA,
        user_roles: crate::auth::permissions::UserRole::SCHEMA,
        user_perms: crate::auth::permissions::UserPermission::SCHEMA,
    };

    impl HolderKind {
        /// Every compiled holder kind.
        pub(crate) const ALL: [Self; 1] = [Self::TenantUser];

        pub(crate) fn tables(self) -> &'static GrantTables {
            match self {
                Self::TenantUser => &TENANT_USER_TABLES,
            }
        }
    }

    impl GrantTables {
        /// The tables that say who holds what: roles, role grants,
        /// memberships and per-user grants.
        pub(crate) fn grant_tables(&self) -> [&'static str; 4] {
            [
                self.roles.table,
                self.role_perms.table,
                self.user_roles.table,
                self.user_perms.table,
            ]
        }
    }

    impl Holder {
        pub(crate) fn kind(self) -> HolderKind {
            match self {
                Self::TenantUser(_) => HolderKind::TenantUser,
            }
        }

        fn id(self) -> UserId {
            match self {
                Self::TenantUser(id) => id,
            }
        }
    }

    /// The holder kind whose grants `table` stores, if it is a grant table.
    pub(crate) fn is_grant_table(table: &str) -> Option<HolderKind> {
        HolderKind::ALL
            .into_iter()
            .find(|k| k.tables().grant_tables().contains(&table))
    }

    /// Whether `table` is a grant table an app source replaces: read-only, and refused on write.
    pub(crate) fn managed_elsewhere(table: &str) -> bool {
        is_grant_table(table).is_some_and(|k| super::mode().replaces(k))
    }

    /// Every compiled holder kind's grant tables.
    pub(crate) fn all_grant_tables() -> impl Iterator<Item = &'static str> {
        HolderKind::ALL
            .into_iter()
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
    }

    impl Effective {
        /// What `holder` holds on `pool`, from the process's grant source: the
        /// framework tables, the app's source, or both. The source is asked
        /// only for an active holder, and never decides superuser.
        pub(crate) async fn read(
            holder: Holder,
            pool: &crate::sql::Pool,
        ) -> Result<Self, crate::tenancy::TenancyError> {
            let mode = super::mode();
            let mut rows = Rows::of(Self::rows(holder, pool).await?);
            if !rows.active {
                return Ok(Self::default());
            }
            let codenames = match mode.source_for(holder.kind()) {
                None => {
                    let granted = std::mem::take(&mut rows.granted);
                    rows.allowed(granted)
                }
                Some((source, replace)) => {
                    let q = super::GrantQuery::new(holder.id(), holder.kind(), pool);
                    let mut from = source.codenames(&q).await?;
                    if !replace {
                        from.append(&mut rows.granted);
                        from = rows.allowed(from);
                    }
                    from
                }
            };
            Ok(Self::new(rows.superuser, codenames))
        }

        /// The framework tables alone, on `exec`: for a check inside a
        /// transaction, where an app source cannot be asked.
        pub(crate) async fn read_tables<'c, E: crate::sql::SqlExecutor<'c>>(
            holder: Holder,
            exec: E,
        ) -> Result<Self, crate::sql::ExecError> {
            let mut rows = Rows::of(Self::rows(holder, exec).await?);
            if !rows.active {
                return Ok(Self::default());
            }
            let granted = std::mem::take(&mut rows.granted);
            Ok(Self::new(rows.superuser, rows.allowed(granted)))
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
        pub(crate) fn of(ext: &axum::http::Extensions) -> Self {
            ext.get::<Self>().cloned().unwrap_or_default()
        }

        /// `holder`'s permissions on `pool`, read on first use.
        pub(crate) async fn get(
            &self,
            holder: Holder,
            pool: &crate::sql::Pool,
        ) -> Result<std::sync::Arc<Effective>, crate::tenancy::TenancyError> {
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
            for kind in HolderKind::ALL {
                for t in kind.tables().grant_tables() {
                    assert_eq!(is_grant_table(t), Some(kind), "{t}");
                }
                assert_eq!(is_grant_table(kind.tables().users.table), None);
            }
            assert_eq!(is_grant_table("rustango_permissions"), None);
        }
    }
}
