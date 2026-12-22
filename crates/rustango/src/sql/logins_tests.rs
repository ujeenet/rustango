use super::*;
use crate::sql::server::{BroughtDatabase, LoginName, ServerHost};
use crate::sql::{Dialect as _, DialectKind, MySql, Postgres, Sqlite};

fn login(s: &str) -> Login {
    Login::new(LoginName::new(s).unwrap())
}

fn db_scope(kind: DialectKind, name: &str) -> LoginScope {
    LoginScope::database(
        ServerHost::new("h", 5432).unwrap(),
        DbIdent::new(name, kind).unwrap(),
    )
}

fn sibling(name: &str, home: At) -> GrantTarget {
    GrantTarget::Sibling {
        name: SiblingName::new(name).unwrap(),
        home,
    }
}

fn pg_caps() -> ServerCaps {
    Postgres.caps(&[("version".into(), "16.4".into())])
}

fn texts(stmts: &[AdminStmt]) -> Vec<(At, &str)> {
    stmts
        .iter()
        .map(|s| (s.at.clone(), s.sql.as_str()))
        .collect()
}

/// MySQL binds by position: every `?` needs exactly one value.
fn binds_match(stmt: &CompiledStatement) {
    assert_eq!(
        stmt.sql.matches('?').count(),
        stmt.params().len(),
        "{}",
        stmt.sql
    );
}

/// Postgres: `$n` up to the number of values, each used.
fn pg_binds_match(stmt: &CompiledStatement) {
    let n = stmt.params().len();
    for i in 1..=n {
        assert!(stmt.sql.contains(&format!("${i}")), "${i} in {}", stmt.sql);
    }
    assert!(!stmt.sql.contains(&format!("${}", n + 1)), "{}", stmt.sql);
}

#[test]
fn sqlite_has_no_logins() {
    assert!(Sqlite.logins().is_none());
    assert!(Postgres.logins().is_some() && MySql.logins().is_some());
}

#[test]
fn caps_read_the_servers_settings() {
    let row = |n: &str, v: &str| (n.to_owned(), v.to_owned());
    let my = MySql.caps(&[
        row("version", "8.4.2-log"),
        row("partial_revokes", "ON"),
        row("log_bin", "ON"),
        row("log_bin_trust_function_creators", "OFF"),
    ]);
    assert!(my.dual_passwords && my.partial_revokes && my.log_bin);
    assert!(!my.is_mariadb && !my.log_bin_trust_function_creators);
    let maria = MySql.caps(&[row("version", "11.4.2-MariaDB-ubu2404")]);
    assert!(maria.is_mariadb && !maria.dual_passwords && !maria.partial_revokes);
    assert!(!MySql.caps(&[row("version", "8.0.13")]).dual_passwords);
    let pg = pg_caps();
    assert_eq!(pg.version, "16.4");
    assert!(!pg.dual_passwords && !pg.partial_revokes && !pg.is_mariadb);
    assert!(version_at_least("8.0.14", (8, 0, 14)) && !version_at_least("x", (0, 0, 0)));
    assert!(has_delete_history("5.5.5-10.11.2-MariaDB") && !has_delete_history("8.0.46"));
}

