//! SSO signals: `sso_signed_up` and `sso_signed_in`.
//!
//! [`sso_signed_in`](connect_sso_signed_in) means the identity provider's
//! sign-in was admitted by the SSO policy. It is not "a session was made":
//! a later step (a code prompt, an access check) can still stop the login.
//! `user_logged_in` stays the session event.
//!
//! Both are sent after the account's rows commit, also when the sign-in
//! runs inside an `atomic` block (then after that block's commit; never on
//! its rollback). Each receiver runs on its own task, so it cannot delay or
//! undo the sign-in, and a panic in one does not stop the others.
//!
//! ```no_run
//! use rustango::auth::sso::signals::{connect_sso_signed_up, SsoSignedUpContext};
//! # async fn send_welcome_mail(_: &rustango::sql::Pool, _: i64, _: &str) {}
//!
//! connect_sso_signed_up(|ctx: SsoSignedUpContext| async move {
//!     if let Some(to) = ctx.verified_email {
//!         send_welcome_mail(&ctx.pool, ctx.user_id, &to).await;
//!     }
//! });
//! ```

use crate::sql;
use std::future::Future;
use std::sync::{Arc, OnceLock, RwLock};

use serde_json::{Map, Value};

use crate::auth::sso::policy::Surface;
use crate::orm::signals::auth::{ReceiverFuture, ReceiverId};
use crate::sql::Pool;

/// The roles a sign-up gave.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SignupRoles {
    /// Granted now.
    Granted(Vec<String>),
    /// Granted once the sign-up is approved.
    Held(Vec<String>),
}

/// What an `sso_signed_up` receiver gets: an SSO sign-in made this account.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct SsoSignedUpContext {
    pub surface: Surface,
    /// The tenant's slug; `None` outside a tenant.
    pub tenant: Option<String>,
    /// The provider's slug.
    pub provider: String,
    pub user_id: i64,
    /// The invite the sign-up used.
    pub invite_id: Option<i64>,
    pub roles: SignupRoles,
    /// The email the IdP vouched for.
    pub verified_email: Option<String>,
    /// The claims named by [`set_signal_claims`] that the IdP sent.
    pub claims: Map<String, Value>,
    /// The database the account lives in: the tenant's own pool.
    pub pool: Pool,
}

/// What an `sso_signed_in` receiver gets: the SSO policy admitted a sign-in.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct SsoSignedInContext {
    pub surface: Surface,
    /// The tenant's slug; `None` outside a tenant.
    pub tenant: Option<String>,
    /// The provider's slug.
    pub provider: String,
    pub user_id: i64,
    /// This sign-in made the account; `sso_signed_up` was sent too.
    pub created: bool,
    /// Roles this sign-in gave: the sign-up's, or the mapped ones synced.
    pub roles_added: Vec<String>,
    /// Mapped roles this sign-in took away.
    pub roles_removed: Vec<String>,
    /// The email the IdP vouched for.
    pub verified_email: Option<String>,
    /// The claims named by [`set_signal_claims`] that the IdP sent.
    pub claims: Map<String, Value>,
    /// The database the account lives in: the tenant's own pool.
    pub pool: Pool,
}

type Receiver<C> = Arc<dyn Fn(C) -> ReceiverFuture + Send + Sync>;
type SignedUpReceiver = Receiver<SsoSignedUpContext>;
type SignedInReceiver = Receiver<SsoSignedInContext>;

fn signed_up() -> &'static RwLock<Vec<(ReceiverId, SignedUpReceiver)>> {
    static REG: OnceLock<RwLock<Vec<(ReceiverId, SignedUpReceiver)>>> = OnceLock::new();
    REG.get_or_init(RwLock::default)
}

fn signed_in() -> &'static RwLock<Vec<(ReceiverId, SignedInReceiver)>> {
    static REG: OnceLock<RwLock<Vec<(ReceiverId, SignedInReceiver)>>> = OnceLock::new();
    REG.get_or_init(RwLock::default)
}

fn claim_names() -> &'static RwLock<&'static [&'static str]> {
    static NAMES: RwLock<&'static [&'static str]> = RwLock::new(&[]);
    &NAMES
}

fn insert<R>(reg: &RwLock<Vec<(ReceiverId, R)>>, r: R) -> ReceiverId {
    let id = crate::orm::signals::auth::next_id();
    reg.write().unwrap_or_else(|e| e.into_inner()).push((id, r));
    id
}

fn remove<R>(reg: &RwLock<Vec<(ReceiverId, R)>>, id: ReceiverId) -> bool {
    let mut bag = reg.write().unwrap_or_else(|e| e.into_inner());
    let before = bag.len();
    bag.retain(|(rid, _)| *rid != id);
    bag.len() != before
}

fn snapshot<R: Clone>(reg: &RwLock<Vec<(ReceiverId, R)>>) -> Vec<R> {
    let bag = reg.read().unwrap_or_else(|e| e.into_inner());
    bag.iter().map(|(_, r)| r.clone()).collect()
}

/// Register an `sso_signed_up` receiver.
pub fn connect_sso_signed_up<F, Fut>(receiver: F) -> ReceiverId
where
    F: Fn(SsoSignedUpContext) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let boxed: SignedUpReceiver = Arc::new(move |ctx| Box::pin(receiver(ctx)));
    insert(signed_up(), boxed)
}

