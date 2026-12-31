//! Column types that must round-trip the same on every backend.

#![cfg(any(feature = "postgres", feature = "mysql", feature = "sqlite"))]

use rustango::core::case::case;
use rustango::core::{SelectQuery, SqlValue};
use rustango::orm::audit::{self, AuditLog};
use rustango::prelude::*;
use rustango::sql::{select_rows_as_json, Auto, ExecError, ForeignKey, Pool, SqlError};
use rustango::testkit::matrix;
use rustango::{sql, tri_dialect_test, Model};
use serde_json::json;
use uuid::Uuid;

#[derive(Model, Debug, Clone)]
#[rustango(table = "coltypes_page", app = "column_types_tri")]
pub struct Page {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub body: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "coltypes_token", app = "column_types_tri")]
pub struct Token {
    #[rustango(primary_key)]
    pub id: Uuid,
    pub parent: Option<Uuid>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "coltypes_grant", app = "column_types_tri")]
pub struct Grant {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub token: ForeignKey<Token, Uuid>,
    #[rustango(related_name = "backup_grants")]
    pub backup: Option<ForeignKey<Token, Uuid>>,
}

#[derive(Model, Debug, Clone)]
#[rustango(table = "coltypes_session", app = "column_types_tri")]
pub struct Session {
    #[rustango(primary_key, default_uuid_v7)]
    pub id: Auto<Uuid>,
    #[rustango(max_length = 32)]
    pub label: String,
}

/// A DB-generated UUID PK; its DEFAULT must exist on every backend.
#[derive(Model, Debug, Clone)]
#[rustango(table = "coltypes_voucher", app = "column_types_tri")]
pub struct Voucher {
    #[rustango(auto_uuid)]
    pub id: Auto<Uuid>,
    #[rustango(max_length = 32)]
    pub label: String,
}

#[derive(Model, Debug, Clone)]
#[rustango(
    table = "coltypes_key",
    app = "column_types_tri",
    audit(track = "owner, label")
)]
pub struct Key {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    pub owner: Uuid,
    #[rustango(max_length = 32)]
    pub label: String,
}

const ID: Uuid = uuid::uuid!("6f1c2a4e-9b7d-4c3a-8e21-0d5f4b6a7c89");
const PARENT: Uuid = uuid::uuid!("0d5f4b6a-7c89-4c3a-8e21-6f1c2a4e9b7d");

async fn setup(pool: &Pool) {
    matrix::drop_table(pool, Grant::SCHEMA.table).await;
    matrix::fresh_table::<Page>(pool).await;
    matrix::fresh_table::<Token>(pool).await;
    matrix::fresh_table::<Grant>(pool).await;
    matrix::fresh_table::<Key>(pool).await;
    matrix::fresh_table::<Session>(pool).await;
    audit::ensure_table(pool).await.expect("audit table");
    AuditLog::delete_where("entity_table", Key::SCHEMA.table, pool)
        .await
        .expect("clear audit rows");
}

async fn seed_tokens(pool: &Pool) {
    for (id, parent) in [(ID, Some(PARENT)), (PARENT, None)] {
        Token { id, parent }
            .insert(pool)
            .await
            .expect("insert token");
    }
}

/// MySQL bound a Uuid as 16 raw bytes into its CHAR(36) column.
async fn uuid_fields_round_trip_through_the_orm(pool: &Pool) {
    seed_tokens(pool).await;
    let rows: Vec<Token> = Token::objects()
        .where_(Token::id.eq(ID))
        .fetch(pool)
        .await
        .expect("fetch by uuid");
    assert_eq!(rows.len(), 1, "{}", pool.dialect().name());
    assert_eq!(rows[0].id, ID);
    assert_eq!(rows[0].parent, Some(PARENT));
    let root: Vec<Token> = Token::objects()
        .where_(Token::id.eq(PARENT))
        .fetch(pool)
        .await
        .expect("fetch root");
    assert_eq!(root[0].parent, None, "{}", pool.dialect().name());
}

