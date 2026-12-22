use super::*;
use crate::sql::server::{LoginName, ServerHost, SiblingName};
use crate::sql::{MySql, Postgres};
use crate::tenancy::logins::{Migrates, OwnSibling, SharedSibling};

fn row(kind: &str, object: &str, privilege: &str) -> Held {
    Held::new(kind, object, privilege)
}

fn sib(s: &str) -> SiblingName {
    SiblingName::new(s).unwrap()
}

fn migrator() -> Migrates {
    Migrates::Migrator(Login::new(LoginName::new("mig").unwrap()))
}

/// Schema tenant `acme` in `app`, migrated by another login, reading `geo`.
fn schema_plan(migrates: Migrates) -> GrantPlan {
    GrantPlan::for_tenant(
        &TenantAuth::Schema(LoginScope::schema("app", "acme").unwrap()),
        &[],
        &[SharedSibling::shared(sib("geo"))],
        migrates,
    )
    .unwrap()
}

fn pg_rules(plan: &GrantPlan) -> Vec<Planned> {
    plan_rules(&Postgres, &Postgres.caps(&[]), plan)
}

fn objects(rows: &[Held]) -> Vec<String> {
    rows.iter()
        .map(|h| format!("{} {}", h.privilege, h.object))
        .collect()
}

/// A schema-mode login holding exactly its plan is isolated.
#[test]
fn a_login_holding_its_plan_is_isolated() {
    let ledger = crate::migrate::v2::ledger::Ledger::default_names().table;
    let held = vec![
        row("schema", "acme", "USAGE"),
        row("table", "acme.posts", "INSERT"),
        row("sequence", "acme.posts_id_seq", "USAGE"),
        row("default", "acme:r:mig", "SELECT"),
        row("routine", "acme.f(integer)", "EXECUTE"),
        row("type", "acme.mood", "USAGE"),
        row("table", &format!("acme.{ledger}"), "SELECT"),
        row("schema", "geo", "USAGE"),
        row("table", "geo.places", "SELECT"),
    ];
    let reach = vec![
        row("database", "app", "CONNECT"),
        row("schema", "acme", "USAGE"),
    ];
    let report = compare(&pg_rules(&schema_plan(migrator())), held, reach);
    assert!(report.isolated(), "{report:?}");
}

/// A shared (read-only) sibling holding writes is extra, by privilege.
#[test]
fn a_read_sibling_holding_writes_is_extra() {
    let held = vec![
        row("schema", "acme", "USAGE"),
        row("schema", "geo", "USAGE"),
        row("schema", "geo", "CREATE"),
        row("table", "geo.places", "SELECT"),
        row("table", "geo.places", "INSERT"),
        row("table", "geo.places", "TRUNCATE"),
    ];
    let report = compare(&pg_rules(&schema_plan(migrator())), held, Vec::new());
    assert_eq!(
        objects(&report.extra),
        ["CREATE geo", "INSERT geo.places", "TRUNCATE geo.places"]
    );
}

/// Under a migrator the ledgers are read-only: their writes are extra.
#[test]
fn ledger_writes_are_extra_under_a_migrator() {
    use crate::migrate::v2::ledger::Ledger;
    let (ledger, system) = (Ledger::default_names(), Ledger::system());
    let held = vec![
        row("schema", "acme", "USAGE"),
        row("schema", "geo", "USAGE"),
        row("table", &format!("acme.{}", ledger.table), "SELECT"),
        row("table", &format!("acme.{}", ledger.table), "INSERT"),
        row("table", &format!("acme.{}", ledger.events), "SELECT"),
        row("table", &format!("acme.{}", system.undo), "DELETE"),
        row("table", "acme.posts", "INSERT"),
    ];
    let report = compare(&pg_rules(&schema_plan(migrator())), held, Vec::new());
    assert_eq!(
        objects(&report.extra),
        [
            format!("INSERT acme.{}", ledger.table),
            format!("SELECT acme.{}", ledger.events),
            format!("DELETE acme.{}", system.undo),
        ]
    );
    // The tenant login that migrates owns its ledgers.
    let mine = schema_plan(Migrates::TenantLogin);
    let held = vec![
        row("schema", "acme", "USAGE"),
        row("schema", "acme", "CREATE"),
        row("schema", "geo", "USAGE"),
        row("table", &format!("acme.{}", ledger.table), "INSERT"),
    ];
    assert!(compare(&pg_rules(&mine), held, Vec::new()).isolated());
}

