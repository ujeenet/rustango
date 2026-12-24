//! The command `setup`: three shops, their users, and something to buy.

use std::path::Path;
use std::sync::Arc;

use rustango::auth::permissions::{
    assign_role, get_or_create_role, grant_role_perm, Grantor, UserId,
};
use rustango::auth::User;
use rustango::core::tenant::{BackendKind, Org, StorageMode};
use rustango::crypto::random::random_alphanum;
use rustango::manage::CommandContext;
use rustango::prelude::*;
use rustango::sql::{sqlx, LoginPassword, Pool};
use rustango::tenancy::manage::api::{
    create_tenant_if_missing, create_user_if_missing, CreateTenantOpts,
};
use rustango::tenancy::{db_server, DbServerError, DbServerSpec, TenantPools, TlsMode};
use rustango_dynmodels::{
    DynCheck, DynColumn, DynExpr, DynIdent, DynIndex, DynModel, DynModelError, DynModelSpec,
    DynOnDelete, DynOp, DynType, DynValue, TableEditor,
};
use serde_json::{json, Map, Value};

use crate::tables::{self, CATEGORIES, PRODUCTS};

type Failure = Box<dyn std::error::Error + Send + Sync>;
type Pools = TenantPools<sqlx::Postgres>;

/// The database server for shops with a database of their own.
const SERVER: &str = "main";

struct Shop {
    slug: &'static str,
    name: &'static str,
    mode: StorageMode,
    /// Category, then its products: name, price in cents, stock, description.
    goods: &'static [(&'static str, &'static [Good])],
}

type Good = (&'static str, i64, i64, &'static str);

const SHOPS: [Shop; 3] = [
    Shop {
        slug: "acme",
        name: "Acme Garden",
        mode: StorageMode::Schema,
        goods: &[
            (
                "Tools",
                &[
                    ("Hand shovel", 1290, 40, "Steel blade, wooden handle."),
                    ("Garden fork", 2450, 18, "Four strong teeth for heavy soil."),
                    ("Pruning shears", 1999, 25, "Cuts branches up to 2 cm."),
                    ("Leaf rake", 1575, 30, "Wide and light."),
                    ("Watering can", 1890, 12, "Holds 8 litres."),
                    (
                        "Wheelbarrow",
                        7900,
                        3,
                        "Carries 120 kg. One wheel, two handles, no motor.",
                    ),
                ],
            ),
            (
                "Seeds",
                &[
                    ("Tomato seeds", 249, 200, "Red, round and early."),
                    ("Basil seeds", 199, 150, "For the kitchen window."),
                    ("Sunflower seeds", 229, 180, "Two metres tall in August."),
                    ("Carrot seeds", 219, 4, "Sweet and crisp."),
                    ("Wild flower mix", 349, 90, "Bees like it."),
                ],
            ),
            (
                "Pots",
                &[
                    ("Clay pot, small", 350, 75, "12 cm wide."),
                    ("Clay pot, large", 1150, 22, "30 cm wide."),
                    ("Balcony box", 1480, 16, "60 cm long, with a hook."),
                    ("Hanging pot", 990, 1, "The last one."),
                ],
            ),
        ],
    },
    Shop {
        slug: "globex",
        name: "Globex Coffee",
        mode: StorageMode::Database,
        goods: &[
            (
                "Beans",
                &[
                    ("House blend, 500 g", 1190, 60, "Chocolate and nuts."),
                    ("Morning roast, 500 g", 1290, 45, "Light and fruity."),
                    (
                        "Decaf, 250 g",
                        790,
                        4,
                        "All of the taste, none of the hurry.",
                    ),
                ],
            ),
            (
                "Things for coffee",
                &[
                    ("French press", 2990, 14, "For four cups."),
                    ("Paper filters, 100", 450, 120, "Size 4."),
                    ("Hand grinder", 4900, 7, "Steel burrs."),
                ],
            ),
        ],
    },
    Shop {
        slug: "initech",
        name: "Initech Books",
        mode: StorageMode::Schema,
        goods: &[
            (
                "Novels",
                &[
                    (
                        "The Long Winter Train",
                        1399,
                        20,
                        "Eleven people and one sandwich.",
                    ),
                    (
                        "A House by the Lake",
                        1199,
                        2,
                        "Somebody has moved the boat.",
                    ),
                ],
            ),
            (
                "Office life",
                &[
                    (
                        "Reports, and How to End Them",
                        2200,
                        33,
                        "With a cover sheet.",
                    ),
                    ("The Printer Is Never Ready", 1650, 11, "A sad story."),
                ],
            ),
        ],
    },
];

