//! `[tenancy.schema_aliases]`: a logical `schema = "…"` renders as each
//! tenant's physical database (Postgres: schema) in every statement that
//! names the table. SQL text only, for two tenants on every dialect;
//! `schema_alias_mysql_live` runs the real thing.

use rustango::core::{
    Assignment, BulkInsertQuery, BulkUpdateQuery, Column as _, DeleteQuery, InsertQuery,
    Model as _, SqlValue, UpdateQuery, WhereExpr,
};
use rustango::sql::{compile_with_names, Auto, Dialect, ForeignKey, SchemaNames};
use rustango::Model;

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
        format!("deep_00000000000{n}_web"),
        [("warehouse", format!("deep_00000000000{n}_dw"))],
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
            one.contains(&q("deep_000000000001_dw", "sae_facts")),
            "{one}"
        );
        assert!(
            two.contains(&q("deep_000000000002_dw", "sae_facts")),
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
    let names = SchemaNames::mapped("deep_000000000001_web", [("other", "x_other")]).unwrap();
    for (d, _) in dialects() {
        let q = Fact::objects().compile().unwrap();
        let err = compile_with_names(names.clone(), || d.compile_select(&q)).unwrap_err();
        assert!(err.to_string().contains("warehouse"), "{err}");
    }
}

/// No rule installed (this test binary installs none): the logical name
/// is the physical one, as before.
#[test]
fn with_no_rule_the_logical_name_is_used() {
    assert!(!rustango::sql::schema_alias::schema_aliases_configured());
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
        rustango::sql::tenant_schema(&names, "warehouse").unwrap(),
        "deep_000000000001_dw"
    );
    assert!(rustango::sql::tenant_schema(&names, "nope").is_err());
    assert_eq!(
        rustango::sql::tenant_schema(&SchemaNames::logical(), "warehouse").unwrap(),
        "warehouse"
    );
}

#[cfg(feature = "tenancy")]
mod rules {
    use rustango::sql::{OnNoMatch, SchemaAliasRule};

    fn rule(map: &[(&str, &str)]) -> Result<SchemaAliasRule, String> {
        SchemaAliasRule::new(
            r"^(?P<prefix>deep_[0-9a-f]{12})_web$",
            OnNoMatch::Error,
            map.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())),
        )
        .map_err(|e| e.to_string())
    }

    #[test]
    fn two_tenants_render_their_own_names() {
        let r = rule(&[("warehouse", "{prefix}_dw")]).unwrap();
        let a = r.resolve("deep_aaaaaaaaaaaa_web");
        let b = r.resolve("deep_bbbbbbbbbbbb_web");
        assert_eq!(a.physical("warehouse").unwrap(), "deep_aaaaaaaaaaaa_dw");
        assert_eq!(b.physical("warehouse").unwrap(), "deep_bbbbbbbbbbbb_dw");
    }

    #[test]
    fn no_match_follows_on_no_match() {
        let r = rule(&[("warehouse", "{prefix}_dw")]).unwrap();
        let refused = r.resolve("registry");
        assert!(refused.physical("warehouse").is_err());
        let logical = SchemaAliasRule::new(
            r"^(?P<prefix>deep_[0-9a-f]{12})_web$",
            OnNoMatch::Logical,
            [("warehouse", "{prefix}_dw")],
        )
        .unwrap()
        .resolve("registry");
        assert_eq!(logical.physical("warehouse").unwrap(), "warehouse");
    }

    #[test]
    fn a_bad_pattern_is_refused() {
        let e = SchemaAliasRule::new("^(deep", OnNoMatch::Error, [("w", "x")]).unwrap_err();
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

    #[test]
    fn on_no_match_takes_only_its_two_words() {
        assert_eq!(OnNoMatch::parse("logical").unwrap(), OnNoMatch::Logical);
        assert!(OnNoMatch::parse("guess").is_err());
    }

    #[test]
    fn a_model_name_the_map_lacks_is_refused_at_install() {
        // `Fact` uses `warehouse`; the map has only `other`.
        let e = rule(&[("other", "{prefix}_o")])
            .unwrap()
            .check_models()
            .unwrap_err();
        assert!(e.to_string().contains("warehouse"), "{e}");
        rule(&[("warehouse", "{prefix}_dw")])
            .unwrap()
            .check_models()
            .unwrap();
    }
}
