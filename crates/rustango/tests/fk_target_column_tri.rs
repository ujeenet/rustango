//! A foreign key names its target column in its type (`On`): two FKs to one
//! model on different columns both load, a self-FK can point at a unique
//! column, and an `i32` primary key takes an `i32` key.

#![cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]

use rustango::core::{Model as _, Relation};
use rustango::migrate::{detect_changes, detect_unsupported_field_changes, SchemaSnapshot};
use rustango::sql::{Auto, ExecError, FetcherPool as _, ForeignKey, Pool};
use rustango::{col, tri_dialect_test, Model};

#[derive(Model, Debug, Clone)]
#[rustango(table = "fkt_target", app = "fkt")]
pub struct Target {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 20, unique, column = "t_code")]
    pub code: String,
    #[rustango(max_length = 20, unique)]
    pub slug: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "fkt_by_code", app = "fkt")]
pub struct ByCode {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 20)]
    pub target: ForeignKey<Target, String, col!(Target::code)>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "fkt_by_slug", app = "fkt")]
pub struct BySlug {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 20)]
    pub target: ForeignKey<Target, String, col!(Target::slug)>,
}

/// A PK FK and a nullable `col!` FK to one model, side by side.
#[derive(Model, Debug, Clone)]
#[rustango(table = "fkt_shipment", app = "fkt")]
pub struct Shipment {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(related_name = "+")]
    pub by_pk: ForeignKey<Target>,
    #[rustango(max_length = 20, related_name = "+")]
    pub by_code: Option<ForeignKey<Target, String, col!(Target::code)>>,
}

/// A self-FK to a unique, renamed column.
#[derive(Model, Debug, Clone)]
#[rustango(table = "fkt_node", app = "fkt")]
pub struct Node {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 20, unique, column = "n_code")]
    pub code: String,
    #[rustango(max_length = 20)]
    pub parent: Option<ForeignKey<Node, String, col!(Node::code)>>,
}

/// An `i32` primary key; the default `i64` key does not compile against it.
#[derive(Model, Debug, Clone)]
#[rustango(table = "fkt_small", app = "fkt")]
pub struct Small {
    #[rustango(primary_key)]
    pub id: i32,
    #[rustango(max_length = 20)]
    pub name: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "fkt_holder", app = "fkt")]
pub struct Holder {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub small: ForeignKey<Small, i32>,
}

/// A nullable unique column a FK can point at.
#[derive(Model, Debug, Clone)]
#[rustango(table = "fkt_badge", app = "fkt")]
pub struct Badge {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 20, unique)]
    pub label: Option<String>,
}

/// `ByCode` pointed at `slug` instead. Never created.
#[derive(Model, Debug, Clone)]
#[rustango(table = "fkt_by_code", app = "fkt_moved")]
pub struct ByCodeOnSlug {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 20)]
    pub target: ForeignKey<Target, String, col!(Target::slug)>,
}

/// What `ByCode` was before `On`: a raw FK naming the column. Never
/// created; only its schema is compared.
#[derive(Model, Debug, Clone)]
#[rustango(table = "fkt_by_code", app = "fkt_twin")]
pub struct ByCodeRaw {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 20, fk = "fkt_target", on = "t_code")]
    pub target: String,
}

async fn setup(pool: &Pool) {
    use rustango::testkit::matrix::{drop_table, fresh_table};
    for t in [
        ByCode::SCHEMA,
        BySlug::SCHEMA,
        Shipment::SCHEMA,
        Node::SCHEMA,
        Holder::SCHEMA,
        Target::SCHEMA,
        Small::SCHEMA,
    ] {
        drop_table(pool, t.table).await;
    }
    fresh_table::<Target>(pool).await;
    fresh_table::<ByCode>(pool).await;
    fresh_table::<BySlug>(pool).await;
    fresh_table::<Shipment>(pool).await;
    fresh_table::<Node>(pool).await;
    fresh_table::<Small>(pool).await;
    fresh_table::<Holder>(pool).await;
}

/// Each code is the other row's slug, so a FK reading the wrong column
/// loads the wrong row.
async fn seed_targets(pool: &Pool) {
    for (id, code, slug) in [(1, "a", "b"), (2, "b", "a")] {
        Target {
            id: Auto::Set(id),
            code: code.into(),
            slug: slug.into(),
        }
        .insert(pool)
        .await
        .expect("target");
    }
}

