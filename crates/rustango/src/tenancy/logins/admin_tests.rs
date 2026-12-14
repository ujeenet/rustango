use super::*;
use crate::sql::server::{LoginName, ServerHost};

fn row(kind: &str, object: &str, privilege: &str) -> Row {
    (kind.to_owned(), object.to_owned(), privilege.to_owned())
}

fn names(held: &[&str], containers: &[&str], reach: &[&str]) -> PlannedNames {
    let v = |x: &[&str]| x.iter().map(|s| (*s).to_owned()).collect();
    PlannedNames {
        held: v(held),
        containers: v(containers),
        reach: v(reach),
    }
}

/// A schema-mode login holding exactly its schema and a shared sibling.
#[test]
fn a_login_holding_its_plan_is_isolated() {
    let planned = [
        names(&["acme"], &["acme"], &["app"]),
        names(&["geo"], &["geo"], &[]),
    ];
    let held = vec![
        row("schema", "acme", "USAGE"),
        row("table", "acme.posts", "SELECT"),
        row("default", "acme:r", "SELECT"),
        row("routine", "acme.f(integer)", "EXECUTE"),
        row("schema", "geo", "USAGE"),
        row("table", "geo.places", "SELECT"),
    ];
    let reach = vec![
        row("database", "app", "CONNECT"),
        row("schema", "acme", "USAGE"),
    ];
    let report = compare(&planned, held, reach);
    assert!(report.isolated(), "{report:?}");
}

/// Grants on another tenant, attributes and memberships are extra;
/// a plan name with no grant is missing; PUBLIC reach is reported apart.
#[test]
fn rows_beyond_the_plan_are_extra_missing_or_reach() {
    let planned = [
        names(&["acme"], &["acme"], &["app"]),
        names(&["geo"], &["geo"], &[]),
    ];
    let held = vec![
        row("schema", "acme", "USAGE"),
        row("table", "beta.secrets", "SELECT"),
        row("schema", "beta", "USAGE"),
        row("default", "*:r", "SELECT"),
        row("attribute", "createrole", ""),
        row("member", "pg_read_all_data", ""),
    ];
    let reach = vec![
        row("database", "postgres", "CONNECT"),
        row("schema", "public", "USAGE"),
    ];
    let report = compare(&planned, held, reach);
    let extra: Vec<&str> = report.extra.iter().map(|h| h.object.as_str()).collect();
    assert_eq!(
        extra,
        [
            "beta.secrets",
            "beta",
            "*:r",
            "createrole",
            "pg_read_all_data"
        ]
    );
    assert_eq!(report.missing, ["geo"]);
    let reach: Vec<&str> = report.reach.iter().map(|h| h.object.as_str()).collect();
    assert_eq!(reach, ["postgres", "public"]);
}

/// MySQL with `partial_revokes` off: the grant must be `acme\_dw`; a bare
/// `acme_dw` is a wildcard reaching `acmexdw`, so it is extra, and the
/// exact grant is missing.
#[test]
fn a_mysql_grant_in_the_wrong_spelling_is_extra() {
    let planned = [names(&[r"acme\_dw"], &["acme_dw"], &[])];
    let held = vec![
        row("database", "acme_dw", "SELECT"),
        row("table", "acme_dw.t", "SELECT"),
        row("global", "*", "CREATE USER"),
        row("role", "app_role@%", ""),
    ];
    let report = compare(&planned, held, Vec::new());
    let extra: Vec<&str> = report.extra.iter().map(|h| h.kind.as_str()).collect();
    assert_eq!(extra, ["database", "global", "role"]);
    assert_eq!(report.missing, [r"acme\_dw"]);
}

#[test]
fn a_lock_is_taken_only_on_a_true_row() {
    let r = |v: Option<&str>| vec![(v.map(str::to_owned),)];
    assert!(lock_taken(&r(Some("1"))));
    assert!(lock_taken(&r(Some(""))), "Postgres' void");
    assert!(!lock_taken(&r(Some("0"))), "MySQL's timeout");
    assert!(!lock_taken(&r(None)), "MySQL's error");
    assert!(!lock_taken(&[]));
}

/// Databases are where `DROP OWNED` runs; anything else blocks the drop.
#[test]
fn definer_rows_split_into_databases_and_blockers() {
    let (dbs, remains) = split_definers(vec![
        row("database", "acme", ""),
        row("owner", "acme_old", ""),
        row("view", "acme.v", "rgo_t_x@%"),
    ]);
    assert_eq!(dbs, ["acme"]);
    assert_eq!(remains, ["owner acme_old", "view acme.v"]);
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

#[test]
fn a_row_sits_in_its_first_name() {
    let h = |o: &str| Held::of(row("table", o, "SELECT"));
    assert_eq!(h("acme.posts").container(), "acme");
    assert_eq!(h("acme:r").container(), "acme");
    assert_eq!(h("acme").container(), "acme");
}

/// SQLite has no logins: a typed refusal, not a silent no-op.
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
