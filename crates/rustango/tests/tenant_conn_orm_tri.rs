//! A held `TenantConn` runs prefetches and raw SQL on its own tenant only.
//! Both tenants hold rows with the same ids, so a read on the wrong
//! tenant shows up as wrong rows, not as missing ones.

#![cfg(all(feature = "tenancy", feature = "testkit"))]

use rustango::core::Model as _;
use rustango::sql::{
    fetch_with_prefetch_related_on, raw_execute_on, raw_query_on, ForeignKey, ReusableExecutor,
    SqlExecutor,
};
use rustango::tenancy::{TenantConn, TenantDb};
use rustango::testkit::two_tenants::{Side, TwoTenants};
use rustango::Model;

#[derive(Model, Debug, Clone)]
#[rustango(table = "tco_shop")]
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
#[rustango(table = "tco_item")]
pub struct Item {
    #[rustango(primary_key)]
    pub id: i64,
    #[rustango(max_length = 16)]
    pub shop: ForeignKey<Shop, String, rustango::col!(Shop::code)>,
}

/// A: shop 1 `zz` with items 1, 2. B: shop 1 `zz` with item 3, shop 2 `bb` with item 4.
async fn seed<DB: TenantDb>(tt: &TwoTenants<DB>) {
    tt.create_tables(&[Shop::SCHEMA, Item::SCHEMA])
        .await
        .unwrap();
    let shops: [(Side, &[(i64, &str)]); 2] =
        [(Side::A, &[(1, "zz")]), (Side::B, &[(1, "zz"), (2, "bb")])];
    for (side, rows) in shops {
        let pool = tt.pool(side).await.unwrap();
        for (id, code) in rows {
            Shop {
                id: *id,
                code: (*code).into(),
            }
            .insert(&pool)
            .await
            .unwrap();
        }
    }
    let items: [(Side, &[(i64, &str)]); 2] = [
        (Side::A, &[(1, "zz"), (2, "zz")]),
        (Side::B, &[(3, "zz"), (4, "bb")]),
    ];
    for (side, rows) in items {
        let pool = tt.pool(side).await.unwrap();
        for (id, shop) in rows {
            Item {
                id: *id,
                shop: ForeignKey::new((*shop).to_owned()),
            }
            .insert(&pool)
            .await
            .unwrap();
        }
    }
}

/// `(shop id, sorted item ids)` per shop, through `side`'s held connection.
async fn shops_on<DB: TenantDb>(tt: &TwoTenants<DB>, side: Side) -> Vec<(i64, Vec<i64>)>
where
    for<'a> &'a mut TenantConn<DB>: ReusableExecutor + SqlExecutor<'a>,
{
    let mut conn = tt.conn(side).await.unwrap();
    let rows: Vec<(Shop, Vec<Item>)> = fetch_with_prefetch_related_on(
        Shop::objects().order_by(&[("id", false)]),
        "items",
        &mut conn,
    )
    .await
    .unwrap();
    rows.into_iter()
        .map(|(s, items)| {
            let mut ids: Vec<i64> = items.iter().map(|i| i.id).collect();
            ids.sort_unstable();
            (s.id, ids)
        })
        .collect()
}

async fn a_prefetch_on_a_tenant_conn_reads_that_tenant<DB: TenantDb>(tt: &TwoTenants<DB>)
where
    for<'a> &'a mut TenantConn<DB>: ReusableExecutor + SqlExecutor<'a>,
{
    seed(tt).await;
    assert_eq!(shops_on(tt, Side::A).await, vec![(1, vec![1, 2])]);
    assert_eq!(
        shops_on(tt, Side::B).await,
        vec![(1, vec![3]), (2, vec![4])]
    );
}

async fn item_ids_on<DB: TenantDb>(tt: &TwoTenants<DB>, side: Side) -> Vec<i64>
where
    for<'a> &'a mut TenantConn<DB>: SqlExecutor<'a>,
{
    let mut conn = tt.conn(side).await.unwrap();
    let sql = format!(
        "SELECT {} FROM {} ORDER BY 1",
        (&mut conn).dialect().quote_ident("id"),
        (&mut conn).dialect().quote_ident(Item::SCHEMA.table),
    );
    let rows: Vec<(i64,)> = raw_query_on(&sql, Vec::new(), &mut conn).await.unwrap();
    rows.into_iter().map(|r| r.0).collect()
}

async fn raw_sql_on_a_tenant_conn_stays_in_that_tenant<DB: TenantDb>(tt: &TwoTenants<DB>)
where
    for<'a> &'a mut TenantConn<DB>: SqlExecutor<'a>,
{
    seed(tt).await;
    let mut conn = tt.conn(Side::B).await.unwrap();
    let d = (&mut conn).dialect();
    let sql = format!(
        "DELETE FROM {} WHERE {} = 1 OR {} = 3",
        d.quote_ident(Item::SCHEMA.table),
        d.quote_ident("id"),
        d.quote_ident("id"),
    );
    let deleted = raw_execute_on(&sql, Vec::new(), &mut conn).await.unwrap();
    drop(conn);
    assert_eq!(deleted, 1, "only B's item 3 matches on B");
    assert_eq!(item_ids_on(tt, Side::A).await, vec![1, 2]);
    assert_eq!(item_ids_on(tt, Side::B).await, vec![4]);
}

rustango::two_tenants_test! {
    scenarios: [
        a_prefetch_on_a_tenant_conn_reads_that_tenant,
        raw_sql_on_a_tenant_conn_stays_in_that_tenant,
    ],
}
