//! Where a tenant user's codenames come from: the framework tables, the
//! app's own tables instead, or both. Chosen once per process.

use std::sync::{Arc, OnceLock};

use super::read::HolderKind;
use crate::core::UserId;
use crate::sql::Pool;
use crate::tenancy::TenancyError;

/// Where a user's codenames come from, when the app keeps its own grant tables.
///
/// **Read only from [`GrantQuery::pool`].** A source that captures a pool
/// answers every tenant from one tenant's grants. App grant tables must live
/// in each tenant (never a shared alias table): a [`UserId`] is local to its
/// tenant. A schema tenant's login role cannot read registry tables, so such
/// a source fails closed.
///
/// The engine keeps these rules whatever the source says: an inactive or
/// missing user holds nothing and the source is not asked; `is_superuser` is
/// read from the user row; codenames compare exactly; an error never allows.
/// A slow source pins its request: mount
/// [`request_timeout`](crate::middleware::request_timeout) for a bound.
///
/// Keeps `#[async_trait]` because it is used as `dyn`.
#[async_trait::async_trait]
pub trait PermissionSource: Send + Sync + 'static {
    /// Every codename the user holds, in any order, duplicates allowed.
    /// Keep it to one query.
    ///
    /// # Errors
    /// Any failure; the check that asked fails closed.
    async fn codenames(&self, q: &GrantQuery<'_>) -> Result<Vec<String>, TenancyError>;
}

/// So a host that picks its source at runtime can pass `Arc<dyn PermissionSource>`.
#[async_trait::async_trait]
impl<T: PermissionSource + ?Sized> PermissionSource for Arc<T> {
    async fn codenames(&self, q: &GrantQuery<'_>) -> Result<Vec<String>, TenancyError> {
        (**self).codenames(q).await
    }
}

/// What a [`PermissionSource`] is asked.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct GrantQuery<'a> {
    user: UserId,
    holder: HolderKind,
    pool: &'a Pool,
}

impl<'a> GrantQuery<'a> {
    pub(crate) fn new(user: UserId, holder: HolderKind, pool: &'a Pool) -> Self {
        Self { user, holder, pool }
    }

    /// The user's `rustango_users.id` on [`Self::pool`]'s database.
    #[must_use]
    pub fn user(&self) -> UserId {
        self.user
    }

    /// Which kind of user this is; only [`HolderKind::TenantUser`] for now.
    #[must_use]
    pub fn holder(&self) -> HolderKind {
        self.holder
    }

    /// The tenant's (or the single) pool: the only one to read grants from.
    #[must_use]
    pub fn pool(&self) -> &'a Pool {
        self.pool
    }
}

/// Which grants count. Without [`set_grant_source`] only the framework tables do.
#[derive(Clone)]
pub struct GrantSource(Mode);

#[derive(Clone)]
pub(crate) enum Mode {
    Builtin,
    /// Only the app's source; the framework grant tables are not read or written.
    Replace(Arc<dyn PermissionSource>),
    /// The framework tables and the source; a framework per-user denial wins.
    Alongside(Arc<dyn PermissionSource>),
}

impl GrantSource {
    /// The app's tables only: framework grant tables are refused on write.
    #[must_use]
    pub fn replace(source: impl PermissionSource) -> Self {
        Self(Mode::Replace(Arc::new(source)))
    }

    /// The framework tables and the app's: a user holds both, less any
    /// framework per-user denial.
    #[must_use]
    pub fn alongside(source: impl PermissionSource) -> Self {
        Self(Mode::Alongside(Arc::new(source)))
    }
}

impl std::fmt::Debug for GrantSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self.0 {
            Mode::Builtin => "GrantSource::Builtin",
            Mode::Replace(_) => "GrantSource::Replace",
            Mode::Alongside(_) => "GrantSource::Alongside",
        })
    }
}

/// Why [`set_grant_source`] refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum GrantSourceError {
    /// A source was set before.
    #[error("a grant source is already set")]
    AlreadySet,
    /// A permission was read or written first, so the framework tables were chosen.
    #[error("a permission was read before the grant source was set")]
    AfterFirstRead,
}

