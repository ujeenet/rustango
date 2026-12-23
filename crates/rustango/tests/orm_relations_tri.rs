//! Relation fetches on every backend: NULL FKs under `select_related` (#2293),
//! shared select_related hops (#2294), bind-cap batching (#2295), M2M `set`
//! with repeated ids (#2297), `prefetch_generic` on an i32 PK (#2298),
//! reverse-generic prefetch batching (#2318), bare columns under joins
//! (#2411), filter-only joins projecting nothing (#2412) and `None` as
//! `IS NULL` (#2413).
//!
//! The cap tests use 33k rows (x2 binds = 66k) or 70k keys: past SQLite's
//! 32,766 and PG/MySQL's 65,535.

#![cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]

use rustango::core::{BulkInsertQuery, FieldSchema, FieldType, ModelSchema, Op, SqlValue};
use rustango::prelude::*;
use rustango::sql::{
    bulk_insert_pool, fetch_with_prefetch, fetch_with_prefetch_filtered, Auto, ExecError,
    ForeignKey, Pool,
};
use rustango::{tri_dialect_test, Model};

#[derive(Model, Debug, Clone)]
#[rustango(table = "rel2293_country", app = "rel2293")]
pub struct Country {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_length = 8)]
    pub code: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "rel2293_agency", app = "rel2293")]
pub struct Agency {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_length = 40)]
    pub name: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "rel2293_profile", app = "rel2293")]
pub struct Profile {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_length = 40)]
    pub bio: String,
    pub country: Option<ForeignKey<Country>>,
    pub agency: Option<ForeignKey<Agency>>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "rel2293_editor", app = "rel2293")]
pub struct Editor {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_length = 40)]
    pub name: String,
    pub profile: ForeignKey<Profile>,
    pub agency: Option<ForeignKey<Agency>>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "rel2293_article", app = "rel2293")]
pub struct Article {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_length = 40)]
    pub title: String,
    pub editor: Option<ForeignKey<Editor>>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "rel2293_row", app = "rel2293")]
pub struct Row {
    #[rustango(primary_key)]
    pub id: i64,
    pub n: i64,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "rel2293_child", app = "rel2293")]
pub struct Child {
    #[rustango(primary_key)]
    pub id: i64,
    pub row: ForeignKey<Row>,
}

/// Keyed by a date, which no one-bind list holds: its `IN` lists bind one
/// key each, so past the cap they split (or are refused) on every backend.
#[derive(Model, Debug, Clone)]
#[rustango(table = "rel2293_dated", app = "rel2293")]
pub struct Dated {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(unique)]
    pub day: chrono::NaiveDate,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "rel2293_dated_kid", app = "rel2293")]
pub struct DatedKid {
    #[rustango(primary_key)]
    pub id: i64,
    pub dated: ForeignKey<Dated, chrono::NaiveDate, rustango::col!(Dated::day)>,
}

/// A parent whose children point at its unique `code`, not its pk.
#[derive(Model, Debug, Clone)]
#[rustango(table = "rel2293_shop", app = "rel2293")]
#[rustango(reverse_has(
    name = "items",
    child = "Item",
    child_fk_column = "shop",
    self_pk_column = "code"
))]
pub struct Shop {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(unique, max_length = 16)]
    pub code: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "rel2293_item", app = "rel2293")]
pub struct Item {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_length = 16)]
    pub shop: ForeignKey<Shop, String, rustango::col!(Shop::code)>,
}

/// A forum's threads soft delete; its replies are reached through them.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "rel_scope_forum",
    app = "rel2293",
    reverse_has(name = "threads", child = "Thread", child_fk_column = "forum_id"),
    through(
        name = "replies",
        far = "Reply",
        far_fk_column = "thread_id",
        intermediate = "Thread",
        intermediate_fk_column = "forum_id",
    )
)]
pub struct Forum {
    #[rustango(primary_key)]
    pub id: i64,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "rel_scope_thread", app = "rel2293")]
pub struct Thread {
    #[rustango(primary_key)]
    pub id: i64,
    pub forum_id: ForeignKey<Forum>,
    #[rustango(soft_delete)]
    pub deleted_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "rel_scope_reply", app = "rel2293")]
pub struct Reply {
    #[rustango(primary_key)]
    pub id: i64,
    pub thread_id: ForeignKey<Thread>,
}

/// Points at any model through a generic FK.
#[derive(Model, Debug, Clone)]
#[rustango(table = "rel2293_note", app = "rel2293")]
#[rustango(generic_fk(name = "target", ct_column = "ct_id", pk_column = "object_pk"))]
pub struct Note {
    #[rustango(primary_key)]
    pub id: i64,
    pub ct_id: i64,
    pub object_pk: i64,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "rel2293_uniq", app = "rel2293")]
pub struct Uniq {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(unique)]
    pub n: i64,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "rel2293_gpost", app = "rel2293")]
#[rustango(generic_m2m(
    name = "tags",
    through = "rel2293_taggables",
    pk_column = "taggable_id",
    ct_column = "taggable_type",
    related_column = "tag_id"
))]
pub struct Gpost {
    #[rustango(primary_key)]
    pub id: i64,
}

/// Shares `Gpost`'s junction and ids, so only the content type tells them apart.
#[derive(Model, Debug, Clone)]
#[rustango(table = "rel2293_gvideo", app = "rel2293")]
#[rustango(generic_m2m(
    name = "tags",
    through = "rel2293_taggables",
    pk_column = "taggable_id",
    ct_column = "taggable_type",
    related_column = "tag_id"
))]
pub struct Gvideo {
    #[rustango(primary_key)]
    pub id: i64,
}

/// An audited owner, so the audited delete and truncate paths run.
#[derive(Model, Debug, Clone)]
#[rustango(table = "rel2293_gaudited", app = "rel2293", audit(track = "label"))]
#[rustango(generic_m2m(
    name = "tags",
    through = "rel2293_taggables",
    pk_column = "taggable_id",
    ct_column = "taggable_type",
    related_column = "tag_id"
))]
pub struct Gaudited {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_length = 16)]
    pub label: String,
}

/// Shares `id` and `at` with `Shift`, so a bare column is ambiguous.
#[derive(Model, Debug, Clone)]
#[rustango(table = "rel2293_crew", app = "rel2293")]
pub struct Crew {
    #[rustango(primary_key)]
    pub id: i64,
    pub at: chrono::DateTime<chrono::Utc>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "rel2293_shift", app = "rel2293")]
pub struct Shift {
    #[rustango(primary_key)]
    pub id: i64,
    pub at: chrono::DateTime<chrono::Utc>,
    pub crew: Option<ForeignKey<Crew>>,
}

/// Self-referential: a reverse FK and an M2M back to its own table.
#[derive(Model, Debug, Clone)]
#[rustango(
    table = "rel1287_cat",
    app = "rel2293",
    reverse_has(name = "children", child = "Cat", child_fk_column = "parent_id"),
    m2m(
        name = "links",
        to = "rel1287_cat",
        through = "rel1287_cat_link",
        src = "from_id",
        dst = "to_id"
    )
)]
pub struct Cat {
    #[rustango(primary_key)]
    pub id: i64,
    pub parent_id: Option<i64>,
    pub weight: i64,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "rel1287_cat_link", app = "rel2293")]
pub struct CatLink {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub from_id: i64,
    pub to_id: i64,
}

/// The generic M2M pivot, kept out of the model registry.
const TAGGABLES: &ModelSchema = &{
    const FIELDS: &[FieldSchema] = &[
        FieldSchema::new("taggable_id", "taggable_id", FieldType::I64),
        FieldSchema::new("taggable_type", "taggable_type", FieldType::I64),
        FieldSchema::new("tag_id", "tag_id", FieldType::I64),
    ];
    let mut s = ModelSchema::new("Taggable", "rel2293_taggables");
    s.fields = FIELDS;
    s
};

#[derive(Model, Debug, Clone)]
#[rustango(
    table = "rel2293_post",
    app = "rel2293",
    m2m(
        name = "tags",
        to = "rel2293_tag",
        through = "rel2293_post_tag",
        src = "post_id",
        dst = "tag_id"
    )
)]
pub struct Post {
    #[rustango(primary_key)]
    pub id: i64,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "rel2293_post_tag", app = "rel2293")]
pub struct PostTag {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub post_id: i64,
    pub tag_id: i64,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "rel2293_badge", app = "rel2293")]
