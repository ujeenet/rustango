//! What an admin write owes when it takes accounts away: the SSO links of a
//! deleted user go with it, and one operator stays active. The delete page,
//! the bulk actions and the inline rows share it.

#[cfg(feature = "sso")]
use crate::auth::sso::link::UserLinks;
use crate::core::{ModelSchema, SqlValue};
use crate::sql::{ExecError, Pool, PoolTx};
#[cfg(feature = "tenancy")]
use crate::tenancy::operators::AdminOperatorWrite;
use serde_json::Value;

/// Read before the write's transaction; [`Self::before`] runs in it.
pub(super) struct AccountRemoval {
    /// The links a hard delete takes along (a soft delete keeps them).
    #[cfg(feature = "sso")]
    links: Option<UserLinks>,
}

impl AccountRemoval {
    #[cfg_attr(not(feature = "sso"), allow(unused_variables, clippy::unused_async))]
    pub(super) async fn of(pool: &Pool, model: &'static ModelSchema) -> Result<Self, ExecError> {
        Ok(Self {
            #[cfg(feature = "sso")]
            links: if model.soft_delete_column.is_some() {
                None
            } else {
                UserLinks::of(pool, model.table).await?
            },
        })
    }

    /// The step before `rows`, keyed `pks`, are deleted in `tx`.
    #[cfg_attr(not(feature = "sso"), allow(unused_variables))]
    pub(super) async fn before(
        &self,
        tx: &mut PoolTx<'_>,
        table: &str,
        rows: &[Value],
        pks: &[SqlValue],
    ) -> Result<AccountsLeft, ExecError> {
        let left = AccountsLeft::lock(tx, table, rows).await?;
        #[cfg(feature = "sso")]
        if let Some(links) = &self.links {
            links.drop_tx(tx, pks).await?;
        }
        Ok(left)
    }
}

/// The step after a write that deletes or deactivates accounts.
#[must_use = "`check` must run after the write"]
pub(super) struct AccountsLeft {
    #[cfg(feature = "tenancy")]
    operators: AdminOperatorWrite,
}

impl AccountsLeft {
    /// `rows` as stored before the write.
    #[cfg_attr(
        not(feature = "tenancy"),
        allow(unused_variables, clippy::unused_async)
    )]
    pub(super) async fn lock(
        tx: &mut PoolTx<'_>,
        table: &str,
        rows: &[Value],
    ) -> Result<Self, ExecError> {
        Ok(Self {
            #[cfg(feature = "tenancy")]
            operators: AdminOperatorWrite::lock(tx, table, rows).await?,
        })
    }

    /// `Some` says why the write is refused.
    #[cfg_attr(
        not(feature = "tenancy"),
        allow(unused_variables, clippy::unused_async)
    )]
    pub(super) async fn check(self, tx: &mut PoolTx<'_>) -> Result<Option<String>, ExecError> {
        #[cfg(feature = "tenancy")]
        match self.operators.check(tx).await {
            Ok(()) => {}
            Err(crate::tenancy::operators::OperatorError::Driver(e)) => return Err(e),
            Err(e) => return Ok(Some(e.to_string())),
        }
        Ok(None)
    }
}