/// Grants on another tenant, attributes and memberships are extra; a
/// database named like the schema is not the schema; a plan name with
/// no grant is missing; PUBLIC reach is reported apart.
#[test]
fn rows_beyond_the_plan_are_extra_missing_or_reach() {
    let held = vec![
        row("schema", "acme", "USAGE"),
        row("database", "acme", "CONNECT"),
        row("table", "beta.secrets", "SELECT"),
        row("schema", "beta", "USAGE"),
        row("default", "*:r:mig", "SELECT"),
        row("attribute", "createrole", ""),
        row("member", "pg_read_all_data", ""),
    ];
    let reach = vec![
        row("database", "postgres", "CONNECT"),
        row("schema", "public", "USAGE"),
        row("schema", "acme", "CREATE"),
    ];
    let report = compare(&pg_rules(&schema_plan(migrator())), held, reach);
    let extra: Vec<&str> = report.extra.iter().map(|h| h.object.as_str()).collect();
    assert_eq!(
        extra,
        [
            "acme",
            "beta.secrets",
            "beta",
            "*:r:mig",
            "createrole",
            "pg_read_all_data"
        ]
    );
    assert_eq!(report.extra[0].kind, "database");
    assert_eq!(report.missing, ["geo"]);
    assert_eq!(
        objects(&report.reach),
        ["CONNECT postgres", "USAGE public", "CREATE acme"]
    );
}

/// MySQL with `partial_revokes` off: the grant must be `acme\_dw`; a bare
/// `acme_dw` is a wildcard reaching `acmexdw`, so it is extra, and the
/// exact grant is missing.
#[test]
fn a_mysql_grant_in_the_wrong_spelling_is_extra() {
    let scope = LoginScope::database(
        ServerHost::new("h", 3306).unwrap(),
        DbIdent::new("acme", crate::sql::DialectKind::Mysql).unwrap(),
    );
    let plan = GrantPlan::for_tenant(
        &TenantAuth::Derived(scope),
        &[OwnSibling::claimed(sib("acme_dw"))],
        &[],
        Migrates::TenantLogin,
    )
    .unwrap();
    let caps = ServerCaps::mysql_for_tests("8.4.2", false);
    let held = vec![
        row("database", "acme", "SELECT"),
        row("database", "acme_dw", "SELECT"),
        row("table", "acme_dw.t", "SELECT"),
        row("global", "*", "CREATE USER"),
        row("role", "app_role@%", ""),
    ];
    let report = compare(&plan_rules(&MySql, &caps, &plan), held, Vec::new());
    let extra: Vec<&str> = report.extra.iter().map(|h| h.kind.as_str()).collect();
    assert_eq!(extra, ["database", "global", "role"]);
    assert_eq!(report.missing, [r"acme\_dw"]);
}

#[test]
fn a_lock_is_taken_only_on_a_true_row() {
    let r = |v: Option<&str>| vec![(v.map(str::to_owned),)];
    assert!(lock_taken(&r(Some("1"))));
    assert!(lock_taken(&r(Some("true"))));
    assert!(!lock_taken(&r(Some("false"))), "Postgres' try");
    assert!(!lock_taken(&r(Some("0"))), "MySQL's try");
    assert!(!lock_taken(&r(None)), "MySQL's error");
    assert!(!lock_taken(&[]));
}

/// The current database is left to the pinned connection; owned
/// databases and definers block the drop apart.
#[test]
fn definer_rows_split_into_databases_and_blockers() {
    let r = |k: &str, o: &str, x: &str| (k.to_owned(), o.to_owned(), x.to_owned());
    let b = blockers(vec![
        r("database", "app", "here"),
        r("database", "acme", ""),
        r("owner", "acme_old", ""),
        r("view", "acme.v", "rgo_t_x@%"),
    ]);
    assert_eq!(b.elsewhere, ["acme"]);
    assert_eq!(b.owns, ["acme_old"]);
    assert_eq!(b.defines, ["view acme.v"]);
}

/// Only a login of the tenant's own may be dropped: never a shared one.
#[test]
fn a_shared_login_cannot_be_dropped() {
    let derived = |_: &LoginScope| Login::new(LoginName::new("rgo_t_x").unwrap());
    for auth in [
        TenantAuth::Registry,
        TenantAuth::File,
        TenantAuth::Shared {
            user: Some("app".into()),
        },
    ] {
        assert!(OwnLogin::of(&auth, derived).is_none(), "{auth:?}");
    }
    let scope = LoginScope::database(
        ServerHost::new("h", 1).unwrap(),
        DbIdent::new("acme", crate::sql::DialectKind::Mysql).unwrap(),
    );
    let own = OwnLogin::of(&TenantAuth::Derived(scope), derived).unwrap();
    assert_eq!(own.0.name().as_str(), "rgo_t_x");
    let stored = TenantAuth::Stored {
        login: LoginName::new("acme").unwrap(),
    };
    assert_eq!(
        OwnLogin::of(&stored, derived).unwrap().0.name().as_str(),
        "acme"
    );
}

