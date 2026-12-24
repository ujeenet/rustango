//! The command `setup`: three tenants, their users, and something to click on.

use std::path::Path;

use rustango::auth::permissions::{
    assign_role, get_or_create_role, grant_role_perm, Grantor, UserId,
};
use rustango::core::tenant::{BackendKind, StorageMode};
use rustango::crypto::random::random_alphanum;
use rustango::manage::CommandContext;
use rustango::prelude::*;
use rustango::sql::{sqlx, ForeignKey, LoginPassword, Pool};
use rustango::tenancy::manage::api::{
    create_tenant_if_missing, create_user_if_missing, CreateTenantOpts,
};
use rustango::tenancy::{db_server, DbServerError, DbServerSpec, TenantPools, TlsMode};
use serde_json::{json, Value};

use crate::models::{CsvImport, Status, Summary, TableSpec};

type Failure = Box<dyn std::error::Error + Send + Sync>;
type Pools = TenantPools<sqlx::Postgres>;

/// The database server for tenants with a database of their own.
const SERVER: &str = "main";

struct Sample {
    slug: &'static str,
    mode: StorageMode,
    /// Name, type, and whether it may be empty.
    columns: &'static [(&'static str, &'static str, bool)],
    csv: &'static str,
    group: &'static str,
    value: &'static str,
}

/// All three have a table `ud_orders`, each with columns of its own.
const SAMPLES: [Sample; 3] = [
    Sample {
        slug: "acme",
        mode: StorageMode::Schema,
        columns: &[("city", "string", false), ("amount", "decimal", false), ("ordered_on", "date", true)],
        csv: "city,amount,ordered_on\nBerlin,19.90,2026-12-01\nParis,5.00,\nBerlin,7.10,2026-12-02\nRome,a lot,2026-12-03\n",
        group: "city",
        value: "amount",
    },
    Sample {
        slug: "globex",
        mode: StorageMode::Database,
        columns: &[("product", "string", false), ("quantity", "i64", false), ("paid", "bool", false)],
        csv: "product,quantity,paid\nBolt,100,yes\nNut,250,no\nBolt,40,yes\n",
        group: "product",
        value: "quantity",
    },
    Sample {
        slug: "initech",
        mode: StorageMode::Schema,
        columns: &[("customer", "string", true), ("hours", "f64", false)],
        csv: "customer,hours\nAda,1.5\n,2.25\nAda,3\n",
        group: "customer",
        value: "hours",
    },
];

/// Codenames of each role, besides `auth.access_admin`.
const ROLES: [(&str, &[&str]); 3] = [
    (
        "editor",
        &[
            "wh_table.view",
            "wh_import.view",
            "wh_import.add",
            "wh_import.run",
            "wh_summary.view",
            "wh_summary.add",
            "wh_summary.change",
            "wh_summary.run",
            "wh_summary_line.view",
            "ud_orders.view",
            "ud_orders.add",
        ],
    ),
    (
        "viewer",
        &[
            "wh_table.view",
            "wh_import.view",
            "wh_summary.view",
            "wh_summary_line.view",
            "ud_orders.view",
        ],
    ),
    ("nobody", &[]),
];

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
    let password = std::env::var("WAREHOUSE_PASSWORD").unwrap_or_else(|_| random_alphanum(16));
    let mut made = false;
    for sample in &SAMPLES {
        let server = (sample.mode == StorageMode::Database).then(|| SERVER.to_owned());
        let opts = CreateTenantOpts::default()
            .with_mode(sample.mode)
            .with_database_server(server);
        let org =
            create_tenant_if_missing(&pools, &url, Path::new("migrations"), sample.slug, opts)
                .await?;
        let pool = pools.scoped_pool(&org).await?;
        made |= users(&pools, sample.slug, &pool, &password).await?;
        samples(sample, &pool).await?;
    }
    let out = ctx.stdout();
    let port = std::env::var("RUSTANGO_TENANT_PORT").unwrap_or_else(|_| "8099".into());
    for sample in &SAMPLES {
        writeln!(out, "http://{}.localhost:{port}/admin", sample.slug)?;
    }
    writeln!(out, "users: admin, editor, viewer, nobody")?;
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
    let before = rustango::auth::User::objects().count(pool).await?;
    create_user_if_missing(pools, slug, "admin", password, true).await?;
    for (name, codenames) in ROLES {
        let role = get_or_create_role(name, "", pool).await?;
        for codename in codenames.iter().chain(&["auth.access_admin"]) {
            grant_role_perm(Grantor::System, role, codename, pool).await?;
        }
        let user = create_user_if_missing(pools, slug, name, password, false).await?;
        assign_role(Grantor::System, UserId::new(user.id.require()?), role, pool).await?;
    }
    Ok(rustango::auth::User::objects().count(pool).await? > before)
}

async fn samples(sample: &Sample, pool: &Pool) -> Result<(), Failure> {
    if TableSpec::objects().exists(pool).await? {
        return Ok(());
    }
    let mut table = TableSpec {
        id: Auto::Unset,
        name: "ud_orders".into(),
        spec: spec("ud_orders", sample.columns),
        version: 1,
    };
    table.insert(pool).await?;
    let table = table.id.require()?;
    let mut import = CsvImport {
        id: Auto::Unset,
        name: "First orders".into(),
        target: ForeignKey::new(table),
        csv: sample.csv.into(),
        status: Status::New,
        done_lines: 0,
        bad_lines: 0,
        problems: String::new(),
        created_at: Auto::Unset,
    };
    import.insert(pool).await?;
    let mut summary = Summary {
        id: Auto::Unset,
        name: format!("Orders per {}", sample.group),
        source: ForeignKey::new(table),
        group_column: sample.group.into(),
        value_column: sample.value.into(),
        built_at: None,
        problem: String::new(),
    };
    summary.insert(pool).await?;
    Ok(())
}

fn spec(table: &str, columns: &[(&str, &str, bool)]) -> Value {
    let mut all = vec![json!({"name": "id", "ty": "i64", "nullable": false, "primary_key": true})];
    all.extend(columns.iter().map(|(name, ty, nullable)| {
        json!({"name": name, "ty": ty, "nullable": nullable, "primary_key": false})
    }));
    json!({ "table": table, "columns": all })
}
