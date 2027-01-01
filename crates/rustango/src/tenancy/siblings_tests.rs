//! Claims, the taken set, `prepare` and the backfill.

use super::*;
#[cfg(any(feature = "mysql", feature = "postgres"))]
use crate::sql::schema_alias::test_rule;
use crate::sql::schema_alias::{NoTenant, SchemaAliasRule};
use crate::sql::Auto;
#[cfg(feature = "sqlite")]
use crate::sql::SqlitePool;
#[cfg(feature = "sqlite")]
use crate::tenancy::decommission;
#[cfg(any(feature = "mysql", feature = "postgres"))]
use crate::tenancy::TenantSecrets;
#[cfg(any(feature = "mysql", feature = "postgres"))]
use crate::testkit::matrix::OwnDatabase;
use crate::testkit::matrix::{fresh_table, Backend};
#[cfg(all(feature = "mysql", feature = "sqlite"))]
use std::sync::atomic::AtomicUsize;
#[cfg(all(feature = "mysql", feature = "sqlite"))]
use std::sync::Arc;
use tokio::sync::Mutex;

/// Each test here rewrites the claims table of its backend's database.
static SERIAL: Mutex<()> = Mutex::const_new(());

/// A per-tenant `dw`, a per-tenant `beta_dw`, and the shared `acme_dw`.
fn rule(no_tenant: NoTenant) -> SchemaAliasRule {
    SchemaAliasRule::new(
        r"(?P<p>[a-z]+)_web",
        no_tenant,
        [
            ("dw", "{p}_dw"),
            ("beta_dw", "{p}_x"),
            ("lookup", "acme_dw"),
        ],
    )
    .unwrap()
}

#[test]
fn the_taken_set_holds_shared_and_logical_names() {
    let taken = Taken::of(&rule(NoTenant::Logical), ["public".to_owned()]);
    for name in ["acme_dw", "dw", "beta_dw", "lookup", "public"] {
        assert!(
            matches!(taken.check(name), Err(SchemaAliasError::Collision { .. })),
            "{name}"
        );
    }
    taken.check("gamma_dw").unwrap();
    // With "error" a logical name never names a database.
    let strict = Taken::of(&rule(NoTenant::Error), std::iter::empty());
    strict.check("dw").unwrap();
    assert!(strict.check("acme_dw").is_err());
}

#[cfg(any(feature = "mysql", feature = "postgres"))]
fn secrets() -> TenantSecrets {
    TenantSecrets::standard()
}

fn sibling(org: &str, place: &str, logical: Option<&str>, physical: &str) -> TenantSibling {
    TenantSibling {
        id: Auto::default(),
        org_slug: org.to_owned(),
        org_id: None,
        place: place.to_owned(),
        logical: logical.map(str::to_owned),
        physical: physical.to_owned(),
        created_at: Auto::default(),
    }
}

async fn claims(pool: &Pool) -> Vec<(String, Option<String>, String, String)> {
    let mut out: Vec<_> = TenantSibling::objects()
        .fetch(pool)
        .await
        .unwrap()
        .into_iter()
        .map(|c| (c.org_slug, c.logical, c.place, c.physical))
        .collect();
    out.sort();
    out
}

