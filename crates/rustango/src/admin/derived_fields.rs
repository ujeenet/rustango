//! Columns the admin computes on every create and update, from the other
//! submitted values (and, on update, the stored row). Registered per table.

use std::future::Future;
use std::pin::Pin;

use crate::core::SqlValue;

/// What a [`DeriveFn`] returns. `Err` is shown on the form and nothing is written.
pub type DeriveFuture<'a> = Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>>;

/// What a [`DeriveFn`] gets.
#[derive(Debug)]
#[non_exhaustive]
pub struct DeriveContext<'a> {
    /// The columns the form is writing. Change them, or add to them.
    pub values: &'a mut Vec<(&'static str, SqlValue)>,
    /// The stored row, on update.
    pub before: Option<&'a serde_json::Value>,
}

impl<'a> DeriveContext<'a> {
    /// For a test of your own hook; the admin builds it otherwise.
    #[must_use]
    pub fn new(
        values: &'a mut Vec<(&'static str, SqlValue)>,
        before: Option<&'a serde_json::Value>,
    ) -> Self {
        Self { values, before }
    }
}

/// Fills one derived column. Async so a hook can hash off the runtime.
pub type DeriveFn = for<'a> fn(DeriveContext<'a>) -> DeriveFuture<'a>;

/// One table's derived-column hook, registered through `inventory`.
#[non_exhaustive]
pub struct AdminDerivedField {
    pub table: &'static str,
    pub derive: DeriveFn,
}

impl AdminDerivedField {
    /// One registration, for `inventory::submit!`.
    #[must_use]
    pub const fn new(table: &'static str, derive: DeriveFn) -> Self {
        Self { table, derive }
    }
}

inventory::collect!(AdminDerivedField);

/// Run every hook registered for `table`.
pub(crate) async fn apply(
    table: &str,
    values: &mut Vec<(&'static str, SqlValue)>,
    before: Option<&serde_json::Value>,
) -> Result<(), String> {
    for entry in inventory::iter::<AdminDerivedField> {
        if entry.table == table {
            (entry.derive)(DeriveContext::new(values, before)).await?;
        }
    }
    Ok(())
}

/// Whether any hook is registered for `table`.
pub(crate) fn has_hook(table: &str) -> bool {
    inventory::iter::<AdminDerivedField>
        .into_iter()
        .any(|e| e.table == table)
}

/// The submitted text for `column`, else the stored one.
#[cfg_attr(not(feature = "sso"), allow(dead_code))]
pub(crate) fn text(
    values: &[(&'static str, SqlValue)],
    before: Option<&serde_json::Value>,
    column: &str,
) -> Option<String> {
    values
        .iter()
        .find(|(c, _)| *c == column)
        .and_then(|(_, v)| match v {
            SqlValue::String(s) => Some(s.clone()),
            _ => None,
        })
        .or_else(|| before?.get(column)?.as_str().map(str::to_owned))
}

/// The admin writes `active` itself; a deactivation there ends the account's
/// sessions and JWT refresh in the same UPDATE, at the cut-off
/// [`crate::auth::signed_cookie::deactivate`] uses elsewhere.
pub(crate) fn revoke_on_deactivate<'a>(ctx: DeriveContext<'a>) -> DeriveFuture<'a> {
    let DeriveContext { values, before, .. } = ctx;
    use crate::auth::signed_cookie::SESSIONS_REVOKED_AT;
    Box::pin(async move {
        let was_active = before
            .and_then(|r| r.get("active"))
            .is_some_and(|v| v.as_bool() == Some(true) || v.as_i64().is_some_and(|n| n != 0));
        let deactivates = values
            .iter()
            .any(|(c, v)| *c == "active" && matches!(v, SqlValue::Bool(false)));
        if !(was_active && deactivates) {
            return Ok(());
        }
        let prev = before
            .and_then(|r| r.get(SESSIONS_REVOKED_AT)?.as_str())
            .and_then(|s| s.parse::<chrono::DateTime<chrono::Utc>>().ok());
        let cutoff = crate::auth::signed_cookie::logout_cutoff_at(prev, 0);
        values.retain(|(c, _)| *c != SESSIONS_REVOKED_AT);
        values.push((SESSIONS_REVOKED_AT, SqlValue::DateTime(cutoff)));
        Ok::<(), String>(())
    })
}

/// The submitted plaintext of a `password`-widget column, taken out of
/// `values`. The admin already dropped it when an edit left it empty.
pub(crate) fn take_secret(
    values: &mut Vec<(&'static str, SqlValue)>,
    column: &str,
) -> Option<String> {
    let i = values.iter().position(|(c, _)| *c == column)?;
    match values.remove(i).1 {
        SqlValue::String(s) => Some(s),
        _ => None,
    }
}

/// The new plaintext password in `column`, held to the built-in policy.
/// `None` when the form sets none or echoes the stored hash.
///
/// # Errors
/// The policy's message, shown on the form.
pub(crate) fn take_new_password(
    values: &mut Vec<(&'static str, SqlValue)>,
    before: Option<&serde_json::Value>,
    column: &str,
) -> Result<Option<String>, String> {
    let Some(plain) = take_secret(values, column) else {
        return Ok(None);
    };
    // A model on this table without the password widget echoes the hash.
    if before.and_then(|r| r.get(column)?.as_str()) == Some(plain.as_str()) {
        return Ok(None);
    }
    crate::auth::password_validators::check_builtin_form_password(&plain).map_err(|e| e.message)?;
    Ok(Some(plain))
}
