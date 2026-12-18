//! Two tenants holding different data, for tests that must fail when one
//! tenant's rows, users or cache entries reach the other.
//!
//! [`TwoTenants`](crate::testkit::two_tenants::TwoTenants) owns a registry of its own and two orgs with distinct ids
//! and process-unique slugs, both migrated as `migrate-tenants` would:
//!
//! | backend  | [`TwoTenants::database`](crate::testkit::two_tenants::TwoTenants::database)          | [`TwoTenants::schema`](crate::testkit::two_tenants::TwoTenants::schema)                |
//! |----------|-----------------------------------|---------------------------------------|
//! | SQLite   | `reg.db`, `a.db`, `b.db` in a temp dir | —                                |
//! | MySQL    | three scratch databases           | —                                     |
//! | Postgres | three scratch databases           | one scratch database, `hstore` in `public` |
//!
//! `hstore` sits in `public` because an extension there puts `public` on a
//! schema tenant's path: the case where a missing table would fall through.
//! Everything is dropped with the fixture. [`two_tenants_test!`](crate::two_tenants_test)
//! runs one generic body on every arm that is compiled in and configured.
//!
//! ```no_run
//! use rustango::testkit::two_tenants::{Side, TwoTenants};
//! use rustango::tenancy::TenantDb;
//!
//! async fn users_stay_home<DB: TenantDb>(tt: &TwoTenants<DB>) {
//!     tt.seed_users(Side::A, &["ann"], "pw").await.unwrap();
//!     tt.assert_rows::<rustango::auth::User, String>(Side::B, "username", &[]).await;
//! }
//! rustango::two_tenants_test! { scenarios: [users_stay_home] }
//! # fn main() {}
//! ```

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use super::matrix::{Backend, FixtureError, ScratchDb};
use crate::core::tenant::{BackendKind, Org, StorageMode, TenantSlug};
use crate::core::{Model, ModelSchema};
use crate::sql::{Auto, FlatScalar, Pool};
use crate::tenancy::{TenancyError, TenantConn, TenantDb, TenantPools};

/// One of the fixture's two tenants.
///
/// Not `#[non_exhaustive]`: the fixture has exactly two, and a test
/// matching on `Side` should not need a wildcard arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Side {
    /// The first tenant.
    A,
    /// The second tenant.
    B,
}

impl Side {
    /// The other tenant.
    #[must_use]
    pub fn other(self) -> Self {
        match self {
            Side::A => Side::B,
            Side::B => Side::A,
        }
    }

    fn index(self) -> usize {
        match self {
            Side::A => 0,
            Side::B => 1,
        }
    }

    fn letter(self) -> char {
        match self {
            Side::A => 'a',
            Side::B => 'b',
        }
    }
}

/// Org ids, unique in the process, so a process-global cache keyed by id
/// never sees one tenant as another fixture's; never `1`.
static NEXT_ID: AtomicI64 = AtomicI64::new(11);

/// Two migrated tenants of one registry, on `DB`. See the [module docs](self).
#[non_exhaustive]
pub struct TwoTenants<DB: TenantDb> {
    pools: Arc<TenantPools<DB>>,
    registry_url: String,
    orgs: [Org; 2],
    mode: StorageMode,
    // Dropped after `pools`: fields drop in declaration order.
    _dbs: Vec<ScratchDb>,
    _dir: Option<tempfile::TempDir>,
}

impl<DB: TenantDb> std::fmt::Debug for TwoTenants<DB> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TwoTenants")
            .field("backend", &DB::BACKEND)
            .field("mode", &self.mode)
            .field("a", &self.orgs[0].slug)
            .field("b", &self.orgs[1].slug)
            .finish_non_exhaustive()
    }
}

