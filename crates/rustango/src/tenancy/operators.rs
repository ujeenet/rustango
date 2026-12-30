//! Operator account state, shared by the console and the CLI.
//!
//! Activating and deactivating an operator carries rules that are not
//! obvious from the column: you cannot deactivate yourself, and you cannot
//! deactivate the last active operator. Both were written inside the console
//! handler, so a CLI verb would have had to restate them — and the copy that
//! drifted would be the one that locked everybody out of the console with
//! only a shell on the registry to undo it.
//!
//! So the rules live here and both surfaces call in. The console passes the
//! signed-in operator as `actor`; the CLI passes `None`, because a shell has
//! no session to lock itself out of. The last-active rule applies to both:
//! it is the invariant, not a UI courtesy.

use crate::core::Column as _;
use crate::sql::{CounterPool as _, FetcherPool as _, Pool, UpdaterPool as _};
use crate::tenancy::auth::Operator;

/// Why an activation change was refused.
#[derive(Debug)]
#[non_exhaustive]
pub enum OperatorError {
    NotFound(String),
    /// The signed-in operator tried to deactivate themselves.
    SelfDeactivation,
    /// Deactivating this one would leave no active operator at all.
    LastActive,
    /// A new operator's username is blank or too long; why, for the form.
    BadUsername(String),
    /// An operator with this username exists.
    Taken(String),
    Driver(crate::sql::ExecError),
}
crate::sql::retry_error!(OperatorError, [Driver]);

impl std::fmt::Display for OperatorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(u) => write!(f, "no operator named `{u}`"),
            Self::SelfDeactivation => write!(
                f,
                "you cannot deactivate yourself — your next request would be rejected. \
                 Ask another operator to do it."
            ),
            Self::LastActive => write!(
                f,
                "this is the last active operator. Deactivating it would lock everyone \
                 out of the console, and only a shell on the registry could undo it."
            ),
            Self::BadUsername(why) => write!(f, "{why}"),
            Self::Taken(u) => write!(f, "an operator named `{u}` already exists"),
            Self::Driver(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for OperatorError {}

impl From<crate::sql::ExecError> for OperatorError {
    fn from(e: crate::sql::ExecError) -> Self {
        Self::Driver(e)
    }
}

/// What [`set_active`] did.
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Outcome {
    Changed,
    /// Already in the requested state — reported, not an error, so a retried
    /// request or a re-run script is not a failure.
    AlreadySo,
}

/// Look an operator up by username.
///
/// # Errors
/// [`OperatorError::NotFound`] when there is no such operator; driver errors
/// otherwise.
pub async fn by_username(registry: &Pool, username: &str) -> Result<Operator, OperatorError> {
    Operator::objects()
        .where_(Operator::username.eq(username.to_owned()))
        .fetch(registry)
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| OperatorError::NotFound(username.to_owned()))
}

/// The column's limit. A longer username is truncated by some backends
/// and rejected by others; neither is a good way to find out.
const USERNAME_MAX: usize = 64;

/// `raw` as an operator's username: trimmed, as sign-in reads it.
///
/// # Errors
/// [`OperatorError::BadUsername`] when it is blank or too long.
pub(crate) fn clean_username(raw: &str) -> Result<&str, OperatorError> {
    let name = raw.trim();
    if name.is_empty() {
        return Err(OperatorError::BadUsername("a username is required".into()));
    }
    if name.chars().count() > USERNAME_MAX {
        return Err(OperatorError::BadUsername(format!(
            "a username may be at most {USERNAME_MAX} characters"
        )));
    }
    Ok(name)
}

/// [`clean_username`], and no operator has it.
///
/// # Errors
/// As [`clean_username`], [`OperatorError::Taken`], or a driver error.
pub(crate) async fn free_username(registry: &Pool, raw: &str) -> Result<String, OperatorError> {
    let name = clean_username(raw)?;
    match by_username(registry, name).await {
        Ok(_) => Err(OperatorError::Taken(name.to_owned())),
        Err(OperatorError::NotFound(_)) => Ok(name.to_owned()),
        Err(e) => Err(e),
    }
}

/// Every operator, username order — the console's list and the CLI's.
///
/// # Errors
/// Driver / query failures.
pub async fn list(registry: &Pool) -> Result<Vec<Operator>, OperatorError> {
    Ok(Operator::objects()
        .order_by(&[("username", false)])
        .fetch(registry)
        .await?)
}

/// How many operators are active, ignoring `except`.
///
/// # Errors
/// Driver / query failures.
pub async fn active_count(registry: &Pool, except: Option<i64>) -> Result<i64, OperatorError> {
    let mut q = Operator::objects().where_(Operator::active.eq(true));
    if let Some(id) = except {
        q = q.where_(Operator::id.ne(id));
    }
    Ok(q.count(registry).await?)
}

/// The last-active rule for one admin write on `table`, in its `tx`:
/// [`Self::lock`] before the write, [`Self::check`] after it.
pub(crate) struct AdminOperatorWrite {
    /// `false` when the write cannot drop an active operator.
    guarded: bool,
}

