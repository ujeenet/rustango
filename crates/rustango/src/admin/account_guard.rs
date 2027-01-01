//! What an admin write owes when it takes accounts away: the SSO links,
//! passkeys and personal agent keys of a deleted user go with it, and one
//! operator stays active. The delete page,
//! the bulk actions and the inline rows share it.

#[cfg(all(feature = "passkey", feature = "tenancy"))]
use crate::auth::passkey;
#[cfg(feature = "sso")]
use crate::auth::sso::link::UserLinks;
#[cfg(any(all(feature = "passkey", feature = "tenancy"), feature = "mcp"))]
use crate::auth::User;
#[cfg(any(all(feature = "passkey", feature = "tenancy"), feature = "mcp"))]
use crate::core::Model as _;
use crate::core::{ModelSchema, SqlValue};
#[cfg(any(all(feature = "passkey", feature = "tenancy"), feature = "mcp"))]
use crate::migrate;
use crate::sql::{ExecError, Pool, PoolTx};
#[cfg(feature = "mcp")]
use crate::tenancy::agents;
#[cfg(feature = "tenancy")]
use crate::tenancy::operators::AdminOperatorWrite;
use serde_json::Value;

/// Read before the write's transaction; [`Self::before`] runs in it. What a
/// hard delete takes along, where the tables exist; a soft delete keeps it all.
#[derive(Default)]
pub(super) struct AccountRemoval {
    #[cfg(feature = "sso")]
    links: Option<UserLinks>,
    #[cfg(all(feature = "passkey", feature = "tenancy"))]
    passkeys: bool,
    #[cfg(feature = "mcp")]
    agent_keys: bool,
}

impl AccountRemoval {
    #[cfg_attr(
        not(any(
            feature = "sso",
            feature = "mcp",
            all(feature = "passkey", feature = "tenancy")
        )),
        allow(unused_variables, clippy::unused_async)
    )]
    pub(super) async fn of(pool: &Pool, model: &'static ModelSchema) -> Result<Self, ExecError> {
        if model.soft_delete_column.is_some() {
            return Ok(Self::default());
        }
        #[cfg(all(feature = "passkey", feature = "tenancy"))]
        let passkeys = has_own(pool, model, passkey::WebauthnCredential::SCHEMA).await?;
        #[cfg(feature = "mcp")]
        let agent_keys = has_own(pool, model, agents::Agent::SCHEMA).await?;
        Ok(Self {
            #[cfg(feature = "sso")]
            links: UserLinks::of(pool, model.table).await?,
            #[cfg(all(feature = "passkey", feature = "tenancy"))]
            passkeys,
            #[cfg(feature = "mcp")]
            agent_keys,
        })
    }

    /// The step before `rows`, keyed `pks`, are deleted in `tx`.
    pub(super) async fn before(
        &self,
        tx: &mut PoolTx<'_>,
        table: &str,
        rows: &[Value],
        pks: &[SqlValue],
    ) -> Result<AccountsLeft, ExecError> {
        let left = AccountsLeft::lock(tx, table, rows).await?;
        self.drop_owned(tx, pks).await?;
        Ok(left)
    }

    #[cfg_attr(
        not(any(
            feature = "sso",
            feature = "mcp",
            all(feature = "passkey", feature = "tenancy")
        )),
        allow(unused_variables, clippy::unused_async)
    )]
    async fn drop_owned(&self, tx: &mut PoolTx<'_>, pks: &[SqlValue]) -> Result<(), ExecError> {
        let users: Vec<i64> = pks
            .iter()
            .filter_map(|v| match v {
                SqlValue::I64(n) => Some(*n),
                SqlValue::I32(n) => Some(i64::from(*n)),
                _ => None,
            })
            .collect();
        if users.is_empty() {
            return Ok(());
        }
        #[cfg(feature = "sso")]
        if let Some(links) = &self.links {
            links.drop_tx(tx, &users).await?;
        }
        #[cfg(all(feature = "passkey", feature = "tenancy"))]
        if self.passkeys {
            passkey::delete_for_users_tx(tx, &users).await?;
        }
        #[cfg(feature = "mcp")]
        if self.agent_keys {
            agents::delete_user_keys_tx(tx, &users).await?;
        }
        Ok(())
    }
}

/// Whether `model` is the tenant user table and `owned`, which points into
/// it by a plain id, is on `pool`.
#[cfg(any(all(feature = "passkey", feature = "tenancy"), feature = "mcp"))]
async fn has_own(
    pool: &Pool,
    model: &'static ModelSchema,
    owned: &'static ModelSchema,
) -> Result<bool, ExecError> {
    Ok(model.table == User::SCHEMA.table
        && migrate::try_table_exists_here(pool, owned.table).await?)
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