/// The flat reads decode through `FlatScalar`, not the model's `FromRow`.
async fn uuid_columns_pluck(pool: &Pool) {
    seed_tokens(pool).await;
    let mut pks: Vec<Uuid> = Token::objects().pks(pool).await.expect("pks");
    pks.sort();
    let mut want = vec![ID, PARENT];
    want.sort();
    assert_eq!(pks, want, "{}", pool.dialect().name());
    let parents: Vec<Option<Uuid>> = Token::objects()
        .order_by(&[("parent", false)])
        .pluck::<Option<Uuid>>("parent", pool)
        .await
        .expect("pluck parent");
    assert!(parents.contains(&None) && parents.contains(&Some(PARENT)));
    let pairs: Vec<(Uuid, Option<Uuid>)> = Token::objects()
        .where_(Token::id.eq(ID))
        .pluck_pairs::<Uuid, Option<Uuid>>("id", "parent", pool)
        .await
        .expect("pluck_pairs");
    assert_eq!(pairs, vec![(ID, Some(PARENT))]);
}

async fn auto_uuid_pk_round_trips(pool: &Pool) {
    let mut s = Session {
        id: Auto::default(),
        label: "s".into(),
    };
    s.insert(pool).await.expect("insert session");
    let id = s.id.get().copied().expect("pk set");
    let rows: Vec<Session> = Session::objects().fetch(pool).await.expect("fetch");
    assert_eq!(
        rows[0].id.get().copied(),
        Some(id),
        "{}",
        pool.dialect().name()
    );
}

async fn db_generated_uuid_pk_fills_on_every_backend(pool: &Pool) {
    matrix::fresh_table::<Voucher>(pool).await;
    let d = pool.dialect();
    let insert = format!(
        "INSERT INTO {} ({}) VALUES ('a'), ('b')",
        d.quote_ident(Voucher::SCHEMA.table),
        d.quote_ident("label")
    );
    sql::raw_execute_pool(&insert, Vec::new(), pool)
        .await
        .expect("the DB fills the PK");
    let rows: Vec<Voucher> = Voucher::objects().fetch(pool).await.expect("fetch");
    let ids: std::collections::HashSet<Uuid> =
        rows.iter().filter_map(|v| v.id.get().copied()).collect();
    assert_eq!(ids.len(), 2, "{}: {ids:?}", d.name());
}

async fn uuid_fk_loads_through_select_related(pool: &Pool) {
    seed_tokens(pool).await;
    let mut grant = Grant {
        id: Auto::default(),
        token: ForeignKey::new(ID),
        backup: Some(ForeignKey::new(PARENT)),
    };
    grant.insert(pool).await.expect("insert grant");
    let rows: Vec<Grant> = Grant::objects()
        .select_related("token")
        .fetch(pool)
        .await
        .expect("fetch grants");
    assert_eq!(*rows[0].token.key(), ID);
    assert_eq!(rows[0].backup.as_ref().map(|fk| *fk.key()), Some(PARENT));
    let token = rows[0].token.value().expect("token loaded");
    assert_eq!(token.parent, Some(PARENT), "{}", pool.dialect().name());
}

async fn uuid_cells_decode_as_json(pool: &Pool) {
    seed_tokens(pool).await;
    let fields: Vec<_> = Token::SCHEMA.scalar_fields().collect();
    let mut q = SelectQuery::new(Token::SCHEMA);
    q.order_by = vec![rustango::core::OrderItem::column("parent", false)];
    let rows = select_rows_as_json(&q, &fields, pool)
        .await
        .expect("select_rows_as_json");
    let ids: Vec<&serde_json::Value> = rows.iter().map(|r| &r["id"]).collect();
    assert!(ids.contains(&&json!(ID.to_string())), "{rows:?}");
    assert!(
        rows.iter()
            .any(|r| r["parent"] == json!(PARENT.to_string())),
        "{rows:?}"
    );
}

/// MySQL `TEXT` refused anything past 64 KiB.
async fn unbounded_string_holds_more_than_64_kib(pool: &Pool) {
    let body = "a".repeat(70_000);
    let mut page = Page {
        id: Auto::default(),
        body: body.clone(),
    };
    page.insert(pool).await.expect("insert 70 KB body");
    let rows: Vec<Page> = Page::objects().fetch(pool).await.expect("fetch");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].body.len(), body.len(), "{}", pool.dialect().name());
}

