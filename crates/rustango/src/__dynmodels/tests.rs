//! What the seam promises the tenant rules rest on, and its list of names.

use super::*;
use crate::migrate::v2;
#[cfg(feature = "sqlite")]
use crate::testkit::matrix;

/// Every name `rustango-dynmodels` can reach. A new one is a new way into
/// core: add it here only when that crate cannot do without it.
const NAMES: &[&str] = &[
    "enum AdminTableError",
    "enum Asks",
    "enum CallerNeed",
    "enum ChangeError",
    "enum FunctionChange",
    "enum LinksError",
    "enum RequestRefused",
    "enum Stopped",
    "enum TriggerChange",
    "enum ViewChange",
    "fn admin_rows",
    "fn alias_of",
    "fn answer_cell",
    "fn app_judges_rows",
    "fn app_keeps_rights",
    "fn apply_change",
    "fn broken_rule",
    "fn broken_rule_answer",
    "fn carried_order",
    "fn check_cursor_field",
    "fn check_json_path",
    "fn column_slot",
    "fn column_slots",
    "fn database_answer",
    "fn fk_constraint_name",
    "fn held_now",
    "fn install_admin_tables",
    "fn is_credential_name",
    "fn is_lock_wait",
    "fn is_lookup",
    "fn is_reserved_table",
    "fn is_stale_table",
    "fn is_still_referenced",
    "fn last_row",
    "fn leaked_bytes",
    "fn mount",
    "fn named_validator",
    "fn not_found",
    "fn ordered_or_by_pk",
    "fn own_function",
    "fn owner_column",
    "fn page_within",
    "fn pool_addr",
    "fn query_slot",
    "fn queryset",
    "fn refused_value_answer",
    "fn refused_values",
    "fn server_version",
    "fn still_referenced_answer",
    "fn table_slot",
    "fn trigger_names",
    "fn unfit_value",
    "fn unique_constraint_name",
    "fn viewset",
    "fn with_prefix",
    "fn within",
    "struct AdminButton",
    "struct AdminRows",
    "struct AdminTable",
    "struct AdminTableName",
    "struct Below",
    "struct BudgetSpent",
    "struct CatalogError",
    "struct Cell",
    "struct DdlTarget",
    "struct Found",
    "struct HeldNow",
    "struct Interner",
    "struct JsonBody",
    "struct Leak",
    "struct LiveColumn",
    "struct LiveFk",
    "struct LiveIndex",
    "struct LiveLinks",
    "struct LiveTable",
    "struct MappedType",
    "struct Pinned",
    "struct RegisterOfTables",
    "struct RequestPin",
    "struct RowLinks",
    "struct Savepoint",
    "struct StoredQuery",
    "struct TableChange",
    "struct TablePlace",
    "struct TenantPin",
    "struct Throttle",
    "struct WebAnswer",
    "trait AdminTables",
    "trait Changer",
    "trait FindLinks",
    "type AdminFound",
];

/// The `pub` items at the start of a line.
fn public_items(src: &str) -> impl Iterator<Item = String> + '_ {
    src.lines().filter_map(|l| {
        let mut words = l.strip_prefix("pub ")?.split_whitespace();
        let kind = words.find(|w| !matches!(*w, "async" | "const"))?;
        let name = words.next()?;
        let end = name
            .find(|c: char| !(c.is_alphanumeric() || c == '_'))
            .unwrap_or(name.len());
        (kind != "use").then(|| format!("{kind} {}", &name[..end]))
    })
}

#[test]
fn the_seam_has_these_names_and_no_other() {
    let root = include_str!("mod.rs");
    let files = [
        root,
        include_str!("web.rs"),
        include_str!("admin.rs"),
        include_str!("ddl.rs"),
        include_str!("limit.rs"),
        include_str!("links.rs"),
    ];
    let mut found: Vec<String> = files.into_iter().flat_map(public_items).collect();
    found.sort();
    assert_eq!(found, NAMES);
    // Re-exported from its own files only, so no other module leaks in through a `use`.
    // `RuleText` alone is lower: the errors of the database speak its words.
    let lower = "pub use crate::sql::error::RuleText;";
    let uses = root.lines().filter(|l| l.starts_with("pub use"));
    let uses: Vec<&str> = uses.filter(|l| *l != lower).collect();
    assert!(
        uses.iter()
            .all(|u| ["web", "admin", "ddl", "limit", "links"]
                .iter()
                .any(|m| u.starts_with(&format!("pub use {m}::")))),
        "{uses:?}"
    );
}

