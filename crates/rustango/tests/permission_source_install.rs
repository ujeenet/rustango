//! The grant source is set once per process, before any read, also through
//! `Cli::with_grant_source`. One test: the order of the steps matters.

#![cfg(all(feature = "tenancy", feature = "manage"))]

use rustango::auth::permissions::{
    set_grant_source, GrantQuery, GrantSource, GrantSourceError, PermissionSource,
};
use rustango::manage::Cli;
use rustango::tenancy::TenancyError;

struct Nothing;

#[async_trait::async_trait]
impl PermissionSource for Nothing {
    async fn codenames(&self, _: &GrantQuery<'_>) -> Result<Vec<String>, TenancyError> {
        Ok(Vec::new())
    }
}

fn help() -> Vec<String> {
    vec!["help".to_owned()]
}

#[tokio::test]
async fn the_source_is_set_once_before_the_first_read() {
    // Building an admin, which asks which tables are read-only, fixes nothing.
    #[cfg(all(feature = "admin", feature = "sqlite"))]
    {
        let pool = rustango::sql::Pool::connect("sqlite::memory:")
            .await
            .unwrap();
        let _admin = rustango::admin::Builder::new(pool).build();
    }
    // The Cli installs its source before the verb runs.
    Cli::new()
        .tenancy()
        .with_grant_source(GrantSource::replace(Nothing))
        .run_with_args(help())
        .await
        .expect("help");
    assert_eq!(
        set_grant_source(GrantSource::alongside(Nothing)),
        Err(GrantSourceError::AlreadySet)
    );
    // A second binary-level set fails boot, it is not ignored.
    let err = Cli::new()
        .tenancy()
        .with_grant_source(GrantSource::alongside(Nothing))
        .run_with_args(help())
        .await
        .expect_err("a second source");
    assert!(err.to_string().contains("already set"), "{err}");
}
