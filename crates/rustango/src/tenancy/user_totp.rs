//! Tenant users' TOTP devices, in each tenant's database.
//!
//! The same store as the admin's and the operators' ([`crate::admin::totp_store`]).
//! The secret is sealed under `RUSTANGO_SECRET_KEY`, bound to the org and
//! the user, so a row copied to another tenant or user does not open. The
//! table ships as a system app, so `migrate` creates it in every tenant.

use crate::admin::totp_store::{self as store, DeviceOwner, DeviceTable, Stored};
use crate::auth::totp::TotpSecret;
use crate::core::tenant::TenantSlug;
use crate::sql::{ExecError, Pool};
use crate::Model;

use super::auth::User;

/// One tenant user's TOTP device. `confirmed = false` is an enrolment not
/// yet finished; only a confirmed device gates sign-in.
#[derive(Model, Clone)]
#[rustango(table = "rustango_user_totp", app = "tenancy", access = "never")]
#[non_exhaustive]
pub struct UserTotp {
    #[rustango(primary_key)]
    #[rustango(fk = "rustango_users", on = "id", on_delete = "cascade")]
    #[rustango(help_text = "The user the device belongs to.")]
    #[rustango(verbose_name = "User")]
    pub(crate) user_id: i64,
    /// Sealed (`enc:v1:`); private so nothing stores it plain.
    #[rustango(secret, max_length = 255)]
    #[rustango(help_text = "The shared TOTP secret, encrypted.")]
    #[rustango(verbose_name = "Secret")]
    secret: String,
    #[rustango(default = "false")]
    #[rustango(help_text = "On once a code was verified; then sign-in asks for codes.")]
    #[rustango(verbose_name = "Confirmed")]
    pub(crate) confirmed: bool,
    #[rustango(default = "now()")]
    #[rustango(help_text = "When the device was added.")]
    #[rustango(verbose_name = "Created at")]
    pub(crate) created_at: chrono::DateTime<chrono::Utc>,
    #[rustango(help_text = "Time step of the last accepted code, so each code works once.")]
    #[rustango(verbose_name = "Last used step")]
    pub(crate) last_used_step: Option<i64>,
    /// A re-enrolment's sealed new secret.
    #[rustango(secret, max_length = 255)]
    #[rustango(
        help_text = "A new secret being enrolled, encrypted; the old one stays until a code confirms it."
    )]
    #[rustango(verbose_name = "Pending secret")]
    pending_secret: Option<String>,
}

impl std::fmt::Debug for UserTotp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UserTotp")
            .field("user_id", &self.user_id)
            .field("confirmed", &self.confirmed)
            .field("created_at", &self.created_at)
            .field("last_used_step", &self.last_used_step)
            .finish_non_exhaustive()
    }
}

/// A tenant user, by org: user ids repeat across tenants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Owner {
    org_id: i64,
    user_id: i64,
}

impl Owner {
    pub(crate) fn new(tenant: &TenantSlug, user_id: i64) -> Self {
        Self {
            org_id: tenant.org_id,
            user_id,
        }
    }

    fn aad(self) -> Vec<u8> {
        format!("rustango:user-totp:v1:{}:{}", self.org_id, self.user_id).into_bytes()
    }
}

impl DeviceOwner for Owner {
    fn id(self) -> i64 {
        self.user_id
    }
}

/// An audit row on the owner for a two-factor `action`, such as
/// `totp_failed`; never the code itself.
pub(super) async fn audit(pool: &Pool, owner: Owner, action: &str) {
    use crate::orm::audit::{AuditOp, AuditSource, PendingEntry};
    let id = owner.user_id.to_string();
    let entry = PendingEntry::new(
        "rustango_users",
        id.clone(),
        AuditOp::Action,
        AuditSource::User { id },
        serde_json::json!({ "action": action }),
    );
    if let Err(e) = crate::orm::audit::emit_security(pool, &entry).await {
        tracing::warn!(target: "rustango::tenancy", org_id = owner.org_id, error = %e, action, "TOTP audit row");
    }
}

impl DeviceTable for UserTotp {
    type Owner = Owner;
    const OWNER: &'static str = "user_id";
    const SECRET: &'static str = "secret";
    const PENDING: &'static str = "pending_secret";

    fn seal(owner: Owner, secret: &TotpSecret) -> Result<String, ExecError> {
        store::sealed::seal(&owner.aad(), secret)
    }

    fn open(owner: Owner, stored: &str) -> Option<TotpSecret> {
        store::sealed::open(&owner.aad(), stored)
    }

    /// `migrate` owns the table: nothing to add here.
    async fn upgrade(_: &Pool) -> Result<(), ExecError> {
        Ok(())
    }
}

/// `stored` sealed again under the current key, for `reseal-tenant-secrets`.
pub(crate) fn reseal(owner: Owner, stored: &str) -> Result<String, String> {
    store::sealed::reseal(&owner.aad(), stored)
}