/// The fleet never holds a plan target, and never revokes on a target
/// naming what the plan grants, even spelt as another kind of target.
#[test]
fn the_fleet_never_touches_the_plan() {
    let plan = schema_plan(migrator());
    let other = GrantTarget::Own(LoginScope::schema("app", "beta").unwrap());
    let geo_as_own = GrantTarget::Own(LoginScope::schema("app", "geo").unwrap());
    let fleet = Fleet::new(
        &plan,
        [
            plan.grants()[1].on.clone(),
            other.clone(),
            other.clone(),
            geo_as_own.clone(),
        ],
    );
    assert_eq!(fleet.0, [other, geo_as_own]);
    let caps = Postgres.caps(&[]);
    let fleet: Vec<Planned> = fleet
        .0
        .iter()
        .map(|t| Postgres.planned(&caps, &Grant::new(t.clone(), Rights::Migrate)))
        .collect();
    let extra = vec![
        row("table", "beta.secrets", "SELECT"),
        row("schema", "geo", "CREATE"),
        row("attribute", "createrole", ""),
    ];
    let hits = fleet_hits(&pg_rules(&plan), &fleet, &extra);
    assert_eq!(
        objects(&hits.into_iter().cloned().collect::<Vec<_>>()),
        ["SELECT beta.secrets"]
    );
}

/// A fleet database's schema `public` is not the tenant's own.
#[test]
fn a_fleet_database_is_another_place() {
    let kind = crate::sql::DialectKind::Postgres;
    let db = |n: &str| {
        GrantTarget::Own(LoginScope::database(
            ServerHost::new("h", 5432).unwrap(),
            DbIdent::new(n, kind).unwrap(),
        ))
    };
    let plan = GrantPlan::for_tenant(
        &TenantAuth::Derived(match db("acme") {
            GrantTarget::Own(s) => s,
            _ => unreachable!(),
        }),
        &[],
        &[],
        Migrates::TenantLogin,
    )
    .unwrap();
    let caps = Postgres.caps(&[]);
    let fleet = vec![Postgres.planned(&caps, &Grant::new(db("beta"), Rights::Migrate))];
    let extra = vec![
        row("database", "beta", "CONNECT"),
        row("schema", "public", "CREATE"),
    ];
    let hits = fleet_hits(&pg_rules(&plan), &fleet, &extra);
    assert_eq!(
        objects(&hits.into_iter().cloned().collect::<Vec<_>>()),
        ["CONNECT beta"]
    );
}

/// Every grantee loses its grants, GRANT OPTION last; PUBLIC and the
/// admin itself are left.
#[test]
fn revoke_target_takes_grant_option_last_and_spares_the_admin() {
    let caps = ServerCaps::mysql_for_tests("8.4.2", false);
    let me = ServerAccount {
        user: "admin".into(),
        host: Some("%".into()),
    };
    let r = |g: &str, k: &str, o: &str, p: &str| {
        (g.to_owned(), k.to_owned(), o.to_owned(), p.to_owned())
    };
    let (revoked, stmts) = revoke_plan(
        &MySql,
        &caps,
        &me,
        vec![
            r("'t1'@'%'", "database", r"acme\_dw", "GRANT OPTION"),
            r("'t1'@'%'", "database", r"acme\_dw", "SELECT"),
            r("'admin'@'%'", "database", r"acme\_dw", "SELECT"),
            r("'t2'@'%'", "table", "acme_dw.t", "INSERT"),
        ],
    );
    assert_eq!(revoked.accounts, ["t1@%", "t2@%"]);
    assert!(!revoked.public);
    assert_eq!(
        stmts,
        [
            r"REVOKE SELECT ON `acme\_dw`.* FROM `t1`@`%`",
            "REVOKE INSERT ON `acme_dw`.`t` FROM `t2`@`%`",
            r"REVOKE GRANT OPTION ON `acme\_dw`.* FROM `t1`@`%`",
        ]
    );
    let pg_me = ServerAccount {
        user: "admin".into(),
        host: None,
    };
    let (revoked, stmts) = revoke_plan(
        &Postgres,
        &Postgres.caps(&[]),
        &pg_me,
        vec![
            r("PUBLIC", "schema", "geo", "USAGE"),
            r("admin", "schema", "geo", "USAGE"),
        ],
    );
    assert!(revoked.public && revoked.accounts.is_empty() && stmts.is_empty());
}

/// Lock-down steps follow the rights: none for a login that migrates.
#[test]
fn hardening_follows_backend_and_rights() {
    use crate::sql::DialectKind::{Mysql, Postgres as Pg, Sqlite};
    assert!(hardening(Pg, Rights::Migrate).is_empty());
    assert!(hardening(Mysql, Rights::Migrate).is_empty());
    assert_eq!(
        hardening(Pg, Rights::Rows),
        [
            Harden::LedgerReadOnly,
            Harden::RevokePublicWrites,
            Harden::RefuseWritable
        ]
    );
    assert_eq!(hardening(Mysql, Rights::Rows), [Harden::LedgerReadOnly]);
    assert!(hardening(Sqlite, Rights::Rows).is_empty());
}