impl<DB: TenantDb> TwoTenants<DB> {
    /// Database mode: a registry and one database per tenant. `None`, after
    /// the standard skip line for `test`, when `DB`'s server is not configured.
    ///
    /// # Errors
    /// Any failure creating, migrating or seeding the three databases.
    pub async fn database(test: &str) -> Result<Option<Self>, FixtureError> {
        if DB::BACKEND == BackendKind::Sqlite {
            let dir = tempfile::tempdir()?;
            let url = |name: &str| {
                format!(
                    "sqlite://{}?mode=rwc",
                    dir.path().join(format!("{name}.db")).display()
                )
            };
            let (registry, a, b) = (url("reg"), url("a"), url("b"));
            let pools = TenantPools::new(DB::connect_registry(&registry).await?);
            return Self::build(
                pools,
                registry,
                [Some(a), Some(b)],
                StorageMode::Database,
                Vec::new(),
                Some(dir),
            )
            .await
            .map(Some);
        }
        let Some(admin) = Backend::of_tenant(DB::BACKEND).admin_url(test) else {
            return Ok(None);
        };
        let registry = ScratchDb::try_create(&admin, "rgo_2t_reg").await?;
        let a = ScratchDb::try_create(&admin, "rgo_2t_a").await?;
        let b = ScratchDb::try_create(&admin, "rgo_2t_b").await?;
        let pools = TenantPools::new(DB::connect_registry(registry.url()).await?);
        let urls = [Some(a.url().to_owned()), Some(b.url().to_owned())];
        let registry_url = registry.url().to_owned();
        Self::build(
            pools,
            registry_url,
            urls,
            StorageMode::Database,
            vec![registry, a, b],
            None,
        )
        .await
        .map(Some)
    }

    async fn build(
        pools: TenantPools<DB>,
        registry_url: String,
        urls: [Option<String>; 2],
        mode: StorageMode,
        dbs: Vec<ScratchDb>,
        dir: Option<tempfile::TempDir>,
    ) -> Result<Self, FixtureError> {
        let migrations = tempfile::tempdir()?;
        crate::tenancy::migrate_registry(&pools, migrations.path()).await?;
        let registry = pools.registry_pool();
        let first = NEXT_ID.fetch_add(3, Ordering::Relaxed);
        let pid = std::process::id();
        let [url_a, url_b] = urls;
        let mut orgs = Vec::with_capacity(2);
        for ((side, url), id) in [(Side::A, url_a), (Side::B, url_b)]
            .into_iter()
            .zip(first..)
        {
            let slug = format!("t{}-{pid}-{id}", side.letter());
            let mut org = Org::new(slug.clone());
            org.id = Auto::Set(id);
            org.display_name = format!("Tenant {}", side.letter().to_ascii_uppercase());
            org.storage_mode = mode;
            org.backend_kind = DB::BACKEND;
            org.database_url = url;
            // Not the slug, so code that mixes the two up fails here.
            org.schema_name = (mode == StorageMode::Schema).then(|| slug.replace('-', "_"));
            org.host_pattern = Some(format!("{slug}.localhost"));
            org.insert(&registry).await?;
            crate::tenancy::migrate_one_tenant(
                &pools,
                &org,
                migrations.path(),
                &registry_url,
                None,
            )
            .await?;
            orgs.push(org);
        }
        let [a, b]: [Org; 2] = orgs.try_into().expect("two orgs");
        Ok(Self {
            pools: Arc::new(pools),
            registry_url,
            orgs: [a, b],
            mode,
            _dbs: dbs,
            _dir: dir,
        })
    }

    /// The tenants' pools, as a server would hold them.
    #[must_use]
    pub fn pools(&self) -> &Arc<TenantPools<DB>> {
        &self.pools
    }

    /// The registry pool: never a tenant's.
    #[must_use]
    pub fn registry(&self) -> Pool {
        self.pools.registry_pool()
    }

    /// The registry's URL.
    #[must_use]
    pub fn registry_url(&self) -> &str {
        &self.registry_url
    }

    /// Database or schema mode.
    #[must_use]
    pub fn mode(&self) -> StorageMode {
        self.mode
    }

    /// The tenant's registry row.
    #[must_use]
    pub fn org(&self, side: Side) -> &Org {
        &self.orgs[side.index()]
    }

    /// The tenant's slug, `ta-<pid>-<id>` or `tb-…`.
    #[must_use]
    pub fn slug(&self, side: Side) -> &str {
        &self.org(side).slug
    }

