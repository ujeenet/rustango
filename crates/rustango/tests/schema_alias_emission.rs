//! `[tenancy.schema_aliases]`: a logical `schema = "…"` renders as each
//! tenant's physical database (Postgres: schema) in every statement that
//! names the table. SQL text only, for two tenants on every dialect;
//! `schema_alias_mysql_live` runs the real thing.

use rustango::core::{
    Assignment, BulkInsertQuery, BulkUpdateQuery, Column as _, DeleteQuery, InsertQuery,
    Model as _, SqlValue, UpdateQuery, WhereExpr,
};
use rustango::sql::{compile_with_names, Auto, CurrentTask, Dialect, ForeignKey, SchemaNames};
use rustango::Model;

/// Held by every test that reads or installs the process-wide rule.
static RULE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A managed table in the tenant's `warehouse` sibling.
#[derive(Model, Debug, Clone)]
#[rustango(table = "sae_facts", schema = "warehouse")]
pub struct Fact {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 50)]
    pub label: String,
    pub amount: i64,
}

/// In the tenant's own database, pointing at a `Fact`.
#[derive(Model, Debug, Clone)]
#[rustango(table = "sae_notes")]
pub struct Note {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 50)]
    pub body: String,
    pub fact: ForeignKey<Fact>,
}

fn tenant(n: u8) -> SchemaNames {
    SchemaNames::mapped(
        format!("app_00000000000{n}_web"),
        [("warehouse", format!("app_00000000000{n}_dw"))],
    )
    .unwrap()
}