pub struct Badge {
    #[rustango(primary_key)]
    pub id: Auto<i32>,
    #[rustango(max_length = 40)]
    pub label: String,
}

/// A PK whose SQL column differs from its field name.
#[derive(Model, Debug, Clone)]
#[rustango(table = "rel_ledger", app = "rel2293")]
pub struct Ledger {
    #[rustango(primary_key, column = "ledger_no")]
    pub number: i64,
    #[rustango(max_length = 40)]
    pub label: String,
}

/// An M2M target whose PK column is not `id`.
#[derive(Model, Debug, Clone)]
#[rustango(table = "rel_gem", app = "rel2293")]
pub struct Gem {
    #[rustango(primary_key, column = "gem_no")]
    pub number: i64,
    pub carat: i64,
}

#[derive(Model, Debug, Clone)]
#[rustango(
    table = "rel_vault",
    app = "rel2293",
    m2m(
        name = "gems",
        to = "rel_gem",
        through = "rel_vault_gem",
        src = "vault_id",
        dst = "gem_no"
    )
)]
pub struct Vault {
    #[rustango(primary_key)]
    pub id: i64,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "rel_vault_gem", app = "rel2293")]
pub struct VaultGem {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub vault_id: i64,
    pub gem_no: i64,
}

/// `rel2293_article` without its FK constraint, so a row can point nowhere.
const LOOSE_ARTICLE: &ModelSchema = &{
    const FIELDS: &[FieldSchema] = &[
        {
            let mut f = FieldSchema::new("id", "id", FieldType::I64);
            f.primary_key = true;
            f
        },
        {
            let mut f = FieldSchema::new("title", "title", FieldType::String);
            f.max_length = Some(40);
            f
        },
        {
            let mut f = FieldSchema::new("editor", "editor", FieldType::I64);
            f.nullable = true;
            f
        },
    ];
    let mut s = ModelSchema::new("LooseArticle", "rel2293_article");
    s.fields = FIELDS;
    s
};

async fn setup(pool: &Pool) {
    use rustango::testkit::matrix::{drop_table, fresh_table};
    for t in [
        Article::SCHEMA,
        Editor::SCHEMA,
        Profile::SCHEMA,
        Child::SCHEMA,
        Item::SCHEMA,
        Shift::SCHEMA,
        TAGGABLES,
        DatedKid::SCHEMA,
        Reply::SCHEMA,
        Thread::SCHEMA,
    ] {
        drop_table(pool, t.table).await;
    }
    fresh_table::<Post>(pool).await;
    fresh_table::<Country>(pool).await;
    fresh_table::<Agency>(pool).await;
    fresh_table::<Profile>(pool).await;
    fresh_table::<Editor>(pool).await;
    fresh_table::<Article>(pool).await;
    fresh_table::<Row>(pool).await;
    fresh_table::<Child>(pool).await;
    fresh_table::<Shop>(pool).await;
    fresh_table::<Item>(pool).await;
    fresh_table::<Uniq>(pool).await;
    fresh_table::<PostTag>(pool).await;
    fresh_table::<Badge>(pool).await;
    fresh_table::<Ledger>(pool).await;
    fresh_table::<Note>(pool).await;
    fresh_table::<Crew>(pool).await;
    fresh_table::<Shift>(pool).await;
    fresh_table::<Cat>(pool).await;
    fresh_table::<CatLink>(pool).await;
    fresh_table::<Gpost>(pool).await;
    fresh_table::<Gvideo>(pool).await;
    fresh_table::<Gaudited>(pool).await;
    fresh_table::<Gem>(pool).await;
    fresh_table::<Vault>(pool).await;
    fresh_table::<VaultGem>(pool).await;
    fresh_table::<Dated>(pool).await;
    fresh_table::<DatedKid>(pool).await;
    fresh_table::<Forum>(pool).await;
    fresh_table::<Thread>(pool).await;
    fresh_table::<Reply>(pool).await;
    rustango::orm::audit::ensure_table(pool)
        .await
        .expect("audit table");
    rustango::testkit::create_tables(pool, &[TAGGABLES])
        .await
        .expect("taggables");
}

/// Article 1 has no editor; article 2 is edited by "Ada", whose profile
/// and agency are set.
async fn seed_articles(pool: &Pool) {
    Country {
        id: 1,
        code: "US".into(),
    }
    .insert(pool)
    .await
    .expect("country");
    for (id, name) in [(1, "Acme"), (2, "Beta")] {
        Agency {
            id,
            name: name.into(),
        }
        .insert(pool)
        .await
        .expect("agency");
    }
    // Profile and editor point at different agencies, so the joins differ.
    Profile {
        id: 1,
        bio: "bio".into(),
        country: Some(ForeignKey::new(1)),
        agency: Some(ForeignKey::new(2)),
    }
    .insert(pool)
    .await
    .expect("profile");
    Editor {
        id: 1,
        name: "Ada".into(),
        profile: ForeignKey::new(1),
        agency: Some(ForeignKey::new(1)),
    }
    .insert(pool)
    .await
    .expect("editor");
    for (id, editor) in [(1, None), (2, Some(ForeignKey::new(1)))] {
        Article {
            id,
            title: format!("a{id}"),
            editor,
        }
        .insert(pool)
        .await
        .expect("article");
    }
}

fn editor_name(a: &Article) -> Option<&str> {
    a.editor
        .as_ref()
        .and_then(|fk| fk.value())
        .map(|e| e.name.as_str())
}

async fn null_fk_select_related_skips_the_row(pool: &Pool) {
    seed_articles(pool).await;
    let rows: Vec<Article> = Article::objects()
        .select_related("editor")
        .order_by(&[("id", false)])
        .fetch(pool)
        .await
        .expect("a NULL FK must not fail the fetch");
    assert_eq!(rows.len(), 2);
    assert!(rows[0].editor.is_none());
    assert_eq!(editor_name(&rows[1]), Some("Ada"));
}

async fn null_fk_multihop_select_related(pool: &Pool) {
    seed_articles(pool).await;
    let rows: Vec<Article> = Article::objects()
        .select_related("editor__profile")
        .order_by(&[("id", false)])
        .fetch(pool)
        .await
        .expect("a NULL first hop must not fail the fetch");
    assert!(rows[0].editor.is_none());
    let editor = rows[1].editor.as_ref().and_then(|fk| fk.value()).unwrap();
    assert_eq!(editor.profile.value().map(|p| p.bio.as_str()), Some("bio"));
}

async fn null_fk_order_by_relation(pool: &Pool) {
    seed_articles(pool).await;
    let rows: Vec<Article> = Article::objects()
        .order_by(&[("editor__name", false), ("id", false)])
        .fetch(pool)
        .await
        .expect("ordering across a NULL FK must not fail the fetch");
    assert_eq!(rows.len(), 2);
}

/// A set FK whose row is missing stays an error; only a NULL FK is skipped.
async fn dangling_fk_select_related_fails(pool: &Pool) {
    rustango::testkit::matrix::drop_table(pool, LOOSE_ARTICLE.table).await;
    rustango::testkit::create_tables(pool, &[LOOSE_ARTICLE])
        .await
        .expect("loose article");
    let row = vec![1_i64.into(), "a".into(), 99_i64.into()];
    let cols = vec!["id", "title", "editor"];
    bulk_insert_pool(&BulkInsertQuery::new(LOOSE_ARTICLE, cols, vec![row]), pool)
        .await
        .expect("dangling row");
    let err = Article::objects()
        .select_related("editor")
        .fetch(pool)
        .await
        .expect_err("a dangling FK must not read as unloaded");
    assert!(err.to_string().contains("missing"), "{err}");
}

async fn shared_first_hop_joins_once(pool: &Pool) {
    seed_articles(pool).await;
    let rows: Vec<Article> = Article::objects()
        .select_related("editor")
        .select_related("editor__profile")
        .order_by(&[("id", false)])
        .fetch(pool)
        .await
        .expect("a hop shared by two select_related names");
    assert_eq!(editor_name(&rows[1]), Some("Ada"));
}

fn editor_of(a: &Article) -> &Editor {
    a.editor
        .as_ref()
        .and_then(|fk| fk.value())
        .expect("editor loaded")
}

fn loaded<T>(fk: &Option<ForeignKey<T>>) -> Option<&T> {
    fk.as_ref().and_then(|fk| fk.value())
}