impl AdminOperatorWrite {
    /// Lock every active operator row in id order, as [`set_active`] does,
    /// when `before` (the rows written) holds an active operator.
    ///
    /// # Errors
    /// Driver errors, a deadlock among them.
    pub(crate) async fn lock(
        tx: &mut crate::sql::PoolTx<'_>,
        table: &str,
        before: &[serde_json::Value],
    ) -> Result<Self, crate::sql::ExecError> {
        use crate::core::Model as _;
        let was_active = |row: &serde_json::Value| {
            row.get("active")
                .is_some_and(|v| v.as_bool() == Some(true) || v.as_i64().is_some_and(|n| n != 0))
        };
        let guarded = table == Operator::SCHEMA.table && before.iter().any(was_active);
        if guarded {
            Self::locked_active(tx).await?;
        }
        Ok(Self { guarded })
    }

    /// Refuse the write when no active operator is left.
    ///
    /// # Errors
    /// [`OperatorError::LastActive`], or a driver error.
    pub(crate) async fn check(self, tx: &mut crate::sql::PoolTx<'_>) -> Result<(), OperatorError> {
        if self.guarded && Self::locked_active(tx).await?.is_empty() {
            return Err(OperatorError::LastActive);
        }
        Ok(())
    }

    async fn locked_active(
        tx: &mut crate::sql::PoolTx<'_>,
    ) -> Result<Vec<Operator>, crate::sql::ExecError> {
        use crate::sql::FetcherTx as _;
        Operator::objects()
            .where_(Operator::active.eq(true))
            .order_by(&[("id", false)])
            .select_for_update()
            .silent_on_sqlite()
            .fetch_tx(tx)
            .await
    }
}

/// Activate or deactivate `target`, enforcing both lockout rules.
/// Deactivating also ends the operator's sessions.
///
/// `actor` is the operator performing the change, when there is one — the
/// console has a session, a shell does not.
///
/// # Errors
/// [`OperatorError::SelfDeactivation`], [`OperatorError::LastActive`], or a
/// driver error. Ordering matters: the no-op check runs first, so
/// deactivating an already-inactive operator reports "already so" instead of
/// claiming a lockout about an operator who was not active to begin with.
pub async fn set_active(
    registry: &Pool,
    target: &mut Operator,
    active: bool,
    actor: Option<i64>,
) -> Result<Outcome, OperatorError> {
    let id = target.id.require()?;

    if target.active == active {
        return Ok(Outcome::AlreadySo);
    }

    if !active {
        if actor == Some(id) {
            return Err(OperatorError::SelfDeactivation);
        }
        return deactivate_unless_last(registry, target, id).await;
    }

    // Only `active`: a whole-row save would undo a password reset that
    // landed since `target` was read.
    Operator::objects()
        .where_(Operator::id.eq(id))
        .update()
        .set_typed(Operator::active.set(true))
        .execute(registry)
        .await?;
    target.active = active;
    Ok(Outcome::Changed)
}

/// Deactivate `id` and end its sessions, unless no other operator would
/// stay active. Every active row is locked first, in id order, so two
/// operators deactivating each other run one after the other.
async fn deactivate_unless_last(
    registry: &Pool,
    target: &mut Operator,
    id: i64,
) -> Result<Outcome, OperatorError> {
    use crate::sql::FetcherTx as _;
    // A registry change commits on its own, never with a caller's block.
    let mut tx = crate::sql::own_transaction(registry).await?;
    // A locking read: MySQL sees the latest rows, PG re-checks `active`.
    let active = Operator::objects()
        .where_(Operator::active.eq(true))
        .order_by(&[("id", false)])
        .select_for_update()
        .silent_on_sqlite()
        .fetch_tx(&mut tx)
        .await?;
    let Some(current) = active.iter().find(|o| o.id.get() == Some(&id)) else {
        target.active = false;
        return Ok(Outcome::AlreadySo);
    };
    if active.len() == 1 {
        return Err(OperatorError::LastActive);
    }
    // Only these two columns, so a concurrent password reset stands; the
    // stamp is read under the lock, so it only moves forward.
    let cutoff = crate::auth::signed_cookie::logout_cutoff_at(current.sessions_revoked_at, 0);
    let update = Operator::objects()
        .where_(Operator::id.eq(id))
        .update()
        .set_typed(Operator::active.set(false))
        .set_typed(Operator::sessions_revoked_at.set(Some(cutoff)))
        .compile()
        .map_err(crate::sql::ExecError::from)?;
    crate::sql::update_tx(&update, &mut tx).await?;
    tx.commit().await.map_err(crate::sql::ExecError::from)?;
    target.active = false;
    Ok(Outcome::Changed)
}

impl From<crate::sql::UnsavedRow> for OperatorError {
    fn from(e: crate::sql::UnsavedRow) -> Self {
        Self::Driver(e.into())
    }
}

