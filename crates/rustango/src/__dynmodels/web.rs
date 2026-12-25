//! The request side: a request's own pool and tenant, who may call, and the
//! mount that takes no pool.

use std::sync::Arc;

use axum::http::request::Parts;
use axum::http::StatusCode;
use axum::response::Response;
use axum::Router;
use tower::ServiceExt as _;

use super::{DdlTarget, FindLinks, RuleText, TenantPin};
use crate::api::viewset::{PinnedRequest, RuntimePin, StaleSchema, ThrottleStore, ViewSet};
use crate::auth::access::{check_codenames, Caller, Need, Outcome, RequestPerms};
use crate::core::{JsonAs, ModelSchema, QueryError};
use crate::http::api_errors::ApiError;
use crate::sql::{ExecError, Pool};

/// The answer to a failed statement, as a REST view gives it: a lost conflict or
/// an outage is a `503`, a double value a `409`, a refused one a `400`.
#[must_use]
pub fn database_answer(context: &str, e: &ExecError) -> ApiError {
    ApiError::database(context, e, StatusCode::BAD_REQUEST)
}

/// The answer to a delete of a row that others point to.
#[must_use]
pub fn still_referenced_answer() -> ApiError {
    ApiError::conflict(crate::sql::STILL_REFERENCED)
}

/// The answer to a value a field refuses; `None` when `e` is another error.
#[must_use]
pub fn refused_value_answer(e: &QueryError) -> Option<ApiError> {
    let (field, message) = e.value_rejection()?;
    Some(ApiError::field(field, message))
}

/// The answer to a broken rule over `columns`.
#[must_use]
pub fn broken_rule_answer(columns: &[String], message: String) -> ApiError {
    ApiError::broken_rule(columns, message, StatusCode::BAD_REQUEST)
}

/// `e` with `prefix` before its message, such as the number of a row.
#[must_use]
pub fn with_prefix(e: ApiError, prefix: &str) -> ApiError {
    e.map_message(|m| format!("{prefix}{m}"))
}

/// One request's pool and its tenant, found together.
pub struct RequestPin(PinnedRequest);

/// Why a request has no [`RequestPin`].
pub enum RequestRefused {
    /// The answer to send.
    Answer(Response),
    /// A schema-mode tenant's pool that does not name its schema.
    Untagged { tenant: String },
}

/// What a caller needs before anything is read for them.
#[derive(Clone, Copy)]
pub enum CallerNeed<'a> {
    SignedIn,
    Codename(&'a str),
}

/// What a mounted view answered.
pub struct WebAnswer {
    pub response: Response,
    /// The table is no longer what the model was read as.
    pub stale: bool,
}

impl RequestPin {
    /// A request on a pool fixed at mount, which serves no tenant.
    #[must_use]
    pub fn fixed(pool: Pool) -> Self {
        Self(PinnedRequest {
            pool,
            closed_links: Vec::new(),
            #[cfg(feature = "tenancy")]
            org: None,
        })
    }

    /// The request's tenant and that tenant's own pool.
    ///
    /// # Errors
    /// No tenant, no pool, or a pool that does not name its schema.
    #[cfg(feature = "tenancy")]
    pub async fn tenant(parts: &Parts) -> Result<Self, RequestRefused> {
        use crate::core::tenant::StorageMode;
        use crate::tenancy::extractors::TenantRejection;
        use crate::tenancy::middleware::{request_org, request_pool};
        use axum::response::IntoResponse as _;
        let refuse = |r: TenantRejection| RequestRefused::Answer(r.into_response());
        let org = match request_org(parts, &parts.extensions).await {
            Some(Ok(Some(org))) => org,
            Some(Ok(None)) => return Err(refuse(TenantRejection::NotFound)),
            Some(Err(e)) => return Err(refuse(e.into())),
            None => return Err(refuse(TenantRejection::MissingContext)),
        };
        let pool = match request_pool(&parts.extensions, &org).await {
            Some(Ok(pool)) => pool,
            Some(Err(e)) => return Err(refuse(e.into())),
            None => return Err(refuse(TenantRejection::MissingContext)),
        };
        // Without its schema's name, nothing would qualify the tenant's tables.
        if org.storage_mode == StorageMode::Schema && crate::sql::tenant_schema_of(&pool).is_none()
        {
            return Err(RequestRefused::Untagged {
                tenant: org.slug.clone(),
            });
        }
        Ok(Self(PinnedRequest {
            pool,
            closed_links: Vec::new(),
            org: Some(org),
        }))
    }

    /// A build without `tenancy` has no tenants.
    ///
    /// # Errors
    /// Always: a logged 500.
    #[cfg(not(feature = "tenancy"))]
    #[allow(clippy::unused_async)] // one signature on every build
    pub async fn tenant(_: &Parts) -> Result<Self, RequestRefused> {
        use axum::response::IntoResponse as _;
        let e = crate::http::api_errors::ApiError::logged(
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "tenant route",
            "a tenant route needs the `tenancy` feature",
        );
        Err(RequestRefused::Answer(e.into_response()))
    }

    #[must_use]
    pub fn pool(&self) -> &Pool {
        &self.0.pool
    }

    /// Where this request may change tables: its tenant, or the pool fixed
    /// at mount.
    ///
    /// # Errors
    /// The request has no tenant context, or the pool names no tenant.
    pub fn ddl_target(&self, parts: &Parts) -> Result<DdlTarget, String> {
        #[cfg(feature = "tenancy")]
        if let Some(org) = &self.0.org {
            let mounted = crate::tenancy::extractors::MountedTenantContext::of(&parts.extensions)
                .ok_or("the request has no tenant context")?;
            return DdlTarget::of_tenant(mounted.pools(), org, self.0.pool.clone());
        }
        let _ = parts;
        DdlTarget::own(&self.0.pool)
    }

