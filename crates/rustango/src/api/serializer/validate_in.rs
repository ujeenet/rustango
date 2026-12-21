//! What an async serializer check works with, inside the write's transaction.

use axum::http::request::Parts;

use crate::api::viewset::HookCaller;
use crate::core::{SqlValue, UserId};
use crate::sql::PoolTx;

/// The write a `#[serializer(validate_in = "fn")]` check runs in.
pub struct ValidateCtx<'a> {
    pub(crate) tx: &'a mut PoolTx<'static>,
    pub(crate) parts: &'a Parts,
    pub(crate) caller: HookCaller,
    pub(crate) key: Option<&'a SqlValue>,
}

impl<'a> ValidateCtx<'a> {
    /// The write's transaction: run the check's queries on it.
    pub fn tx(&mut self) -> &mut PoolTx<'static> {
        self.tx
    }

    /// The request without its body.
    #[must_use]
    pub fn parts(&self) -> &'a Parts {
        self.parts
    }

    /// The signed-in user of this API's tenant; `None` for an anonymous one.
    #[must_use]
    pub fn user_id(&self) -> Option<UserId> {
        self.caller.user_id
    }

    /// Whether that user is a superuser.
    #[must_use]
    pub fn is_superuser(&self) -> bool {
        self.caller.superuser
    }

    /// The key of the row being changed, to leave it out of a uniqueness
    /// check; `None` on a create.
    #[must_use]
    pub fn key(&self) -> Option<&'a SqlValue> {
        self.key
    }
}