/// Remove an `sso_signed_up` receiver. `true` when one was removed.
pub fn disconnect_sso_signed_up(id: ReceiverId) -> bool {
    remove(signed_up(), id)
}

/// Register an `sso_signed_in` receiver.
pub fn connect_sso_signed_in<F, Fut>(receiver: F) -> ReceiverId
where
    F: Fn(SsoSignedInContext) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let boxed: SignedInReceiver = Arc::new(move |ctx| Box::pin(receiver(ctx)));
    insert(signed_in(), boxed)
}

/// Remove an `sso_signed_in` receiver. `true` when one was removed.
pub fn disconnect_sso_signed_in(id: ReceiverId) -> bool {
    remove(signed_in(), id)
}

/// Claim names copied into the contexts; default none. Tokens never are.
pub fn set_signal_claims(names: &'static [&'static str]) {
    *claim_names().write().unwrap_or_else(|e| e.into_inner()) = names;
}

/// What an `sso_signup_decided` receiver gets: a waiting sign-up was
/// approved or rejected. Sent after the decision commits.
#[cfg(feature = "tenancy")]
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct SsoSignupDecidedContext {
    /// The tenant's slug; `None` when the caller named none.
    pub tenant: Option<String>,
    pub user_id: i64,
    pub decision: crate::auth::sso::approval::SignupDecision,
    pub by: crate::auth::sso::approval::DecidedBy,
    /// The tenant's database. After a rejection the user is gone.
    pub pool: Pool,
}

#[cfg(feature = "tenancy")]
type DecidedReceiver = Receiver<SsoSignupDecidedContext>;

#[cfg(feature = "tenancy")]
fn decided() -> &'static RwLock<Vec<(ReceiverId, DecidedReceiver)>> {
    static REG: OnceLock<RwLock<Vec<(ReceiverId, DecidedReceiver)>>> = OnceLock::new();
    REG.get_or_init(RwLock::default)
}

/// Register an `sso_signup_decided` receiver.
#[cfg(feature = "tenancy")]
pub fn connect_sso_signup_decided<F, Fut>(receiver: F) -> ReceiverId
where
    F: Fn(SsoSignupDecidedContext) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let boxed: DecidedReceiver = Arc::new(move |ctx| Box::pin(receiver(ctx)));
    insert(decided(), boxed)
}

/// Remove an `sso_signup_decided` receiver. `true` when one was removed.
#[cfg(feature = "tenancy")]
pub fn disconnect_sso_signup_decided(id: ReceiverId) -> bool {
    remove(decided(), id)
}

/// Send `sso_signup_decided` once `ctx.pool`'s writes commit.
#[cfg(feature = "tenancy")]
pub(crate) fn send_signup_decided(ctx: SsoSignupDecidedContext) {
    let on = ctx.pool.clone();
    let pool = on.clone();
    sql::after_commit_on(&on, move || send_all(decided(), &pool, &ctx));
}

/// Remove every SSO-signal receiver and the claim names; for tests.
pub fn clear_all() {
    signed_up()
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    signed_in()
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    #[cfg(feature = "tenancy")]
    decided().write().unwrap_or_else(|e| e.into_inner()).clear();
    set_signal_claims(&[]);
}

/// The allowed claims of `identity`. A Microsoft directory's count only
/// once the policy pins its `tid`.
pub(crate) fn allowed_claims(identity: &crate::auth::sso::policy::Identity) -> Map<String, Value> {
    let names = *claim_names().read().unwrap_or_else(|e| e.into_inner());
    names
        .iter()
        .filter_map(|n| {
            identity
                .directory_claim(n)
                .map(|v| ((*n).to_owned(), v.clone()))
        })
        .collect()
}

/// Send both signals once `pool`'s writes commit, each receiver on its own
/// task with the caller's context and `pool`'s schema names.
pub(crate) fn send_after_commit(up: Option<SsoSignedUpContext>, inn: Option<SsoSignedInContext>) {
    let Some(on) = up
        .as_ref()
        .map(|c| c.pool.clone())
        .or_else(|| inn.as_ref().map(|c| c.pool.clone()))
    else {
        return;
    };
    let pool = on.clone();
    sql::after_commit_on(&on, move || {
        if let Some(ctx) = up {
            send_all(signed_up(), &pool, &ctx);
        }
        if let Some(ctx) = inn {
            send_all(signed_in(), &pool, &ctx);
        }
    });
}

/// Each receiver is called on its own task, so a panic before its first
/// await stops neither the sign-in nor the others.
fn send_all<C: Clone + Send + 'static>(
    reg: &RwLock<Vec<(ReceiverId, Receiver<C>)>>,
    pool: &Pool,
    ctx: &C,
) {
    for r in snapshot(reg) {
        let ctx = ctx.clone();
        spawn(pool, Box::pin(async move { r(ctx).await }));
    }
}

fn spawn(pool: &Pool, fut: ReceiverFuture) {
    let ctx = crate::core::task_context::TaskContext::capture();
    #[cfg(feature = "tenancy")]
    let fut = {
        let pool = pool.clone();
        async move { crate::sql::schema_alias::with_pool_schema_names(&pool, fut).await }
    };
    #[cfg(not(feature = "tenancy"))]
    let _ = pool;
    drop(tokio::spawn(ctx.install(fut)));
}