async fn two_fks_on_code_and_slug_both_load(pool: &Pool) {
    seed_targets(pool).await;
    let mut by_code = ByCode {
        id: Auto::Unset,
        target: ForeignKey::new("a".into()),
    };
    by_code.insert(pool).await.expect("by_code");
    let mut by_slug = BySlug {
        id: Auto::Unset,
        target: ForeignKey::new("a".into()),
    };
    by_slug.insert(pool).await.expect("by_slug");

    assert_eq!(
        by_code.target.get(pool).await.expect("get").id,
        Auto::Set(1)
    );
    assert_eq!(
        by_slug.target.get(pool).await.expect("get").id,
        Auto::Set(2)
    );

    let codes: Vec<ByCode> = ByCode::objects()
        .select_related("target")
        .fetch(pool)
        .await
        .expect("select_related code");
    let slugs: Vec<BySlug> = BySlug::objects()
        .select_related("target")
        .fetch(pool)
        .await
        .expect("select_related slug");
    assert_eq!(codes[0].target.value().map(|t| t.id), Some(Auto::Set(1)));
    assert_eq!(slugs[0].target.value().map(|t| t.id), Some(Auto::Set(2)));
    assert_eq!(codes[0].target.key(), "a");
}

async fn optional_col_fk_null_and_set_under_select_related(pool: &Pool) {
    seed_targets(pool).await;
    for by_code in [None, Some(ForeignKey::new("b".to_owned()))] {
        Shipment {
            id: Auto::Unset,
            by_pk: ForeignKey::new(1),
            by_code,
        }
        .insert(pool)
        .await
        .expect("shipment");
    }
    let rows: Vec<Shipment> = Shipment::objects()
        .select_related("by_pk")
        .select_related("by_code")
        .order_by(&[("id", false)])
        .fetch(pool)
        .await
        .expect("fetch");
    assert_eq!(rows.len(), 2);
    assert!(rows[0].by_code.is_none());
    assert_eq!(rows[0].by_pk.value().map(|t| t.code.as_str()), Some("a"));
    let set = rows[1].by_code.as_ref().expect("set FK");
    assert_eq!(set.value().map(|t| t.id), Some(Auto::Set(2)));
    assert_eq!(set.key(), "b");
}

async fn self_fk_on_a_unique_column_loads(pool: &Pool) {
    let mut root = Node {
        id: Auto::Unset,
        code: "root".into(),
        parent: None,
    };
    root.insert(pool).await.expect("root");
    let mut leaf = Node {
        id: Auto::Unset,
        code: "leaf".into(),
        parent: Some(ForeignKey::from_parent(root.clone()).expect("saved parent")),
    };
    assert_eq!(leaf.parent.as_ref().map(|p| p.key().as_str()), Some("root"));
    leaf.insert(pool).await.expect("leaf");

    let got: Vec<Node> = Node::objects()
        .filter("code", "leaf")
        .select_related("parent")
        .fetch(pool)
        .await
        .expect("select_related self");
    let parent = got[0].parent.as_ref().expect("parent FK");
    assert_eq!(parent.value().map(|p| p.id), Some(root.id));

    let mut lazy: ForeignKey<Node, String, col!(Node::code)> =
        ForeignKey::new(parent.key().clone());
    assert_eq!(lazy.get(pool).await.expect("get").id, root.id);
}

async fn i32_key_loads_an_i32_primary_key(pool: &Pool) {
    Small {
        id: 7,
        name: "seven".into(),
    }
    .insert(pool)
    .await
    .expect("small");
    let small = Small {
        id: 7,
        name: "seven".into(),
    };
    let fk: ForeignKey<Small, i32> = ForeignKey::from_parent(small).expect("has key");
    assert_eq!(*fk.key(), 7_i32);
    let mut holder = Holder {
        id: Auto::Unset,
        small: ForeignKey::new(7),
    };
    holder.insert(pool).await.expect("holder");
    assert_eq!(holder.small.get(pool).await.expect("get").name, "seven");
    let rows: Vec<Holder> = Holder::objects()
        .select_related("small")
        .fetch(pool)
        .await
        .expect("select_related");
    assert_eq!(rows[0].small.value().map(|s| s.id), Some(7));
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        two_fks_on_code_and_slug_both_load,
        optional_col_fk_null_and_set_under_select_related,
        self_fk_on_a_unique_column_loads,
        i32_key_loads_an_i32_primary_key,
    ],
}

