//! Who may call a generated route: decided when the router mounts, checked
//! per request. ViewSet and the template views share it, so a surface over a
//! model cannot mount with nobody having said who may use it. Routers over no
//! model take a [`RouteAccess`](crate::auth::access::RouteAccess) argument instead.

use axum::http::request::Parts;

use crate::sql::Pool;

/// One route's access rule.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum Gate {
    /// Nothing was said: [`require_decided`] refuses to mount it.
    #[default]
    Undecided,
    /// Any caller that reaches the router, behind whatever auth layer the app adds.
    Anonymous,
    /// Any signed-in user.
    #[cfg_attr(
        not(all(feature = "tenancy", feature = "template_views")),
        allow(dead_code)
    )]
    SignedIn,
    /// A signed-in user holding every `all` codename and, when `any` is
    /// not empty, one of `any`; superusers pass.
    #[cfg_attr(not(feature = "admin"), allow(dead_code))]
    Codenames { all: Vec<String>, any: Vec<String> },
    /// A signed-in superuser.
    #[cfg_attr(not(feature = "tenancy"), allow(dead_code))]
    Superuser,
}

impl Gate {
    /// Every one of `all` required.
    #[cfg_attr(
        not(all(feature = "tenancy", feature = "template_views")),
        allow(dead_code)
    )]
    pub(crate) fn codenames(all: Vec<String>) -> Self {
        Self::Codenames {
            all,
            any: Vec::new(),
        }
    }

    /// The check for one request. `caller` is the signed-in user, if any;
    /// codenames are read from `pool` once per request through `perms`.
    #[cfg_attr(
        not(all(feature = "tenancy", feature = "template_views")),
        allow(dead_code)
    )]
    pub(crate) async fn check(
        &self,
        caller: Option<&Caller>,
        pool: &Pool,
        perms: &RequestPerms,
    ) -> Outcome {
        match self {
            Self::Codenames { all, any } => {
                check_codenames(Need { all, any }, caller, pool, perms).await
            }
            other => other.check_caller(caller),
        }
    }

    /// The check for a rule that reads no codenames; codenames deny here.
    fn check_caller(&self, caller: Option<&Caller>) -> Outcome {
        match (self, caller) {
            (Self::Anonymous, _) => Outcome::Allow,
            (Self::SignedIn | Self::Superuser | Self::Codenames { .. }, None) => {
                Outcome::Unauthenticated
            }
            (Self::SignedIn, Some(_)) => Outcome::Allow,
            (Self::Superuser, Some(c)) if c.is_superuser => Outcome::Allow,
            // Mount refuses `Undecided`; fail closed should one get here anyway.
            _ => Outcome::Forbidden,
        }
    }
}

/// Who may read a router that serves no model, such as the debug panel or
/// metrics. A required argument, so such a router cannot mount undecided.
#[cfg(feature = "admin")]
#[derive(Clone, Debug)]
pub struct RouteAccess(Gate);

#[cfg(feature = "admin")]
impl RouteAccess {
    /// Any caller that reaches the router: mount it on an internal port or
    /// behind your own auth layer.
    #[must_use]
    pub fn allow_anonymous() -> Self {
        Self(Gate::Anonymous)
    }

    /// Only a signed-in superuser, from `require_auth` / `optional_auth`:
    /// `401` without a user, `403` for anyone else or a tenant's credential.
    #[cfg(feature = "tenancy")]
    #[must_use]
    pub fn superuser() -> Self {
        Self(Gate::Superuser)
    }

    /// `router` with this rule checked before each of its routes.
    pub(crate) fn guard(self, router: axum::Router) -> axum::Router {
        if self.0 == Gate::Anonymous {
            return router;
        }
        let gate = std::sync::Arc::new(self.0);
        router.route_layer(axum::middleware::from_fn_with_state(gate, check_route))
    }
}

/// A process-wide route serves no tenant: the caller is checked as on a fixed pool.
#[cfg(feature = "admin")]
async fn check_route(
    axum::extract::State(gate): axum::extract::State<std::sync::Arc<Gate>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let (parts, body) = req.into_parts();
    let outcome = match Caller::on_fixed(&parts) {
        Ok(caller) => gate.check_caller(caller.as_ref()),
        Err(refused) => refused,
    };
    match outcome.refusal() {
        Some(resp) => resp,
        None => {
            next.run(axum::extract::Request::from_parts(parts, body))
                .await
        }
    }
}

/// The signed-in user a check runs for.
pub(crate) struct Caller {
    #[cfg_attr(not(feature = "tenancy"), allow(dead_code))]
    pub(crate) id: crate::core::UserId,
    #[cfg_attr(not(feature = "tenancy"), allow(dead_code))]
    pub(crate) is_superuser: bool,
}