/// Two chains under one hop both load; the second used to re-decode
/// `editor` and drop what the first stitched on (#2294).
async fn sibling_chains_under_one_hop_both_load(pool: &Pool) {
    seed_articles(pool).await;
    let rows: Vec<Article> = Article::objects()
        .select_related("editor__profile")
        .select_related("editor__agency")
        .order_by(&[("id", false)])
        .fetch(pool)
        .await
        .expect("sibling chains");
    let editor = editor_of(&rows[1]);
    assert_eq!(editor.profile.value().map(|p| p.bio.as_str()), Some("bio"));
    assert_eq!(
        loaded(&editor.agency).map(|a| a.name.as_str()),
        Some("Acme")
    );
}

/// The same three levels deep: both chains share `editor__profile`.
async fn sibling_chains_three_levels_both_load(pool: &Pool) {
    seed_articles(pool).await;
    let rows: Vec<Article> = Article::objects()
        .select_related("editor__profile__country")
        .select_related("editor__profile__agency")
        .select_related("editor__agency")
        .order_by(&[("id", false)])
        .fetch(pool)
        .await
        .expect("three-level sibling chains");
    let editor = editor_of(&rows[1]);
    let profile = editor.profile.value().expect("profile loaded");
    assert_eq!(
        loaded(&profile.country).map(|c| c.code.as_str()),
        Some("US")
    );
    assert_eq!(
        loaded(&profile.agency).map(|a| a.name.as_str()),
        Some("Beta")
    );
    assert_eq!(
        loaded(&editor.agency).map(|a| a.name.as_str()),
        Some("Acme")
    );
}

/// A NULL FK two hops down leaves only that hop unloaded (#2293).
async fn null_fk_on_a_deeper_hop(pool: &Pool) {
    seed_articles(pool).await;
    Profile {
        id: 2,
        bio: "bare".into(),
        country: None,
        agency: None,
    }
    .insert(pool)
    .await
    .expect("bare profile");
    Editor {
        id: 2,
        name: "Bo".into(),
        profile: ForeignKey::new(2),
        agency: None,
    }
    .insert(pool)
    .await
    .expect("editor 2");
    Article {
        id: 3,
        title: "a3".into(),
        editor: Some(ForeignKey::new(2)),
    }
    .insert(pool)
    .await
    .expect("article 3");
    let rows: Vec<Article> = Article::objects()
        .select_related("editor__profile__country")
        .select_related("editor__agency")
        .order_by(&[("id", false)])
        .fetch(pool)
        .await
        .expect("a NULL deeper hop must not fail the fetch");
    let editor = editor_of(&rows[2]);
    let profile = editor.profile.value().expect("profile loaded");
    assert_eq!(profile.bio, "bare");
    assert!(profile.country.is_none());
    assert!(editor.agency.is_none());
}

/// `__isnull` across a NULL FK joins the relation and must not fail (#2293).
async fn isnull_across_a_null_fk(pool: &Pool) {
    seed_articles(pool).await;
    let rows: Vec<Article> = Article::objects()
        .filter("editor__name__isnull", true)
        .fetch(pool)
        .await
        .expect("__isnull across a NULL FK");
    assert_eq!(rows.iter().map(|a| a.id).collect::<Vec<_>>(), vec![1]);
}

fn article_ids(rows: &[Article]) -> Vec<i64> {
    rows.iter().map(|a| a.id).collect()
}

/// `id` is on both joined tables; bare `F` columns must point at the base (#2411).
async fn bare_columns_qualified_under_joins(pool: &Pool) {
    use rustango::core::{funcs::abs, F};
    seed_articles(pool).await;
    let rows: Vec<Article> = Article::objects()
        .select_related("editor")
        .where_column_op("id", Op::Gt, "editor")
        .order_by_expr(abs(F("id")), true)
        .fetch(pool)
        .await
        .expect("where_column_op and order_by_expr under a join");
    assert_eq!(article_ids(&rows), vec![2]);

    let at = |s: &str| s.parse::<chrono::DateTime<chrono::Utc>>().unwrap();
    Crew {
        id: 1,
        at: at("2025-01-01T00:00:00Z"),
    }
    .insert(pool)
    .await
    .expect("crew");
    for (id, when) in [(1, "2024-05-01T00:00:00Z"), (2, "2025-05-01T00:00:00Z")] {
        Shift {
            id,
            at: at(when),
            crew: Some(ForeignKey::new(1)),
        }
        .insert(pool)
        .await
        .expect("shift");
    }
    let shifts: Vec<Shift> = Shift::objects()
        .select_related("crew")
        .filter("at__year", 2025_i64)
        .fetch(pool)
        .await
        .expect("date transform under a join");
    assert_eq!(shifts.iter().map(|s| s.id).collect::<Vec<_>>(), vec![2]);
}

/// A join only used to filter adds no columns, even with `values()` (#2412).
async fn filter_joins_project_nothing(pool: &Pool) {
    seed_articles(pool).await;
    // Two editors named Ada, each with a "dup" article: a projected
    // join column would split the DISTINCT row in two.
    Editor {
        id: 2,
        name: "Ada".into(),
        profile: ForeignKey::new(1),
        agency: None,
    }
    .insert(pool)
    .await
    .expect("editor 2");
    for id in [3, 4] {
        Article {
            id,
            title: "dup".into(),
            editor: Some(ForeignKey::new(id - 2)),
        }
        .insert(pool)
        .await
        .expect("article");
    }
    let rows = Article::objects()
        .filter("editor__name", "Ada")
        .distinct()
        .values_list(&["title"])
        .fetch(pool)
        .await
        .expect("distinct values over a span filter");
    let mut titles: Vec<SqlValue> = rows.into_iter().flatten().collect();
    titles.sort_by_key(|v| format!("{v:?}"));
    assert_eq!(titles, vec![SqlValue::from("a2"), SqlValue::from("dup")]);

    let dicts = Article::objects()
        .select_related("editor")
        .filter("id", 2_i64)
        .values_dict(&["title"])
        .fetch(pool)
        .await
        .expect("values beside select_related");
    assert_eq!(dicts.len(), 1);
    assert_eq!(dicts[0].keys().collect::<Vec<_>>(), vec!["title"]);

    let sub = Article::objects()
        .filter("editor__name", "Ada")
        .values_list_flat("editor")
        .compile()
        .expect("subquery");
    let mut eds: Vec<i64> = Editor::objects()
        .where_in_subquery("id", sub)
        .fetch(pool)
        .await
        .expect("span-filtered IN subquery has one column")
        .into_iter()
        .map(|e| e.id)
        .collect();
    eds.sort_unstable();
    assert_eq!(eds, vec![1, 2]);
}

/// `None` as a filter value means `IS NULL`.
async fn none_filter_is_null(pool: &Pool) {
    seed_articles(pool).await;
    let ids = |qs: rustango::query::QuerySet<Article>| async move {
        let rows: Vec<Article> = qs
            .order_by(&[("id", false)])
            .fetch(pool)
            .await
            .expect("None filter");
        article_ids(&rows)
    };
    let none = None::<i64>;
    assert_eq!(
        ids(Article::objects().filter("editor", none)).await,
        vec![1]
    );
    assert_eq!(
        ids(Article::objects().filter("editor__exact", none)).await,
        vec![1]
    );
    assert_eq!(
        ids(Article::objects().exclude("editor", none)).await,
        vec![2]
    );
    assert_eq!(
        ids(Article::objects().filter("editor__ne", none)).await,
        vec![2]
    );
    assert_eq!(
        ids(Article::objects().filter("editor__name", None::<String>)).await,
        vec![1]
    );
    assert_eq!(
        ids(Article::objects().filter("editor__name__ne", None::<String>)).await,
        vec![2]
    );
    // Built predicates take the same rule as `filter`.
    use rustango::core::{Expr, WhereExpr, F};
    use rustango::query::Q;
    assert_eq!(
        ids(Article::objects().where_raw(Q::eq("editor", none).into())).await,
        vec![1]
    );
    assert_eq!(
        ids(Article::objects().where_raw(Q::ne("editor", none).into())).await,
        vec![2]
    );
    let lhs = || -> Expr { F("editor").into() };
    let compare = |op| WhereExpr::ExprCompare {
        lhs: lhs(),
        op,
        rhs: Expr::Literal(SqlValue::Null),
    };
    assert_eq!(
        ids(Article::objects().where_raw(compare(Op::Eq))).await,
        vec![1]
    );
    assert_eq!(
        ids(Article::objects().where_raw(compare(Op::Ne))).await,
        vec![2]
    );
}

