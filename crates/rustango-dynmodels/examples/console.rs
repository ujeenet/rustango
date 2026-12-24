//! An admin where people make their own tables. Sign in as `anna` with the
//! password `try-the-console` and open "Tables".
//! `cargo run --example console --features sqlite,console`

pub mod common;

use axum::Router;
use rustango::admin::{AdminSessionSecret, AdminUser};
use rustango::sql::Pool;
use rustango_dynmodels::Console;

/// The admin at `/admin`, with the page "Tables".
pub async fn site(pool: &Pool) -> Result<Router, common::BoxError> {
    // Once in a process: every table made here is named `ud_…`.
    Console::new("ud_")?.install()?;

    let mut anna = AdminUser::new_with_password("anna", "try-the-console", true)?;
    anna.insert(pool).await?;
    let admin = rustango::admin::Builder::new(pool.clone())
        .admin_prefix("/admin")
        .with_session_auth(AdminSessionSecret::from_env_or_random())
        .build();
    Ok(Router::new().nest("/admin", admin))
}

#[tokio::main]
pub async fn main() -> Result<(), common::BoxError> {
    let (pool, _folder) = common::new_database().await?;
    let site = site(&pool).await?;
    let door = tokio::net::TcpListener::bind("127.0.0.1:8098").await?;
    println!("open http://127.0.0.1:8098/admin/dyn_table and sign in as anna");
    axum::serve(door, site).await?;
    Ok(())
}