/// A dialect and how it quotes `db`.`table`.
type Quoted = (&'static dyn Dialect, fn(&str, &str) -> String);

/// Every dialect this build has, with how it quotes `db`.`table`.
fn dialects() -> Vec<Quoted> {
    let mut out: Vec<Quoted> = Vec::new();
    #[cfg(feature = "mysql")]
    out.push((&rustango::sql::MySql, |s, t| format!("`{s}`.`{t}`")));
    #[cfg(feature = "postgres")]
    out.push((&rustango::sql::Postgres, |s, t| format!("\"{s}\".\"{t}\"")));
    #[cfg(feature = "sqlite")]
    out.push((&rustango::sql::Sqlite, |s, t| format!("\"{s}\".\"{t}\"")));
    out
}

/// `f`'s SQL for tenants 1 and 2, checked to name only their own sibling.
fn per_tenant(f: impl Fn(&'static dyn Dialect) -> String) {
    for (d, q) in dialects() {
        let one = compile_with_names(tenant(1), || f(d));
        let two = compile_with_names(tenant(2), || f(d));
        assert!(
            one.contains(&q("app_000000000001_dw", "sae_facts")),
            "{one}"
        );
        assert!(
            two.contains(&q("app_000000000002_dw", "sae_facts")),
            "{two}"
        );
        assert!(!one.contains("000000000002"), "{one}");
        assert!(!two.contains("000000000001"), "{two}");
        assert!(!one.contains("warehouse"), "the logical name leaked: {one}");
        assert_ne!(one, two);
    }
}

#[test]
fn select_names_each_tenants_sibling() {
    per_tenant(|d| {
        let q = Fact::objects()
            .where_(Fact::amount.gt(3))
            .compile()
            .unwrap();
        d.compile_select(&q).unwrap().sql
    });
}

#[test]
fn join_qualifies_only_the_aliased_side() {
    per_tenant(|d| {
        let q = Note::objects().select_related("fact").compile().unwrap();
        let sql = d.compile_select(&q).unwrap().sql;
        assert!(
            sql.contains(&format!("FROM {}", d.quote_ident("sae_notes"))),
            "{sql}"
        );
        sql
    });
}

#[test]
fn insert_names_each_tenants_sibling() {
    per_tenant(|d| {
        let q = InsertQuery::new(
            Fact::SCHEMA,
            vec!["label", "amount"],
            vec![SqlValue::from("a"), SqlValue::from(1_i64)],
        );
        d.compile_insert(&q).unwrap().sql
    });
}

#[test]
fn bulk_insert_names_each_tenants_sibling() {
    per_tenant(|d| {
        let q = BulkInsertQuery::new(
            Fact::SCHEMA,
            vec!["label", "amount"],
            vec![
                vec![SqlValue::from("a"), SqlValue::from(1_i64)],
                vec![SqlValue::from("b"), SqlValue::from(2_i64)],
            ],
        );
        d.compile_bulk_insert(&q).unwrap().sql
    });
}

#[test]
fn update_names_each_tenants_sibling() {
    per_tenant(|d| {
        let q = UpdateQuery::new(
            Fact::SCHEMA,
            vec![Assignment::new("amount", SqlValue::from(9_i64))],
            WhereExpr::And(Vec::new()),
        );
        d.compile_update(&q).unwrap().sql
    });
}

#[test]
fn bulk_update_names_each_tenants_sibling() {
    per_tenant(|d| {
        let q = BulkUpdateQuery::new(
            Fact::SCHEMA,
            vec!["amount"],
            vec![
                vec![SqlValue::from(1_i64), SqlValue::from(5_i64)],
                vec![SqlValue::from(2_i64), SqlValue::from(6_i64)],
            ],
        );
        d.compile_bulk_update(&q).unwrap().sql
    });
}

#[test]
fn delete_names_each_tenants_sibling() {
    per_tenant(|d| {
        let q = DeleteQuery::new(Fact::SCHEMA, WhereExpr::And(Vec::new()));
        d.compile_delete(&q).unwrap().sql
    });
}

#[test]
fn a_logical_name_the_names_lack_is_an_error_not_a_guess() {
    let names = SchemaNames::mapped("app_000000000001_web", [("other", "x_other")]).unwrap();
    for (d, _) in dialects() {
        let q = Fact::objects().compile().unwrap();
        let err = compile_with_names(names.clone(), || d.compile_select(&q)).unwrap_err();
        assert!(err.to_string().contains("warehouse"), "{err}");
    }
}

/// No rule installed: the logical name is the physical one, as before.
#[test]
fn with_no_rule_the_logical_name_is_used() {
    let _rule = RULE_LOCK.blocking_lock();
    assert_eq!(
        rustango::sql::tenant_schema("warehouse", &CurrentTask).unwrap(),
        "warehouse"
    );
    for (d, q) in dialects() {
        let compiled = Fact::objects().compile().unwrap();
        let sql = d.compile_select(&compiled).unwrap().sql;
        assert!(sql.contains(&q("warehouse", "sae_facts")), "{sql}");
        let plain = Note::objects().compile().unwrap();
        let sql = d.compile_select(&plain).unwrap().sql;
        assert!(!sql.contains("warehouse"), "{sql}");
    }
}

#[test]
fn the_raw_helper_reads_the_same_names() {
    let names = tenant(1);
    assert_eq!(
        rustango::sql::tenant_schema("warehouse", &names).unwrap(),
        "app_000000000001_dw"
    );
    assert!(rustango::sql::tenant_schema("nope", &names).is_err());
}

#[cfg(feature = "tenancy")]
mod rules {
    use rustango::tenancy::{NoTenant, SchemaAliasRule};

    fn rule(map: &[(&str, &str)]) -> Result<SchemaAliasRule, String> {
        SchemaAliasRule::new(
            r"^(?P<prefix>app_[0-9a-f]{12})_web$",
            NoTenant::Error,
            map.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())),
        )
        .map_err(|e| e.to_string())
    }

    #[test]
    fn a_bad_pattern_is_refused() {
        let e = SchemaAliasRule::new("^(deep", NoTenant::Error, [("w", "x")]).unwrap_err();
        assert!(e.to_string().contains("pattern"), "{e}");
    }

    #[test]
    fn a_placeholder_that_is_no_capture_is_refused() {
        let e = rule(&[("warehouse", "{tenant}_dw")]).unwrap_err();
        assert!(e.contains("`{tenant}`"), "{e}");
    }

    #[test]
    fn a_rendered_name_must_be_an_identifier() {
        let e = rule(&[("warehouse", "{prefix}-dw")]).unwrap_err();
        assert!(e.contains("warehouse"), "{e}");
    }

    #[cfg(feature = "config")]
    #[test]
    fn no_tenant_takes_only_its_two_words() {
        use rustango::config::SchemaAliasSettings;
        let read = |no_tenant: &str| {
            serde_json::from_value::<SchemaAliasSettings>(serde_json::json!({
                "pattern": "^x$", "no_tenant": no_tenant
            }))
        };
        assert_eq!(read("logical").unwrap().no_tenant, NoTenant::Logical);
        assert!(read("guess").is_err());
    }

    /// An `IN` list's bind room is the same under any names, so the
    /// `find_many` / `destroy` shortcuts split keys with no
    /// tenant scope around them.
    #[tokio::test]
    async fn in_list_batches_need_no_tenant_scope() {
        let _rule = super::RULE_LOCK.lock().await;
        rustango::testkit::reset_schema_aliases();
        rustango::tenancy::install_schema_aliases(rule(&[("warehouse", "{prefix}_dw")]).unwrap())
            .unwrap();
        #[cfg(feature = "postgres")]
        let url = "postgres://u@127.0.0.1:1/x";
        #[cfg(all(not(feature = "postgres"), feature = "mysql"))]
        let url = "mysql://u@127.0.0.1:1/x";
        #[cfg(all(not(feature = "postgres"), not(feature = "mysql")))]
        let url = "sqlite::memory:";
        let pool = rustango::sql::Pool::connect_lazy(url).unwrap();
        let batches = rustango::sql::__rustango_in_batches::<super::Fact>(
            vec![rustango::core::SqlValue::from(1_i64)],
            &pool,
        );
        rustango::testkit::reset_schema_aliases();
        assert!(batches.is_ok(), "{batches:?}");
    }

    /// A model on a shared name is read-only on every dialect: each write
    /// statement is refused when it is built, a read is not.
    #[test]
    fn every_write_to_a_shared_name_is_refused() {
        use rustango::core::{
            Assignment, BulkInsertQuery, BulkUpdateQuery, DeleteQuery, InsertQuery, Model as _,
            SqlValue, UpdateQuery, WhereExpr,
        };
        use rustango::sql::{SchemaAliasError, SqlError};
        let _rule = super::RULE_LOCK.blocking_lock();
        rustango::testkit::reset_schema_aliases();
        rustango::tenancy::install_schema_aliases(rule(&[("warehouse", "sae_shared")]).unwrap())
            .unwrap();
        let fact = super::Fact::SCHEMA;
        let row = || vec![SqlValue::from("a"), SqlValue::from(1_i64)];
        let insert = InsertQuery::new(fact, vec!["label", "amount"], row());
        let bulk = BulkInsertQuery::new(fact, vec!["label", "amount"], vec![row(), row()]);
        let update = UpdateQuery::new(
            fact,
            vec![Assignment::new("amount", SqlValue::from(9_i64))],
            WhereExpr::And(Vec::new()),
        );
        let bulk_update = BulkUpdateQuery::new(
            fact,
            vec!["amount"],
            vec![vec![SqlValue::from(1_i64), SqlValue::from(5_i64)]],
        );
        let delete = DeleteQuery::new(fact, WhereExpr::And(Vec::new()));
        let names = rustango::sql::SchemaNames::mapped(
            "app_000000000001_web",
            [("warehouse", "sae_shared")],
        )
        .unwrap();
        for (d, _) in super::dialects() {
            let shared = |what: &str, r: Result<rustango::sql::CompiledStatement, SqlError>| {
                assert!(
                    matches!(
                        &r,
                        Err(SqlError::SchemaAlias(SchemaAliasError::SharedReadOnly { physical, .. }))
                            if physical == "sae_shared"
                    ),
                    "{} {what}: {r:?}",
                    d.name()
                );
            };
            let under = |f: &dyn Fn() -> Result<rustango::sql::CompiledStatement, SqlError>| {
                rustango::sql::compile_with_names(names.clone(), f)
            };
            shared("insert", under(&|| d.compile_insert(&insert)));
            shared("bulk insert", under(&|| d.compile_bulk_insert(&bulk)));
            shared("update", under(&|| d.compile_update(&update)));
            shared(
                "bulk update",
                under(&|| d.compile_bulk_update(&bulk_update)),
            );
            shared("delete", under(&|| d.compile_delete(&delete)));
            let select = super::Fact::objects().compile().unwrap();
            assert!(under(&|| d.compile_select(&select)).is_ok(), "{}", d.name());
        }
        rustango::testkit::reset_schema_aliases();
    }

    #[test]
    fn a_model_name_the_map_lacks_is_refused_at_install() {
        let _rule = super::RULE_LOCK.blocking_lock();
        // `Fact` uses `warehouse`; the map has only `other`.
        rustango::testkit::reset_schema_aliases();
        let e =
            rustango::tenancy::install_schema_aliases(rule(&[("other", "{prefix}_o")]).unwrap())
                .unwrap_err();
        assert!(e.to_string().contains("warehouse"), "{e}");
        assert_eq!(
            rustango::sql::tenant_schema("warehouse", &super::CurrentTask).unwrap(),
            "warehouse",
            "a refused rule installs nothing"
        );
        rustango::tenancy::install_schema_aliases(rule(&[("warehouse", "{prefix}_dw")]).unwrap())
            .unwrap();
        // Set once: a second rule is refused and the first one stays.
        let again = rustango::tenancy::install_schema_aliases(
            rule(&[("warehouse", "{prefix}_wh")]).unwrap(),
        )
        .unwrap_err();
        assert!(
            matches!(again, rustango::sql::SchemaAliasError::AlreadyInstalled),
            "{again:?}"
        );
        rustango::testkit::reset_schema_aliases();
    }
}