impl Caller {
    /// The user an auth layer (`require_auth`, a Bearer or custom backend) proved.
    fn authenticated(parts: &Parts) -> Option<Self> {
        #[cfg(feature = "tenancy")]
        if let Some(u) = parts.extensions.get::<crate::auth::AuthenticatedUser>() {
            return Some(Self {
                id: u.id(),
                is_superuser: u.is_superuser(),
            });
        }
        let _ = parts;
        None
    }

    /// The caller on a route whose pool was fixed at mount. That pool holds
    /// no tenant's users, so a tenant's credential (user id, superuser bit)
    /// names someone else there: refused.
    ///
    /// # Errors
    /// `Forbidden` for a principal bound to a tenant, or on a request
    /// routed to one.
    #[cfg_attr(not(feature = "admin"), allow(dead_code))]
    pub(crate) fn on_fixed(parts: &Parts) -> Result<Option<Self>, Outcome> {
        let caller = Self::authenticated(parts);
        #[cfg(feature = "tenancy")]
        {
            let principal = crate::auth::Principal::from_parts(parts);
            let tenant_bound = principal
                .as_ref()
                .is_some_and(|p| p.tenant_slug().is_some())
                || crate::auth::object_permissions::credential_tenant(parts).is_some()
                || routed_to_tenant(&parts.extensions);
            if (caller.is_some() || principal.is_some()) && tenant_bound {
                return Err(Outcome::Forbidden);
            }
        }
        Ok(caller)
    }

    /// The caller on a route serving `org`. A credential bound to another
    /// tenant, or to none, is refused: its user id is not this tenant's.
    ///
    /// # Errors
    /// `Forbidden` for a foreign or untenanted principal.
    #[cfg(feature = "tenancy")]
    pub(crate) fn on_tenant(
        parts: &Parts,
        org: &crate::core::tenant::Org,
    ) -> Result<Option<Self>, Outcome> {
        match Binding::of(parts, org) {
            Binding::Foreign | Binding::Untenanted => Err(Outcome::Forbidden),
            Binding::Fits => Ok(Self::authenticated(parts)),
        }
    }
}

/// A tenant route's signed-in user, with the row when the session cookie read it.
#[cfg(feature = "tenancy")]
pub(crate) struct SignedIn {
    pub(crate) caller: Caller,
    pub(crate) row: Option<crate::auth::User>,
}

#[cfg(feature = "tenancy")]
impl Caller {
    /// The caller on a route serving `org`: an auth layer's user, else the
    /// session cookie's. The session user is handed on as an
    /// `AuthenticatedUser`, so the handler's `Principal` is that user.
    ///
    /// # Errors
    /// As [`Self::on_tenant`]; `Forbidden` for an agent or a custom
    /// `Principal`, which a cookie must not stand in for; `Unavailable` when
    /// the session read failed.
    pub(crate) async fn signed_in(
        parts: &mut Parts,
        org: &crate::core::tenant::Org,
    ) -> Result<Option<SignedIn>, Outcome> {
        if let Some(caller) = Self::on_tenant(parts, org)? {
            return Ok(Some(SignedIn { caller, row: None }));
        }
        if crate::auth::principal::non_user_credential(parts) {
            return Err(Outcome::Forbidden);
        }
        let row = crate::tenancy::extractors::SessionUser::read_for(parts, org)
            .await
            .map_err(Outcome::Unavailable)?;
        let Some(row) = row else {
            return Ok(None);
        };
        let Ok(authed) = crate::auth::AuthenticatedUser::of(&row) else {
            return Ok(None);
        };
        let caller = Self {
            id: authed.id(),
            is_superuser: authed.is_superuser(),
        };
        if let Some(tenant) = crate::core::tenant::TenantSlug::of(org) {
            parts.extensions.insert(tenant);
            parts.extensions.insert(authed);
        }
        Ok(Some(SignedIn {
            caller,
            row: Some(row),
        }))
    }
}

/// Whether the request came through tenant routing: a dispatched org, a
/// mounted tenant context, or any marker but `Global`. Its users are a
/// tenant's, never a fixed pool's.
#[cfg(feature = "tenancy")]
#[must_use]
pub(crate) fn routed_to_tenant(ext: &axum::http::Extensions) -> bool {
    use crate::core::tenant::RequestTenant;
    ext.get::<crate::core::tenant::DispatchedOrg>().is_some()
        || crate::tenancy::extractors::MountedTenantContext::of(ext).is_some()
        || RequestTenant::get(ext).is_some_and(|t| *t != RequestTenant::Global)
}

