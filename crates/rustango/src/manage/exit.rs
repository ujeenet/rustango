//! A `manage` run's exit code: [`MigrateExit`](crate::migrate::MigrateExit)
//! for a migrate error or a usage mistake anywhere in the chain, else 1.

use crate::migrate::{MigrateError, MigrateExit};

/// The exit code for `e`, an error [`Cli::run`](super::Cli::run) returned:
/// a migrate command's class (`0`, `1`, `65`, `69`, `75`, see
/// [`MigrateExit`]), `65` for wrong arguments to any command, else `1`.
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

pub(super) fn class(e: &(dyn std::error::Error + 'static)) -> MigrateExit {
    let mut at = Some(e);
    while let Some(e) = at {
        if let Some(m) = e.downcast_ref::<MigrateError>() {
            return MigrateExit::of(m);
        }
        if e.is::<crate::manage::ArgError>() {
            return MigrateExit::Refused;
        }
        // Transparent variants: their source skips the inner error.
        #[cfg(feature = "tenancy")]
        match e.downcast_ref::<crate::tenancy::TenancyError>() {
            Some(crate::tenancy::TenancyError::Migrate(m)) => return MigrateExit::of(m),
            Some(crate::tenancy::TenancyError::Usage(_)) => return MigrateExit::Refused,
            _ => {}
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
        let usage = || crate::manage::ArgError::new("x");
        let e: Box<dyn std::error::Error> = usage().into();
        assert_eq!(class(&*e), MigrateExit::Refused);
        #[cfg(feature = "tenancy")]
        {
            use crate::tenancy::TenancyError;
            let e: Box<dyn std::error::Error> = Box::new(TenancyError::from(usage()));
            assert_eq!(class(&*e), MigrateExit::Refused);
            assert_eq!(e.to_string(), "x", "no prefix");
            // A refusal stays a failure.
            let e: Box<dyn std::error::Error> = Box::new(TenancyError::Validation("x".into()));
            assert_eq!(class(&*e), MigrateExit::Failed);
        }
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