/// DISTINCT needs the ORDER BY term in the select list on PG and MySQL,
/// so an ordering span projects its column, also over a filter span's join.
async fn distinct_order_by_relation(pool: &Pool) {
    seed_articles(pool).await;
    let rows: Vec<Article> = Article::objects()
        .distinct()
        .order_by(&[("editor__name", false), ("id", false)])
        .fetch(pool)
        .await
        .expect("distinct ordered by a relation");
    assert_eq!(rows.len(), 2);
    let rows: Vec<Article> = Article::objects()
        .filter("editor__name__isnull", false)
        .distinct()
        .order_by(&[("editor__name", false)])
        .fetch(pool)
        .await
        .expect("distinct ordered by a filtered relation");
    assert_eq!(article_ids(&rows), vec![2]);
    assert!(
        rows[0]
            .editor
            .as_ref()
            .is_some_and(|fk| fk.value().is_none()),
        "an ordering span does not load the relation"
    );
    // The helper column the ORDER BY needs stays out of value rows.
    let distinct = || {
        Article::objects()
            .distinct()
            .order_by(&[("editor__name", false), ("title", false)])
    };
    let list = distinct()
        .values_list(&["title"])
        .fetch(pool)
        .await
        .expect("distinct values_list ordered by a relation");
    assert_eq!(list.len(), 2, "{list:?}");
    assert!(list.iter().all(|r| r.len() == 1), "{list:?}");
    let dicts = distinct()
        .values_dict(&["title"])
        .fetch(pool)
        .await
        .expect("distinct values_dict ordered by a relation");
    assert_eq!(dicts.len(), 2);
    assert!(
        dicts.iter().all(|r| r.keys().eq(["title"].iter())),
        "{dicts:?}"
    );
    // As an IN subquery it must stay one column wide.
    let sub = distinct()
        .values_list_flat("id")
        .compile()
        .expect("subquery");
    let mut ids = article_ids(
        &Article::objects()
            .where_in_subquery("id", sub)
            .fetch(pool)
            .await
            .expect("distinct relation-ordered IN subquery"),
    );
    ids.sort_unstable();
    assert_eq!(ids, vec![1, 2]);
}

/// A relation filter on the tx and executor paths: the filter join is not
/// decoded, a `select_related` one still is.
#[allow(irrefutable_let_patterns)]
async fn relation_filter_on_tx_and_executor(pool: &Pool) {
    use rustango::sql::{transaction_pool, FetcherTx as _};
    seed_articles(pool).await;
    let filtered = || Article::objects().filter("editor__profile__bio", "bio");
    let mut tx = transaction_pool(pool).await.expect("begin");
    let rows = filtered().fetch_tx(&mut tx).await.expect("tx fetch");
    assert_eq!(article_ids(&rows), vec![2]);
    assert!(rows[0]
        .editor
        .as_ref()
        .is_some_and(|fk| fk.value().is_none()));
    let rows = filtered()
        .select_related("editor")
        .fetch_tx(&mut tx)
        .await
        .expect("tx fetch with select_related");
    assert_eq!(editor_name(&rows[0]), Some("Ada"));
    tx.commit().await.expect("commit");
    #[cfg(feature = "postgres")]
    if let Pool::Postgres(pg) = pool {
        let rows = filtered()
            .select_related("editor")
            .fetch_on(pg)
            .await
            .expect("fetch_on");
        assert_eq!(editor_name(&rows[0]), Some("Ada"));
    }
}

/// A bare `F` naming a joined column stays bare; the DISTINCT ON fallback's
/// outer ORDER BY reads the derived table's bare names.
async fn bare_f_on_joined_column_and_distinct_on(pool: &Pool) {
    use rustango::core::{funcs::abs, F};
    seed_articles(pool).await;
    let rows: Vec<Article> = Article::objects()
        .select_related("editor")
        .order_by_expr(F("name"), false)
        .fetch(pool)
        .await
        .expect("bare F on a joined column");
    assert_eq!(rows.len(), 2);
    let rows: Vec<Article> = Article::objects()
        .filter("editor__name__isnull", false)
        .distinct_on(&["title"])
        .order_by(&[("title", false)])
        .order_by_expr(abs(F("id")), false)
        .fetch(pool)
        .await
        .expect("distinct_on under a join");
    assert_eq!(article_ids(&rows), vec![2]);
}

/// Past every backend's bind cap: 33k rows x 2 binds, 70k `IN` keys.
const ROWS: i64 = 33_000;

async fn bulk_update_past_the_bind_cap(pool: &Pool) {
    let rows: Vec<Vec<SqlValue>> = (0..ROWS).map(|i| vec![i.into(), 0_i64.into()]).collect();
    bulk_insert_pool(
        &BulkInsertQuery::new(Row::SCHEMA, vec!["id", "n"], rows),
        pool,
    )
    .await
    .expect("seed");
    let objs: Vec<Row> = (0..ROWS).map(|id| Row { id, n: 7 }).collect();
    let n = Row::bulk_update(&objs, &["n"], pool)
        .await
        .expect("bulk_update batches under the bind cap");
    assert_eq!(n, ROWS as u64);
    let sevens = Row::objects().filter("n", 7_i64).count(pool).await.unwrap();
    assert_eq!(sevens, ROWS);
}

async fn in_bulk_past_the_bind_cap(pool: &Pool) {
    seed_rows(pool, (0..10).chain([69_999])).await;
    let got = Row::objects()
        .in_bulk(Row::id, 0..70_000_i64, |r| r.id, pool)
        .await
        .expect("in_bulk batches its IN list");
    assert_eq!(got.len(), 11);
    assert!(got.contains_key(&69_999), "a key in the last batch");
}

/// Rows with `n = id`.
async fn seed_rows(pool: &Pool, ids: impl Iterator<Item = i64>) {
    let rows: Vec<Vec<SqlValue>> = ids.map(|i| vec![i.into(), i.into()]).collect();
    bulk_insert_pool(
        &BulkInsertQuery::new(Row::SCHEMA, vec!["id", "n"], rows),
        pool,
    )
    .await
    .expect("seed rows");
}

/// `n IN (..)` over `count` values, so the queryset carries `count` binds.
fn carrying(count: i64) -> rustango::query::QuerySet<Row> {
    let vals: Vec<SqlValue> = (0..count).map(SqlValue::from).collect();
    Row::objects().filter_op("n", Op::In, SqlValue::List(vals))
}

/// The chunk budget leaves room for the binds the queryset already has.
async fn in_bulk_beside_carried_binds(pool: &Pool) {
    seed_rows(pool, (0..10).chain([49_999])).await;
    let got = carrying(20_000)
        .in_bulk(Row::id, 0..50_000_i64, |r| r.id, pool)
        .await
        .expect("chunks fit beside the queryset's own binds");
    assert_eq!(
        got.len(),
        10,
        "id 49_999 has n = 49_999, outside the filter"
    );
}

/// A queryset whose own binds fill the cap cannot take any keys.
async fn carried_binds_alone_over_the_cap_are_refused(pool: &Pool) {
    // A NULL keeps the list one bind per value on PG too (no `= ANY`).
    let mut vals: Vec<SqlValue> = (0..70_000_i64).map(SqlValue::from).collect();
    vals.push(SqlValue::Null);
    let err = Row::objects()
        .filter_op("n", Op::In, SqlValue::List(vals))
        .in_bulk(Row::id, [1_i64], |r| r.id, pool)
        .await
        .expect_err("no room for an IN list");
    assert!(
        matches!(err, ExecError::InListUnsplittable { max: 0, .. }),
        "{err}"
    );
}

/// A sliced queryset cannot be batched (the limit would apply per batch),
/// so its keys go in one list bind on every backend and the slice applies once.
async fn sliced_in_bulk_past_the_bind_cap_binds_once(pool: &Pool) {
    seed_rows(pool, 0..10).await;
    let sliced = [
        ("limit", Row::objects().limit(5), 5),
        ("offset", Row::objects().offset(5), 5),
    ];
    for (what, qs, want) in sliced {
        let got = qs
            .in_bulk(Row::id, 0..70_000_i64, |r| r.id, pool)
            .await
            .unwrap_or_else(|e| panic!("{what}: one list bind: {e}"));
        assert_eq!(got.len(), want, "{what}");
    }
    // The key list would filter the first queryset only.
    let err = Row::objects()
        .limit(5)
        .union(Row::objects())
        .in_bulk(Row::id, 0..70_000_i64, |r| r.id, pool)
        .await
        .expect_err("keys after a set operation");
    assert!(
        matches!(
            err,
            ExecError::Query(rustango::core::QueryError::AfterSetOperation { .. })
        ),
        "{err}"
    );
}