/// What a check decided.
#[derive(Debug)]
pub(crate) enum Outcome {
    /// Authorised — proceed.
    Allow,
    /// No signed-in user → `401`. Only the `tenancy` engine builds it.
    #[cfg_attr(not(feature = "tenancy"), allow(dead_code))]
    Unauthenticated,
    /// Signed in, but lacks a required codename → `403`.
    Forbidden,
    /// The permission read failed → logged `503`; carries the cause.
    #[cfg_attr(not(feature = "tenancy"), allow(dead_code))]
    Unavailable(String),
}

impl Outcome {
    /// The answer to a refused request, in the app's error format; `None`
    /// to proceed.
    pub(crate) fn refusal(self) -> Option<axum::response::Response> {
        use crate::http::api_errors::ApiError;
        use axum::response::IntoResponse as _;
        let err = match self {
            Self::Allow => return None,
            Self::Unauthenticated => ApiError::unauthorized("authentication required"),
            Self::Forbidden => ApiError::forbidden("permission denied"),
            Self::Unavailable(e) => {
                tracing::error!(target: "rustango::access", error = %e, "permission read failed");
                ApiError::fixed(
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    "service unavailable",
                )
            }
        };
        Some(err.into_response())
    }
}

/// The codenames one check requires: every one of `all`, and one of `any`
/// when `any` is not empty.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Need<'a> {
    pub(crate) all: &'a [String],
    pub(crate) any: &'a [String],
}

impl Need<'_> {
    /// Nothing required: the route is not gated on codenames.
    #[cfg(any(feature = "admin", feature = "tenancy"))]
    pub(crate) fn is_empty(&self) -> bool {
        self.all.is_empty() && self.any.is_empty()
    }

    /// Whether a user holding what `held` says passes.
    #[cfg_attr(not(feature = "tenancy"), allow(dead_code))]
    fn met_by(&self, held: impl Fn(&str) -> bool) -> bool {
        // A second `all` codename narrows; a second `any` one widens only `any`.
        self.all.iter().all(|c| held(c))
            && (self.any.is_empty() || self.any.iter().any(|c| held(c)))
    }
}

/// The request's permission cache; a unit without `tenancy`, where no
/// codename is ever read.
#[cfg(feature = "tenancy")]
pub(crate) use crate::auth::grants::RequestPerms;
#[cfg(not(feature = "tenancy"))]
#[derive(Clone, Default)]
pub(crate) struct RequestPerms;
#[cfg(not(feature = "tenancy"))]
impl RequestPerms {
    #[allow(dead_code)]
    pub(crate) fn install(_: &mut axum::http::Extensions) -> Self {
        Self
    }
    // Read by the ViewSet, which needs `admin` without `tenancy`.
    #[cfg(feature = "admin")]
    pub(crate) fn of(_: &axum::http::Extensions) -> Self {
        Self
    }
}

/// `need` against the caller's codenames, read once per request through
/// `perms`; superusers pass. Without `tenancy` there is no engine, so deny:
/// mount refuses codenames there anyway. 403, not 401: signing in cannot
/// satisfy it, and 401 would send a token client into a refresh loop.
pub(crate) async fn check_codenames(
    need: Need<'_>,
    caller: Option<&Caller>,
    pool: &Pool,
    perms: &RequestPerms,
) -> Outcome {
    #[cfg(feature = "tenancy")]
    {
        let Some(caller) = caller else {
            return Outcome::Unauthenticated;
        };
        if caller.is_superuser {
            return Outcome::Allow;
        }
        match perms
            .get(crate::auth::grants::Holder::TenantUser(caller.id), pool)
            .await
        {
            Ok(held) if need.met_by(|c| held.has(c)) => Outcome::Allow,
            Ok(_) => Outcome::Forbidden,
            // A failed read is an outage, not a missing permission.
            Err(e) => Outcome::Unavailable(e.to_string()),
        }
    }
    #[cfg(not(feature = "tenancy"))]
    {
        let _ = (need, caller, pool, perms);
        Outcome::Forbidden
    }
}

/// The tables a hard delete of `model` reaches on which the caller lacks
/// the reach's `<table>.<perm>`. `Err` only for a failed permission read.
#[cfg(feature = "admin")]
pub(crate) async fn lacking_cascade_perms(
    model: &crate::core::ModelSchema,
    caller: Option<&Caller>,
    pool: &Pool,
    perms: &RequestPerms,
) -> Result<
    Vec<(
        &'static str,
        crate::auth::object_permissions::cascade::Cascaded,
    )>,
    Outcome,
> {
    let mut lacking = Vec::new();
    for (table, how) in crate::auth::object_permissions::cascade::cascade_tables(model) {
        let all = [format!("{table}.{}", how.perm())];
        let need = Need {
            all: &all,
            any: &[],
        };
        match check_codenames(need, caller, pool, perms).await {
            Outcome::Allow => {}
            Outcome::Unavailable(e) => return Err(Outcome::Unavailable(e)),
            _ => lacking.push((table, how)),
        }
    }
    Ok(lacking)
}

