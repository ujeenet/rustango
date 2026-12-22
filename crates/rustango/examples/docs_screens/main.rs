//! Demo servers behind the docs screenshots (`scripts/docs-screenshots.mjs`).
//! SQLite only, seeded on boot, nothing outside `DOCS_SCREENS_DIR`.
//!
//! ```bash
//! export DOCS_SCREENS_PASSWORD="$(openssl rand -hex 12)"
//! DOCS_SCREENS_DIR=/tmp/shots RUSTANGO_BIND=127.0.0.1:8081 \
//!   cargo run --example docs_screens --features sqlite,tenancy -- admin
//! DOCS_SCREENS_DIR=/tmp/shots RUSTANGO_BIND=127.0.0.1:8082 \
//!   cargo run --example docs_screens --features sqlite,tenancy -- console
//! ```
//!
//! `admin` serves the `admin_demo` models at `/admin` (login `admin` / `$DOCS_SCREENS_PASSWORD`);
//! `console` serves the operator console at `/` (same login).

#![cfg(all(feature = "sqlite", feature = "tenancy"))]

// The same models and admin block the admin guide shows, on SQLite.
#[path = "../admin_demo/src/lib.rs"]
mod admin_demo;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rustango::core::tenant::{BackendKind, Org, StorageMode};
use rustango::core::Model as _;
use rustango::sql::sqlx;
use rustango::tenancy::operator_console::{OperatorConsole, SessionSecret};
use rustango::tenancy::provision::Provisioner;
use rustango::tenancy::provision_store::{self, RunState, RunText};
use rustango::tenancy::{Operator, OrgHost, TenantPools};

const USER: &str = "admin";

type Res<T> = Result<T, Box<dyn std::error::Error>>;

fn password() -> Res<String> {
    std::env::var("DOCS_SCREENS_PASSWORD").map_err(|_| "set DOCS_SCREENS_PASSWORD".into())
}

#[rustango::main]
async fn main() -> Res<()> {
    let mode = std::env::args().nth(1).unwrap_or_default();
    let dir = PathBuf::from(std::env::var("DOCS_SCREENS_DIR").unwrap_or_else(|_| "./var".into()));
    std::fs::create_dir_all(dir.join("var"))?;
    // The admin keeps its session key under `./var`.
    std::env::set_current_dir(&dir)?;
    let bind = std::env::var("RUSTANGO_BIND").unwrap_or_else(|_| "127.0.0.1:8080".into());
    let app = match mode.as_str() {
        "admin" => admin_app(&dir).await?,
        "console" => console_app(&dir).await?,
        _ => return Err("usage: docs_screens admin|console".into()),
    };
    let listener = tokio::net::TcpListener::bind(&bind).await?;
    println!("docs_screens {mode} ready on http://{bind}");
    axum::serve(listener, app).await?;
    Ok(())
}

async fn admin_app(dir: &Path) -> Res<axum::Router> {
    use rustango::server::AppBuilder;
    let db = dir.join("admin.db");
    let url = format!("sqlite:{}?mode=rwc", db.display());
    std::env::set_var("DATABASE_URL", &url);
    let app = AppBuilder::from_env()
        .await?
        .bootstrap(&[
            admin_demo::Author::SCHEMA,
            admin_demo::Tag::SCHEMA,
            admin_demo::Post::SCHEMA,
            admin_demo::Comment::SCHEMA,
            rustango::admin::AdminUser::SCHEMA,
            rustango::orm::audit::AuditLog::SCHEMA,
        ])
        .await?;
    let pool = app.pool().clone();
    admin_demo::seed(&pool)
        .await
        .map_err(|e| -> Box<dyn std::error::Error> { e })?;
    let mut user = rustango::admin::AdminUser::new_with_password(USER, &password()?, true)?;
    user.save(&pool).await?;
    Ok(axum::Router::new().nest("/admin", admin_demo::admin_router(pool)?))
}

async fn console_app(dir: &Path) -> Res<axum::Router> {
    let url = format!("sqlite://{}?mode=rwc", dir.join("registry.db").display());
    let pool = rustango::sql::SqlitePool::connect(&url).await?;
    let pools = Arc::new(TenantPools::<sqlx::Sqlite>::new(pool));
    let migrations = dir.join("migrations");
    std::fs::create_dir_all(&migrations)?;
    let mut sink: Vec<u8> = Vec::new();
    rustango::tenancy::manage::run_with_writer(
        pools.as_ref(),
        &url,
        &migrations,
        vec!["migrate-registry".to_owned()],
        &mut sink,
    )
    .await?;
    let registry = pools.registry_pool();

    let mut op = Operator::new(USER, rustango::auth::passwords::hash(&password()?)?);
    op.insert(&registry).await?;

    let tenants = [
        ("acme", "Acme Corp", StorageMode::Database),
        ("globex", "Globex", StorageMode::Database),
        ("initech", "Initech", StorageMode::Schema),
        ("northwind", "Northwind Traders", StorageMode::Schema),
    ];
    let mut acme_id = 0;
    for (slug, name, mode) in tenants {
        let mut org = Org::new(slug);
        org.display_name = name.into();
        org.storage_mode = mode;
        org.backend_kind = BackendKind::Sqlite;
        org.host_pattern = Some(format!("{slug}.localhost"));
        if mode == StorageMode::Schema {
            org.schema_name = Some(slug.into());
        } else {
            org.database_url = Some(format!("sqlite://{slug}.db?mode=rwc"));
        }
        org.insert(&registry).await?;
        if slug == "acme" {
            acme_id = org.id.require()?;
        }
    }
    OrgHost::new(acme_id, "shop.example.com")
        .insert(&registry)
        .await?;
    let mut parked = OrgHost::new(acme_id, "legacy.example.com");
    parked.enabled = false;
    parked.insert(&registry).await?;

    seed_runs(&registry).await?;

    // The provisioner mounts the "New tenant" and "Runs" pages too.
    let provisioner = Provisioner::new(pools.clone(), url, &migrations).erased();
    Ok(
        OperatorConsole::new(pools, SessionSecret::from_env_or_random())
            .provisioner(provisioner)
            .router(),
    )
}

/// A few finished runs, one of them failed, so the runs page has something to show.
async fn seed_runs(registry: &rustango::sql::Pool) -> Res<()> {
    let done = |s: &'static str| RunText::fixed(s);
    let run = provision_store::open_run(
        registry,
        "northwind",
        "schema",
        "sqlite",
        None,
        Some(USER),
        None,
    )
    .await?;
    let id = run.id.require()?;
    provision_store::append_event_text(
        registry,
        id,
        0,
        "create_org",
        "ok",
        &done("registered the tenant"),
    )
    .await?;
    provision_store::append_event_text(
        registry,
        id,
        1,
        "migrate",
        "ok",
        &done("applied 14 migrations"),
    )
    .await?;
    provision_store::finish_run_text(registry, id, RunState::Succeeded, None).await?;

    let run = provision_store::open_migrate_run(registry, None, Some(USER)).await?;
    provision_store::finish_run_text(registry, run.id.require()?, RunState::Succeeded, None)
        .await?;

    let run = provision_store::open_run(
        registry,
        "umbrella",
        "database",
        "sqlite",
        Some("sqlite://umbrella.db"),
        Some(USER),
        None,
    )
    .await?;
    provision_store::finish_run_text(
        registry,
        run.id.require()?,
        RunState::Failed,
        Some(&done("could not create the tenant database: disk full")),
    )
    .await?;
    Ok(())
}
