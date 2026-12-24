//! An admin where people make their own tables, with two logins to compare:
//! `anna` may do everything, `bob` is in the role "Stock team". Their password
//! is `try-the-console`. Open "Warehouse" in the side menu.
//! `cargo run --example console --features sqlite,admin-staff,schedules`

pub mod common;

use std::sync::Arc;

use axum::{Extension, Router};
use rustango::admin::access::ConsoleAccess;
use rustango::admin::staff::{AdminRole, AdminRolePermission, AdminUserRole};
use rustango::admin::{AdminSessionSecret, AdminUser};
use rustango::jobs::{DatabaseJobQueue, JobQueue as _};
use rustango::sql::Pool;
use rustango::storage::InMemoryStorage;
use rustango_dynmodels::{Console, RefreshSummary};
use rustango_schedules::Schedules;

const PASSWORD: &str = "try-the-console";

/// The admin at `/admin`, with the page "Warehouse".
pub async fn site(pool: &Pool) -> Result<Router, common::BoxError> {
    // Once in a process: every table made here is named `ud_…`. An uploaded
    // file waits in memory here, so use a disk that all your servers share.
    // The timetables of summary tables are schedules that may start one job.
    let schedules = Schedules::new().task::<RefreshSummary>();
    let console = Console::new("ud_")?
        .storage(Arc::new(InMemoryStorage::default()))
        .schedules(&schedules);
    // Imports and refreshes run in this queue.
    DatabaseJobQueue::ensure_table(pool).await?;
    let queue = Arc::new(DatabaseJobQueue::with_workers(pool.clone(), 1));
    console.jobs(&*queue).await;
    schedules.install(&*queue).await?;
    queue.start().await;
    console.install()?;

    let mut anna = AdminUser::new_with_password("anna", PASSWORD, true)?;
    anna.insert(pool).await?;
    let mut bob = AdminUser::new_with_password("bob", PASSWORD, false)?;
    bob.insert(pool).await?;

    // Bob's role opens the admin and the page "Warehouse", and no table yet:
    // choose it under "Who may see and edit this" when you make one.
    let mut stock = AdminRole::new("Stock team", "Counts what is on the shelves");
    stock.insert(pool).await?;
    let (bob, stock) = (*bob.id.get().unwrap(), *stock.id.get().unwrap());
    for right in ["auth.access_admin", "dyn_table.view"] {
        AdminRolePermission::new(stock, right).insert(pool).await?;
    }
    AdminUserRole::new(bob, stock).insert(pool).await?;

    let admin = rustango::admin::Builder::new(pool.clone())
        .admin_prefix("/admin")
        .with_session_auth(AdminSessionSecret::from_env_or_random())
        .console_access(ConsoleAccess::AccessAdmin)
        .build();
    Ok(Router::new().nest("/admin", admin).layer(Extension(queue)))
}

#[tokio::main]
pub async fn main() -> Result<(), common::BoxError> {
    let (pool, _folder) = common::new_database().await?;
    let site = site(&pool).await?;
    let door = tokio::net::TcpListener::bind("127.0.0.1:8098").await?;
    println!("open http://127.0.0.1:8098/admin/dyn_table and sign in as anna or bob");
    axum::serve(door, site).await?;
    Ok(())
}