    /// The tenant's `Host`, `<slug>.localhost`: resolve it with
    /// `SubdomainResolver::new("localhost")`.
    #[must_use]
    pub fn host(&self, side: Side) -> &str {
        self.org(side)
            .host_pattern
            .as_deref()
            .expect("the fixture sets a host")
    }

    /// The tenant as a request carries it.
    #[must_use]
    pub fn tenant_slug(&self, side: Side) -> TenantSlug {
        TenantSlug::of(self.org(side)).expect("the fixture's orgs are saved")
    }

    /// The tenant's ORM pool ([`TenantPools::scoped_pool`]).
    ///
    /// # Errors
    /// As [`TenantPools::scoped_pool`].
    pub async fn pool(&self, side: Side) -> Result<Pool, TenancyError> {
        self.pools.scoped_pool(self.org(side)).await
    }

    /// A held connection on the tenant ([`TenantPools::acquire`]).
    ///
    /// # Errors
    /// As [`TenantPools::acquire`].
    pub async fn conn(&self, side: Side) -> Result<TenantConn<DB>, TenancyError> {
        self.pools.acquire(self.org(side)).await
    }

    /// The tenant as the `Tenant` extractor builds it, over the fixture's pools.
    ///
    /// # Errors
    /// As [`TenantPools::scoped_pool`].
    #[cfg(feature = "test_utils")]
    pub async fn tenant(
        &self,
        side: Side,
    ) -> Result<crate::tenancy::extractors::Tenant<DB>, TenancyError> {
        crate::tenancy::extractors::Tenant::for_test_pools(self.org(side).clone(), &self.pools)
            .await
    }

