//! What `Cli::jobs` hands the app's queue builder once the database is migrated.

#[cfg(feature = "config")]
use crate::config::Settings;
#[cfg(feature = "email")]
use crate::email::BoxedMailer;
use crate::env::Tier;
use crate::sql::Pool;
use std::error;

/// The app's pool, mailer, settings and tier, for building its job queue.
#[non_exhaustive]
pub struct JobsInit {
    pool: Pool,
    #[cfg(feature = "email")]
    mailer: Option<BoxedMailer>,
    #[cfg(feature = "config")]
    settings: Option<Settings>,
    tier: Tier,
}

impl JobsInit {
    #[cfg_attr(not(feature = "manage"), allow(dead_code))]
    pub(crate) fn new(pool: Pool, tier: Tier) -> Self {
        Self {
            pool,
            #[cfg(feature = "email")]
            mailer: None,
            #[cfg(feature = "config")]
            settings: None,
            tier,
        }
    }

    #[cfg(feature = "email")]
    #[cfg_attr(not(feature = "manage"), allow(dead_code))]
    pub(crate) fn with_mailer(mut self, mailer: Option<BoxedMailer>) -> Self {
        self.mailer = mailer;
        self
    }

    #[cfg(feature = "config")]
    #[cfg_attr(not(feature = "manage"), allow(dead_code))]
    pub(crate) fn with_settings(mut self, settings: Option<Settings>) -> Self {
        self.settings = settings;
        self
    }

    /// The app's database pool. `Cli::jobs` is refused under tenancy (`JobsUnderTenancy`).
    #[must_use]
    pub fn pool(&self) -> &Pool {
        &self.pool
    }

    /// The process's one mailer, if `Cli::mailer` or `[mail] backend` set one.
    #[cfg(feature = "email")]
    #[must_use]
    pub fn mailer(&self) -> Option<&BoxedMailer> {
        self.mailer.as_ref()
    }

    /// The settings `Cli::with_settings` loaded, if any.
    #[cfg(feature = "config")]
    #[must_use]
    pub fn settings(&self) -> Option<&Settings> {
        self.settings.as_ref()
    }

    /// The deployment tier.
    #[must_use]
    pub fn tier(&self) -> Tier {
        self.tier.clone()
    }
}

/// Why the app's job queue could not be built.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum JobsInitError {
    /// Creating or reading the jobs table failed.
    #[error("jobs table: {0}")]
    Table(#[from] crate::sql::ExecError),
    /// Any other failure in the builder.
    #[error(transparent)]
    Other(Box<dyn error::Error + Send + Sync>),
}
crate::sql::retry_error!(JobsInitError, [Table]);

impl JobsInitError {
    /// Wrap any error from the builder.
    pub fn other(e: impl Into<Box<dyn error::Error + Send + Sync>>) -> Self {
        Self::Other(e.into())
    }
}