/// The audit diff reads the old value back; an unchanged Uuid is no change.
async fn audit_diff_skips_an_unchanged_uuid(pool: &Pool) {
    let mut key = Key {
        id: Auto::default(),
        owner: ID,
        label: "a".into(),
    };
    key.insert(pool).await.expect("insert key");
    key.label = "b".into();
    key.save(pool).await.expect("save key");
    let pk = key.id.get().expect("pk").to_string();
    let rows = audit::fetch_for_entity(pool, Key::SCHEMA.table, &pk)
        .await
        .expect("audit rows");
    let update = rows
        .iter()
        .find(|r| r.operation == "update")
        .expect("update row");
    assert!(
        update.changes.get("label").is_some(),
        "{:?}",
        update.changes
    );
    assert!(
        update.changes.get("owner").is_none(),
        "{}: {:?}",
        pool.dialect().name(),
        update.changes
    );
}

/// Raw helpers refuse a Postgres-only bind elsewhere instead of panicking.
async fn raw_helpers_refuse_pg_only_values(pool: &Pool) {
    // A raw `List` bind panicked on every backend.
    let list = || vec![SqlValue::List(vec![SqlValue::I64(1)])];
    let sql = format!("SELECT {}", pool.dialect().placeholder(1));
    let r = sql::raw_execute_pool(&sql, list(), pool).await;
    assert!(
        matches!(
            r,
            Err(ExecError::Sql(SqlError::ValueNotSupportedInDialect {
                value: "list",
                ..
            }))
        ),
        "{r:?}"
    );
    if pool.dialect().kind() == rustango::sql::DialectKind::Postgres {
        return;
    }
    fn refused<T>(r: Result<T, ExecError>) -> bool {
        matches!(
            r,
            Err(ExecError::Sql(SqlError::ValueNotSupportedInDialect {
                value: "array",
                ..
            }))
        )
    }
    let arr = || vec![SqlValue::Array(vec![SqlValue::I64(1)])];
    assert!(refused(sql::raw_execute_pool(&sql, arr(), pool).await));
    assert!(refused(
        sql::raw_query_pool::<(i64,)>(&sql, arr(), pool).await
    ));
    let mut tx = sql::transaction_pool(pool).await.expect("tx");
    assert!(refused(sql::raw_execute_tx(&sql, arr(), &mut tx).await));
    assert!(refused(
        sql::raw_query_tx::<(i64,)>(&sql, arr(), &mut tx).await
    ));
}

/// The ORM refuses a `List` left as one bind, as the raw helpers do; it panicked.
async fn orm_refuses_an_unexpanded_list(pool: &Pool) {
    let r = Page::objects()
        .filter("body", SqlValue::List(vec![SqlValue::String("a".into())]))
        .fetch(pool)
        .await;
    assert!(
        matches!(
            r,
            Err(ExecError::Sql(SqlError::ValueNotSupportedInDialect {
                value: "list",
                ..
            }))
        ),
        "{r:?}"
    );
}

/// A CASE of nothing but NULLs has no type of its own; PG took it as text.
async fn a_case_writes_null_to_a_uuid(pool: &Pool) {
    seed_tokens(pool).await;
    let null = case().when(Token::id.eq(ID), SqlValue::Null);
    let n = Token::objects()
        .where_(Token::id.eq(ID))
        .update()
        .set_expr("parent", null)
        .execute(pool)
        .await;
    assert_eq!(n.expect("update with CASE"), 1);
    let rows = Token::objects().where_(Token::id.eq(ID)).fetch(pool).await;
    assert_eq!(rows.expect("fetch")[0].parent, None);
}

tri_dialect_test! {
    setup: setup,
    scenarios: [
        raw_helpers_refuse_pg_only_values,
        orm_refuses_an_unexpanded_list,
        unbounded_string_holds_more_than_64_kib,
        uuid_fields_round_trip_through_the_orm,
        uuid_fk_loads_through_select_related,
        uuid_cells_decode_as_json,
        uuid_columns_pluck,
        auto_uuid_pk_round_trips,
        db_generated_uuid_pk_fills_on_every_backend,
        audit_diff_skips_an_unchanged_uuid,
        a_case_writes_null_to_a_uuid,
    ],
}