    /// Create `models`' tables in both tenants, as migrations would.
    ///
    /// # Errors
    /// The DDL pool or a DDL failure.
    pub async fn create_tables(&self, models: &[&'static ModelSchema]) -> Result<(), FixtureError> {
        for org in &self.orgs {
            // Not closed: on a database tenant it can be the cached pool.
            let ddl = self.pools.ddl_pool(org).await?;
            super::create_tables(&ddl, models).await?;
        }
        Ok(())
    }

    /// Active users named `names` in one tenant, all with `password`.
    ///
    /// # Errors
    /// The pool, the hash or an insert failure.
    pub async fn seed_users(
        &self,
        side: Side,
        names: &[&str],
        password: &str,
    ) -> Result<Vec<crate::auth::User>, FixtureError> {
        let pool = self.pool(side).await?;
        let hash = crate::auth::passwords::hash_async(password)
            .await
            .map_err(|e| TenancyError::Validation(format!("hash a fixture password: {e}")))?;
        let mut users = Vec::with_capacity(names.len());
        for name in names {
            let mut u = crate::auth::User::new(*name, hash.clone());
            u.insert(&pool).await?;
            users.push(u);
        }
        Ok(users)
    }

    /// `M`'s `col` over every row in the tenant is exactly `expected`, in any order.
    ///
    /// # Panics
    /// When it is not, or the read fails.
    pub async fn assert_rows<M, U>(&self, side: Side, col: &'static str, expected: &[U])
    where
        M: Model,
        U: FlatScalar + Ord + Clone + std::fmt::Debug,
    {
        let mut got = self.read::<M, U>(side, col).await;
        let mut want = expected.to_vec();
        got.sort();
        want.sort();
        assert_eq!(
            got,
            want,
            "{}.{col} in tenant {side:?} ({})",
            M::SCHEMA.table,
            self.slug(side)
        );
    }

    /// No row of `M` in the tenant has `col == value`.
    ///
    /// # Panics
    /// When one does, or the read fails.
    pub async fn assert_absent<M, U>(&self, side: Side, col: &'static str, value: U)
    where
        M: Model,
        U: FlatScalar + PartialEq + std::fmt::Debug,
    {
        let got = self.read::<M, U>(side, col).await;
        assert!(
            !got.contains(&value),
            "{}.{col} = {value:?} reached tenant {side:?} ({})",
            M::SCHEMA.table,
            self.slug(side)
        );
    }

    /// `M`'s `col` over every row in the tenant, in no set order.
    ///
    /// # Errors
    /// The pool or the read.
    pub async fn rows<M: Model, U: FlatScalar>(
        &self,
        side: Side,
        col: &'static str,
    ) -> Result<Vec<U>, FixtureError> {
        let pool = self.pool(side).await?;
        Ok(crate::query::QuerySet::<M>::new()
            .pluck::<U>(col, &pool)
            .await?)
    }

    async fn read<M: Model, U: FlatScalar>(&self, side: Side, col: &'static str) -> Vec<U> {
        self.rows::<M, U>(side, col)
            .await
            .unwrap_or_else(|e| panic!("read {}.{col} in tenant {side:?}: {e}", M::SCHEMA.table))
    }

    /// `source` reads the pool it is asked with: `user` holds something in
    /// A's grants and nothing in B's. Seed A first; nothing is installed.
    ///
    /// # Panics
    /// When A's answer is empty, B's is not, or the source fails.
    pub async fn assert_source_is_tenant_scoped(
        &self,
        source: &dyn crate::auth::permissions::PermissionSource,
        user: crate::core::UserId,
    ) {
        use crate::auth::permissions::{GrantQuery, HolderKind};
        let mut answers = Vec::new();
        for side in [Side::A, Side::B] {
            let pool = (self.pool(side).await).unwrap_or_else(|e| panic!("pool {side:?}: {e}"));
            let q = GrantQuery::new(user, HolderKind::TenantUser, &pool);
            let got = (source.codenames(&q).await)
                .unwrap_or_else(|e| panic!("source in tenant {side:?}: {e}"));
            answers.push(got);
        }
        assert!(
            !answers[0].is_empty(),
            "the source found nothing in tenant A"
        );
        assert!(
            answers[1].is_empty(),
            "tenant A's grants reached tenant B ({}): {:?}",
            self.slug(Side::B),
            answers[1]
        );
    }

    /// `table` is not in the registry's own schema (Postgres: `public`).
    ///
    /// # Panics
    /// When it is, or the lookup fails.
    pub async fn assert_not_in_registry(&self, table: &str) {
        let found = crate::migrate::try_table_exists_here(&self.registry(), table)
            .await
            .unwrap_or_else(|e| panic!("look up {table} in the registry: {e}"));
        assert!(!found, "{table} is in the registry database");
    }

    /// A new org that reuses A's slug and storage under a new id, A's row
    /// deleted: a purged tenant's heir. [`Self::org`] still returns the old A.
    ///
    /// # Errors
    /// The registry delete or insert.
    pub async fn heir_of_a(&self) -> Result<Org, FixtureError> {
        let registry = self.registry();
        let a = self.org(Side::A);
        a.clone().delete(&registry).await?;
        let mut heir = a.clone();
        heir.id = Auto::Set(NEXT_ID.fetch_add(1, Ordering::Relaxed));
        heir.insert(&registry).await?;
        Ok(heir)
    }
}

/// The schema fixture's tenant role secret: a child process given it as
/// `RUSTANGO_TENANT_ROLE_SECRET` (base64) derives the same logins.
#[cfg(feature = "postgres")]
pub const ROLE_SECRET: &[u8; 32] = b"two-tenants-fixture-role-secret!";

#[cfg(feature = "postgres")]
impl TwoTenants<crate::sql::sqlx::Postgres> {
    /// Schema mode: both tenants are schemas of one scratch database, with
    /// `hstore` in `public`. `None` when `DATABASE_URL` is unset, or locally
    /// when `hstore` is unavailable.
    ///
    /// # Errors
    /// Any failure creating, migrating or seeding the database.
    pub async fn schema(test: &str) -> Result<Option<Self>, FixtureError> {
        Self::schema_with_roles(test, true).await
    }

    /// [`Self::schema`] with `schema_tenant_roles` off: the tenants' pools
    /// log in as the registry, so `public` is reachable from their path.
    ///
    /// # Errors
    /// As [`Self::schema`].
    pub async fn schema_without_roles(test: &str) -> Result<Option<Self>, FixtureError> {
        Self::schema_with_roles(test, false).await
    }

    async fn schema_with_roles(test: &str, roles: bool) -> Result<Option<Self>, FixtureError> {
        let Some(admin) = Backend::Postgres.admin_url(test) else {
            return Ok(None);
        };
        let db = ScratchDb::try_create(&admin, "rgo_2t_schema").await?;
        let registry = Pool::connect(db.url()).await?;
        let hstore = super::matrix::pg_extension(&registry, "hstore").await;
        registry.close().await;
        if !hstore {
            return Ok(None);
        }
        // A fixed key, so the tenants' login roles never write a dev key file.
        let secret = crate::auth::signed_cookie::SessionSecret::from_bytes(ROLE_SECRET.to_vec());
        let pools = TenantPools::new(
            <crate::sql::sqlx::Postgres as TenantDb>::connect_registry(db.url()).await?,
        )
        .login_secrets(crate::tenancy::logins::LoginDeriver::new(secret, None))
        .config(crate::tenancy::TenantPoolsConfig::default().with_schema_tenant_roles(roles));
        let url = db.url().to_owned();
        Self::build(
            pools,
            url,
            [None, None],
            StorageMode::Schema,
            vec![db],
            None,
        )
        .await
        .map(Some)
    }

    /// The tenant pool's `current_schemas(false)` is exactly `expected`.
    ///
    /// # Panics
    /// When it is not, or the read fails.
    pub async fn assert_path_is(&self, side: Side, expected: &[&str]) {
        let pool = self
            .pool(side)
            .await
            .unwrap_or_else(|e| panic!("tenant {side:?} pool: {e}"));
        let pg = pool.as_postgres().expect("a Postgres tenant");
        let got: Vec<String> =
            crate::sql::sqlx::query_scalar("SELECT current_schemas(false)::text[]")
                .fetch_one(pg)
                .await
                .unwrap_or_else(|e| panic!("read tenant {side:?}'s path: {e}"));
        assert_eq!(got, expected, "tenant {side:?}'s search path");
    }

    /// The schema tenant `side`'s schema name.
    #[must_use]
    pub fn schema_name(&self, side: Side) -> &str {
        self.org(side)
            .schema_name
            .as_deref()
            .expect("a schema-mode fixture")
    }
}

/// Run each `async fn(&TwoTenants<DB>)` scenario on every fixture arm that
/// is compiled in and configured: SQLite, MySQL and Postgres database mode,
/// and Postgres schema mode. Arms take the suite's
/// [`live_lock`](crate::testkit::matrix::live_lock).
///
/// ```no_run
/// # use rustango::{tenancy::TenantDb, testkit::two_tenants::TwoTenants};
/// # async fn rows_stay_home<DB: TenantDb>(_: &TwoTenants<DB>) {}
/// # async fn users_stay_home<DB: TenantDb>(_: &TwoTenants<DB>) {}
/// rustango::two_tenants_test! { scenarios: [rows_stay_home, users_stay_home] }
/// # fn main() {}
/// ```
#[macro_export]
macro_rules! two_tenants_test {
    (scenarios: [ $($name:ident),* $(,)? ] $(,)?) => {
        $crate::__if_sqlite! {
            mod two_tenants_sqlite {
                use super::*;
                $( $crate::two_tenants_test!(@arm $name, $crate::sql::sqlx::Sqlite, database); )*
            }
        }
        $crate::__if_my! {
            mod two_tenants_mysql {
                use super::*;
                $( $crate::two_tenants_test!(@arm $name, $crate::sql::sqlx::MySql, database); )*
            }
        }
        $crate::__if_pg! {
            mod two_tenants_postgres_database {
                use super::*;
                $( $crate::two_tenants_test!(@arm $name, $crate::sql::sqlx::Postgres, database); )*
            }
            mod two_tenants_postgres_schema {
                use super::*;
                $( $crate::two_tenants_test!(@arm $name, $crate::sql::sqlx::Postgres, schema); )*
            }
        }
    };

    (@arm $name:ident, $db:ty, $mode:ident) => {
        #[tokio::test]
        async fn $name() {
            let _guard = $crate::testkit::matrix::live_lock().lock().await;
            let Some(tt) =
                $crate::testkit::two_tenants::TwoTenants::<$db>::$mode(stringify!($name))
                    .await
                    .expect("two-tenant fixture")
            else {
                return;
            };
            super::$name(&tt).await;
        }
    };
}