/// The unique indexes, not a read-then-write check, keep one name with one
/// tenant per place, and one name per logical name per tenant.
async fn a_second_org_cannot_claim_a_name(b: Backend) {
    let _s = SERIAL.lock().await;
    let Some(pool) = b.pool().await else {
        return;
    };
    fresh_table::<TenantSibling>(&pool).await;
    sibling("a", "db:3306", None, "acme_web")
        .insert(&pool)
        .await
        .unwrap();
    sibling("a", "db:3306", Some("dw"), "acme_dw")
        .insert(&pool)
        .await
        .unwrap();
    let e = sibling("b", "db:3306", Some("dw"), "acme_dw")
        .insert(&pool)
        .await
        .unwrap_err();
    assert!(e.is_unique_violation(), "{e}");
    let e = sibling("a", "db:3306", Some("dw"), "acme_dw2")
        .insert(&pool)
        .await
        .unwrap_err();
    assert!(e.is_unique_violation(), "{e}");
    // `claim` names no holder and writes none of its rows.
    let e = claim(
        &pool,
        vec![
            sibling("c", "db:3306", Some("x"), "c_x"),
            sibling("c", "db:3306", Some("dw"), "acme_dw"),
        ],
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&e, TenancyError::SchemaAlias(SchemaAliasError::Collision { name, with })
            if name == "acme_dw" && with == "another tenant"),
        "{e:?}"
    );
    assert!(claims(&pool).await.iter().all(|c| c.0 != "c"));
    // The same claims from a concurrent run of the same tenant are fine.
    claim(
        &pool,
        vec![
            sibling("a", "db:3306", None, "acme_web"),
            sibling("a", "db:3306", Some("dw"), "acme_dw"),
        ],
    )
    .await
    .unwrap();
    // Another Postgres place may hold the same name; on MySQL any place is
    // the same server spelled another way.
    let other_place = claim(&pool, vec![sibling("b", "db2:3306", Some("dw"), "acme_dw")]).await;
    if b == Backend::MySql {
        assert!(
            matches!(&other_place, Err(TenancyError::SchemaAlias(SchemaAliasError::Collision { name, with }))
                if name == "acme_dw" && with == "another tenant"),
            "{other_place:?}"
        );
    } else {
        other_place.unwrap();
    }
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_second_org_cannot_claim_a_name_sqlite() {
    a_second_org_cannot_claim_a_name(Backend::Sqlite).await;
}