/// Codenames of each role, besides `auth.access_admin`.
const ROLES: [(&str, &[&str]); 3] = [
    (
        "editor",
        &[
            "dyn_table.view",
            "dyn_table.change",
            "ud_products.view",
            "ud_products.add",
            "ud_products.change",
            "ud_products.delete",
            "ud_categories.view",
            "ud_categories.add",
            "ud_categories.change",
            "ud_categories.delete",
            "shop_order.view",
            "shop_order.change",
            "shop_order_line.view",
            "shop_review.view",
            "shop_review.delete",
            "shop_low_stock.view",
            "shop_daily_sales.view",
        ],
    ),
    (
        "viewer",
        &[
            "dyn_table.view",
            "ud_products.view",
            "ud_categories.view",
            "shop_order.view",
            "shop_order_line.view",
            "shop_review.view",
            "shop_low_stock.view",
            "shop_daily_sales.view",
        ],
    ),
    ("nobody", &[]),
];

const SHOPPERS: [&str; 2] = ["anna", "ben"];

/// Makes what is missing, so it is safe to run again.
///
/// # Errors
/// No tenancy, a database that refuses, or a server that cannot be reached.
pub async fn setup(mut ctx: CommandContext, _args: Vec<String>) -> Result<(), Failure> {
    let handle = ctx.tenant_pools().ok_or("this command needs tenants")?;
    let pools = handle
        .typed::<sqlx::Postgres>()
        .ok_or("this app runs on PostgreSQL")?;
    let url = rustango::env::database_url_from_env()?;
    save_server(&pools.registry_pool()).await?;
    let password = std::env::var("STORE_PASSWORD").unwrap_or_else(|_| random_alphanum(16));
    let mut made = false;
    for shop in &SHOPS {
        let server = (shop.mode == StorageMode::Database).then(|| SERVER.to_owned());
        let opts = CreateTenantOpts::default()
            .with_mode(shop.mode)
            .with_display_name(Some(shop.name.to_owned()))
            .with_database_server(server);
        let dir = Path::new("migrations");
        let org = create_tenant_if_missing(&pools, &url, dir, shop.slug, opts).await?;
        let pool = pools.scoped_pool(&org).await?;
        made |= users(&pools, shop.slug, &pool, &password).await?;
        goods(shop, &pools, &org).await?;
        // Code made these tables; the pages list the rights of theirs by themselves.
        tables::console()?.sync_permissions(&pool).await?;
    }
    let out = ctx.stdout();
    let var = |name: &str, or: &str| std::env::var(name).unwrap_or_else(|_| or.into());
    let port = var("RUSTANGO_TENANT_PORT", "8100");
    let apex = var("RUSTANGO_APEX_DOMAIN", "store.localhost");
    for shop in &SHOPS {
        writeln!(out, "http://{}.{apex}:{port}/  (admin: /admin)", shop.slug)?;
    }
    writeln!(out, "in the admin: admin, editor, viewer, nobody")?;
    writeln!(out, "shoppers: {}", SHOPPERS.join(", "))?;
    if made {
        writeln!(out, "password of the new users: {password}")?;
    } else {
        writeln!(out, "the users were there already and keep their password")?;
    }
    Ok(())
}

