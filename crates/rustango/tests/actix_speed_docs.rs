//! Backing test for `docs/actix-web.md` and `docs/speed-tuning.md`.
//!
//! The actix page: the Rustango half of its shop (pool tuning first, the
//! model, list, create, a cart kept in `DatabaseCache`, the pool-free migrate
//! verbs) on in-memory SQLite. actix-web is not a dependency here.
//! The speed page: the settings and the scaffolded mimalloc lines it cites.
//!
//! Run: `cargo test -p rustango --features sqlite,cache --test actix_speed_docs`

#![cfg(all(feature = "sqlite", feature = "cache"))]

use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Utc};
use rustango::cache::{Cache, DatabaseCache};
use rustango::prelude::*;
use rustango::sql::{configure_pools, Pool, PoolTuning};

#[derive(Model, Clone, Debug, serde::Serialize)]
#[rustango(table = "products")]
pub struct Product {
    #[rustango(primary_key)]
    pub id: Auto<i64>,
    #[rustango(max_length = 100)]
    pub name: String,
    pub price_cents: i64,
    #[rustango(auto_now_add)]
    pub created_at: Auto<DateTime<Utc>>,
}

#[derive(Default, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
struct Cart {
    product_ids: Vec<i64>,
}

#[tokio::test]
async fn the_shop_runs_on_the_orm_without_axum() {
    // Step 3: tuning before any pool. Nothing in this binary opened one yet.
    let mut tuning = PoolTuning::default();
    tuning.max_connections = Some(16);
    assert!(
        configure_pools(tuning),
        "the first call installs the tuning"
    );
    assert!(
        !configure_pools(PoolTuning::default()),
        "only the first call counts"
    );

    let pool = Pool::connect("sqlite::memory:").await.unwrap();
    rustango::testkit::create_tables_for::<Product>(&pool)
        .await
        .unwrap();

    // Step 4: create, then list by name.
    for (name, price) in [("Teapot", 1999), ("Mug", 499)] {
        let mut p = Product {
            id: Auto::default(),
            name: name.into(),
            price_cents: price,
            created_at: Auto::default(),
        };
        p.save(&pool).await.unwrap();
        assert!(p.id.get().is_some(), "save fills the id");
    }
    let names: Vec<String> = Product::objects()
        .order_by(Product::name.asc())
        .limit(50)
        .fetch(&pool)
        .await
        .unwrap()
        .into_iter()
        .map(|p| p.name)
        .collect();
    assert_eq!(names, ["Mug", "Teapot"]);
    let teapot = Product::find(1_i64, &pool).await.unwrap().unwrap();
    assert_eq!(serde_json::to_value(&teapot).unwrap()["price_cents"], 1999);
    assert!(Product::find(999_i64, &pool).await.unwrap().is_none());

    // The speed page, "Ask once, not in a loop": both ways give the same rows.
    let ids = vec![1_i64, 2, 999];
    let mut one_by_one = Vec::new();
    for id in &ids {
        let found = Product::objects().where_(Product::id.eq(*id));
        one_by_one.extend(found.fetch(&pool).await.unwrap());
    }
    let mut at_once = Product::objects()
        .where_(Product::id.is_in(ids))
        .fetch(&pool)
        .await
        .unwrap();
    at_once.sort_by_key(|p| p.id.get().copied());
    let names = |rows: &[Product]| rows.iter().map(|p| p.name.clone()).collect::<Vec<_>>();
    assert_eq!(names(&at_once), ["Teapot", "Mug"]);
    assert_eq!(names(&at_once), names(&one_by_one));
    let none = Product::id.is_in(Vec::<i64>::new());
    let none = Product::objects().where_(none).fetch(&pool).await.unwrap();
    assert!(none.is_empty(), "an empty list matches no row");

    // Step 5: the cart lives in the database cache under a random id.
    let cache = DatabaseCache::new(pool.clone(), "shop_cache");
    cache.ensure_table().await.unwrap();
    let id = uuid::Uuid::new_v4().simple().to_string();
    let cart = Cart {
        product_ids: vec![1],
    };
    let raw = serde_json::to_string(&cart).unwrap();
    cache
        .set(
            &format!("cart:{id}"),
            &raw,
            Some(Duration::from_secs(7 * 24 * 3600)),
        )
        .await
        .unwrap();
    let back = cache.get(&format!("cart:{id}")).await.unwrap().unwrap();
    assert_eq!(serde_json::from_str::<Cart>(&back).unwrap(), cart);
    assert!(cache.get("cart:nobody").await.unwrap().is_none());

    // Step 6: pool-free verbs answer without a database; `dbmigrate` needs `run`.
    let dir = Path::new("migrations");
    let mut out = Vec::new();
    let version = rustango::manage::migrate::run_pool_free(&["version".to_owned()], dir, &mut out);
    assert!(matches!(version, Some(Ok(()))));
    let status = ["dbmigrate".to_owned(), "status".to_owned()];
    assert!(rustango::manage::migrate::run_pool_free(&status, dir, &mut out).is_none());
}

fn repo_file(rel: &str) -> String {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    std::fs::read_to_string(root.join(rel)).unwrap_or_else(|e| panic!("read {rel}: {e}"))
}

#[test]
fn the_speed_page_names_real_settings() {
    assert!(
        !PoolTuning::default().sqlite_memory_stats,
        "memory stats default off"
    );

    let pool_rs = repo_file("crates/rustango/src/sql/pool.rs");
    for env in [
        "RUSTANGO_DB_MAX_CONNECTIONS",
        "RUSTANGO_DB_SQLITE_MEMORY_STATS",
    ] {
        assert!(
            pool_rs.contains(&format!("\"{env}\"")),
            "{env} is not a pool setting"
        );
    }
    let tenancy = repo_file("crates/rustango/src/tenancy/pools.rs");
    assert!(
        tenancy.contains("scoped_pool_max_connections: 3,"),
        "tenant pool default is not 3"
    );
    let sections = repo_file("crates/rustango/src/config/sections.rs");
    assert!(sections.contains("pub access_log: Option<bool>"));

    // `cargo rustango new` turns mimalloc on by default, as the page shows.
    let templates = repo_file("crates/cargo-rustango/src/templates.rs");
    for line in [
        r#"default = ["{default_backend}", "mimalloc"]"#,
        r#"mimalloc = ["dep:mimalloc"]"#,
        "static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;",
    ] {
        assert!(templates.contains(line), "template lost: {line}");
    }
}
