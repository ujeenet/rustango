//! The pre-sign-up hook: one app function that may veto an SSO sign-up.
//!
//! It runs inside the sign-up's transaction, after the user, its link, its
//! invite and its roles are written and before the commit. A veto, a timeout
//! or a panic rolls all of them back and refuses the sign-in (rule
//! `signup_hook`, audited with the token); the user sees a generic refusal.
//!
//! **Write only through [`PreSignUp::tx`].** On SQLite the transaction holds
//! the write lock, so a write through the pool waits for it and the sign-up
//! times out; on Postgres and MySQL the pool does not see the new rows. The
//! hook only decides: it can still be rolled back after it returns (a commit
//! error, a racing first sign-in), so mail, CRM and other outside calls
//! belong in the `sso_signed_up` signal. Under `panic = "abort"` a panic
//! ends the process rather than refusing.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use super::policy::{EmailAddr, Identity, Refusal, Surface};
use crate::sql::PoolTx;

/// The time a hook gets unless [`set_pre_sign_up`] says otherwise.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(2);

/// One sign-up for the hook to decide.
#[non_exhaustive]
pub struct PreSignUp<'a, 't> {
    pub surface: Surface,
    /// The tenant's slug; `None` outside a tenant.
    pub tenant: Option<&'a str>,
    /// The provider's slug.
    pub provider: &'a str,
    /// The verified email the account is made for.
    pub email: &'a EmailAddr,
    pub identity: &'a Identity,
    /// The new user's id, not yet committed.
    pub user_id: i64,
    /// The sign-up waits for approval: its roles are held.
    pub pending: bool,
    /// The sign-up's transaction: the only connection the hook may write on.
    pub tx: &'a mut PoolTx<'t>,
}

/// A hook's refusal. Its token goes to the audit log, never to the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct SignUpVeto(&'static str);

impl SignUpVeto {
    /// A veto with audit token `token`: 1 to 32 of `a-z` and `_`.
    ///
    /// # Panics
    /// On any other token; in a `const` that is a compile error.
    #[must_use]
    pub const fn new(token: &'static str) -> Self {
        let b = token.as_bytes();
        assert!(
            !b.is_empty() && b.len() <= 32,
            "a veto token is 1 to 32 characters"
        );
        let mut i = 0;
        while i < b.len() {
            assert!(
                b[i].is_ascii_lowercase() || b[i] == b'_',
                "a veto token is a-z and _ only"
            );
            i += 1;
        }
        Self(token)
    }

    /// The audit token.
    #[must_use]
    pub const fn token(&self) -> &'static str {
        self.0
    }
}

/// The future a hook returns.
pub type PreSignUpFuture<'a> = Pin<Box<dyn Future<Output = Result<(), SignUpVeto>> + Send + 'a>>;

/// The hook: see [`pre_sign_up_hook`] to build one from a closure.
pub type PreSignUpHook =
    Arc<dyn for<'a, 't> Fn(PreSignUp<'a, 't>) -> PreSignUpFuture<'a> + Send + Sync>;

/// A [`PreSignUpHook`] from a closure, so its lifetimes are inferred.
pub fn pre_sign_up_hook<F>(f: F) -> PreSignUpHook
where
    F: for<'a, 't> Fn(PreSignUp<'a, 't>) -> PreSignUpFuture<'a> + Send + Sync + 'static,
{
    Arc::new(f)
}

/// Why [`set_pre_sign_up`] refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum HookError {
    /// A hook is already set; there is one per process.
    AlreadySet,
}

impl std::fmt::Display for HookError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AlreadySet => f.write_str("a pre-sign-up hook is already set"),
        }
    }
}

impl std::error::Error for HookError {}

struct Installed {
    hook: PreSignUpHook,
    timeout: Duration,
}

fn installed() -> &'static OnceLock<Installed> {
    static HOOK: OnceLock<Installed> = OnceLock::new();
    &HOOK
}

/// Set the process's pre-sign-up hook, refused after `timeout` (see
/// [`DEFAULT_TIMEOUT`]). Every tenant shares it: it gets the tenant's slug.
///
/// # Errors
/// [`HookError::AlreadySet`] when one is set.
pub fn set_pre_sign_up(hook: PreSignUpHook, timeout: Duration) -> Result<(), HookError> {
    installed()
        .set(Installed { hook, timeout })
        .map_err(|_| HookError::AlreadySet)
}

/// Run the hook, if one is set, on `call`. Fails closed.
pub(crate) async fn run(call: PreSignUp<'_, '_>) -> Result<(), Refusal> {
    use futures_util::FutureExt as _;
    let Some(Installed { hook, timeout }) = installed().get() else {
        return Ok(());
    };
    let decided = std::panic::AssertUnwindSafe(hook(call)).catch_unwind();
    let token = match tokio::time::timeout(*timeout, decided).await {
        Ok(Ok(Ok(()))) => return Ok(()),
        Ok(Ok(Err(veto))) => veto.token(),
        Ok(Err(_)) => "hook_panicked",
        Err(_) => "hook_timed_out",
    };
    Err(Refusal::SignupHook { token })
}
