//! The member flow's outcome, decided through `sso::policy::admit`.
#![allow(dead_code)]

use rustango::auth::oauth2::NormalizedUser;
use rustango::auth::sso::policy::{
    admit, AdmitRequest, Denied, EffectivePolicy, Identity, Refusal, SignupMode, Surface,
    TenantSettings,
};
use rustango::auth::sso::ProviderKey;
use rustango::sql::Pool;
use rustango::tenancy::member_auth::TenantAccounts;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemberSignIn {
    Member(i64),
    NotLinked,
    NoAccount,
    Inactive,
    Unverified,
    Refused,
}

/// An app-level key's policy: email linking as given, sign-up open or closed.
pub async fn app_policy(
    pool: &Pool,
    allow_email_link: bool,
    auto_provision: bool,
) -> EffectivePolicy {
    let mode = if auto_provision {
        SignupMode::Open
    } else {
        SignupMode::Closed
    };
    let policy = EffectivePolicy::legacy(allow_email_link).default_signup(mode);
    match TenantSettings::load(pool).await {
        Ok(s) => policy.tenant(&s),
        Err(e) => policy.tighten(Err(e)),
    }
}

/// One member sign-in under `policy`, outcomes as the member flow shows them.
pub async fn member_sign_in(
    pool: &Pool,
    key: &ProviderKey,
    policy: &EffectivePolicy,
    profile: &NormalizedUser,
) -> Result<MemberSignIn, String> {
    let identity = Identity::from_profile(profile.clone());
    let req = AdmitRequest::new(pool, Surface::Member, key, policy, &identity);
    match admit(req, &TenantAccounts(pool)).await {
        Ok(a) => Ok(MemberSignIn::Member(a.user_id)),
        Err(Denied::Refused(r)) => Ok(match r {
            Refusal::EmailLinkDisabled | Refusal::Privileged | Refusal::EmailCollides => {
                MemberSignIn::NotLinked
            }
            Refusal::SignupClosed => MemberSignIn::NoAccount,
            Refusal::Inactive => MemberSignIn::Inactive,
            Refusal::EmailUnverified => MemberSignIn::Unverified,
            _ => MemberSignIn::Refused,
        }),
        Err(e) => Err(e.to_string()),
    }
}

/// The removed `find_or_provision_member(pool, key, allow, profile, auto)` for app keys.
pub async fn find_or_provision_app_member(
    pool: &Pool,
    key: &ProviderKey,
    allow_email_link: bool,
    profile: &NormalizedUser,
    auto_provision: bool,
) -> Result<MemberSignIn, String> {
    let policy = app_policy(pool, allow_email_link, auto_provision).await;
    member_sign_in(pool, key, &policy, profile).await
}
