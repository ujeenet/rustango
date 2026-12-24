//! A database that fails every UPDATE of one table, for as long as a test needs.

use rustango::sql::{DialectKind, Pool};

/// Refuse every UPDATE of `table`, or allow them again. `ddl` must be
/// allowed to change `table`.
pub async fn refuse_updates(ddl: &Pool, table: &str, on: bool) {
    let name = format!("refuse_{table}");
    let sql: Vec<String> = match (ddl.dialect().kind(), on) {
        (DialectKind::Postgres, true) => vec![
            format!(
                "CREATE OR REPLACE FUNCTION {name}() RETURNS trigger LANGUAGE plpgsql AS \
                 $$ BEGIN RAISE EXCEPTION 'injected failure'; END $$"
            ),
            format!(
                "CREATE TRIGGER {name} BEFORE UPDATE ON {table} \
                 FOR EACH ROW EXECUTE FUNCTION {name}()"
            ),
        ],
        (DialectKind::Postgres, false) => vec![format!("DROP TRIGGER {name} ON {table}")],
        (DialectKind::Mysql, true) => vec![format!(
            "CREATE TRIGGER {name} BEFORE UPDATE ON {table} \
             FOR EACH ROW SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'injected failure'"
        )],
        (DialectKind::Sqlite, true) => vec![format!(
            "CREATE TRIGGER {name} BEFORE UPDATE ON {table} \
             BEGIN SELECT RAISE(ABORT, 'injected failure'); END"
        )],
        (_, false) => vec![format!("DROP TRIGGER {name}")],
        (other, _) => unreachable!("unhandled backend {other:?}"),
    };
    for s in sql {
        // As text: MySQL cannot prepare `CREATE TRIGGER`.
        let q = rustango::testkit::sql::raw_sql(&s);
        match ddl {
            #[cfg(feature = "postgres")]
            Pool::Postgres(p) => drop(q.execute(p).await.expect(&s)),
            #[cfg(feature = "mysql")]
            Pool::Mysql(p) => drop(q.execute(p).await.expect(&s)),
            #[cfg(feature = "sqlite")]
            Pool::Sqlite(p) => drop(q.execute(p).await.expect(&s)),
            #[allow(unreachable_patterns)]
            _ => unreachable!("unhandled variant"),
        }
    }
}
