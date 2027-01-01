//! How a migrate command ends, as a process exit code: the one mapping
//! from [`MigrateError`] that `manage dbmigrate apply`, `down` and the
//! fleet exit with, so a Job or an initContainer can tell a run to retry
//! from one to fix.

use super::MigrateError;

/// The outcome classes of a migrate command, each with its own exit code
/// (`sysexits.h` where one fits).
///
/// | Class | Code | When |
/// |---|---|---|
/// | [`Self::Done`] | 0 | everything applied |
/// | [`Self::Failed`] | 1 | any other error |
/// | [`Self::Refused`] | 65 | a refusal, wrong arguments or invalid input; rerunning changes nothing |
/// | [`Self::Lock`] | 69 | the migrate lock was lost, or waiting for it timed out |
/// | [`Self::Resumable`] | 75 | a planned stop with work pending; the next run resumes |
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum MigrateExit {
    /// Everything applied.
    Done,
    /// Any error not classed below.
    Failed,
    /// A refusal or invalid input (`EX_DATAERR`).
    Refused,
    /// The lock was lost, a wait for it timed out, or its holder hung (`EX_UNAVAILABLE`).
    Lock,
    /// SIGTERM, `--max-duration` or a batch cap stopped it with work pending (`EX_TEMPFAIL`).
    Resumable,
}

impl MigrateExit {
    /// The process exit code.
    #[must_use]
    pub const fn code(self) -> u8 {
        match self {
            Self::Done => 0,
            Self::Failed => 1,
            Self::Refused => 65,
            Self::Lock => 69,
            Self::Resumable => 75,
        }
    }

    /// The class of `e`.
    #[must_use]
    pub fn of(e: &MigrateError) -> Self {
        match e {
            MigrateError::Context { source, .. } => Self::of(source),
            MigrateError::Stopped(_) => Self::Resumable,
            MigrateError::LockTimeout(_)
            | MigrateError::LockLost(_)
            | MigrateError::HungLockHolder { .. }
            | MigrateError::TableLocked { .. } => Self::Lock,
            MigrateError::Validation(_)
            | MigrateError::Usage(_)
            | MigrateError::Json(_)
            | MigrateError::V2 { .. }
            | MigrateError::EngineV2 { .. }
            | MigrateError::MixedEngine { .. }
            | MigrateError::SystemChainV2 { .. }
            | MigrateError::SwitchedToV2 { .. }
            | MigrateError::UnsupportedServer { .. }
            | MigrateError::ServerTooOld { .. }
            | MigrateError::MigrationsDirMissing { .. }
            | MigrateError::MovedTable { .. }
            | MigrateError::NameClash { .. } => Self::Refused,
            _ => Self::Failed,
        }
    }
}

impl From<MigrateExit> for std::process::ExitCode {
    fn from(e: MigrateExit) -> Self {
        Self::from(e.code())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_class_has_its_own_code() {
        let cases = [
            (MigrateError::Stopped("x".into()), 75),
            (
                MigrateError::LockTimeout(std::time::Duration::from_secs(1)),
                69,
            ),
            (MigrateError::LockLost("x".into()), 69),
            (
                MigrateError::HungLockHolder {
                    lock: "migrate",
                    holder: "x".into(),
                    age_secs: 9,
                },
                69,
            ),
            (MigrateError::Validation("x".into()), 65),
            (
                MigrateError::during("prune", MigrateError::Validation("x".into())),
                65,
            ),
            (
                MigrateError::during("prune", crate::sql::sqlx::Error::PoolTimedOut),
                1,
            ),
            (crate::cli_args::ArgError::new("x").into(), 65),
            (
                MigrateError::MigrationsDirMissing {
                    dir: "m".into(),
                    why: "x".into(),
                },
                65,
            ),
            (
                MigrateError::TenantsFailed {
                    failed: 1,
                    total: 2,
                    skipped: 0,
                },
                1,
            ),
            (MigrateError::Io(std::io::Error::other("x")), 1),
            (MigrateError::DataStep("x".into()), 1),
        ];
        for (e, code) in cases {
            assert_eq!(MigrateExit::of(&e).code(), code, "{e}");
        }
        assert_eq!(MigrateExit::Done.code(), 0);
    }
}