#[cfg(feature = "mysql")]
#[tokio::test]
async fn a_second_org_cannot_claim_a_name_mysql() {
    a_second_org_cannot_claim_a_name(Backend::MySql).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn a_second_org_cannot_claim_a_name_postgres() {
    a_second_org_cannot_claim_a_name(Backend::Postgres).await;
}

// ---------------------------------------------------------------- backfill

/// A SQLite registry with orgs and claims; its MySQL tenants are never
/// reached, as the backfill reads only the registry.
#[cfg(all(feature = "sqlite", feature = "mysql"))]
async fn sqlite_registry() -> (Pool, TenantPools<sqlx::Sqlite>) {
    let raw = SqlitePool::connect("sqlite::memory:").await.unwrap();
    let pool: Pool = raw.clone().into();
    crate::testkit::create_tables_for::<Org>(&pool)
        .await
        .unwrap();
    crate::testkit::create_tables_for::<TenantSibling>(&pool)
        .await
        .unwrap();
    (pool, TenantPools::new(raw))
}

#[cfg(all(feature = "sqlite", feature = "mysql"))]
fn mysql_url(db: &str) -> String {
    format!("mysql://u:p@DB.example:3306/{db}")
}

#[cfg(all(feature = "sqlite", feature = "mysql"))]
async fn add_org(pool: &Pool, slug: &str, url: &str) {
    add_org_at(pool, slug, Some(url)).await;
}

/// [`add_org`], or with no URL a tenant that lives where the template says.
#[cfg(all(feature = "sqlite", feature = "mysql"))]
async fn add_org_at(pool: &Pool, slug: &str, url: Option<&str>) {
    let mut org = crate::testkit::org_with(|o| {
        o.id = Auto::default();
        o.slug = slug.into();
        o.display_name = slug.into();
        o.storage_mode = StorageMode::Database;
        o.backend_kind = BackendKind::MySql;
        o.database_url = url.map(str::to_owned);
        o.schema_name = None;
        o.host_pattern = None;
        o.port = None;
        o.path_prefix = None;
    });
    org.insert(pool).await.unwrap();
}

#[cfg(all(feature = "sqlite", feature = "mysql"))]
#[tokio::test]
async fn the_backfill_claims_every_tenants_names_once() {
    let _s = SERIAL.lock().await;
    let _rule = test_rule::warehouse(NoTenant::Error).await;
    let (pool, pools) = sqlite_registry().await;
    add_org(&pool, "a", &mysql_url("app_aaaaaaaaaaaa_web")).await;
    add_org(&pool, "b", &mysql_url("app_bbbbbbbbbbbb_web")).await;
    // Off the pattern: left to its own run, which refuses it.
    add_org(&pool, "legacy", &mysql_url("legacy")).await;
    let taken = Taken::build(&pool, &secrets()).await.unwrap();
    assert_eq!(backfill(&pools, &taken).await.unwrap(), 4);
    let at = "db.example:3306".to_owned();
    let row = |org: &str, logical: Option<&str>, physical: &str| {
        (
            org.to_owned(),
            logical.map(str::to_owned),
            at.clone(),
            physical.to_owned(),
        )
    };
    assert_eq!(
        claims(&pool).await,
        vec![
            row("a", None, "app_aaaaaaaaaaaa_web"),
            row("a", Some("warehouse"), "app_aaaaaaaaaaaa_dw"),
            row("b", None, "app_bbbbbbbbbbbb_web"),
            row("b", Some("warehouse"), "app_bbbbbbbbbbbb_dw"),
        ]
    );
    assert_eq!(backfill(&pools, &taken).await.unwrap(), 0, "claimed once");
    // Two tenants on one database: the whole pass is refused.
    add_org(&pool, "twin", &mysql_url("app_aaaaaaaaaaaa_web")).await;
    let e = backfill(&pools, &taken).await.unwrap_err();
    assert!(
        matches!(&e, TenancyError::SchemaAlias(SchemaAliasError::Collision { name, with })
            if name == "app_aaaaaaaaaaaa_web" && with == "another tenant"),
        "{e:?}"
    );
    assert_eq!(claims(&pool).await.len(), 4);
}

/// Give `slug`'s row a storage mode no version reads.
#[cfg(all(feature = "sqlite", feature = "mysql"))]
async fn spoil(pool: &Pool, slug: &str) {
    crate::sql::raw_execute_pool(
        "UPDATE rustango_orgs SET storage_mode = 'Database' WHERE slug = ?",
        vec![slug.to_owned().into()],
        pool,
    )
    .await
    .unwrap();
}

/// A row that cannot be read is skipped by the backfill and by the check of
/// a new tenant, but a name it may own is never claimed for another.
#[cfg(all(feature = "sqlite", feature = "mysql"))]
#[tokio::test]
async fn an_unreadable_row_is_skipped_and_its_names_stay_its_own() {
    let _s = SERIAL.lock().await;
    let _rule = test_rule::warehouse(NoTenant::Error).await;
    let refused = |e: TenancyError, name: &str| {
        assert!(
            matches!(&e, TenancyError::SchemaAlias(SchemaAliasError::Collision { name: n, with })
                if n == name && with.contains("cannot be read")),
            "{e:?}"
        );
    };

    let (pool, pools) = sqlite_registry().await;
    add_org(&pool, "bad", &mysql_url("app_bbbbbbbbbbbb_web")).await;
    spoil(&pool, "bad").await;
    add_org(&pool, "a", &mysql_url("app_aaaaaaaaaaaa_web")).await;
    let taken = Taken::build(&pool, &secrets()).await.unwrap();
    assert_eq!(backfill(&pools, &taken).await.unwrap(), 2, "only a's");
    check_unique(&pools.tenant_urls(), &new_tenant("app_cccccccccccc_web"))
        .await
        .expect("nothing in common with the bad row");
    // The bad row's sibling, as a new tenant's own database.
    let e = check_unique(&pools.tenant_urls(), &new_tenant("app_bbbbbbbbbbbb_dw"))
        .await
        .unwrap_err();
    refused(e, "app_bbbbbbbbbbbb_dw");

    // The bad row's own database is `a`'s sibling.
    let (pool, pools) = sqlite_registry().await;
    add_org(&pool, "bad", &mysql_url("app_aaaaaaaaaaaa_dw")).await;
    spoil(&pool, "bad").await;
    add_org(&pool, "a", &mysql_url("app_aaaaaaaaaaaa_web")).await;
    let taken = Taken::build(&pool, &secrets()).await.unwrap();
    refused(
        backfill(&pools, &taken).await.unwrap_err(),
        "app_aaaaaaaaaaaa_dw",
    );
    assert!(claims(&pool).await.is_empty(), "nothing claimed");

    // Its URL does not resolve, so any new name may be its own; a tenant
    // with its claims goes on.
    let (pool, pools) = sqlite_registry().await;
    add_org(&pool, "a", &mysql_url("app_aaaaaaaaaaaa_web")).await;
    let taken = Taken::build(&pool, &secrets()).await.unwrap();
    assert_eq!(backfill(&pools, &taken).await.unwrap(), 2);
    add_org(&pool, "bad", "env://RUSTANGO_SIBLINGS_UNSET_URL").await;
    spoil(&pool, "bad").await;
    let taken = Taken::build(&pool, &secrets()).await.unwrap();
    assert_eq!(backfill(&pools, &taken).await.unwrap(), 0);
    add_org(&pool, "c", &mysql_url("app_cccccccccccc_web")).await;
    refused(
        backfill(&pools, &taken).await.unwrap_err(),
        "app_cccccccccccc_web",
    );
}

/// A tenant about to be created on the MySQL server of [`mysql_url`].
#[cfg(all(feature = "sqlite", feature = "mysql"))]
fn new_tenant(own: &str) -> NewTenant {
    NewTenant {
        slug: "new".into(),
        place: ServerPlace("db.example:3306".into()),
        own: own.into(),
        claim_own: true,
        schema_mode: false,
    }
}

/// A tenant with no URL of its own lives where the template says, so a new
/// tenant may take neither its sibling nor, as a sibling, its database.
#[cfg(all(feature = "sqlite", feature = "mysql"))]
#[tokio::test]
async fn a_template_tenants_names_are_not_free() {
    let _s = SERIAL.lock().await;
    let _rule = test_rule::warehouse(NoTenant::Error).await;
    for (slug, own) in [
        ("aaaaaaaaaaaa_web", "app_aaaaaaaaaaaa_dw"),
        ("aaaaaaaaaaaa_dw", "app_aaaaaaaaaaaa_web"),
    ] {
        let (pool, pools) = sqlite_registry().await;
        add_org_at(&pool, slug, None).await;
        check_unique(&pools.tenant_urls(), &new_tenant(own))
            .await
            .expect("with no template the tenant has no database");
        let urls = pools.url_template(mysql_url("app_{slug}")).tenant_urls();
        let e = check_unique(&urls, &new_tenant(own)).await.unwrap_err();
        assert!(
            matches!(&e, TenancyError::SchemaAlias(SchemaAliasError::Collision { with, .. })
                if with == "another tenant"),
            "{e:?}"
        );
    }
}

/// Counts URL lookups; each reference is its own URL.
#[cfg(all(feature = "sqlite", feature = "mysql"))]
struct CountingSecrets(Arc<AtomicUsize>);

#[cfg(all(feature = "sqlite", feature = "mysql"))]
#[async_trait::async_trait]
impl crate::tenancy::SecretsResolver for CountingSecrets {
    async fn resolve(&self, r: &str) -> Result<String, crate::tenancy::SecretsError> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(r.to_owned())
    }
}