const KEYS: i64 = 70_000;

fn day(i: i64) -> chrono::NaiveDate {
    chrono::NaiveDate::from_ymd_opt(1800, 1, 1).unwrap() + chrono::Duration::days(i)
}

fn days(ids: impl Iterator<Item = i64>) -> Vec<chrono::NaiveDate> {
    ids.map(day).collect()
}

/// `Dated` rows with `day = day(id)`.
async fn seed_dated(pool: &Pool, ids: impl Iterator<Item = i64>) {
    let rows: Vec<Vec<SqlValue>> = ids.map(|i| vec![i.into(), day(i).into()]).collect();
    bulk_insert_pool(
        &BulkInsertQuery::new(Dated::SCHEMA, vec!["id", "day"], rows),
        pool,
    )
    .await
    .expect("seed dated");
}

/// The tests below rely on date keys binding one each: if a list form ever
/// takes them, they no longer reach the batching path and must change.
async fn expanded_keys_stay_one_bind_each(pool: &Pool) {
    let q = Dated::objects()
        .filter(
            "day__in",
            SqlValue::List(days(0..3).into_iter().map(Into::into).collect()),
        )
        .compile()
        .unwrap();
    assert_eq!(pool.dialect().compile_select(&q).unwrap().params().len(), 3);
}

/// Past the cap the keys split into batches; a key in the last batch is found.
async fn expanded_in_bulk_past_the_bind_cap(pool: &Pool) {
    seed_dated(pool, (0..10).chain([KEYS - 1])).await;
    let got = Dated::objects()
        .in_bulk(Dated::day, days(0..KEYS), |d| d.day, pool)
        .await
        .expect("in_bulk batches its IN list");
    assert_eq!(got.len(), 11);
    assert!(got.contains_key(&day(KEYS - 1)), "a key in the last batch");
}

/// Each batch leaves room for the binds the queryset already carries.
async fn expanded_in_bulk_beside_carried_binds(pool: &Pool) {
    seed_dated(pool, (0..10).chain([49_999])).await;
    // A NULL keeps the queryset's own list one bind per value everywhere.
    let mut ids: Vec<SqlValue> = (0..20_000_i64).map(SqlValue::from).collect();
    ids.push(SqlValue::Null);
    let got = Dated::objects()
        .filter_op("id", Op::In, SqlValue::List(ids))
        .in_bulk(Dated::day, days(0..50_000), |d| d.day, pool)
        .await
        .expect("batches fit beside the queryset's own binds");
    assert_eq!(got.len(), 10, "id 49_999 is outside the id filter");
}

/// Batching would apply a limit or offset per batch, so it is refused.
async fn expanded_sliced_in_bulk_is_refused(pool: &Pool) {
    let sliced = [
        ("limit", Dated::objects().limit(5)),
        ("offset", Dated::objects().offset(5)),
        (
            "head limit",
            Dated::objects().limit(5).union(Dated::objects()),
        ),
        (
            "head offset",
            Dated::objects().offset(5).union(Dated::objects()),
        ),
    ];
    for (what, qs) in sliced {
        let err = qs
            .in_bulk(Dated::day, days(0..KEYS), |d| d.day, pool)
            .await
            .expect_err(what);
        assert!(
            matches!(err, ExecError::InListUnsplittable { keys: 70_000, .. }),
            "{what}: {err}"
        );
    }
}

/// A `NOT IN` cannot split: past the cap it is refused, unless dropping
/// duplicates makes it fit. An `IN` list outside the split shortcuts too.
async fn expanded_where_not_in_past_the_bind_cap(pool: &Pool) {
    seed_dated(pool, 1..=3).await;
    let ids = |rows: Vec<Dated>| {
        let mut v: Vec<i64> = rows.iter().map(|d| d.id).collect();
        v.sort_unstable();
        v
    };
    let left = Dated::objects()
        .where_(Dated::day.not_in(vec![day(2); KEYS as usize]))
        .fetch(pool)
        .await
        .expect("duplicates fit");
    assert_eq!(ids(left), [1, 3]);
    let err = Dated::objects()
        .where_(Dated::day.not_in(days(3..KEYS + 3)))
        .fetch(pool)
        .await
        .expect_err("past the bind cap");
    assert!(
        matches!(err, ExecError::InListUnsplittable { .. }),
        "{err:?}"
    );
    let err = Dated::objects()
        .where_(Dated::day.is_in(days(3..KEYS + 3)))
        .count(pool)
        .await
        .expect_err("past the bind cap");
    assert!(
        matches!(err, ExecError::InListUnsplittable { .. }),
        "{err:?}"
    );
}

/// Prefetch past the cap by a date FK column: batched, and a limited child
/// queryset is refused.
async fn expanded_prefetch_past_the_bind_cap(pool: &Pool) {
    seed_dated(pool, 0..KEYS).await;
    for (id, at) in [(1, 0), (2, KEYS - 1)] {
        DatedKid {
            id,
            dated: ForeignKey::new(day(at)),
        }
        .insert(pool)
        .await
        .expect("kid");
    }
    let all = fetch_with_prefetch::<Dated, DatedKid>(Dated::objects(), "dated", pool)
        .await
        .expect("prefetch batches its IN list");
    assert_eq!(all.len(), KEYS as usize);
    let last = all
        .iter()
        .find(|(d, _)| d.id == KEYS - 1)
        .map(|(_, k)| k.len());
    assert_eq!(last, Some(1), "a child of a parent in the last batch");
    let limited = DatedKid::objects().limit(1);
    let got =
        fetch_with_prefetch_filtered::<Dated, DatedKid>(Dated::objects(), "dated", limited, pool)
            .await;
    assert!(
        matches!(got, Err(ExecError::InListUnsplittable { .. })),
        "a limited child queryset over the cap is refused"
    );
}

/// A union of `select_related` branches takes an outer ORDER BY.
async fn ordered_union_of_select_related(pool: &Pool) {
    seed_rows(pool, 1..3).await;
    for (id, row) in [(2, 1), (4, 2), (6, 1)] {
        Child {
            id,
            row: ForeignKey::new(row),
        }
        .insert(pool)
        .await
        .expect("child");
    }
    let kid = |id: i64| Child::objects().select_related("row").filter("id", id);
    let kids: Vec<Child> = kid(2)
        .union(kid(4))
        .order_by(&[("id", true)])
        .fetch(pool)
        .await
        .expect("ordered union of select_related");
    let got: Vec<(i64, Option<i64>)> = kids
        .iter()
        .map(|c| (c.id, c.row.value().map(|r| r.n)))
        .collect();
    assert_eq!(got, [(4, Some(2)), (2, Some(1))]);
}

/// 33k parents: past SQLite's budget, which is the smallest.
async fn prefetch_past_the_bind_cap(pool: &Pool) {
    seed_rows(pool, 0..ROWS).await;
    for (id, row) in [(1, 0), (2, ROWS - 1)] {
        Child {
            id,
            row: ForeignKey::new(row),
        }
        .insert(pool)
        .await
        .expect("child");
    }
    let kids_of_last = |groups: Vec<(Row, Vec<Child>)>| {
        assert_eq!(groups.len(), ROWS as usize);
        groups
            .into_iter()
            .find(|(p, _)| p.id == ROWS - 1)
            .map(|(_, kids)| kids.len())
    };
    let all = fetch_with_prefetch::<Row, Child>(Row::objects(), "row", pool)
        .await
        .expect("prefetch batches its IN list");
    assert_eq!(kids_of_last(all), Some(1));
    let ordered = Child::objects().order_by(&[("id", false)]);
    let filtered = fetch_with_prefetch_filtered::<Row, Child>(Row::objects(), "row", ordered, pool)
        .await
        .expect("filtered prefetch batches its IN list");
    assert_eq!(kids_of_last(filtered), Some(1));

    // One list bind on every backend, so the limit applies once.
    let limited = Child::objects().limit(1);
    let got = fetch_with_prefetch_filtered::<Row, Child>(Row::objects(), "row", limited, pool)
        .await
        .expect("a limited child queryset takes one list bind");
    assert_eq!(got.iter().map(|(_, kids)| kids.len()).sum::<usize>(), 1);
}