#[test]
fn postgres_lifecycle_goldens() {
    let d = Postgres;
    let caps = pg_caps();
    // Non-ASCII, so sent as text even where SCRAM is available; E'' reads
    // `\` as an escape whatever `standard_conforming_strings` says.
    let pw = LoginPassword::new(r#"é'b\c"d"#).unwrap();
    assert_eq!(
        d.create_login_sql(&login("acme-shop"), &pw),
        r#"CREATE ROLE "acme-shop" LOGIN PASSWORD E'é''b\\c"d'"#
    );
    assert_eq!(
        d.ensure_login_sql(&login("u"), &LoginPassword::new("é'y").unwrap()),
        r#"CREATE ROLE "u" LOGIN NOINHERIT PASSWORD 'é''y'"#
    );
    // No dual passwords on Postgres: retaining is ignored.
    assert_eq!(
        d.alter_login_password_sql(
            &caps,
            &login("u"),
            &LoginPassword::new("é'y").unwrap(),
            true
        ),
        r#"ALTER ROLE "u" PASSWORD 'é''y'"#
    );
    assert!(d.discard_old_password_sql(&caps, &login("u")).is_none());
    assert_eq!(d.drop_login_sql(&login("u")), r#"DROP ROLE IF EXISTS "u""#);
    assert_eq!(
        d.disable_login_sql(&login("u")),
        r#"ALTER ROLE "u" NOLOGIN"#
    );
    assert_eq!(
        d.as_role_sql("a\"b", r#"REVOKE USAGE ON SCHEMA "s" FROM "u""#),
        Some(r#"SET ROLE "a""b"; REVOKE USAGE ON SCHEMA "s" FROM "u"; RESET ROLE;"#.to_owned())
    );
    assert_eq!(
        d.login_options_sql(&caps, &login("u")),
        [r#"ALTER ROLE "u" LOGIN NOINHERIT NOCREATEROLE"#]
    );
    // A CREATEROLE admin without CREATEDB may not name it on PG 16+.
    assert!(!d.login_options_sql(&caps, &login("u"))[0].contains("CREATEDB"));
    let exists = d.login_exists_sql(&login("u"));
    assert_eq!(
        exists.sql,
        "SELECT count(*) FROM pg_catalog.pg_roles WHERE rolname = $1"
    );
    pg_binds_match(&exists);
    let db = DatabaseName::new("acme-shop").unwrap();
    let rights = d.tenant_rights_sql(&db, &login("u")).unwrap();
    assert!(rights.sql.contains("ADMIN OPTION") && rights.sql.contains("pg_signal_backend"));
    pg_binds_match(&rights);
    let lock = d.login_lock_sql(&login("u"));
    assert_eq!(lock.sql, "SELECT pg_try_advisory_lock(hashtext($1))::text");
    assert_eq!(
        lock.params()[0],
        crate::core::SqlValue::String("rustango.tenant-role:u".into())
    );
    let unlock = d.login_unlock_sql(&login("u"));
    assert_eq!(unlock.sql, "SELECT pg_advisory_unlock(hashtext($1))::text");
    assert_eq!(unlock.params(), lock.params());
}

/// The new password never reaches the statement as text on Postgres.
#[test]
fn postgres_sends_a_scram_verifier_for_ascii() {
    let secret = crate::testkit::secrets::password("login");
    let pw = LoginPassword::new(format!("{secret}'?")).unwrap();
    for sql in [
        Postgres.create_login_sql(&login("u"), &pw),
        Postgres.alter_login_password_sql(&pg_caps(), &login("u"), &pw, false),
    ] {
        assert!(
            sql.contains(r#""u" "#) && sql.contains("'SCRAM-SHA-256$4096:"),
            "{sql}"
        );
        assert!(!sql.contains(&secret), "{sql}");
    }
}

#[test]
fn mysql_lifecycle_goldens() {
    let d = MySql;
    let caps = ServerCaps::mysql_for_tests("8.4.2", false);
    let pw = LoginPassword::new(r#"a'b\c"d"#).unwrap();
    let u = login("u").with_host("10.0.%").unwrap();
    assert_eq!(
        d.create_login_sql(&u, &pw),
        r#"CREATE USER `u`@`10.0.%` IDENTIFIED BY 'a''b\\c"d'"#
    );
    assert_eq!(
        d.ensure_login_sql(&login("u"), &LoginPassword::new("x").unwrap()),
        "CREATE USER IF NOT EXISTS `u`@`%` IDENTIFIED BY 'x'"
    );
    assert_eq!(d.drop_login_sql(&u), "DROP USER IF EXISTS `u`@`10.0.%`");
    // A backtick in a host is doubled, not a way out of the quotes.
    let odd = login("u").with_host("a`b").unwrap();
    assert_eq!(d.drop_login_sql(&odd), "DROP USER IF EXISTS `u`@`a``b`");
    assert_eq!(
        d.disable_login_sql(&odd),
        "ALTER USER `u`@`a``b` ACCOUNT LOCK"
    );
    assert_eq!(
        d.login_options_sql(&caps, &login("u")),
        [
            "ALTER USER `u`@`%` DEFAULT ROLE NONE",
            "ALTER USER `u`@`%` ACCOUNT UNLOCK"
        ]
    );
    let maria = ServerCaps::mysql_for_tests("11.4.2-MariaDB", false);
    assert_eq!(
        d.login_options_sql(&maria, &login("u")),
        [
            "SET DEFAULT ROLE NONE FOR `u`@`%`",
            "ALTER USER `u`@`%` ACCOUNT UNLOCK"
        ]
    );
    let exists = d.login_exists_sql(&u);
    assert_eq!(
        exists.sql,
        "SELECT count(*) FROM mysql.user WHERE User = ? AND Host = ?"
    );
    binds_match(&exists);
    assert!(d
        .tenant_rights_sql(&DatabaseName::new("a").unwrap(), &u)
        .is_none());
    let lock = d.login_lock_sql(&login("u"));
    assert_eq!(
        lock.sql,
        "SELECT CAST(GET_LOCK(CONCAT('rgo_login:', ?), 0) AS CHAR)"
    );
    binds_match(&lock);
    binds_match(&d.login_unlock_sql(&login("u")));
}

/// RETAIN only where the server keeps two passwords: MySQL 8.0.14+, never
/// MariaDB, whatever the caller asks.
#[test]
fn mysql_retains_the_old_password_only_where_it_can() {
    let d = MySql;
    let (u, pw) = (login("u"), LoginPassword::new("a'b").unwrap());
    let alter = |version: &str, retain| {
        d.alter_login_password_sql(
            &ServerCaps::mysql_for_tests(version, false),
            &u,
            &pw,
            retain,
        )
    };
    assert_eq!(
        alter("8.4.2", true),
        "ALTER USER `u`@`%` IDENTIFIED BY 'a''b' RETAIN CURRENT PASSWORD"
    );
    assert_eq!(
        alter("8.4.2", false),
        "ALTER USER `u`@`%` IDENTIFIED BY 'a''b'"
    );
    for version in ["11.4.2-MariaDB", "8.0.13"] {
        assert_eq!(
            alter(version, true),
            "ALTER USER `u`@`%` IDENTIFIED BY 'a''b'",
            "{version}"
        );
        let caps = ServerCaps::mysql_for_tests(version, false);
        assert!(d.discard_old_password_sql(&caps, &u).is_none(), "{version}");
    }
    let caps = ServerCaps::mysql_for_tests("8.4.2", false);
    assert_eq!(
        d.discard_old_password_sql(&caps, &u).unwrap(),
        "ALTER USER `u`@`%` DISCARD OLD PASSWORD"
    );
}

/// MySQL matches a `db.*` grant's name as LIKE does, `\` escaping.
fn like(pattern: &[u8], name: &[u8]) -> bool {
    match pattern.split_first() {
        None => name.is_empty(),
        Some((b'\\', rest)) => match rest.split_first() {
            Some((c, r)) => name.first() == Some(c) && like(r, &name[1..]),
            None => false,
        },
        Some((b'_', rest)) => !name.is_empty() && like(rest, &name[1..]),
        Some((b'%', rest)) => (0..=name.len()).any(|i| like(rest, &name[i..])),
        Some((c, rest)) => name.first() == Some(c) && like(rest, &name[1..]),
    }
}

/// With `partial_revokes` off the grant escapes `_`, so it reaches its
/// sibling only; on, `_` is literal there and is written plain.
#[test]
fn a_mysql_grant_spells_underscore_as_the_server_reads_it() {
    let d = MySql;
    let acme = login("acme").account();
    let grant = |partial: bool, rights| {
        let caps = ServerCaps::mysql_for_tests("8.4.2", partial);
        let on = sibling("acme_dw", At::Server);
        texts(&d.grant_sql(&caps, &Grant::new(on, rights), &acme).unwrap())
            .into_iter()
            .map(|(at, s)| (at, s.to_owned()))
            .collect::<Vec<_>>()
    };
    let server = |s: &str| vec![(At::Server, s.to_owned())];
    assert_eq!(
        grant(false, Rights::Rows),
        server(r"GRANT SELECT, INSERT, UPDATE, DELETE ON `acme\_dw`.* TO `acme`@`%`")
    );
    assert_eq!(
        grant(false, Rights::Read),
        server(r"GRANT SELECT ON `acme\_dw`.* TO `acme`@`%`")
    );
    assert_eq!(
        grant(false, Rights::Migrate),
        server(
            r"GRANT SELECT, INSERT, UPDATE, DELETE, CREATE, DROP, ALTER, INDEX, REFERENCES ON `acme\_dw`.* TO `acme`@`%`"
        )
    );
    assert_eq!(
        grant(true, Rights::Read),
        server("GRANT SELECT ON `acme_dw`.* TO `acme`@`%`")
    );
    let p = br"acme\_dw";
    assert!(like(p, b"acme_dw"));
    for other in ["acmexdw", "acme1dw", "acme_d", "acme_dwx"] {
        assert!(!like(p, other.as_bytes()), "{other}");
    }
    assert!(
        like(b"acme_dw", b"acmexdw"),
        "LIKE reads a bare `_` as a wildcard"
    );
}

/// The own database's Migrate is everything `ALL` holds, MariaDB's
/// `DELETE HISTORY` too; MySQL has no schema tenants.
#[test]
fn a_mysql_own_database_gets_what_all_holds() {
    let d = MySql;
    let u = login("u").account();
    let own = Grant::new(
        GrantTarget::Own(db_scope(DialectKind::Mysql, "acme_shop")),
        Rights::Migrate,
    );
    let caps = ServerCaps::mysql_for_tests("8.4.2", false);
    let all = MYSQL_DB_PRIVILEGES.join(", ");
    assert_eq!(
        texts(&d.grant_sql(&caps, &own, &u).unwrap()),
        [(
            At::Server,
            format!(r"GRANT {all} ON `acme\_shop`.* TO `u`@`%`").as_str()
        )]
    );
    let maria = ServerCaps::mysql_for_tests("11.4.2-MariaDB", false);
    assert!(d.grant_sql(&maria, &own, &u).unwrap()[0]
        .sql
        .contains("TRIGGER, DELETE HISTORY ON"));
    let schema = Grant::new(
        GrantTarget::Own(LoginScope::schema("app", "acme").unwrap()),
        Rights::Rows,
    );
    assert_eq!(d.grant_sql(&caps, &schema, &u), Err(NoSchemaScope));
}

/// A grant made before `partial_revokes` flipped is in the other spelling,
/// so both go where the server can skip a missing one.
#[test]
fn a_mysql_revoke_covers_both_spellings() {
    let d = MySql;
    let u = login("u").account();
    let on = sibling("acme_dw", At::Server);
    let revoke = |version| {
        d.revoke_sql(&ServerCaps::mysql_for_tests(version, false), &on, &u)
            .unwrap()
            .into_iter()
            .map(|s| s.sql)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        revoke("8.4.2"),
        [
            r"REVOKE IF EXISTS ALL PRIVILEGES ON `acme\_dw`.* FROM `u`@`%` IGNORE UNKNOWN USER",
            "REVOKE IF EXISTS ALL PRIVILEGES ON `acme_dw`.* FROM `u`@`%` IGNORE UNKNOWN USER",
        ]
    );
    assert_eq!(
        revoke("11.4.2-MariaDB"),
        [r"REVOKE ALL PRIVILEGES ON `acme\_dw`.* FROM `u`@`%`"]
    );
    let q = d
        .grants_on_sql(&ServerCaps::mysql_for_tests("8.4.2", false), &on)
        .unwrap();
    assert_eq!(q.at, At::Server);
    binds_match(&q.stmt);
    assert_eq!(
        q.stmt.params()[..2],
        [
            crate::core::SqlValue::String("acme_dw".into()),
            crate::core::SqlValue::String(r"acme\_dw".into())
        ]
    );
}

/// A database tenant's role is granted its database on the server and its
/// schema inside the database; PUBLIC loses CONNECT.
#[test]
fn a_postgres_database_grant_runs_where_it_must() {
    let d = Postgres;
    let caps = pg_caps();
    let u = login("u").account();
    let scope = db_scope(DialectKind::Postgres, "acme");
    let inside = At::Database(DbIdent::new("acme", DialectKind::Postgres).unwrap());
    let migrate = Grant::new(GrantTarget::Own(scope.clone()), Rights::Migrate);
    assert_eq!(
        texts(&d.grant_sql(&caps, &migrate, &u).unwrap()),
        [
            (At::Server, r#"REVOKE ALL ON DATABASE "acme" FROM PUBLIC"#),
            (
                At::Server,
                r#"GRANT ALL PRIVILEGES ON DATABASE "acme" TO "u""#
            ),
            (inside.clone(), r#"GRANT ALL ON SCHEMA public TO "u""#),
        ]
    );
    let rows = d
        .grant_sql(
            &caps,
            &Grant::new(GrantTarget::Own(scope.clone()), Rights::Rows),
            &u,
        )
        .unwrap();
    assert_eq!(rows[1].sql, r#"GRANT CONNECT ON DATABASE "acme" TO "u""#);
    assert!(rows[2..].iter().all(|s| s.at == inside));
    assert_eq!(
        rows[2..].iter().map(|s| s.sql.as_str()).collect::<Vec<_>>(),
        [
            r#"ALTER DEFAULT PRIVILEGES IN SCHEMA public GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO "u""#,
            r#"ALTER DEFAULT PRIVILEGES IN SCHEMA public GRANT USAGE, SELECT, UPDATE ON SEQUENCES TO "u""#,
            r#"ALTER DEFAULT PRIVILEGES IN SCHEMA public GRANT EXECUTE ON FUNCTIONS TO "u""#,
            r#"ALTER DEFAULT PRIVILEGES IN SCHEMA public GRANT USAGE ON TYPES TO "u""#,
            r#"GRANT USAGE ON SCHEMA public TO "u""#,
        ]
    );
    // Existing objects: only what the grantor may grant, read first.
    let rows_grant = Grant::new(GrantTarget::Own(scope.clone()), Rights::Rows);
    let q = d
        .grantable_sql(&rows_grant, &[])
        .expect("rows name objects");
    assert_eq!(q.at, inside);
    let found = [
        ("table", r#""public"."t""#),
        ("sequence", r#""public"."t_id_seq""#),
        ("routine", "f(integer)"),
    ]
    .map(|(k, n)| (k.to_owned(), n.to_owned(), String::new()));
    assert_eq!(
        d.object_grants_sql(&rows_grant, &u, &found),
        [
            r#"GRANT SELECT, INSERT, UPDATE, DELETE ON TABLE "public"."t" TO "u""#,
            r#"GRANT USAGE, SELECT, UPDATE ON SEQUENCE "public"."t_id_seq" TO "u""#,
            r#"GRANT EXECUTE ON ROUTINE f(integer) TO "u""#,
        ]
    );
    assert!(d.object_grants_sql(&rows_grant, &u, &[]).is_empty());
    // The login owns what it migrates.
    assert!(d.grantable_sql(&migrate, &[]).is_none());
    let revoke = d.revoke_sql(&caps, &GrantTarget::Own(scope), &u).unwrap();
    assert_eq!(
        revoke.last().map(|s| (s.at.clone(), s.sql.as_str())),
        Some((At::Server, r#"REVOKE ALL ON DATABASE "acme" FROM "u""#))
    );
    assert!(revoke[..revoke.len() - 1].iter().all(|s| s.at == inside));
}

/// Schema mode runs on the admin's own connection; a sibling of a database
/// tenant lives in its database. Shared siblings are read-only.
#[test]
fn postgres_schema_and_sibling_grants() {
    let d = Postgres;
    let caps = pg_caps();
    let u = login("u").account();
    let own = Grant::new(
        GrantTarget::Own(LoginScope::schema("app", "acme").unwrap()),
        Rights::Rows,
    );
    let stmts = d.grant_sql(&caps, &own, &u).unwrap();
    assert!(stmts.iter().all(|s| s.at == At::Server));
    // USAGE last: a run stopped half way leaves the rest out of reach.
    assert_eq!(
        stmts.last().map(|s| s.sql.as_str()),
        Some(r#"GRANT USAGE ON SCHEMA "acme" TO "u""#)
    );
    assert_eq!(
        stmts.iter().filter(|s| s.sql.contains("ON SCHEMA")).count(),
        1
    );
    let inside = At::Database(DbIdent::new("acme", DialectKind::Postgres).unwrap());
    let read = Grant::new(sibling("geo", inside.clone()), Rights::Read);
    assert_eq!(
        texts(&d.grant_sql(&caps, &read, &u).unwrap()),
        [(inside.clone(), r#"GRANT USAGE ON SCHEMA "geo" TO "u""#)]
    );
    assert!(
        d.defaults_sql(&read, &u).is_empty(),
        "read-only gets nothing later"
    );
    let found = [("table".to_owned(), r#""geo"."t""#.to_owned(), String::new())];
    assert_eq!(
        d.object_grants_sql(&read, &u, &found),
        [r#"GRANT SELECT ON TABLE "geo"."t" TO "u""#]
    );
    let migrate = Grant::new(sibling("acme_dw", At::Server), Rights::Migrate);
    let stmts = d.grant_sql(&caps, &migrate, &u).unwrap();
    assert_eq!(
        stmts.last().map(|s| s.sql.as_str()),
        Some(r#"GRANT USAGE, CREATE ON SCHEMA "acme_dw" TO "u""#)
    );
    assert!(
        !stmts.iter().any(|s| s.sql.contains("FUNCTIONS")),
        "a sibling holds no code"
    );
    let q = d
        .grants_on_sql(&caps, &sibling("geo", inside.clone()))
        .unwrap();
    assert_eq!(q.at, inside);
    pg_binds_match(&q.stmt);
}

#[test]
fn catalog_reads_bind_every_placeholder() {
    let u = login("rgo_t_x");
    let others = [login("a"), login("b")];
    let db = DbIdent::new("acme", DialectKind::Mysql).unwrap();
    for caps in [
        ServerCaps::mysql_for_tests("8.4.2", false),
        ServerCaps::mysql_for_tests("8.4.2", true),
        ServerCaps::mysql_for_tests("11.4.2-MariaDB", false),
    ] {
        let d = MySql;
        binds_match(&d.held_grants_sql(&caps, &u));
        binds_match(&d.effective_reach_sql(&caps, &u));
    }
    let d = MySql;
    for logins in [&others[..], &[]] {
        let q = d.foreign_definers_sql(&db, logins);
        assert_eq!(q.at, At::Server);
        binds_match(&q.stmt);
    }
    binds_match(&d.definers_of_sql(&u));
    assert!(d.foreign_owners_sql(&others).is_none() && d.drop_owned_sql(&u).is_none());
    assert!(MySql
        .effective_reach_sql(&ServerCaps::mysql_for_tests("8.4.2", true), &u)
        .sql
        .contains("s.SCHEMA_NAME = p.TABLE_SCHEMA"));
    assert!(MySql
        .effective_reach_sql(&ServerCaps::mysql_for_tests("8.4.2", false), &u)
        .sql
        .contains("s.SCHEMA_NAME LIKE p.TABLE_SCHEMA"));

    let (d, caps) = (Postgres, pg_caps());
    pg_binds_match(&d.held_grants_sql(&caps, &u));
    pg_binds_match(&d.held_grantors_sql(&u).unwrap());
    pg_binds_match(&d.effective_reach_sql(&caps, &u));
    pg_binds_match(&d.definers_of_sql(&u));
    let pg_db = DbIdent::new("acme", DialectKind::Postgres).unwrap();
    for logins in [&others[..], &[]] {
        let q = d.foreign_definers_sql(&pg_db, logins);
        assert_eq!(q.at, At::Database(pg_db.clone()));
        pg_binds_match(&q.stmt);
        pg_binds_match(&d.foreign_owners_sql(logins).unwrap());
    }
    assert_eq!(d.drop_owned_sql(&u).unwrap(), r#"DROP OWNED BY "rgo_t_x""#);
}

/// The ledger lock-down: Postgres names every table in one statement,
/// MySQL one per table.
#[test]
fn table_rights_goldens() {
    let to = ServerAccount {
        user: "t".into(),
        host: None,
    };
    let tables = ["\"a\"".to_owned(), "\"b\"".to_owned()];
    assert_eq!(
        Postgres.table_revoke_sql(&[], &tables, &to),
        [r#"REVOKE ALL ON TABLE "a", "b" FROM "t""#]
    );
    assert_eq!(
        Postgres.table_grant_sql(&["SELECT"], &tables[..1], &to),
        [r#"GRANT SELECT ON TABLE "a" TO "t""#]
    );
    assert!(Postgres.table_grant_sql(&["SELECT"], &[], &to).is_empty());
    let my = ["`a`".to_owned(), "`b`".to_owned()];
    assert_eq!(
        MySql.table_revoke_sql(&["INSERT", "DELETE"], &my, &to),
        [
            "REVOKE INSERT, DELETE ON `a` FROM `t`@`%`",
            "REVOKE INSERT, DELETE ON `b` FROM `t`@`%`"
        ]
    );
    assert_eq!(
        MySql.table_grant_sql(&["SELECT"], &my[1..], &to),
        ["GRANT SELECT ON `b` TO `t`@`%`"]
    );
    assert_eq!(
        parse_grantee("'u'@'10.0.%'"),
        Some(ServerAccount {
            user: "u".into(),
            host: Some("10.0.%".into())
        })
    );
    assert_eq!(parse_grantee("u@h"), None);
}

/// A grant reads only a strict name; a purge drops any brought one.
#[test]
fn a_grant_name_is_stricter_than_a_dropped_one() {
    for bad in ["a%b", "a'b", "a`b", r"a\b", "a\0b", "", "mysql"] {
        assert!(DbIdent::new(bad, DialectKind::Mysql).is_err(), "{bad:?}");
    }
    assert!(DbIdent::new("sys", DialectKind::Postgres).is_ok());
    assert!(DbIdent::new("acme_dw", DialectKind::Mysql).is_ok());
    for odd in ["a%b", "a'b", "a`b"] {
        assert!(
            BroughtDatabase::new(odd, DialectKind::Mysql).is_ok(),
            "{odd:?}"
        );
    }
    assert!(BroughtDatabase::new("postgres", DialectKind::Postgres).is_err());
}

fn held(kind: &str, object: &str, privilege: &str) -> Held {
    Held::new(kind, object, privilege)
}

/// The first rule covering a row decides; `None` when none covers it.
fn verdict(p: &Planned, h: &Held) -> Option<bool> {
    p.allowed
        .iter()
        .find(|a| a.covers(h))
        .map(|a| a.allows(&h.privilege))
}

/// `check` compares rows to these rules; MySQL's `db.*` row holds the
/// pattern, finer rows the plain name.
#[test]
fn planned_rules_follow_the_grant_rows() {
    let db = |k| DbIdent::new("acme_dw", k).unwrap();
    let own_db = |k| {
        GrantTarget::Own(LoginScope::database(
            ServerHost::new("h", 1).unwrap(),
            db(k),
        ))
    };
    let off = ServerCaps::mysql_for_tests("8.4.2", false);
    let on = ServerCaps::mysql_for_tests("8.4.2", true);
    let own = MySql.planned(
        &off,
        &Grant::new(own_db(DialectKind::Mysql), Rights::Migrate),
    );
    assert_eq!(
        verdict(&own, &held("database", r"acme\_dw", "INSERT")),
        Some(true)
    );
    assert_eq!(verdict(&own, &held("database", "acme_dw", "INSERT")), None);
    assert_eq!(
        verdict(&own, &held("table", "acme_dw.t", "DROP")),
        Some(true)
    );
    assert_eq!(own.reach, ["acme_dw"]);
    let sib = MySql.planned(
        &on,
        &Grant::new(sibling("acme_dw", At::Server), Rights::Read),
    );
    assert_eq!(
        verdict(&sib, &held("database", "acme_dw", "SELECT")),
        Some(true)
    );
    assert_eq!(
        verdict(&sib, &held("database", "acme_dw", "INSERT")),
        Some(false)
    );
    assert_eq!(verdict(&sib, &held("table", "acme_dw.t", "SELECT")), None);
    // A migrator runs: rows per table, no database grant at all.
    let rows = MySql.planned(&off, &Grant::new(own_db(DialectKind::Mysql), Rights::Rows));
    assert_eq!(
        verdict(&rows, &held("database", r"acme\_dw", "SELECT")),
        None
    );
    assert_eq!(
        verdict(&rows, &held("table", "acme_dw.t", "INSERT")),
        Some(true)
    );
    assert_eq!(
        verdict(&rows, &held("table", "acme_dw.t", "DROP")),
        Some(false)
    );
    assert!(MySql
        .grant_sql(
            &off,
            &Grant::new(own_db(DialectKind::Mysql), Rights::Rows),
            &ServerAccount {
                user: "u".into(),
                host: Some("%".into())
            }
        )
        .unwrap()
        .is_empty());
    assert_eq!(
        MySql.planned(
            &off,
            &Grant::new(
                GrantTarget::Own(LoginScope::schema("app", "x").unwrap()),
                Rights::Rows
            )
        ),
        Planned::default()
    );

    let caps = pg_caps();
    let pg_db = Postgres.planned(
        &caps,
        &Grant::new(own_db(DialectKind::Postgres), Rights::Rows),
    );
    assert_eq!(
        verdict(&pg_db, &held("database", "acme_dw", "CONNECT")),
        Some(true)
    );
    assert_eq!(
        verdict(&pg_db, &held("database", "acme_dw", "CREATE")),
        Some(false)
    );
    assert_eq!(
        verdict(&pg_db, &held("schema", "public", "USAGE")),
        Some(true)
    );
    assert_eq!(
        verdict(&pg_db, &held("table", "public.t", "TRUNCATE")),
        Some(false)
    );
    assert_eq!(
        verdict(&pg_db, &held("sequence", "public.s", "USAGE")),
        Some(true)
    );
    assert_eq!(pg_db.home, At::Database(db(DialectKind::Postgres)));
    let schema = Postgres.planned(
        &caps,
        &Grant::new(
            GrantTarget::Own(LoginScope::schema("app", "acme").unwrap()),
            Rights::Rows,
        ),
    );
    assert_eq!(
        verdict(&schema, &held("schema", "acme", "USAGE")),
        Some(true)
    );
    assert_eq!(
        verdict(&schema, &held("schema", "acme", "CREATE")),
        Some(false)
    );
    // A database row of the same name is not the schema.
    assert_eq!(verdict(&schema, &held("database", "acme", "CONNECT")), None);
    assert_eq!(
        verdict(&schema, &held("routine", "acme.f(integer)", "EXECUTE")),
        Some(true)
    );
    assert_eq!(schema.reach, ["app"]);
    let read = Postgres.planned(&caps, &Grant::new(sibling("geo", At::Server), Rights::Read));
    assert_eq!(
        verdict(&read, &held("table", "geo.t", "SELECT")),
        Some(true)
    );
    for p in ["INSERT", "TRUNCATE", "UPDATE"] {
        assert_eq!(
            verdict(&read, &held("table", "geo.t", p)),
            Some(false),
            "{p}"
        );
    }
    assert_eq!(
        verdict(&read, &held("schema", "geo", "CREATE")),
        Some(false)
    );
    assert_eq!(
        verdict(&read, &held("default", "geo:r:mig", "SELECT")),
        None
    );
}

/// One revoke per held row, quoted from the row's parts.
#[test]
fn a_held_row_has_one_revoke() {
    let caps = pg_caps();
    let u = ServerAccount {
        user: "u".into(),
        host: None,
    };
    let pg = |kind, object, privilege| {
        Postgres.revoke_held_sql(&caps, &held(kind, object, privilege), Grantee::Account(&u))
    };
    assert_eq!(
        pg("database", "acme", "TEMPORARY"),
        [r#"REVOKE TEMPORARY ON DATABASE "acme" FROM "u""#]
    );
    assert_eq!(
        pg("type", "acme.mood", "USAGE"),
        [r#"REVOKE USAGE ON TYPE "acme"."mood" FROM "u""#]
    );
    assert_eq!(
        pg("sequence", "acme.s", "USAGE"),
        [r#"REVOKE USAGE ON SEQUENCE "acme"."s" FROM "u""#]
    );
    assert_eq!(
        pg("routine", "acme.f(a integer)", "EXECUTE"),
        [r#"REVOKE EXECUTE ON ROUTINE "acme"."f"(a integer) FROM "u""#]
    );
    assert_eq!(
        pg("default", "acme:r:mig", "INSERT"),
        [
            r#"ALTER DEFAULT PRIVILEGES FOR ROLE "mig" IN SCHEMA "acme" REVOKE INSERT ON TABLES FROM "u""#
        ]
    );
    assert_eq!(
        pg("attribute", "createrole", ""),
        [r#"ALTER ROLE "u" NOCREATEROLE"#]
    );
    assert_eq!(
        pg("member", "pg_read_all_data", ""),
        [r#"REVOKE "pg_read_all_data" FROM "u""#]
    );
    assert!(
        pg("table", "acme.t", "SELECT; DROP").is_empty(),
        "not a catalog word"
    );
    assert_eq!(
        Postgres.revoke_held_sql(&caps, &held("schema", "public", "CREATE"), Grantee::Public),
        [r#"REVOKE CREATE ON SCHEMA "public" FROM PUBLIC"#]
    );
    let off = ServerCaps::mysql_for_tests("8.4.2", false);
    let m = ServerAccount {
        user: "u".into(),
        host: Some("%".into()),
    };
    let my = |kind, object, privilege| {
        MySql.revoke_held_sql(&off, &held(kind, object, privilege), Grantee::Account(&m))
    };
    assert_eq!(
        my("database", r"acme\_dw", "INSERT"),
        [r"REVOKE INSERT ON `acme\_dw`.* FROM `u`@`%`"]
    );
    assert_eq!(
        my("column", "acme.t.c", "SELECT"),
        ["REVOKE SELECT (`c`) ON `acme`.`t` FROM `u`@`%`"]
    );
    assert_eq!(
        my("procedure", "acme.p", "Execute,Grant"),
        ["REVOKE EXECUTE, GRANT OPTION ON PROCEDURE `acme`.`p` FROM `u`@`%`"]
    );
    assert_eq!(my("role", "r@%", ""), ["REVOKE `r`@`%` FROM `u`@`%`"]);
    assert!(MySql
        .revoke_held_sql(&off, &held("database", "acme", "SELECT"), Grantee::Public)
        .is_empty());
    assert_eq!(MySql.account_of("'u'@'%'"), Some(m));
    assert_eq!(Postgres.account_of("PUBLIC"), None);
}

/// Only objects the grantor holds with grant option, never a ledger, and
/// routines in the own schema only; binds match the text.
#[test]
fn postgres_grantable_reads_what_the_grantor_may_grant() {
    let d = Postgres;
    let own = Grant::new(
        GrantTarget::Own(LoginScope::schema("app", "acme").unwrap()),
        Rights::Rows,
    );
    let except = ["ledger".to_owned(), "x".to_owned()];
    let q = d.grantable_sql(&own, &except).unwrap();
    assert_eq!(q.at, At::Server);
    assert!(
        q.stmt.sql.contains(
            "has_table_privilege(c.oid, 'SELECT WITH GRANT OPTION, INSERT WITH GRANT OPTION"
        ),
        "{}",
        q.stmt.sql
    );
    assert!(q.stmt.sql.contains("NOT IN ($2, $3)"), "{}", q.stmt.sql);
    assert!(q.stmt.sql.contains("'routine'"), "{}", q.stmt.sql);
    assert_eq!(q.stmt.params().len(), 3);
    pg_binds_match(&q.stmt);
    let read = Grant::new(sibling("geo", At::Server), Rights::Read);
    let q = d.grantable_sql(&read, &[]).unwrap();
    assert!(!q.stmt.sql.contains("'routine'"), "{}", q.stmt.sql);
    assert!(
        q.stmt
            .sql
            .contains("c.relkind IN ('r', 'p', 'v', 'm', 'f')"),
        "no sequences: {}",
        q.stmt.sql
    );
    assert!(!q.stmt.sql.contains("INSERT WITH"), "{}", q.stmt.sql);
    assert!(
        q.stmt
            .sql
            .contains("has_table_privilege(c.oid, 'SELECT WITH GRANT OPTION')"),
        "{}",
        q.stmt.sql
    );
    pg_binds_match(&q.stmt);
    let ext = Grant::new(
        GrantTarget::ExtensionSchema("extensions".into()),
        Rights::Read,
    );
    assert!(d.grantable_sql(&ext, &[]).is_none());
}

/// An extension schema gets USAGE alone, never its tables; MySQL has none.
#[test]
fn an_extension_schema_gets_usage_only() {
    let u = login("u").account();
    let ext = Grant::new(GrantTarget::ExtensionSchema("public".into()), Rights::Read);
    let d = Postgres;
    assert_eq!(
        texts(&d.grant_sql(&pg_caps(), &ext, &u).unwrap()),
        [(At::Server, r#"GRANT USAGE ON SCHEMA "public" TO "u""#)]
    );
    assert!(d.defaults_sql(&ext, &u).is_empty());
    let planned = d.planned(&pg_caps(), &ext);
    assert_eq!(planned.allowed.len(), 1);
    let rule = &planned.allowed[0];
    assert!(rule.covers(&Held::new("schema", "public", "USAGE")) && rule.allows("USAGE"));
    assert!(!rule.covers(&Held::new("table", "public.rustango_orgs", "SELECT")));
    assert!(!rule.required, "PUBLIC often holds it");
    let caps = ServerCaps::mysql_for_tests("8.4.2", false);
    assert_eq!(MySql.grant_sql(&caps, &ext, &u), Err(NoSchemaScope));
    assert!(MySql.grantable_sql(&ext, &[]).is_none());
}

/// Schema mode reads its state in one query; MySQL has no schema tenants.
#[test]
fn schema_readiness_is_postgres_only() {
    let q = Postgres
        .schema_readiness_sql(&login("rgo_t_x"), "acme")
        .unwrap();
    pg_binds_match(&q);
    for word in ["'ensure'", "'cover'", "'ready'", "current_user"] {
        assert!(q.sql.contains(word), "{word}: {}", q.sql);
    }
    assert_eq!(
        MySql.schema_readiness_sql(&login("rgo_t_x"), "acme").err(),
        Some(NoSchemaScope)
    );
}

/// The `DEFINER` clause goes from the header of every kind; a body that
/// names a definer, or a quoted name holding the word, stays.
#[test]
fn the_definer_clause_is_cut_from_the_header_only() {
    use super::super::mysql_logins::strip_definer;
    let cases = [
        (
            "CREATE ALGORITHM=UNDEFINED DEFINER=`root`@`localhost` SQL SECURITY DEFINER VIEW `v` AS select 1",
            "CREATE ALGORITHM=UNDEFINED SQL SECURITY DEFINER VIEW `v` AS select 1",
        ),
        (
            "CREATE DEFINER=`a``b`@`%` PROCEDURE `p`()\nSELECT 'DEFINER=`x`@`y`'",
            "CREATE PROCEDURE `p`()\nSELECT 'DEFINER=`x`@`y`'",
        ),
        (
            "CREATE DEFINER = 'u'@'h' FUNCTION `f`() RETURNS int DETERMINISTIC RETURN 1",
            "CREATE FUNCTION `f`() RETURNS int DETERMINISTIC RETURN 1",
        ),
        (
            "CREATE DEFINER=CURRENT_USER() TRIGGER `tr` BEFORE INSERT ON `t` FOR EACH ROW SET @a = 1",
            "CREATE TRIGGER `tr` BEFORE INSERT ON `t` FOR EACH ROW SET @a = 1",
        ),
        (
            "CREATE DEFINER=root@localhost EVENT `e` ON SCHEDULE EVERY 1 DAY DO DELETE FROM t",
            "CREATE EVENT `e` ON SCHEDULE EVERY 1 DAY DO DELETE FROM t",
        ),
        // No clause: as it is.
        ("CREATE VIEW `definer` AS select 1", "CREATE VIEW `definer` AS select 1"),
    ];
    for (input, want) in cases {
        assert_eq!(strip_definer(input).as_deref(), Some(want), "{input}");
    }
    assert_eq!(strip_definer("SELECT 1"), None);
}

/// Each kind's recipe: a view in place, routines and events dropped then
/// made, a trigger swapped under a table lock; the session mode follows.
#[test]
fn definer_rebuild_recipes() {
    let d = MySql;
    let wide = |cols: [&str; 6]| cols.map(|s| (!s.is_empty()).then(|| s.to_owned()));
    let row = |a: &str, b: &str, c: &str, e: &str| wide([a, b, c, e, "", ""]);
    let view = d
        .rebuild_definer_sql(
            Defined::View,
            "v",
            &row(
                "v",
                "CREATE DEFINER=`r`@`%` VIEW `v` AS select 1",
                "utf8mb4",
                "",
            ),
        )
        .unwrap();
    assert_eq!(view.stmts, ["CREATE OR REPLACE VIEW `v` AS select 1"]);
    assert!(view.original.contains("DEFINER"));
    assert_eq!(view.restore, [view.original.clone()]);
    let p = d
        .rebuild_definer_sql(
            Defined::Procedure,
            "p",
            &row(
                "p",
                "STRICT_TRANS_TABLES",
                "CREATE DEFINER=`r`@`%` PROCEDURE `p`() SELECT 1",
                "",
            ),
        )
        .unwrap();
    assert_eq!(
        p.stmts,
        [
            "SET SESSION sql_mode = 'STRICT_TRANS_TABLES'",
            "DROP PROCEDURE IF EXISTS `p`",
            "CREATE PROCEDURE `p`() SELECT 1",
            "SET SESSION sql_mode = DEFAULT, time_zone = DEFAULT",
        ]
    );
    // Put back as it was, definer and mode included.
    assert_eq!(
        p.restore,
        [
            "SET SESSION sql_mode = 'STRICT_TRANS_TABLES'",
            "CREATE DEFINER=`r`@`%` PROCEDURE `p`() SELECT 1",
            "SET SESSION sql_mode = DEFAULT, time_zone = DEFAULT",
        ]
    );
    assert_eq!(
        p.cleanup,
        ["SET SESSION sql_mode = DEFAULT, time_zone = DEFAULT"]
    );
    let e = d
        .rebuild_definer_sql(
            Defined::Event,
            "e",
            &row(
                "e",
                "",
                "SYSTEM",
                "CREATE DEFINER=`r`@`%` EVENT `e` ON SCHEDULE EVERY 1 DAY DO SELECT 1",
            ),
        )
        .unwrap();
    assert_eq!(e.stmts[0], "SET SESSION time_zone = 'SYSTEM'");
    assert_eq!(e.stmts[1], "DROP EVENT IF EXISTS `e`");
    let tr = d
        .rebuild_definer_sql(
            Defined::Trigger,
            "tr",
            &row("t", "", "BEFORE INSERT", "SET NEW.id = 1"),
        )
        .unwrap();
    assert_eq!(
        tr.stmts,
        [
            "LOCK TABLES `t` WRITE",
            "DROP TRIGGER IF EXISTS `tr`",
            "CREATE TRIGGER `tr` BEFORE INSERT ON `t` FOR EACH ROW SET NEW.id = 1",
            "UNLOCK TABLES",
        ]
    );
    assert_eq!(tr.cleanup, ["UNLOCK TABLES"]);
    // A trigger keeps its place among the table's others, and its definer
    // when put back.
    let second = d
        .rebuild_definer_sql(
            Defined::Trigger,
            "tr2",
            &wide(["t", "", "BEFORE INSERT", "SET NEW.id = 2", "old@%", "Ftr"]),
        )
        .unwrap();
    assert_eq!(
        second.stmts[2],
        "CREATE TRIGGER `tr2` BEFORE INSERT ON `t` FOR EACH ROW FOLLOWS `tr` SET NEW.id = 2"
    );
    assert_eq!(
        second.restore,
        ["CREATE DEFINER = 'old'@'%' TRIGGER `tr2` BEFORE INSERT ON `t` FOR EACH ROW FOLLOWS `tr` SET NEW.id = 2"]
    );
    let first = d
        .rebuild_definer_sql(
            Defined::Trigger,
            "tr",
            &wide(["t", "", "BEFORE INSERT", "SET NEW.id = 1", "", "Ptr2"]),
        )
        .unwrap();
    assert!(
        first.stmts[2].contains("FOR EACH ROW PRECEDES `tr2` SET"),
        "{:?}",
        first.stmts
    );
    assert!(d
        .rebuild_definer_sql(Defined::View, "v", &row("v", "garbage", "", ""))
        .is_none());
    // Postgres moves owners instead.
    let db = DbIdent::new("acme", DialectKind::Postgres).unwrap();
    assert!(Postgres
        .definer_source_sql(&db, Defined::Routine, "f")
        .is_none());
    let my_db = DbIdent::new("acme", DialectKind::Mysql).unwrap();
    for kind in [
        Defined::View,
        Defined::Procedure,
        Defined::Function,
        Defined::Event,
    ] {
        let q = d.definer_source_sql(&my_db, kind, "x").unwrap();
        let sql = &q.stmt.sql;
        assert!(
            sql.starts_with("SHOW CREATE") && sql.ends_with("`acme`.`x`"),
            "{sql}"
        );
        assert_eq!(q.columns, if kind == Defined::View { 4 } else { 6 });
    }
    let tr = d.definer_source_sql(&my_db, Defined::Trigger, "x").unwrap();
    assert!(
        tr.stmt.sql.contains("information_schema.TRIGGERS") && tr.stmt.sql.contains("ACTION_ORDER")
    );
    assert_eq!(tr.columns, 6);
    for k in [
        Defined::View,
        Defined::Procedure,
        Defined::Function,
        Defined::Trigger,
        Defined::Event,
        Defined::Routine,
    ] {
        assert_eq!(Defined::parse(k.as_str()), Some(k));
    }
    assert!(Defined::Trigger.needs_trusted_creator() && Defined::Function.needs_trusted_creator());
    assert!(!Defined::View.needs_trusted_creator());
}

/// PG 16 grants INHERIT and SET apart; older servers inherit by default.
/// Owners move with `ALTER <kind>`; MySQL has neither.
#[test]
fn acting_for_a_role_and_owner_changes() {
    let old = login("app");
    let pg = |v: &str| ServerCaps {
        version: v.to_owned(),
        ..pg_caps()
    };
    let act = Postgres.act_for_sql(&pg("16.4"), &old, true).unwrap();
    assert_eq!(
        act.grant,
        r#"GRANT "app" TO CURRENT_USER WITH INHERIT TRUE, SET TRUE"#
    );
    assert_eq!(act.revoke, r#"REVOKE "app" FROM CURRENT_USER"#);
    assert!(act.held.sql.contains("'SET'"));
    let set = Postgres.act_for_sql(&pg("17.0"), &old, false).unwrap();
    assert!(set.grant.ends_with("WITH INHERIT FALSE, SET TRUE"));
    let old_pg = Postgres.act_for_sql(&pg("15.8"), &old, true).unwrap();
    assert_eq!(old_pg.grant, r#"GRANT "app" TO CURRENT_USER"#);
    assert!(!old_pg.held.sql.contains("'SET'"));
    pg_binds_match(&act.held);
    let to = login("rgo_t_x");
    assert_eq!(
        Postgres
            .reown_sql("materialized view", "public.mv", Some(&to))
            .unwrap(),
        r#"ALTER MATERIALIZED VIEW public.mv OWNER TO "rgo_t_x""#
    );
    assert!(Postgres.reown_sql("index", "public.i", Some(&to)).is_none());
    let db = DbIdent::new("acme", DialectKind::Postgres).unwrap();
    assert_eq!(
        Postgres.reown_database_sql(&db).unwrap(),
        r#"ALTER DATABASE "acme" OWNER TO CURRENT_USER"#
    );
    let caps = ServerCaps::mysql_for_tests("8.4.2", false);
    assert!(MySql.act_for_sql(&caps, &old, true).is_none());
    assert!(MySql.reown_sql("table", "t", Some(&to)).is_none());
    assert_eq!(
        MySql.probe_table_sql("p"),
        [
            "CREATE TABLE `p` (id INT)".to_owned(),
            "DROP TABLE `p`".to_owned()
        ]
    );
}