/// A tenant whose names are all claimed costs no URL lookup on the next run.
#[cfg(all(feature = "sqlite", feature = "mysql"))]
#[tokio::test]
async fn the_backfill_resolves_only_tenants_with_missing_claims() {
    use std::sync::atomic::Ordering;
    let _s = SERIAL.lock().await;
    let _rule = test_rule::warehouse(NoTenant::Error).await;
    let (pool, _) = sqlite_registry().await;
    let lookups = Arc::new(AtomicUsize::new(0));
    let raw = pool.as_sqlite().unwrap().clone();
    let pools = TenantPools::with_secrets(raw, CountingSecrets(lookups.clone()));
    add_org(&pool, "a", &mysql_url("app_aaaaaaaaaaaa_web")).await;
    let taken = Taken::build(&pool, &secrets()).await.unwrap();
    assert_eq!(backfill(&pools, &taken).await.unwrap(), 2);
    assert_eq!(lookups.load(Ordering::SeqCst), 1);
    assert_eq!(backfill(&pools, &taken).await.unwrap(), 0);
    assert_eq!(
        lookups.load(Ordering::SeqCst),
        1,
        "a claimed tenant was resolved"
    );
    // A new tenant is resolved; the claimed one still is not.
    add_org(&pool, "b", &mysql_url("app_bbbbbbbbbbbb_web")).await;
    assert_eq!(backfill(&pools, &taken).await.unwrap(), 2);
    assert_eq!(lookups.load(Ordering::SeqCst), 2);
}