/// Saves the app's own database server, for new tenant databases.
async fn save_server(registry: &Pool) -> Result<(), Failure> {
    let var = |name: &str| std::env::var(name).map_err(|_| format!("{name} is not set"));
    let spec = DbServerSpec::default()
        .with_name(SERVER.into())
        .with_backend(BackendKind::Postgres)
        .with_host(Some(var("DB_HOST")?))
        .with_port(Some(var("DB_PORT")?.parse()?))
        .with_admin_user(Some(var("DB_USER")?))
        // The demo's server is on this computer and has no certificate.
        .with_tls(Some(TlsMode::Disable))
        .with_active(true);
    let password = LoginPassword::new(var("DB_PASSWORD")?)?;
    match db_server::add(registry, &spec, Some(&password)).await {
        Ok(_) | Err(DbServerError::Taken(_)) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// `true` when a user is new.
async fn users(pools: &Pools, slug: &str, pool: &Pool, password: &str) -> Result<bool, Failure> {
    let before = User::objects().count(pool).await?;
    create_user_if_missing(pools, slug, "admin", password, true).await?;
    for (name, codenames) in ROLES {
        let role = get_or_create_role(name, "", pool).await?;
        for codename in codenames.iter().chain(&["auth.access_admin"]) {
            grant_role_perm(Grantor::System, role, codename, pool).await?;
        }
        let user = create_user_if_missing(pools, slug, name, password, false).await?;
        assign_role(Grantor::System, UserId::new(user.id.require()?), role, pool).await?;
    }
    for name in SHOPPERS {
        let mut user = create_user_if_missing(pools, slug, name, password, false).await?;
        if user.email.is_none() {
            user.email = Some(format!("{name}@example.com"));
            user.save(pool).await?;
        }
    }
    Ok(User::objects().count(pool).await? > before)
}

/// The two tables, with rules the database itself checks, and what is in them.
async fn goods(shop: &Shop, pools: &Arc<Pools>, org: &Org) -> Result<(), Failure> {
    let editor = TableEditor::for_tenant(&tables::rules()?, pools, org).await?;
    let editor = editor.by("setup");
    if editor.get(PRODUCTS).await.is_ok() {
        return Ok(());
    }
    if editor.get(CATEGORIES).await.is_err() {
        editor.create(&categories()?, "Categories").await?;
    }
    editor.create(&products()?, "Products").await?;
    let pool = editor.pool();
    let (categories, products) = (model(CATEGORIES, pool).await?, model(PRODUCTS, pool).await?);
    for (category, goods) in shop.goods {
        let row = categories
            .insert(&fields(json!({ "name": category })), pool)
            .await?;
        let category = row.get("id").cloned().ok_or("a category without a key")?;
        for (name, cents, stock, description) in *goods {
            let row = fields(json!({
                "name": name,
                "price": format!("{}.{:02}", cents / 100, cents % 100),
                "stock": stock,
                "description": description,
                "category": category,
                "on_sale": true,
            }));
            products.insert(&row, pool).await?;
        }
    }
    Ok(())
}

fn fields(row: Value) -> Map<String, Value> {
    row.as_object().cloned().unwrap_or_default()
}

async fn model(name: &str, pool: &Pool) -> Result<DynModel, Failure> {
    let found = tables::load(name, pool).await?;
    found.ok_or_else(|| format!("`{name}` is not there").into())
}

fn categories() -> Result<DynModelSpec, DynModelError> {
    let name = column("name", DynType::String)?.max_length(60).unique();
    let columns = vec![DynColumn::id(DynIdent::column("id")?), name];
    Ok(DynModelSpec::new(DynIdent::new(CATEGORIES)?, columns))
}

fn products() -> Result<DynModelSpec, DynModelError> {
    let columns = vec![
        DynColumn::id(DynIdent::column("id")?),
        column("name", DynType::String)?.max_length(120),
        column("price", DynType::Decimal)?.decimal(10, 2),
        column("stock", DynType::I64)?.default(0_i64),
        column("description", DynType::String)?.nullable(),
        column("category", DynType::I64)?
            .nullable()
            .references(DynIdent::new(CATEGORIES)?, DynOnDelete::Restrict),
        column("on_sale", DynType::Bool)?.default(true),
    ];
    let index = |name: &str, on: &str| -> Result<DynIndex, DynModelError> {
        Ok(DynIndex::new(
            DynIdent::new(name)?,
            vec![DynIdent::column(on)?],
        ))
    };
    let not_negative = |name: &str, on: &str| -> Result<DynCheck, DynModelError> {
        let rule = DynExpr::column(DynIdent::column(on)?);
        let rule = rule.compare(DynOp::Gte, DynExpr::value(DynValue::from(0_i64)));
        Ok(DynCheck::new(DynIdent::new(name)?, rule))
    };
    Ok(DynModelSpec::new(DynIdent::new(PRODUCTS)?, columns)
        .index(index("ud_products_category", "category")?)
        .index(index("ud_products_price", "price")?)
        .check(not_negative("ud_products_price_ok", "price")?)
        .check(not_negative("ud_products_stock_ok", "stock")?))
}

fn column(name: &str, ty: DynType) -> Result<DynColumn, DynModelError> {
    Ok(DynColumn::new(DynIdent::column(name)?, ty))
}