/// A pin runs nothing on another pool.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_pin_gives_no_statement_on_another_pool() {
    let own = matrix::sqlite_file_pool().await;
    let other = matrix::sqlite_file_pool().await;
    let pin = TenantPin::of(&own);
    assert!(pin.on(&own).is_some() && pin.on(&other).is_none());
    assert!(!pin.same(&TenantPin::of(&other)));
    drop(own);
    assert!(pin.is_closed(), "a pin kept a dropped pool open");
}

/// A slot is written as the column's name, and a formula that doubles its text
/// stops at the limit instead of filling the memory.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn ddl_names_its_columns_and_has_an_end() {
    use crate::core::{funcs, DateKind, Expr, Op, WhereExpr};
    let pool = matrix::sqlite_file_pool().await;
    let ddl = DdlTarget::own(&pool).unwrap();
    let day = Expr::Column(column_slot(1, FieldType::Date).unwrap());
    let text = ddl.expr(&day, &["a", "b"]).unwrap();
    assert_eq!(text, "\"b\"");
    let deleted = WhereExpr::ExprCompare {
        lhs: day.clone(),
        op: Op::IsNull,
        rhs: Expr::Literal(true.into()),
    };
    let text = ddl.condition(&deleted, &["a", "b"]).unwrap();
    assert_eq!(text, "\"b\" IS NULL");
    assert!(column_slot(64, FieldType::Date).is_none());

    let quarter = |e| funcs::bucket(e, DateKind::Quarter).into();
    let two = (0..2).fold(day.clone(), |e, _| quarter(e));
    assert!(ddl.expr(&two, &["a", "b"]).is_ok());
    let many = (0..14).fold(day, |e, _| quarter(e));
    let why = ddl.expr(&many, &["a", "b"]).unwrap_err();
    assert!(why.contains("too long"), "{why}");
}

/// Runtime schemas and migration schemas spend separate budgets.
#[test]
fn runtime_schemas_leave_the_migrations_budget_alone() {
    static OWN: Interner = Interner::new("seam test", usize::MAX);
    let before = v2::leaked_bytes();
    let built = OWN.0.get_or_build(intern::key(&[b"seam"]), |leak| {
        let name = leak.str("seam_t");
        Ok::<_, ()>(ModelSchema::new(name, name))
    });
    assert!(built.is_ok() && OWN.used() > 0);
    assert_eq!(v2::leaked_bytes(), before);
}

/// In schema mode a model's statements name the tenant's schema, and one
/// rendered outside a pin is an error, never a bare name.
#[cfg(all(feature = "tenancy", feature = "postgres"))]
#[tokio::test]
async fn a_schema_tenants_statements_name_its_schema() {
    use crate::sql::Dialect as _;
    use crate::testkit::matrix::{live_lock, Backend};
    use crate::testkit::two_tenants::{Side, TwoTenants};
    let _g = live_lock().lock().await;
    let test = "a_schema_tenants_statements_name_its_schema";
    let Some(tt) = TwoTenants::<sqlx::Postgres>::schema(test).await.unwrap() else {
        Backend::Postgres.skip_arm(test);
        return;
    };
    static OWN: Interner = Interner::new("seam test", usize::MAX);
    let render = |q: &SelectQuery| crate::sql::Postgres.compile_select(q).map(|s| s.sql);
    for side in [Side::A, Side::B] {
        let pool = tt.pool(side).await.unwrap();
        let place = TablePlace::of("dyn_seam", None, &pool).unwrap();
        let (schema, pin) = place
            .model(&OWN, b"", |leak| {
                let mut key = FieldSchema::new("id", "id", FieldType::I64);
                key.primary_key = true;
                let mut schema = ModelSchema::new("Seam", "ignored");
                schema.fields = leak.slice(vec![key]);
                schema
            })
            .unwrap();
        assert_eq!(schema.table, "dyn_seam");
        assert_eq!(schema.name, "Seam", "people read it in errors");
        let q = queryset::<crate::core::tenant::Org>(schema)
            .compile()
            .unwrap();
        let sql = in_tenant_schema(pin.schema.clone(), async { render(&q).unwrap() }).await;
        let want = format!(r#""{}"."dyn_seam""#, tt.schema_name(side));
        assert!(sql.contains(&want), "{sql}");
        assert!(render(&q).is_err(), "bare outside a tenant scope");
    }
}
