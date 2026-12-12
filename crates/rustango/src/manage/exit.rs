//! A `manage` run's exit code: [`MigrateExit`](crate::migrate::MigrateExit)
//! for a migrate error anywhere in the chain, else 1.

use crate::migrate::{MigrateError, MigrateExit};

/// The exit code for `e`, an error [`Cli::run`](super::Cli::run) returned:
/// a migrate command's class (`0`, `1`, `65`, `69`, `75`, see
/// [`MigrateExit`]), else `1`.
///
/// ```no_run
/// #[rustango::main]
/// async fn main() -> std::process::ExitCode {
///     if let Err(e) = rustango::manage::Cli::new().run().await {
///         eprintln!("Error: {e}");
///         return rustango::manage::exit_code(&*e);
///     }
///     std::process::ExitCode::SUCCESS
/// }
/// ```
#[must_use]
pub fn exit_code(e: &(dyn std::error::Error + 'static)) -> std::process::ExitCode {
    class(e).into()
}

fn class(e: &(dyn std::error::Error + 'static)) -> MigrateExit {
    let mut at = Some(e);
    while let Some(e) = at {
        if let Some(m) = e.downcast_ref::<MigrateError>() {
            return MigrateExit::of(m);
        }
        // `TenancyError::Migrate` is transparent: its source skips the inner error.
        #[cfg(feature = "tenancy")]
        if let Some(crate::tenancy::TenancyError::Migrate(m)) =
            e.downcast_ref::<crate::tenancy::TenancyError>()
        {
            return MigrateExit::of(m);
        }
        at = e.source();
    }
    MigrateExit::Failed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_boxed_migrate_error_keeps_its_class() {
        let e: Box<dyn std::error::Error> = Box::new(MigrateError::Stopped("x".into()));
        assert_eq!(class(&*e), MigrateExit::Resumable);
        let e: Box<dyn std::error::Error> = "plain".into();
        assert_eq!(class(&*e), MigrateExit::Failed);
        #[cfg(feature = "tenancy")]
        {
            let e: Box<dyn std::error::Error> = Box::new(crate::tenancy::TenancyError::Migrate(
                MigrateError::LockLost("x".into()),
            ));
            assert_eq!(class(&*e), MigrateExit::Lock);
        }
    }
}