/// A parent the parent query returns twice gets its children on each copy.
async fn prefetch_fills_every_copy_of_a_parent(pool: &Pool) {
    use rustango::core::{joins::aliased, Join, WhereExpr};
    seed_rows(pool, 1..3).await;
    for id in [1, 2] {
        Child {
            id,
            row: ForeignKey::new(1),
        }
        .insert(pool)
        .await
        .expect("child");
    }
    // One parent row per child.
    let parents = || {
        Row::objects().join(Join::inner(
            Child::SCHEMA,
            "kid",
            WhereExpr::ExprCompare {
                lhs: aliased("kid", "row"),
                op: Op::Eq,
                rhs: aliased(Row::SCHEMA.table, "id"),
            },
        ))
    };
    let check = |groups: Vec<(Row, Vec<Child>)>| {
        let kids: Vec<(i64, usize)> = groups.iter().map(|(p, k)| (p.id, k.len())).collect();
        assert_eq!(kids, [(1, 2), (1, 2)], "on {}", pool.dialect().name());
    };
    check(
        fetch_with_prefetch::<Row, Child>(parents(), "row", pool)
            .await
            .expect("prefetch"),
    );
    check(
        fetch_with_prefetch_filtered::<Row, Child>(parents(), "row", Child::objects(), pool)
            .await
            .expect("filtered prefetch"),
    );
}

/// A child FK `on` a unique column is matched by that column, not the pk.
/// `reverse_has` helpers on a non-PK target filter on that column, as the
/// EXISTS form joins on it.
async fn reverse_has_helpers_follow_self_pk_column(pool: &Pool) {
    for (id, code) in [(1, "b"), (2, "a")] {
        Shop {
            id,
            code: code.into(),
        }
        .insert(pool)
        .await
        .expect("shop");
    }
    for (id, code) in [(10, "a"), (11, "a"), (12, "b")] {
        Item {
            id,
            shop: ForeignKey::new(code.to_owned()),
        }
        .insert(pool)
        .await
        .expect("item");
    }
    let shop = Shop {
        id: 1,
        code: "b".into(),
    };
    assert_eq!(shop.items_count(pool).await.unwrap(), 1);
    let ids: Vec<i64> = shop
        .items_fetch(pool)
        .await
        .unwrap()
        .iter()
        .map(|i| i.id)
        .collect();
    assert_eq!(ids, [12]);
    let with: Vec<i64> = Shop::objects()
        .where_raw(Shop::items_exists_expr())
        .fetch(pool)
        .await
        .unwrap()
        .iter()
        .map(|s| s.id)
        .collect();
    assert_eq!(with.len(), 2);
}

/// A trashed thread is hidden from the generated `whereHas` helpers and
/// bridges no replies, as `where_has` and the count already treat it.
async fn relation_helpers_hide_trashed_rows(pool: &Pool) {
    Forum { id: 1 }.insert(pool).await.expect("forum");
    let mut thread = Thread {
        id: 1,
        forum_id: ForeignKey::new(1),
        deleted_at: None,
    };
    thread.insert(pool).await.expect("thread");
    Reply {
        id: 1,
        thread_id: ForeignKey::new(1),
    }
    .insert(pool)
    .await
    .expect("reply");
    thread.soft_delete(pool).await.expect("trash");
    let forum = Forum { id: 1 };
    assert_eq!(forum.threads_count(pool).await.unwrap(), 0);
    let ids = |rows: Vec<Forum>| rows.iter().map(|f| f.id).collect::<Vec<_>>();
    let has = Forum::objects().where_raw(Forum::threads_exists_expr());
    assert_eq!(ids(has.fetch(pool).await.unwrap()), Vec::<i64>::new());
    let lacks = Forum::objects().where_raw(Forum::threads_not_exists_expr());
    assert_eq!(ids(lacks.fetch(pool).await.unwrap()), [1]);
    assert!(forum.replies_through_fetch(pool).await.unwrap().is_empty());
}

async fn prefetch_matches_an_fk_on_a_unique_column(pool: &Pool) {
    for (id, code) in [(1, "b"), (2, "a")] {
        Shop {
            id,
            code: code.into(),
        }
        .insert(pool)
        .await
        .expect("shop");
    }
    for (id, code) in [(10, "a"), (11, "a"), (12, "b")] {
        Item {
            id,
            shop: ForeignKey::new(code.to_owned()),
        }
        .insert(pool)
        .await
        .expect("item");
    }
    let ids = |rows: Vec<(Shop, Vec<Item>)>| -> Vec<(i64, Vec<i64>)> {
        let mut out: Vec<(i64, Vec<i64>)> = rows
            .into_iter()
            .map(|(s, kids)| {
                let mut k: Vec<i64> = kids.iter().map(|i| i.id).collect();
                k.sort_unstable();
                (s.id, k)
            })
            .collect();
        out.sort_unstable();
        out
    };
    let want = vec![(1, vec![12]), (2, vec![10, 11])];
    let all = fetch_with_prefetch::<Shop, Item>(Shop::objects(), "shop", pool)
        .await
        .expect("prefetch");
    assert_eq!(ids(all), want);
    let filtered =
        fetch_with_prefetch_filtered::<Shop, Item>(Shop::objects(), "shop", Item::objects(), pool)
            .await
            .expect("filtered prefetch");
    assert_eq!(ids(filtered), want);
}

/// `prefetch_soft` splits its keys too.
async fn prefetch_soft_past_the_bind_cap(pool: &Pool) {
    // Hits in the first and the last batch.
    seed_rows(pool, (0..10).chain([69_999])).await;
    for (id, row) in [(1, 9), (2, 69_999)] {
        Child {
            id,
            row: ForeignKey::new(row),
        }
        .insert(pool)
        .await
        .expect("child");
    }
    let keys: Vec<i64> = (0..70_000).collect();
    let grouped = rustango::orm::contenttypes::prefetch_soft::<Child, _>(pool, &keys, "row", |c| {
        *c.row.key()
    })
    .await
    .expect("prefetch_soft batches its IN list");
    assert_eq!(grouped.get(&9).map(Vec::len), Some(1));
    assert_eq!(grouped.get(&69_999).map(Vec::len), Some(1));
}

/// A failing later batch rolls back the earlier ones.
async fn bulk_update_is_all_or_none(pool: &Pool) {
    let rows: Vec<Vec<SqlValue>> = (0..ROWS).map(|i| vec![i.into(), i.into()]).collect();
    bulk_insert_pool(
        &BulkInsertQuery::new(Uniq::SCHEMA, vec!["id", "n"], rows),
        pool,
    )
    .await
    .expect("seed");
    // The last two rows land in the last batch and collide on `n`.
    let objs: Vec<Uniq> = (0..ROWS)
        .map(|id| Uniq {
            id,
            n: if id >= ROWS - 2 { -1 } else { id + 1_000_000 },
        })
        .collect();
    Uniq::bulk_update(&objs, &["n"], pool)
        .await
        .expect_err("the last batch breaks the unique key");
    let moved = Uniq::objects()
        .filter("n__gte", 1_000_000_i64)
        .count(pool)
        .await
        .unwrap();
    assert_eq!(moved, 0, "earlier batches rolled back");
}

/// A self relation's subquery correlates to the outer row, not its own.
/// Cat 1 has children 2 and 3; 2 has child 4. Links: 1->2,
/// 1->3, 2->4.
async fn self_relation_correlates_to_the_outer_row(pool: &Pool) {
    for (id, parent_id) in [(1, None), (2, Some(1)), (3, Some(1)), (4, Some(2))] {
        Cat {
            id,
            parent_id,
            weight: id * 10,
        }
        .insert(pool)
        .await
        .expect("seed cat");
    }
    for (from_id, to_id) in [(1, 2), (1, 3), (2, 4)] {
        let mut l = CatLink {
            id: Auto::default(),
            from_id,
            to_id,
        };
        l.insert(pool).await.expect("seed link");
    }
    let ids = |rows: Vec<Cat>| {
        let mut v: Vec<i64> = rows.into_iter().map(|c| c.id).collect();
        v.sort_unstable();
        v
    };
    let has = Cat::objects().where_has("children").fetch(pool).await;
    assert_eq!(ids(has.expect("where_has")), vec![1, 2]);
    let hasnt = Cat::objects()
        .where_doesnt_have("children")
        .fetch(pool)
        .await;
    assert_eq!(ids(hasnt.expect("where_doesnt_have")), vec![3, 4]);

    let col = |rows: &[std::collections::HashMap<String, SqlValue>], key: &str| {
        let mut v: Vec<(i64, String)> = rows
            .iter()
            .map(|r| match &r["id"] {
                SqlValue::I64(id) => (*id, format!("{:?}", r[key])),
                other => panic!("id: {other:?}"),
            })
            .collect();
        v.sort_unstable();
        v.into_iter().map(|(_, s)| s).collect::<Vec<_>>()
    };
    let counts = Cat::objects()
        .annotate_count("children")
        .fetch(pool)
        .await
        .expect("annotate_count");
    assert_eq!(
        col(&counts, "children_count"),
        ["I64(2)", "I64(1)", "I64(0)", "I64(0)"]
    );
    let sums = Cat::objects()
        .annotate_max("links", "weight")
        .fetch(pool)
        .await
        .expect("annotate_max");
    assert_eq!(
        col(&sums, "links_max_weight"),
        ["I64(30)", "I64(40)", "Null", "Null"]
    );
}