#[cfg(all(feature = "sqlite", feature = "mysql"))]
#[tokio::test]
async fn the_backfill_refuses_a_changed_rule() {
    let _s = SERIAL.lock().await;
    let _rule = test_rule::warehouse(NoTenant::Error).await;
    let (pool, pools) = sqlite_registry().await;
    add_org(&pool, "a", &mysql_url("app_aaaaaaaaaaaa_web")).await;
    sibling(
        "a",
        "db.example:3306",
        Some("warehouse"),
        "app_aaaaaaaaaaaa_old",
    )
    .insert(&pool)
    .await
    .unwrap();
    let taken = Taken::build(&pool, &secrets()).await.unwrap();
    let e = backfill(&pools, &taken).await.unwrap_err();
    assert!(
        matches!(&e, TenancyError::SchemaAlias(SchemaAliasError::RuleChanged { logical, claimed, now })
            if logical == "warehouse" && claimed == "app_aaaaaaaaaaaa_old"
                && now == "app_aaaaaaaaaaaa_dw"),
        "{e:?}"
    );
    assert_eq!(claims(&pool).await.len(), 1, "nothing claimed");
}

/// A tenant rendering a shared name or, under `no_tenant = "logical"`, a
/// logical name (the registry's database) is refused.
#[cfg(all(feature = "sqlite", feature = "mysql"))]
#[tokio::test]
async fn the_backfill_refuses_a_shared_or_logical_name() {
    let _s = SERIAL.lock().await;
    let _rule = test_rule::install(rule(NoTenant::Logical)).await;
    for (slug, db, taken_name) in [
        ("acme", "acme_web", "acme_dw"),
        ("beta", "beta_web", "beta_dw"),
    ] {
        let (pool, pools) = sqlite_registry().await;
        add_org(&pool, slug, &mysql_url(db)).await;
        let taken = Taken::build(&pool, &secrets()).await.unwrap();
        let e = backfill(&pools, &taken).await.unwrap_err();
        assert!(
            matches!(&e, TenancyError::SchemaAlias(SchemaAliasError::Collision { name, .. })
                if name == taken_name),
            "{slug}: {e:?}"
        );
        assert!(claims(&pool).await.is_empty(), "{slug}");
    }
}

// ---------------------------------------------------------------- prepare