/// PUBLIC's rows are fixed from PUBLIC, the login's own from the login.
#[test]
fn a_writable_login_is_refused_with_its_fix() {
    let caps = Postgres.caps(&[]);
    let u = ServerAccount {
        user: "rgo_t_x".into(),
        host: None,
    };
    let temp = row("database", "app", "TEMPORARY");
    let create = row("schema", "acme", "CREATE");
    assert!(can_create(&Postgres, &caps, "x", &[], &[], Some(&u)).is_ok());
    let Err(LoginError::CanCreate {
        objects, fix_sql, ..
    }) = can_create(
        &Postgres,
        &caps,
        "x",
        std::slice::from_ref(&temp),
        &[temp.clone(), create],
        Some(&u),
    )
    else {
        panic!("refused")
    };
    assert_eq!(objects.len(), 2);
    assert_eq!(
        fix_sql,
        [
            r#"REVOKE TEMPORARY ON DATABASE "app" FROM PUBLIC"#,
            r#"REVOKE CREATE ON SCHEMA "acme" FROM "rgo_t_x""#,
        ]
    );
}

/// SQLite has no logins, and MySQL no borrowed admin: typed refusals.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_has_no_login_service() {
    let pool = Pool::connect("sqlite::memory:").await.unwrap();
    assert!(matches!(
        LoginAdmin::over("acme", &pool).await,
        Err(LoginError::FileOnly)
    ));
    let dir = tempfile::tempdir().unwrap();
    assert!(matches!(
        LoginAdmin::new("acme", ServerAdmin::sqlite_dir(dir.path())),
        Err(LoginError::FileOnly)
    ));
}

/// Keeping the data, a drop revokes the login's grants as their grantor:
/// `DROP OWNED` would need the login's own privileges. Attributes and
/// memberships go with the login.
#[test]
fn a_kept_drop_revokes_grants_only() {
    let l = Login::new(LoginName::new("rgo_t_x").unwrap());
    let rows = vec![
        ("attribute".to_owned(), "createdb".to_owned(), String::new()),
        ("member".to_owned(), "app".to_owned(), String::new()),
        ("schema".to_owned(), "acme".to_owned(), "USAGE".to_owned()),
        ("table".to_owned(), "acme.t".to_owned(), "SELECT".to_owned()),
        (
            "default".to_owned(),
            "acme:r:registry".to_owned(),
            "INSERT".to_owned(),
        ),
    ];
    assert_eq!(
        drop_revokes(&Postgres, &Postgres.caps(&[]), &l, rows),
        [
            r#"REVOKE USAGE ON SCHEMA "acme" FROM "rgo_t_x""#,
            r#"REVOKE SELECT ON TABLE "acme"."t" FROM "rgo_t_x""#,
            r#"ALTER DEFAULT PRIVILEGES FOR ROLE "registry" IN SCHEMA "acme" REVOKE INSERT ON TABLES FROM "rgo_t_x""#,
        ]
    );
}

/// Schema mode: the registry migrates, so the login gets rows, never a
/// ledger write, and `USAGE` on the extension schemas of its path.
#[test]
fn a_registry_migrated_schema_plan() {
    let plan = schema_plan(Migrates::Registry).with_extension_schemas(&["extensions".into()]);
    assert_eq!(plan.own_rights(), Rights::Rows);
    let ledger = crate::migrate::v2::ledger::Ledger::default_names();
    assert!(ledger_tables(&plan).contains(&ledger.table));
    let report = compare(
        &pg_rules(&plan),
        vec![
            row("schema", "acme", "USAGE"),
            row("schema", "geo", "USAGE"),
            row("schema", "extensions", "USAGE"),
        ],
        Vec::new(),
    );
    assert!(report.isolated(), "{report:?}");
    let report = compare(
        &pg_rules(&plan),
        vec![
            row("schema", "acme", "USAGE"),
            row("schema", "geo", "USAGE"),
            row("schema", "extensions", "CREATE"),
        ],
        Vec::new(),
    );
    assert_eq!(objects(&report.extra), ["CREATE extensions"]);
    // A login that migrates writes its own ledger.
    assert!(ledger_tables(&schema_plan(Migrates::TenantLogin)).is_empty());
    // Database mode has no search path to add.
    let db = LoginScope::database(
        ServerHost::new("h", 5432).unwrap(),
        DbIdent::new("acme", crate::sql::DialectKind::Postgres).unwrap(),
    );
    let plan = GrantPlan::for_tenant(&TenantAuth::Derived(db), &[], &[], Migrates::Registry)
        .unwrap()
        .with_extension_schemas(&["extensions".into()]);
    assert_eq!(plan.grants().len(), 1);
}