/// M2M target aggregates join on the target's real PK column.
async fn m2m_aggregate_on_a_renamed_target_pk(pool: &Pool) {
    for (number, carat) in [(10, 3), (11, 7), (12, 5)] {
        Gem { number, carat }.insert(pool).await.expect("seed gem");
    }
    for id in [1, 2] {
        Vault { id }.insert(pool).await.expect("seed vault");
    }
    for (vault_id, gem_no) in [(1, 10), (1, 11)] {
        let mut l = VaultGem {
            id: Auto::default(),
            vault_id,
            gem_no,
        };
        l.insert(pool).await.expect("seed link");
    }
    let rows = Vault::objects()
        .annotate_max("gems", "carat")
        .fetch(pool)
        .await
        .expect("annotate_max over a renamed target pk");
    let mut got: Vec<(String, String)> = rows
        .iter()
        .map(|r| {
            (
                format!("{:?}", r["id"]),
                format!("{:?}", r["gems_max_carat"]),
            )
        })
        .collect();
    got.sort_unstable();
    assert_eq!(
        got,
        [
            ("I64(1)".to_owned(), "I64(7)".to_owned()),
            ("I64(2)".to_owned(), "Null".to_owned())
        ]
    );
}

async fn m2m_set_ignores_repeated_ids(pool: &Pool) {
    let post = Post { id: 1 };
    post.tags_m2m()
        .set(&[3_i64, 3, 4], pool)
        .await
        .expect("a repeated id is linked once");
    let mut tags = post.tags_m2m().all::<i64>(pool).await.unwrap();
    tags.sort_unstable();
    assert_eq!(tags, vec![3, 4]);
}

async fn generic_m2m_set_ignores_repeated_ids(pool: &Pool) {
    rustango::orm::contenttypes::ensure_seeded(pool)
        .await
        .expect("seed content types");
    rustango::orm::contenttypes::clear_cache();
    let post = Gpost { id: 1 };
    post.tags_m2m()
        .set(&[3_i64, 3, 4], pool)
        .await
        .expect("a repeated id is linked once");
    let mut tags = post.tags_m2m().all::<i64>(pool).await.unwrap();
    tags.sort_unstable();
    assert_eq!(tags, vec![3, 4]);
}

/// `set` writes only what changed: one link fewer is one statement more than
/// an unchanged set, and the other owner type's links on the pivot stay.
async fn generic_m2m_set_writes_only_the_diff(pool: &Pool) {
    use rustango::sql::query_counter::QueryCounter;
    rustango::orm::contenttypes::ensure_seeded(pool)
        .await
        .expect("seed content types");
    rustango::orm::contenttypes::clear_cache();
    let (post, video) = (Gpost { id: 1 }, Gvideo { id: 1 });
    video.tags_m2m().set(&[1_i64, 2], pool).await.unwrap();
    post.tags_m2m().set(&[1_i64, 2, 3], pool).await.unwrap();
    let counted = |ids: &'static [i64]| {
        let post = post.clone();
        QueryCounter::scope(async move {
            post.tags_m2m().set(ids, pool).await.unwrap();
            QueryCounter::current()
        })
    };
    let same = counted(&[1, 2, 3]).await;
    let fewer = counted(&[1, 2]).await;
    assert_eq!(fewer, same + 1, "only the removal is written");
    let mut tags = post.tags_m2m().all::<i64>(pool).await.unwrap();
    tags.sort_unstable();
    assert_eq!(tags, vec![1, 2]);
    let mut tags = video.tags_m2m().all::<i64>(pool).await.unwrap();
    tags.sort_unstable();
    assert_eq!(tags, vec![1, 2], "the other content type keeps its links");
}

/// The pivot has no unique key, so `add` itself keeps a link from being stored twice.
async fn generic_m2m_add_twice_is_one_link(pool: &Pool) {
    rustango::orm::contenttypes::ensure_seeded(pool)
        .await
        .expect("seed content types");
    rustango::orm::contenttypes::clear_cache();
    let post = Gpost { id: 1 };
    post.tags_m2m().add(7_i64, pool).await.expect("first add");
    post.tags_m2m().add(7_i64, pool).await.expect("second add");
    let tags = post.tags_m2m().all::<i64>(pool).await.unwrap();
    assert_eq!(tags, vec![7], "the second add was a no-op");
}

/// Every delete path takes the owner's generic M2M rows with it, and only its own.
async fn generic_m2m_rows_go_with_their_owner(pool: &Pool) {
    use rustango::core::{CountQuery, SelectQuery};
    rustango::orm::contenttypes::ensure_seeded(pool)
        .await
        .expect("seed content types");
    rustango::orm::contenttypes::clear_cache();
    // Posts 1-7 are deleted below; post 8 stays.
    for id in 1..=8 {
        Gpost { id }.insert(pool).await.expect("post");
        Gpost { id }
            .tags_m2m()
            .set(&[id, 10], pool)
            .await
            .expect("tag post");
    }
    let video = Gvideo { id: 1 };
    video.insert(pool).await.expect("video");
    video
        .tags_m2m()
        .set(&[1_i64], pool)
        .await
        .expect("tag video");
    for id in 1..=3 {
        let mut a = Gaudited {
            id,
            label: "a".into(),
        };
        a.insert(pool).await.expect("audited");
        a.tags_m2m().set(&[id], pool).await.expect("tag audited");
    }

    Gpost { id: 1 }.delete(pool).await.expect("delete_pool");
    Gpost::delete_where("id", 2_i64, pool)
        .await
        .expect("delete_where");
    let mut tx = rustango::sql::transaction_pool(pool).await.expect("tx");
    Gpost { id: 3 }.delete_tx(&mut tx).await.expect("delete_tx");
    tx.commit().await.expect("commit");
    let mut conn = pool.acquire().await.expect("conn");
    Gpost::objects()
        .filter_op("id", Op::Eq, 4_i64)
        .delete_on(&mut conn)
        .await
        .expect("delete_on conn");
    drop(conn);
    Gpost::objects()
        .filter_op("id", Op::Eq, 5_i64)
        .delete_on(pool)
        .await
        .expect("delete_on pool");
    let mut tx = rustango::sql::transaction_pool(pool).await.expect("tx");
    Gpost::objects()
        .filter_op("id", Op::Eq, 6_i64)
        .delete_on(&mut tx)
        .await
        .expect("delete_on tx");
    tx.commit().await.expect("commit");
    // The sqlx-executor delete exists on Postgres only.
    #[cfg(feature = "postgres")]
    #[allow(irrefutable_let_patterns)]
    let deleted = if let Pool::Postgres(pg) = pool {
        Gpost { id: 7 }
            .delete(&pg.clone().into())
            .await
            .expect("pg delete");
        7
    } else {
        6
    };
    #[cfg(not(feature = "postgres"))]
    let deleted = 6;
    Gaudited {
        id: 1,
        label: "a".into(),
    }
    .delete(pool)
    .await
    .expect("audited delete_pool");
    Gaudited::delete_where("id", 2_i64, pool)
        .await
        .expect("audited delete_where");

    for id in 1..=deleted {
        let links = Gpost { id }.tags_m2m().all::<i64>(pool).await.unwrap();
        assert!(links.is_empty(), "post {id}'s links outlive it: {links:?}");
    }
    let mut kept = Gpost { id: 8 }.tags_m2m().all::<i64>(pool).await.unwrap();
    kept.sort_unstable();
    assert_eq!(kept, vec![8, 10], "a live post lost its links");
    for id in 1..=2 {
        let a = Gaudited {
            id,
            label: "a".into(),
        };
        let links = a.tags_m2m().all::<i64>(pool).await.unwrap();
        assert!(
            links.is_empty(),
            "audited {id}'s links outlive it: {links:?}"
        );
    }
    assert_eq!(video.tags_m2m().all::<i64>(pool).await.unwrap(), vec![1]);
    let rows =
        rustango::sql::count_rows_pool(&CountQuery::from_select(SelectQuery::new(TAGGABLES)), pool)
            .await
            .unwrap();
    // Post 8's two, the video's, audited 3's, and post 7's two off Postgres.
    assert_eq!(rows, if deleted == 7 { 4 } else { 6 });
}