#[cfg(all(test, feature = "sqlite", feature = "testkit"))]
mod tests {
    use super::*;
    use crate::sql::Auto;

    async fn operator(pool: &Pool, username: &str) -> Operator {
        let mut op = Operator {
            id: Auto::default(),
            username: username.into(),
            password_hash: "OLD".into(),
            active: true,
            created_at: chrono::Utc::now(),
            password_changed_at: None,
            sessions_revoked_at: None,
        };
        op.insert(pool).await.unwrap();
        op
    }

    /// Deactivating writes only `active`, so a password reset that
    /// landed since the row was read stands.
    #[tokio::test]
    async fn set_active_keeps_a_concurrent_password_reset() {
        let pool = Pool::connect("sqlite::memory:").await.unwrap();
        crate::testkit::create_tables_for::<Operator>(&pool)
            .await
            .unwrap();
        operator(&pool, "keeper").await;
        let mut stale = operator(&pool, "target").await;
        let id = *stale.id.get().unwrap();
        Operator::objects()
            .where_(Operator::id.eq(id))
            .update()
            .set_typed(Operator::password_hash.set("NEW".to_owned()))
            .execute(&pool)
            .await
            .unwrap();

        let out = set_active(&pool, &mut stale, false, None).await.unwrap();
        assert!(matches!(out, Outcome::Changed));
        let now = Operator::objects()
            .where_(Operator::id.eq(id))
            .fetch(&pool)
            .await
            .unwrap()
            .remove(0);
        assert!(!now.active);
        assert_eq!(now.password_hash, "NEW", "deactivate undid the reset");
    }

    /// An admin edit that deactivates an operator ends its
    /// sessions, as `set_active` does; other edits leave them alone.
    #[cfg(feature = "admin")]
    #[tokio::test]
    async fn admin_deactivation_revokes_sessions() {
        use crate::core::SqlValue;
        let before = serde_json::json!({"active": true, "sessions_revoked_at": null});
        let mut values = vec![("active", SqlValue::Bool(false))];
        crate::admin::derived_fields::apply("rustango_operators", &mut values, Some(&before))
            .await
            .unwrap();
        let stamp = values.iter().find(|(c, _)| *c == "sessions_revoked_at");
        assert!(
            matches!(stamp, Some((_, SqlValue::DateTime(t))) if *t >= chrono::Utc::now() - chrono::Duration::seconds(5)),
            "{values:?}"
        );

        let mut values = vec![("active", SqlValue::Bool(true))];
        crate::admin::derived_fields::apply("rustango_operators", &mut values, Some(&before))
            .await
            .unwrap();
        assert_eq!(values.len(), 1, "{values:?}");

        // An int bool (SQLite/MySQL rows) counts; an inactive row is not re-stamped.
        for (was, stamps) in [
            (serde_json::json!(1), true),
            (serde_json::json!(false), false),
        ] {
            let before = serde_json::json!({"active": was, "sessions_revoked_at": null});
            let mut values = vec![("active", SqlValue::Bool(false))];
            crate::admin::derived_fields::apply("rustango_operators", &mut values, Some(&before))
                .await
                .unwrap();
            let stamped = values.iter().any(|(c, _)| *c == "sessions_revoked_at");
            assert_eq!(stamped, stamps, "active was {was}: {values:?}");
        }
    }

    /// A bulk delete of every active operator is refused; of some, allowed.
    #[tokio::test]
    async fn delete_selected_on_every_operator_is_refused() {
        use crate::core::Model as _;
        let pool = Pool::connect("sqlite::memory:").await.unwrap();
        crate::testkit::create_tables_for::<Operator>(&pool)
            .await
            .unwrap();
        let (a, b) = (operator(&pool, "a").await, operator(&pool, "b").await);
        let row = |o: &Operator| serde_json::json!({ "id": o.id.get(), "active": true });
        let delete_and_check = |rows: Vec<serde_json::Value>, ids: Vec<i64>| {
            let pool = pool.clone();
            async move {
                let mut tx = crate::sql::write_transaction(&pool).await.unwrap();
                let w = AdminOperatorWrite::lock(&mut tx, Operator::SCHEMA.table, &rows)
                    .await
                    .unwrap();
                let q = Operator::objects()
                    .where_(Operator::id.is_in(ids))
                    .compile_delete()
                    .unwrap();
                crate::sql::delete_tx(&q, &mut tx).await.unwrap();
                let out = w.check(&mut tx).await;
                tx.rollback().await.unwrap();
                out
            }
        };
        let (ai, bi) = (*a.id.get().unwrap(), *b.id.get().unwrap());
        let all = delete_and_check(vec![row(&a), row(&b)], vec![ai, bi]).await;
        assert!(matches!(all, Err(OperatorError::LastActive)), "{all:?}");
        let one = delete_and_check(vec![row(&a)], vec![ai]).await;
        assert!(one.is_ok(), "{one:?}");
    }
}