    /// The tenant's slug, when the request has a tenant.
    #[must_use]
    pub fn slug(&self) -> Option<&str> {
        #[cfg(feature = "tenancy")]
        if let Some(org) = &self.0.org {
            return Some(&org.slug);
        }
        None
    }

    /// The signed-in caller on this pool, as the mounted view will see it.
    fn caller(&self, parts: &Parts) -> Result<Option<Caller>, Outcome> {
        #[cfg(feature = "tenancy")]
        if let Some(org) = &self.0.org {
            return Caller::on_tenant(parts, org);
        }
        Caller::on_fixed(parts)
    }

    /// The refusal for a caller without `need`; `None` lets them through.
    /// The view's own check reuses the codenames read here.
    pub async fn refusal(&self, parts: &mut Parts, need: CallerNeed<'_>) -> Option<Response> {
        self.outcome(parts, need).await.refusal()
    }

    /// [`Self::refusal`] of `{table}.{action}`, which tells a signed-in caller
    /// without `{table}.view` no more than that nothing is there.
    pub async fn refusal_on(
        &self,
        parts: &mut Parts,
        table: &str,
        action: &str,
    ) -> Option<Response> {
        // A token of another tenant: the same answer for every table.
        if let Err(refused) = self.caller(parts) {
            return refused.refusal();
        }
        let name = format!("{table}.{action}");
        let refused = self.outcome(parts, CallerNeed::Codename(&name)).await;
        if !matches!(refused, Outcome::Forbidden) {
            return refused.refusal();
        }
        let view = format!("{table}.view");
        match self.outcome(parts, CallerNeed::Codename(&view)).await {
            Outcome::Allow => refused.refusal(),
            Outcome::Forbidden => Some(not_found()),
            other => other.refusal(),
        }
    }

    async fn outcome(&self, parts: &mut Parts, need: CallerNeed<'_>) -> Outcome {
        let caller = match self.caller(parts) {
            Ok(c) => c,
            Err(refused) => return refused,
        };
        match need {
            CallerNeed::SignedIn if caller.is_some() => Outcome::Allow,
            CallerNeed::SignedIn => Outcome::Unauthenticated,
            CallerNeed::Codename(name) => {
                let all = [name.to_owned()];
                let need = Need {
                    all: &all,
                    any: &[],
                };
                let perms = RequestPerms::install(&mut parts.extensions);
                check_codenames(need, caller.as_ref(), &self.0.pool, &perms).await
            }
        }
    }

    /// The caller may set no new value for these link columns: every key gets
    /// one answer, whether or not the other table has it.
    pub fn close_links(&mut self, columns: Vec<String>) {
        self.0.closed_links = columns;
    }

    /// Run `router`, from [`mount`], on this request's pool and tenant. A
    /// view of another pool answers 500.
    pub async fn serve(self, router: Router, mut req: axum::extract::Request) -> WebAnswer {
        req.extensions_mut().insert(self.0);
        let response = match router.oneshot(req).await {
            Ok(r) => r,
            Err(never) => match never {},
        };
        let stale = response.extensions().get::<StaleSchema>().is_some();
        WebAnswer { response, stale }
    }
}

/// One throttle budget that several mounts share.
#[derive(Clone)]
pub struct Throttle(Arc<ThrottleStore>);

impl Throttle {
    #[must_use]
    #[allow(clippy::new_without_default)] // a budget is made on purpose
    pub fn new() -> Self {
        Self(ThrottleStore::shared())
    }
}

/// A ViewSet over a runtime schema. It mounts only on the pin's pool, decodes
/// strictly and refuses unknown body keys. `rules` are those of its table, and
/// `links` finds what a delete of its rows also takes.
#[must_use]
pub fn viewset(
    schema: &'static ModelSchema,
    fields: &[&str],
    pin: &TenantPin,
    rules: Arc<[RuleText]>,
    links: Arc<dyn FindLinks>,
) -> ViewSet {
    ViewSet::for_model(schema, fields)
        .pinned(RuntimePin {
            pool: pin.pool.clone(),
            schema: pin.schema.clone(),
            rules,
            links,
        })
        .strict_bodies(true)
}

/// Mount a [`viewset`] at `path` for [`RequestPin::serve`]; it holds no pool.
/// `fix` tells the reader how to decide an undecided route.
///
/// # Errors
/// A route whose access nobody decided, or that this build cannot check.
pub fn mount(vs: ViewSet, path: &str, throttle: &Throttle, fix: &str) -> Result<Router, String> {
    vs.router_pinned(path, throttle.0.clone(), fix)
}

/// A ViewSet may filter on this JSON key path.
///
/// # Errors
/// Why not.
pub fn check_json_path(
    schema: &'static ModelSchema,
    path: &str,
    as_: JsonAs,
) -> Result<(), String> {
    crate::query::list_params::check_json_filter_path(schema, path, as_)
}

/// The framework's `404` for a path nothing serves.
#[must_use]
pub fn not_found() -> Response {
    crate::http::error_format::not_found_response()
}

/// The column an owner filter reads.
#[cfg(feature = "tenancy")]
#[must_use]
pub fn owner_column(by: &crate::api::viewset::OwnedBy) -> &'static str {
    by.column_name()
}

/// A list of this schema can be paged by a cursor on `field`.
///
/// # Errors
/// Why not.
pub fn check_cursor_field(schema: &'static ModelSchema, field: &str) -> Result<(), String> {
    crate::api::viewset::check_cursor_field(schema, field)
}