/// Refuse to mount `surface` over `table` while any of its `(action, gate)`
/// routes is undecided, or gated on users a build without `tenancy` cannot
/// read. `fix` names the builder calls this build has.
///
/// # Panics
/// On either; the router builders call it before mounting a route.
pub(crate) fn require_decided(surface: &str, table: &str, routes: &[(&str, &Gate)], fix: &str) {
    if let Err(why) = decided(surface, table, routes, fix) {
        panic!("{why}");
    }
}

/// [`require_decided`] as a value, for surfaces mounted while serving.
pub(crate) fn decided(
    surface: &str,
    table: &str,
    routes: &[(&str, &Gate)],
    fix: &str,
) -> Result<(), String> {
    let open: Vec<&str> = routes
        .iter()
        .filter(|(_, g)| **g == Gate::Undecided)
        .map(|(action, _)| *action)
        .collect();
    if !open.is_empty() {
        return Err(format!(
            "{surface} `{table}`: {open:?} would serve any caller, and nothing says that is \
             intended; {fix}"
        ));
    }
    if routes
        .iter()
        .any(|(_, g)| matches!(g, Gate::Codenames { all, any } if all.is_empty() && any.is_empty()))
    {
        return Err(format!(
            "{surface} `{table}`: an empty codename list would let any signed-in user in; \
             name the codenames, or call `.login_required()` if that is intended"
        ));
    }
    let needs_users = routes
        .iter()
        .any(|(_, g)| matches!(g, Gate::SignedIn | Gate::Codenames { .. }));
    if !cfg!(feature = "tenancy") && needs_users {
        return Err(format!(
            "{surface} `{table}`: permission codenames need the `tenancy` feature; on a \
             single-database app {fix}"
        ));
    }
    Ok(())
}

/// Whose tenant the request's credential is bound to, against the tenant
/// the request was routed to.
#[cfg(feature = "tenancy")]
pub(crate) enum Binding {
    /// Bound to another tenant (slug or registry id): refuse it.
    Foreign,
    /// A principal with no tenant at all.
    Untenanted,
    /// Bound to this tenant, or no principal.
    Fits,
}

#[cfg(feature = "tenancy")]
impl Binding {
    #[must_use]
    pub(crate) fn of(parts: &Parts, org: &crate::core::tenant::Org) -> Self {
        Self::to(parts, crate::core::tenant::TenantSlug::of(org).as_ref())
    }

    /// [`Self::of`] for the routed tenant's slug.
    #[must_use]
    pub(crate) fn to(parts: &Parts, routed: Option<&crate::core::tenant::TenantSlug>) -> Self {
        // The org id too: a credential of a purged tenant is not the heir's.
        let other_org = crate::auth::object_permissions::credential_tenant(parts)
            .is_some_and(|c| Some(&c) != routed);
        match crate::auth::Principal::from_parts(parts).map(|p| p.tenant_slug().cloned()) {
            Some(Some(t)) if Some(&t) != routed || other_org => Self::Foreign,
            Some(None) => Self::Untenanted,
            _ => Self::Fits,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every refusal is a tagged error, so the renderer answers it.
    #[test]
    fn a_refusal_is_in_the_error_format() {
        let cases = [
            (Outcome::Unauthenticated, "unauthorized"),
            (Outcome::Forbidden, "forbidden"),
            (Outcome::Unavailable("x".into()), "service_unavailable"),
        ];
        for (outcome, code) in cases {
            let res = outcome.refusal().expect("refused");
            let tag = res
                .extensions()
                .get::<crate::http::error_format::FrameworkError>()
                .expect("tagged");
            assert_eq!(tag.0.code(), code);
        }
        assert!(Outcome::Allow.refusal().is_none());
    }

    #[test]
    #[should_panic(expected = "[\"delete\"] would serve any caller")]
    fn an_undecided_route_refuses_to_mount() {
        require_decided(
            "DeleteView",
            "post",
            &[("delete", &Gate::Undecided)],
            "say who",
        );
    }

    #[test]
    fn a_decided_surface_mounts() {
        require_decided("ListView", "post", &[("list", &Gate::Anonymous)], "x");
    }

    #[test]
    #[should_panic(expected = "call `.login_required()`")]
    fn empty_codenames_refuse_to_mount() {
        require_decided(
            "ListView",
            "post",
            &[("GET", &Gate::codenames(Vec::new()))],
            "x",
        );
    }

    #[cfg(not(feature = "tenancy"))]
    #[test]
    #[should_panic(expected = "need the `tenancy` feature")]
    fn codenames_need_tenancy() {
        require_decided(
            "ViewSet",
            "post",
            &[("list", &Gate::codenames(vec!["post.view".into()]))],
            "x",
        );
    }
}
