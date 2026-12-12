//! MySQL compares CHECK names without case: two that differ only in case
//! are one name, so makemigrations refuses them.

use rustango::migrate::{make_migrations, MigrateError};
use rustango::Model;

#[derive(Model)]
#[rustango(table = "ncc_a")]
#[rustango(check(name = "ncc_positive", expr = "n >= 0"))]
#[allow(dead_code)]
pub struct CaseA {
    #[rustango(primary_key)]
    pub id: i64,
    pub n: i64,
}

#[derive(Model)]
#[rustango(table = "ncc_b")]
#[rustango(check(name = "NCC_Positive", expr = "n >= 0"))]
#[allow(dead_code)]
pub struct CaseB {
    #[rustango(primary_key)]
    pub id: i64,
    pub n: i64,
}

#[test]
fn check_names_that_differ_in_case_clash() {
    let dir = tempfile::tempdir().unwrap();
    match make_migrations(dir.path(), None) {
        Err(MigrateError::NameClash { kind, name, .. }) => {
            assert_eq!((kind, name.as_str()), ("CHECK", "ncc_positive"));
        }
        other => panic!("expected NameClash, got {other:?}"),
    }
}