/// A [`PermissionSource`] failure that is not SQL (a cache, LDAP, HTTP).
#[derive(Debug, thiserror::Error)]
#[error("permission source: {0}")]
pub struct PermissionSourceError(#[source] Box<dyn std::error::Error + Send + Sync>);

impl PermissionSourceError {
    /// Wrap the source's own error.
    pub fn new(e: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> Self {
        Self(e.into())
    }
}

pub(crate) struct Installed {
    mode: Mode,
    by_first_read: bool,
}

static GRANT_SOURCE: OnceLock<Installed> = OnceLock::new();

/// Set the process-wide grant source once, before the first permission read.
///
/// # Errors
/// [`GrantSourceError::AlreadySet`], or [`GrantSourceError::AfterFirstRead`]
/// when a read already fixed the framework tables.
pub fn set_grant_source(source: GrantSource) -> Result<(), GrantSourceError> {
    install_into(&GRANT_SOURCE, source)
}

/// The mode if one is fixed, without fixing it.
pub(crate) fn peek() -> Option<&'static Mode> {
    GRANT_SOURCE.get().map(|i| &i.mode)
}

/// Whether an app source is set, instead of or beside the framework tables.
#[cfg(feature = "_dynmodels")]
pub(crate) fn has_app_source() -> bool {
    peek().is_some_and(|m| !matches!(m, Mode::Builtin))
}

/// The process's mode; the first call without a source fixes the framework tables.
pub(crate) fn mode() -> &'static Mode {
    mode_of(&GRANT_SOURCE)
}

fn install_into(cell: &OnceLock<Installed>, source: GrantSource) -> Result<(), GrantSourceError> {
    let new = Installed {
        mode: source.0,
        by_first_read: false,
    };
    cell.set(new).map_err(|_| match cell.get() {
        Some(i) if i.by_first_read => GrantSourceError::AfterFirstRead,
        _ => GrantSourceError::AlreadySet,
    })
}

fn mode_of(cell: &OnceLock<Installed>) -> &Mode {
    &cell
        .get_or_init(|| Installed {
            mode: Mode::Builtin,
            by_first_read: true,
        })
        .mode
}

impl Mode {
    /// The source asked for `kind`, and whether it replaces the framework tables.
    pub(crate) fn source_for(&self, kind: HolderKind) -> Option<(&dyn PermissionSource, bool)> {
        match (self, kind) {
            (Self::Builtin, _) => None,
            (Self::Replace(s), HolderKind::TenantUser) => Some((&**s, true)),
            (Self::Alongside(s), HolderKind::TenantUser) => Some((&**s, false)),
            // Admin staff always read their own tables.
            #[cfg(feature = "admin-staff")]
            (_, HolderKind::AdminUser) => None,
        }
    }

    /// Whether `kind`'s framework grant tables are managed by an app source.
    pub(crate) fn replaces(&self, kind: HolderKind) -> bool {
        self.source_for(kind).is_some_and(|(_, replace)| replace)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Nothing;

    #[async_trait::async_trait]
    impl PermissionSource for Nothing {
        async fn codenames(&self, _: &GrantQuery<'_>) -> Result<Vec<String>, TenancyError> {
            Ok(Vec::new())
        }
    }

    /// A read fixes the framework tables; a set after it says so.
    #[test]
    fn a_read_before_the_set_refuses_it() {
        let cell = OnceLock::new();
        assert!(matches!(mode_of(&cell), Mode::Builtin));
        let err = install_into(&cell, GrantSource::replace(Nothing)).unwrap_err();
        assert_eq!(err, GrantSourceError::AfterFirstRead);
        assert!(matches!(mode_of(&cell), Mode::Builtin));
    }

    /// The first set wins; a second is refused and reads see the first.
    #[test]
    fn a_second_set_is_refused() {
        let cell = OnceLock::new();
        install_into(&cell, GrantSource::alongside(Nothing)).unwrap();
        let err = install_into(&cell, GrantSource::replace(Nothing)).unwrap_err();
        assert_eq!(err, GrantSourceError::AlreadySet);
        assert!(matches!(mode_of(&cell), Mode::Alongside(_)));
        assert!(!mode_of(&cell).replaces(HolderKind::TenantUser));
    }
}