/// The device a sign-in owes a code for. A tenant not migrated yet has no
/// table, so no device; any other read error fails closed.
pub(crate) async fn owed(pool: &Pool, owner: Owner) -> Result<Option<Stored>, ExecError> {
    match store::confirmed_in::<UserTotp>(pool, owner).await {
        Ok(device) => Ok(device),
        Err(e) if store::table_missing::<UserTotp>(pool).await => {
            tracing::warn!(target: "rustango::tenancy::totp", error = %e, "rustango_user_totp is missing; run `migrate`");
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// The confirmed device, read strictly: a missing table is an error too.
pub(crate) async fn confirmed(pool: &Pool, owner: Owner) -> Result<Option<Stored>, ExecError> {
    store::confirmed_in::<UserTotp>(pool, owner).await
}

/// The secret an enrolment in progress would confirm.
pub(crate) async fn pending(pool: &Pool, owner: Owner) -> Result<Option<Stored>, ExecError> {
    store::pending_in::<UserTotp>(pool, owner).await
}

/// Start (or restart) an enrolment; a confirmed device keeps gating
/// until this one is confirmed.
pub(crate) async fn start(pool: &Pool, owner: Owner, secret: &TotpSecret) -> Result<(), ExecError> {
    store::start_in::<UserTotp>(pool, owner, secret).await
}

/// Accept `code` once against `device`.
pub(crate) async fn redeem(
    pool: &Pool,
    owner: Owner,
    device: &Stored,
    code: &str,
) -> Result<bool, ExecError> {
    store::redeem_in::<UserTotp>(pool, owner, device, code, false).await
}

/// Finish the enrolment of `secret` with `code`.
pub(crate) async fn confirm(
    pool: &Pool,
    owner: Owner,
    secret: &Stored,
    code: &str,
) -> Result<bool, ExecError> {
    store::redeem_in::<UserTotp>(pool, owner, secret, code, true).await
}

/// Drop the device whose confirmed secret is `device`.
pub(crate) async fn remove(pool: &Pool, owner: Owner, device: &Stored) -> Result<bool, ExecError> {
    store::remove_in::<UserTotp>(pool, owner, device).await
}

/// End `user`'s sessions and drop their TOTP device, for a lost one: the
/// number of devices dropped. `pool` is the user's tenant.
///
/// # Errors
/// [`ExecError`] from the writes; the sessions end first, so a retry
/// after a failed delete still ends them.
pub async fn reset_user_totp(pool: &Pool, user: &User) -> Result<u64, ExecError> {
    let id = user.id.require()?;
    crate::auth::signed_cookie::revoke_sessions::<User>(pool, id, user.sessions_revoked_at, 0)
        .await?;
    // Owner's org only binds the seal; a delete by user id needs none.
    store::reset_in::<UserTotp>(
        pool,
        Owner {
            org_id: 0,
            user_id: id,
        },
    )
    .await
}

#[cfg(all(test, feature = "testkit"))]
mod missing_table_tests {
    use super::*;
    use crate::testkit::matrix::OwnDatabase;

    fn owner() -> Owner {
        Owner::new(&TenantSlug::new(1, "acme"), 1)
    }

    /// Each scenario opens a database of its own, which has no table yet.
    async fn no_table(_: &Pool) {}

    /// A tenant not migrated yet holds no device: the password signs in.
    async fn a_missing_table_owes_no_code(pool: &Pool) {
        let db = OwnDatabase::on(pool).await;
        let owed = owed(&db.pool, owner()).await;
        assert!(matches!(owed, Ok(None)), "{:?}", owed.err());
        // The code step reads strictly: no table is an error there.
        assert!(confirmed(&db.pool, owner()).await.is_err());
    }

    /// The table exists but the device does not decode: refused.
    async fn an_unreadable_device_is_refused(pool: &Pool) {
        use crate::sql::UpdaterPool as _;
        crate::crypto::aead::set_test_key();
        let db = OwnDatabase::on(pool).await;
        let pool = &db.pool;
        crate::testkit::create_tables_for::<User>(pool)
            .await
            .unwrap();
        crate::testkit::create_tables_for::<UserTotp>(pool)
            .await
            .unwrap();
        let mut user = crate::testkit::user();
        user.username = "u".into();
        user.insert(pool).await.unwrap();
        let o = Owner::new(&TenantSlug::new(1, "acme"), user.id.require().unwrap());
        start(pool, o, &TotpSecret::generate()).await.unwrap();
        UserTotp::objects()
            .filter("user_id", o.id())
            .update()
            .set("confirmed", true)
            .execute(pool)
            .await
            .unwrap();
        assert!(owed(pool, o).await.unwrap().is_some());
        // The same row under another org does not open: refused, not "no device".
        let elsewhere = Owner::new(&TenantSlug::new(2, "acme"), o.id());
        assert!(owed(pool, elsewhere).await.is_err());
    }

    crate::tri_dialect_test!(
        setup: no_table,
        scenarios: [a_missing_table_owes_no_code, an_unreadable_device_is_refused],
    );
}