/// A database-mode tenant `app_<hex>_web` on the live server, its sibling
/// `app_<hex>_dw` (Postgres: a schema inside it).
#[cfg(any(feature = "mysql", feature = "postgres"))]
async fn prepare_claims_before_it_creates(b: Backend) {
    let _s = SERIAL.lock().await;
    let Some(admin_url) = b.admin_url("prepare_claims_before_it_creates") else {
        return;
    };
    let Some(shared) = b.pool().await else {
        return;
    };
    let own_registry = OwnDatabase::on(&shared).await;
    let registry = own_registry.pool.clone();
    fresh_table::<Org>(&registry).await;
    fresh_table::<TenantSibling>(&registry).await;
    let _rule = test_rule::warehouse(NoTenant::Error).await;
    let hex = format!("{:012x}", u64::from(std::process::id()) * 7919);
    let (own, dw) = (format!("app_{hex}_web"), format!("app_{hex}_dw"));
    let admin = Pool::connect(&admin_url).await.unwrap();
    let d = admin.dialect();
    let mysql = d.kind() == crate::sql::DialectKind::Mysql;
    let reset = |names: Vec<String>| {
        let admin = admin.clone();
        async move {
            for n in names {
                let force = if mysql { "" } else { " WITH (FORCE)" };
                let sql = format!("DROP DATABASE IF EXISTS {}{force}", d.quote_ident(&n));
                crate::sql::raw_execute_pool(&sql, Vec::new(), &admin)
                    .await
                    .unwrap();
            }
        }
    };
    reset(vec![own.clone(), dw.clone()]).await;
    let sql = format!("CREATE DATABASE {}", d.quote_ident(&own));
    crate::sql::raw_execute_pool(&sql, Vec::new(), &admin)
        .await
        .unwrap();
    let (base, _) = admin_url.rsplit_once('/').unwrap();
    let tenant = Pool::connect(&format!("{base}/{own}")).await.unwrap();
    crate::sql::tag_tenant_database(&tenant);
    let org = crate::testkit::org_with(|o| o.slug = "pa".into());
    let placement = crate::migrate::places::Placement::for_run(&tenant)
        .await
        .unwrap();
    let taken = Taken::build(&registry, &secrets()).await.unwrap();
    let place = ServerPlace::of_pool(&tenant).unwrap();
    let sib = SiblingName::new(&dw).unwrap();
    let exists = || async {
        let n: Vec<(i64,)> =
            crate::sql::raw_query_stmt(sib.exists_sql(tenant.dialect()).unwrap(), &tenant)
                .await
                .unwrap();
        n[0].0 > 0
    };

    // Claimed under another name: refused before anything is made.
    sibling("pa", place.as_str(), Some("warehouse"), "app_old_dw")
        .insert(&registry)
        .await
        .unwrap();
    let e = prepare(
        &registry,
        &org,
        &tenant,
        &placement,
        &taken,
        Existing::Adopt,
        None,
        &mut Prepared::default(),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&e, TenancyError::SchemaAlias(SchemaAliasError::RuleChanged { now, .. }) if *now == dw),
        "{e:?}"
    );
    assert!(!exists().await, "a refused run creates no sibling");

    fresh_table::<TenantSibling>(&registry).await;
    prepare(
        &registry,
        &org,
        &tenant,
        &placement,
        &taken,
        Existing::Adopt,
        None,
        &mut Prepared::default(),
    )
    .await
    .unwrap();
    assert!(exists().await);
    let mut want = vec![(
        "pa".to_owned(),
        Some("warehouse".to_owned()),
        place.as_str().to_owned(),
        dw.clone(),
    )];
    // MySQL siblings share the server's database names with the tenant's own.
    if mysql {
        want.insert(
            0,
            (
                "pa".to_owned(),
                None,
                place.as_str().to_owned(),
                own.clone(),
            ),
        );
    }
    assert_eq!(claims(&registry).await, want);
    prepare(
        &registry,
        &org,
        &tenant,
        &placement,
        &taken,
        Existing::Adopt,
        None,
        &mut Prepared::default(),
    )
    .await
    .unwrap();
    assert_eq!(claims(&registry).await, want, "a second run claims nothing");

    // The same server under another host name: proven, so the claims move.
    let (host, rest) = place.as_str().split_once(':').unwrap();
    let alias = if host == "localhost" {
        "127.0.0.1"
    } else {
        "localhost"
    };
    move_claims(&registry, &format!("{alias}:{rest}")).await;
    let run = || async {
        prepare(
            &registry,
            &org,
            &tenant,
            &placement,
            &taken,
            Existing::Adopt,
            None,
            &mut Prepared::default(),
        )
        .await
    };
    run().await.expect("another name of the same server");
    assert_eq!(
        claims(&registry).await,
        want,
        "the claims follow the server"
    );

    // A place nobody answers at proves nothing: refused, claims kept.
    let (_, tail) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let gone = format!("{host}:1{tail}");
    move_claims(&registry, &gone).await;
    let e = run().await.unwrap_err();
    assert!(
        matches!(&e, TenancyError::SchemaAlias(SchemaAliasError::RuleChanged { claimed, .. }) if claimed.contains(&gone)),
        "{e:?}"
    );
    assert!(claims(&registry).await.iter().all(|c| c.2 == gone));
    tenant.close().await;
    reset(vec![own, dw]).await;
}