/// `truncate` clears the owner's generic M2M rows, so a reused id starts bare.
async fn generic_m2m_rows_go_with_truncate(pool: &Pool) {
    rustango::orm::contenttypes::ensure_seeded(pool)
        .await
        .expect("seed content types");
    rustango::orm::contenttypes::clear_cache();
    let video = Gvideo { id: 1 };
    video.insert(pool).await.expect("video");
    video
        .tags_m2m()
        .set(&[1_i64], pool)
        .await
        .expect("tag video");
    for id in 1..=2 {
        Gpost { id }.insert(pool).await.expect("post");
        Gpost { id }
            .tags_m2m()
            .set(&[id, 10], pool)
            .await
            .expect("tag post");
        let mut a = Gaudited {
            id,
            label: "a".into(),
        };
        a.insert(pool).await.expect("audited");
        a.tags_m2m().set(&[id], pool).await.expect("tag audited");
    }

    Gpost::truncate(pool).await.expect("truncate");
    Gaudited::truncate(pool).await.expect("audited truncate");

    // Reuse id 1, as a restarted identity or a reused rowid would.
    let post = Gpost { id: 1 };
    post.insert(pool).await.expect("post again");
    let links = post.tags_m2m().all::<i64>(pool).await.unwrap();
    assert!(links.is_empty(), "a new post inherits old links: {links:?}");
    let mut a = Gaudited {
        id: 1,
        label: "a".into(),
    };
    a.insert(pool).await.expect("audited again");
    let links = a.tags_m2m().all::<i64>(pool).await.unwrap();
    assert!(
        links.is_empty(),
        "a new audited row inherits old links: {links:?}"
    );
    assert_eq!(video.tags_m2m().all::<i64>(pool).await.unwrap(), vec![1]);
}

async fn prefetch_generic_keeps_i32_pks(pool: &Pool) {
    use rustango::orm::contenttypes::{self, ContentType};
    contenttypes::ensure_seeded(pool)
        .await
        .expect("seed content types");
    let mut badge = Badge {
        id: Auto::default(),
        label: "gold".into(),
    };
    badge.insert(pool).await.expect("badge");
    let pk = i64::from(*badge.id.get().expect("pk"));
    let ct = ContentType::for_model::<Badge>(pool)
        .await
        .unwrap()
        .expect("badge ct");
    let ct_id = *ct.id.get().expect("ct id");
    // A badge past the 70k filler keys, so a hit lands in the last batch.
    Badge {
        id: Auto::from(200_000),
        label: "last".into(),
    }
    .insert(pool)
    .await
    .expect("last badge");
    // 70k pairs: past every backend's bind cap.
    let pairs: Vec<(i64, i64)> = (100_000..170_000)
        .map(|p| (ct_id, p))
        .chain([(ct_id, pk), (ct_id, 200_000)])
        .collect();
    let map = contenttypes::prefetch_generic::<Badge>(pool, &pairs)
        .await
        .expect("prefetch_generic");
    assert_eq!(
        map.get(&(ct_id, pk)).map(|b| b.label.as_str()),
        Some("gold")
    );
    assert_eq!(
        map.get(&(ct_id, 200_000)).map(|b| b.label.as_str()),
        Some("last")
    );
}

/// A generic-FK prefetch filters by the PK field, not its renamed column.
async fn prefetch_generic_on_a_renamed_pk_column(pool: &Pool) {
    use rustango::orm::contenttypes::{self, ContentType};
    contenttypes::ensure_seeded(pool)
        .await
        .expect("seed content types");
    Ledger {
        number: 7,
        label: "seven".into(),
    }
    .insert(pool)
    .await
    .expect("ledger");
    let ct = ContentType::for_model::<Ledger>(pool)
        .await
        .unwrap()
        .expect("ledger ct");
    let ct_id = *ct.id.get().expect("ct id");
    let map = contenttypes::prefetch_generic::<Ledger>(pool, &[(ct_id, 7)])
        .await
        .expect("prefetch_generic");
    assert_eq!(
        map.get(&(ct_id, 7)).map(|l| l.label.as_str()),
        Some("seven")
    );
}

/// `prefetch_reverse_generic_for` splits its parent keys too (#2318).
async fn prefetch_reverse_generic_past_the_bind_cap(pool: &Pool) {
    use rustango::orm::contenttypes::{self, ContentType};
    contenttypes::ensure_seeded(pool)
        .await
        .expect("seed content types");
    let ct = ContentType::for_model::<Row>(pool)
        .await
        .unwrap()
        .expect("row ct");
    let ct_id = *ct.id.get().expect("ct id");
    let other = ContentType::for_model::<Badge>(pool)
        .await
        .unwrap()
        .expect("badge ct");
    let other_ct = *other.id.get().expect("other ct id");
    // Hits in the first and the last batch; note 3 is a badge's, not a row's.
    for (id, ct_id, object_pk) in [(1, ct_id, 9), (2, ct_id, 69_999), (3, other_ct, 9)] {
        Note {
            id,
            ct_id,
            object_pk,
        }
        .insert(pool)
        .await
        .expect("note");
    }
    let keys: Vec<i64> = (0..70_000).collect();
    let grouped =
        contenttypes::prefetch_reverse_generic_for::<Row>(pool, Note::SCHEMA, &keys, None)
            .await
            .expect("prefetch_reverse_generic_for batches its IN list");
    assert_eq!(grouped.get(&9).map(Vec::len), Some(1));
    assert_eq!(grouped.get(&69_999).map(Vec::len), Some(1));
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        null_fk_select_related_skips_the_row,
        null_fk_multihop_select_related,
        null_fk_order_by_relation,
        dangling_fk_select_related_fails,
        shared_first_hop_joins_once,
        sibling_chains_under_one_hop_both_load,
        sibling_chains_three_levels_both_load,
        null_fk_on_a_deeper_hop,
        isnull_across_a_null_fk,
        bare_columns_qualified_under_joins,
        filter_joins_project_nothing,
        none_filter_is_null,
        distinct_order_by_relation,
        relation_filter_on_tx_and_executor,
        bare_f_on_joined_column_and_distinct_on,
        bulk_update_past_the_bind_cap,
        in_bulk_past_the_bind_cap,
        sliced_in_bulk_past_the_bind_cap_binds_once,
        in_bulk_beside_carried_binds,
        carried_binds_alone_over_the_cap_are_refused,
        prefetch_past_the_bind_cap,
        expanded_keys_stay_one_bind_each,
        expanded_in_bulk_past_the_bind_cap,
        expanded_in_bulk_beside_carried_binds,
        expanded_sliced_in_bulk_is_refused,
        expanded_where_not_in_past_the_bind_cap,
        expanded_prefetch_past_the_bind_cap,
        ordered_union_of_select_related,
        prefetch_fills_every_copy_of_a_parent,
        prefetch_soft_past_the_bind_cap,
        prefetch_matches_an_fk_on_a_unique_column,
        reverse_has_helpers_follow_self_pk_column,
        relation_helpers_hide_trashed_rows,
        bulk_update_is_all_or_none,
        m2m_set_ignores_repeated_ids,
        m2m_aggregate_on_a_renamed_target_pk,
        self_relation_correlates_to_the_outer_row,
        generic_m2m_add_twice_is_one_link,
        generic_m2m_set_ignores_repeated_ids,
        generic_m2m_set_writes_only_the_diff,
        generic_m2m_rows_go_with_their_owner,
        generic_m2m_rows_go_with_truncate,
        prefetch_generic_keeps_i32_pks,
        prefetch_generic_on_a_renamed_pk_column,
        prefetch_reverse_generic_past_the_bind_cap,
    ],
}