/// The type names the SQL column, renamed or not, for normal and self FKs.
#[test]
fn on_comes_from_the_type() {
    let on = |schema: &rustango::core::ModelSchema, field: &str| match schema
        .field(field)
        .and_then(|f| f.relation)
    {
        Some(Relation::Fk { to, on, .. }) => (to, on),
        other => panic!("{field}: {other:?}"),
    };
    assert_eq!(on(ByCode::SCHEMA, "target"), ("fkt_target", "t_code"));
    assert_eq!(on(BySlug::SCHEMA, "target"), ("fkt_target", "slug"));
    assert_eq!(on(Shipment::SCHEMA, "by_pk"), ("fkt_target", "id"));
    assert_eq!(on(Node::SCHEMA, "parent"), ("fkt_node", "n_code"));
    assert_eq!(on(Holder::SCHEMA, "small"), ("fkt_small", "id"));
}

/// Moving `on = "t_code"` into the type changes nothing a migration sees.
#[test]
fn col_fk_snapshot_matches_the_on_attribute() {
    let before = SchemaSnapshot::from_models(&[Target::SCHEMA, ByCodeRaw::SCHEMA]);
    let after = SchemaSnapshot::from_models(&[Target::SCHEMA, ByCode::SCHEMA]);
    let changes = detect_changes(&before, &after);
    assert!(changes.is_empty(), "spurious changes: {changes:?}");
    let on = |s: &SchemaSnapshot| {
        let t = s.table("fkt_by_code").expect("table");
        t.fields
            .iter()
            .find_map(|f| f.fk.as_ref())
            .map(|r| r.on.clone())
    };
    assert_eq!(on(&after).as_deref(), Some("t_code"));
}

/// Engine v1 cannot move a FK to another column: `make` refuses, never
/// writes an empty migration.
#[test]
fn engine_v1_refuses_a_target_column_change() {
    let before = SchemaSnapshot::from_models(&[Target::SCHEMA, ByCode::SCHEMA]);
    let after = SchemaSnapshot::from_models(&[Target::SCHEMA, ByCodeOnSlug::SCHEMA]);
    let refused = detect_unsupported_field_changes(&before, &after);
    assert!(
        refused
            .iter()
            .any(|l| l.contains("fk changed") && l.contains("t_code") && l.contains("slug")),
        "{refused:?}"
    );
}

/// A loaded and an unloaded FK to one row are equal and hash alike.
#[test]
fn eq_ignores_load_state() {
    let target = Target {
        id: Auto::Set(1),
        code: "a".into(),
        slug: "b".into(),
    };
    let loaded: ForeignKey<Target, String, col!(Target::code)> =
        ForeignKey::from_parent(target.clone()).expect("has key");
    let unloaded = ForeignKey::new("a".to_owned());
    assert!(loaded.is_loaded() && !unloaded.is_loaded());
    assert_eq!(loaded, unloaded);
    let unsaved = Target {
        id: Auto::Unset,
        ..target
    };
    assert!(ForeignKey::<Target>::from_parent(unsaved).is_err());
}

/// `from_parent` fails with `UnsavedRow`, which `?` turns into `ExecError`,
/// and names the unique column when that column is NULL.
#[test]
fn from_parent_without_a_key_is_an_unsaved_row() {
    fn by_label(b: Badge) -> Result<ForeignKey<Badge, String, col!(Badge::label)>, ExecError> {
        Ok(ForeignKey::from_parent(b)?)
    }
    let err = by_label(Badge {
        id: Auto::Set(1),
        label: None,
    })
    .expect_err("NULL label");
    assert!(
        matches!(
            err,
            ExecError::UnsavedRow {
                table: "fkt_badge",
                column: "label",
                ..
            }
        ),
        "{err:?}"
    );
    assert!(err.to_string().contains("NULL"), "{err}");
    let unsaved = ForeignKey::<Badge>::from_parent(Badge {
        id: Auto::Unset,
        label: Some("x".into()),
    })
    .expect_err("unsaved");
    assert_eq!((unsaved.table, unsaved.column), ("fkt_badge", ""));
    assert!(unsaved.to_string().contains("save it first"), "{unsaved}");
}