/// Put every claim at `place`, as an older name of the server left it.
#[cfg(any(feature = "mysql", feature = "postgres"))]
async fn move_claims(registry: &Pool, place: &str) {
    use crate::sql::UpdaterPool as _;
    TenantSibling::objects()
        .update()
        .set_typed(TenantSibling::place.set(place.to_owned()))
        .execute(registry)
        .await
        .unwrap();
}

#[cfg(feature = "mysql")]
#[tokio::test]
async fn prepare_claims_before_it_creates_mysql() {
    prepare_claims_before_it_creates(Backend::MySql).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn prepare_claims_before_it_creates_postgres() {
    prepare_claims_before_it_creates(Backend::Postgres).await;
}

/// A run whose login may not create or migrate the sibling is refused
/// before any claim or database is written; with the escaped grant it runs.
#[cfg(feature = "mysql")]
#[tokio::test]
async fn prepare_refuses_a_login_without_sibling_rights_mysql() {
    let _s = SERIAL.lock().await;
    let b = Backend::MySql;
    let Some(admin_url) = b.admin_url("prepare_refuses_a_login_without_sibling_rights") else {
        return;
    };
    let Some(shared) = b.pool().await else {
        return;
    };
    let own_registry = OwnDatabase::on(&shared).await;
    let registry = own_registry.pool.clone();
    fresh_table::<Org>(&registry).await;
    fresh_table::<TenantSibling>(&registry).await;
    let _rule = test_rule::warehouse(NoTenant::Error).await;
    let hex = format!("{:012x}", u64::from(std::process::id()) * 7907);
    let (own, dw) = (format!("app_{hex}_web"), format!("app_{hex}_dw"));
    let user = format!("pr{}", &hex[..10]);
    let admin = Pool::connect(&admin_url).await.unwrap();
    let exec = |sql: String| {
        let admin = admin.clone();
        async move {
            crate::sql::raw_execute_pool(&sql, Vec::new(), &admin)
                .await
                .unwrap();
        }
    };
    let reset = || async {
        exec(format!("DROP DATABASE IF EXISTS `{own}`")).await;
        exec(format!("DROP DATABASE IF EXISTS `{dw}`")).await;
        exec(format!("DROP USER IF EXISTS `{user}`@`%`")).await;
    };
    reset().await;
    exec(format!("CREATE DATABASE `{own}`")).await;
    exec(format!("CREATE USER `{user}`@`%` IDENTIFIED BY 'pr_pw'")).await;
    exec(format!("GRANT ALL PRIVILEGES ON `{own}`.* TO `{user}`@`%`")).await;
    let (base, _) = admin_url.rsplit_once('/').unwrap();
    let host = base.rsplit_once('@').unwrap().1;
    let tenant = Pool::connect(&format!("mysql://{user}:pr_pw@{host}/{own}"))
        .await
        .unwrap();
    crate::sql::tag_tenant_database(&tenant);
    let org = crate::testkit::org_with(|o| o.slug = "pr".into());
    let placement = crate::migrate::places::Placement::for_run(&tenant)
        .await
        .unwrap();
    let taken = Taken::build(&registry, &secrets()).await.unwrap();
    let sib = SiblingName::new(&dw).unwrap();
    let exists = || async {
        let n: Vec<(i64,)> =
            crate::sql::raw_query_stmt(sib.exists_sql(admin.dialect()).unwrap(), &admin)
                .await
                .unwrap();
        n[0].0 > 0
    };

    let e = prepare(
        &registry,
        &org,
        &tenant,
        &placement,
        &taken,
        Existing::Adopt,
        None,
        &mut Prepared::default(),
    )
    .await
    .unwrap_err();
    let TenancyError::SiblingRights { report, .. } = &e else {
        panic!("{e:?}");
    };
    let text = e.to_string();
    assert!(text.contains(&format!("`{dw}`")), "{text}");
    assert!(
        report
            .fix_sql()
            .iter()
            .any(|s| s.contains(&format!("`app\\_{hex}\\_dw`.*"))),
        "{:?}",
        report.fix_sql()
    );
    assert!(
        claims(&registry).await.is_empty(),
        "a refused run claims nothing"
    );
    assert!(!exists().await, "a refused run creates nothing");

    let to = crate::sql::ServerAccount {
        user: user.clone(),
        host: Some("%".into()),
    };
    {
        use crate::sql::logins::{At, Grant, GrantTarget, LoginEmitter as _, ServerCaps};
        let caps = ServerCaps::read(&admin).await.unwrap().unwrap();
        let on = GrantTarget::Sibling {
            name: sib.clone(),
            home: At::Server,
        };
        let grant = Grant::new(on, Rights::Migrate);
        for g in crate::sql::MySql.grant_sql(&caps, &grant, &to).unwrap() {
            exec(g.sql).await;
        }
    }
    let mut done = Prepared::default();
    prepare(
        &registry,
        &org,
        &tenant,
        &placement,
        &taken,
        Existing::Adopt,
        None,
        &mut done,
    )
    .await
    .unwrap();
    assert!(exists().await);
    assert_eq!(done.created, [sib.clone()]);
    assert_eq!(claims(&registry).await.len(), 2);
    tenant.close().await;
    reset().await;
}

// ---------------------------------------------------------------- removal

/// The tenant row and its claims go in one transaction: a failed claim
/// delete keeps the row, a failed row delete keeps the claims.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_claim_never_outlives_its_tenant_row() {
    use crate::tenancy::org_host::OrgHost;
    use crate::tenancy::provision_store::ProvisioningRun;
    let pool: Pool = SqlitePool::connect("sqlite::memory:").await.unwrap().into();
    use crate::testkit::create_tables_for as create;
    create::<Org>(&pool).await.unwrap();
    create::<TenantSibling>(&pool).await.unwrap();
    create::<OrgHost>(&pool).await.unwrap();
    create::<ProvisioningRun>(&pool).await.unwrap();
    let mut org = crate::testkit::org_with(|o| {
        o.id = Auto::default();
        o.slug = "gone".into();
    });
    org.insert(&pool).await.unwrap();
    sibling("gone", "db:3306", Some("dw"), "gone_dw")
        .insert(&pool)
        .await
        .unwrap();
    let exec = |sql: &'static str| {
        let pool = pool.clone();
        async move {
            crate::sql::raw_execute_pool(sql, Vec::new(), &pool)
                .await
                .unwrap()
        }
    };
    let state = || async {
        let orgs = Org::objects().fetch(&pool).await.unwrap().len();
        (orgs, claims(&pool).await.len())
    };

    exec(
        "CREATE TRIGGER no_claim_delete BEFORE DELETE ON rustango_tenant_siblings \
          BEGIN SELECT RAISE(ABORT, 'claims stay'); END",
    )
    .await;
    decommission::remove_org_row(&pool, &org).await.unwrap_err();
    assert_eq!(state().await, (1, 1), "the row went without its claims");
    exec("DROP TRIGGER no_claim_delete").await;

    exec(
        "CREATE TRIGGER no_org_delete BEFORE DELETE ON rustango_orgs \
          BEGIN SELECT RAISE(ABORT, 'org stays'); END",
    )
    .await;
    decommission::remove_org_row(&pool, &org).await.unwrap_err();
    assert_eq!(state().await, (1, 1), "the claims went without the row");
    exec("DROP TRIGGER no_org_delete").await;

    decommission::remove_org_row(&pool, &org).await.unwrap();
    assert_eq!(state().await, (0, 0));
}
