//! REST endpoints for tables a resolver names at request time. Each
//! resolved view mounts a [`ViewSet`] once per pool and table; a request
//! the resolver refuses gets the framework's plain 404.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::extract::{Path, Request};
use axum::http::request::Parts;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::Router;
use tower::ServiceExt as _;

use super::{DynModel, DynModelError};
use crate::api::viewset::{PinnedRequest, StaleSchema, ThrottleStore, ViewSet, ViewSetPerms};
use crate::core::JsonAs;
use crate::http::api_errors::ApiError;
use crate::sql::{Pool, PoolId};

/// Picks the view a path name serves. Gets the request's own pool (a
/// tenant's scoped pool under `tenant_router`), never the registry.
#[async_trait::async_trait]
pub trait DynResolve: Send + Sync + 'static {
    /// `None` answers 404 and must read no catalog. `cached` is the view
    /// this router holds for the pool and name: hand it back while current.
    async fn resolve(
        &self,
        name: &str,
        req: &Parts,
        pool: &Pool,
        cached: Option<&DynView>,
    ) -> Result<Option<DynView>, DynModelError>;
}

/// What a runtime table serves: fields, lookups and access, checked when
/// built. Reads and writes need `{table}.view` / `add` / `change` /
/// `delete` unless set otherwise.
#[derive(Clone)]
#[non_exhaustive]
pub struct DynView {
    model: DynModel,
    fields: Vec<String>,
    filter: Vec<String>,
    search: Vec<String>,
    ordering: Option<Vec<String>>,
    json_paths: Vec<(String, JsonAs)>,
    perms: ViewSetPerms,
    read_only: bool,
    #[cfg(feature = "tenancy")]
    owned_by: Option<crate::api::viewset::OwnedBy>,
    version: i64,
}

impl std::fmt::Debug for DynView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DynView")
            .field("table", &self.model.table())
            .field("fields", &self.fields)
            .finish_non_exhaustive()
    }
}

/// `{table}.view` / `add` / `change` / `delete`; written out, as
/// `auth::permissions::model_codenames` needs `tenancy`.
fn default_perms(table: &str) -> ViewSetPerms {
    let [add, change, delete, view] =
        ["add", "change", "delete", "view"].map(|a| format!("{table}.{a}"));
    ViewSetPerms {
        list: vec![view.clone()],
        retrieve: vec![view],
        create: vec![add],
        update: vec![change],
        destroy: vec![delete],
        ..ViewSetPerms::default()
    }
}

fn owned(names: &[&str]) -> Vec<String> {
    names.iter().map(|&s| s.to_owned()).collect()
}

impl DynView {
    /// # Errors
    /// [`DynModelError::UnknownField`] or [`DynModelError::CredentialField`].
    pub fn new(model: &DynModel, fields: &[&str]) -> Result<Self, DynModelError> {
        model.check_fields(fields)?;
        Ok(Self {
            model: model.clone(),
            fields: owned(fields),
            filter: Vec::new(),
            search: Vec::new(),
            ordering: None,
            json_paths: Vec::new(),
            perms: default_perms(model.table()),
            read_only: false,
            #[cfg(feature = "tenancy")]
            owned_by: None,
            version: 0,
        })
    }

    /// `?field=` filters.
    ///
    /// # Errors
    /// An unknown, credential or not filterable field.
    pub fn filter_fields(mut self, fields: &[&str]) -> Result<Self, DynModelError> {
        self.model.check_fields(fields)?;
        for f in fields {
            self.model.check_plain(f)?;
        }
        self.filter = owned(fields);
        Ok(self)
    }

    /// `?search=` across these text fields.
    ///
    /// # Errors
    /// An unknown, credential or non-text field.
    pub fn search_fields(mut self, fields: &[&str]) -> Result<Self, DynModelError> {
        self.model.check_fields(fields)?;
        for f in fields {
            self.model.text_column(f)?;
        }
        self.search = owned(fields);
        Ok(self)
    }

    /// The `?ordering=` allow list (default: the rendered fields).
    ///
    /// # Errors
    /// An unknown, credential or not orderable field.
    pub fn ordering_fields(mut self, fields: &[&str]) -> Result<Self, DynModelError> {
        self.model.check_fields(fields)?;
        for f in fields {
            self.model.check_plain(f)?;
        }
        self.ordering = Some(owned(fields));
        Ok(self)
    }

    /// JSON key paths a query string may filter on, each read as `as_`.
    ///
    /// # Errors
    /// [`DynModelError::JsonPath`] for a path the ViewSet would refuse.
    pub fn filter_json_paths(mut self, paths: &[(&str, JsonAs)]) -> Result<Self, DynModelError> {
        for (path, as_) in paths {
            crate::query::list_params::check_json_filter_path(self.model.schema(), path, *as_)
                .map_err(|why| DynModelError::JsonPath {
                    path: (*path).to_owned(),
                    why,
                })?;
            let head = path.split("__").next().unwrap_or_default();
            self.model.check_fields(&[head])?;
            self.json_paths.push(((*path).to_owned(), *as_));
        }
        Ok(self)
    }

    /// Replace the default codenames.
    #[must_use]
    pub fn permissions(mut self, perms: ViewSetPerms) -> Self {
        self.perms = perms;
        self
    }

    /// Mount no write route.
    #[must_use]
    pub fn read_only(mut self) -> Self {
        self.read_only = true;
        self
    }

    /// Anyone may list and retrieve; writes keep their codenames.
    #[must_use]
    pub fn public_reads(mut self) -> Self {
        self.perms.list.clear();
        self.perms.list_any.clear();
        self.perms.retrieve.clear();
        self.perms.retrieve_any.clear();
        self
    }

    /// Scope every row to its owner.
    ///
    /// # Errors
    /// [`DynModelError::UnknownField`] when the table has no such column.
    #[cfg(feature = "tenancy")]
    pub fn owned_by(mut self, by: crate::api::viewset::OwnedBy) -> Result<Self, DynModelError> {
        self.model.field_named(by.column_name())?;
        self.owned_by = Some(by);
        Ok(self)
    }

    /// The model it serves.
    #[must_use]
    pub fn model(&self) -> &DynModel {
        &self.model
    }

    /// A version a resolver keys its views on; a new one remounts.
    #[must_use]
    pub fn with_version(mut self, version: i64) -> Self {
        self.version = version;
        self
    }

    #[must_use]
    pub fn version(&self) -> i64 {
        self.version
    }

    /// The same view: same model shape, version and pool.
    fn same(&self, other: &Self) -> bool {
        std::ptr::eq(self.model.schema(), other.model.schema())
            && self.version == other.version
            && self.model.target.same(&other.model.target)
    }

    /// The codenames `new` set, which `DynAccess::Codenames` checks up front.
    fn has_default_perms(&self) -> bool {
        let (p, d) = (&self.perms, default_perms(self.model.table()));
        [
            (&p.list, &d.list),
            (&p.retrieve, &d.retrieve),
            (&p.create, &d.create),
            (&p.update, &d.update),
            (&p.destroy, &d.destroy),
        ]
        .iter()
        .all(|(a, b)| a == b)
            && [
                &p.list_any,
                &p.retrieve_any,
                &p.create_any,
                &p.update_any,
                &p.destroy_any,
            ]
            .iter()
            .all(|v| v.is_empty())
    }

    /// Every name was checked when set, so no builder below panics.
    fn viewset(&self) -> ViewSet {
        fn names(v: &[String]) -> Vec<&str> {
            v.iter().map(String::as_str).collect()
        }
        let mut vs = self
            .model
            .viewset(&names(&self.fields))
            .expect("checked in `new`")
            .permissions(self.perms.clone());
        if !self.filter.is_empty() {
            vs = vs.filter_fields(&names(&self.filter));
        }
        if !self.search.is_empty() {
            vs = vs.search_fields(&names(&self.search));
        }
        if let Some(o) = &self.ordering {
            vs = vs.ordering_fields(&names(o));
        }
        if !self.json_paths.is_empty() {
            let paths: Vec<(&str, JsonAs)> = self
                .json_paths
                .iter()
                .map(|(p, a)| (p.as_str(), *a))
                .collect();
            vs = vs.filter_json_paths(&paths);
        }
        if self.read_only {
            vs = vs.read_only();
        }
        #[cfg(feature = "tenancy")]
        if let Some(by) = self.owned_by {
            vs = vs.filter_backend(by);
        }
        vs
    }
}

/// One mounted view. It holds no pool: each request brings its own.
struct Mounted {
    view: DynView,
    router: Router,
    last_used: u64,
}

/// Pool address, tenant slug, table.
type Key = (usize, Option<String>, String);

/// How long a name that resolved to nothing answers 404 without a resolve.
const MISS_TTL: Duration = Duration::from_secs(5);
const MISS_CAP: usize = 4096;

#[derive(Default)]
struct Cache {
    entries: HashMap<Key, Mounted>,
    misses: HashMap<Key, Instant>,
    tick: u64,
    /// Bumped by every invalidation, so a resolve that raced one is not kept.
    generation: u64,
}

/// Who reaches the resolver. Checked before any catalog read, so a caller
/// it refuses costs no resolve; the view's own codenames still apply after.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum DynAccess {
    /// The codename [`DynView::new`] sets for the request's action:
    /// `{table}.view`, `add`, `change` or `delete`.
    #[default]
    Codenames,
    /// Any signed-in caller; for views with other codenames.
    SignedIn,
    /// Anyone, for `public_reads` views: the resolver runs for every caller.
    Public,
}

impl DynAccess {
    /// The refusal for a caller this level does not let through.
    async fn refuse(
        self,
        parts: &mut Parts,
        pool: &Pool,
        org: &ReqOrg,
        table: &str,
    ) -> Option<Response> {
        use crate::auth::access::{check_codenames, Need, Outcome, RequestPerms};
        if self == Self::Public {
            return None;
        }
        let caller = match caller_of(parts, org) {
            Ok(c) => c,
            Err(refused) => return refused.refusal(),
        };
        let outcome = match self {
            Self::SignedIn if caller.is_some() => Outcome::Allow,
            Self::SignedIn => Outcome::Unauthenticated,
            _ => {
                let all = [format!("{table}.{}", action(&parts.method))];
                // Installed, so the view's own check reuses this read.
                let perms = RequestPerms::install(&mut parts.extensions);
                check_codenames(
                    Need {
                        all: &all,
                        any: &[],
                    },
                    caller.as_ref(),
                    pool,
                    &perms,
                )
                .await
            }
        };
        outcome.refusal()
    }
}

/// The `DynView::new` action a method needs.
fn action(method: &axum::http::Method) -> &'static str {
    use axum::http::Method;
    match *method {
        Method::POST => "add",
        Method::PUT | Method::PATCH => "change",
        Method::DELETE => "delete",
        _ => "view",
    }
}

/// The signed-in caller on this pool, as the view will see it.
#[cfg(feature = "tenancy")]
fn caller_of(
    parts: &Parts,
    org: &ReqOrg,
) -> Result<Option<crate::auth::access::Caller>, crate::auth::access::Outcome> {
    use crate::auth::access::Caller;
    match org {
        Some(org) => Caller::on_tenant(parts, org),
        None => Caller::on_fixed(parts),
    }
}

#[cfg(not(feature = "tenancy"))]
fn caller_of(
    parts: &Parts,
    _: &ReqOrg,
) -> Result<Option<crate::auth::access::Caller>, crate::auth::access::Outcome> {
    crate::auth::access::Caller::on_fixed(parts)
}

/// Serves `{prefix}/{table}` and `{prefix}/{table}/{pk}` for whatever the
/// resolver allows. Cheap to clone; clones share the view cache.
#[derive(Clone)]
pub struct DynRouter {
    resolver: Arc<dyn DynResolve>,
    access: DynAccess,
    cache: Arc<Mutex<Cache>>,
    cap: usize,
    /// One throttle budget for every view, so a remount resets nothing.
    throttle: Arc<ThrottleStore>,
}

impl std::fmt::Debug for DynRouter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DynRouter")
            .field("cap", &self.cap)
            .finish_non_exhaustive()
    }
}

/// Where a request's pool comes from.
#[derive(Clone)]
enum Source {
    Static(Pool),
    #[cfg(feature = "tenancy")]
    Tenant,
}

/// The request's tenant, when the pool is one.
#[cfg(feature = "tenancy")]
type ReqOrg = Option<Arc<crate::core::tenant::Org>>;
#[cfg(not(feature = "tenancy"))]
type ReqOrg = ();

impl DynRouter {
    #[must_use]
    pub fn new(resolver: impl DynResolve) -> Self {
        Self {
            resolver: Arc::new(resolver),
            cache: Arc::default(),
            access: DynAccess::default(),
            cap: 1024,
            throttle: ThrottleStore::shared(),
        }
    }

    /// Who reaches the resolver (default [`DynAccess::Codenames`]).
    #[must_use]
    pub fn access(mut self, access: DynAccess) -> Self {
        self.access = access;
        self
    }

    /// Most views kept mounted (default 1024); the least recently used goes.
    #[must_use]
    pub fn cache_cap(mut self, n: usize) -> Self {
        self.cap = n.max(1);
        self
    }

    /// Forget `table`'s view on `pool`, for every tenant on it: the next
    /// request reads the catalog. Only this process: other replicas see a
    /// new table within `MISS_TTL` (5 s), and a changed one on its first error.
    pub fn invalidate(&self, pool: &Pool, table: &str) {
        let addr = PoolId::addr_of(pool);
        let mut cache = self.lock();
        cache.generation += 1;
        cache.entries.retain(|k, _| !(k.0 == addr && k.2 == table));
        cache.misses.retain(|k, _| !(k.0 == addr && k.2 == table));
    }

    /// Mount on one pool. Mounts of one router share a throttle budget
    /// per table name, across pools too.
    pub fn router(&self, prefix: &str, pool: impl Into<Pool>) -> Router {
        self.mount(prefix, Source::Static(pool.into()))
    }

    /// Mount per tenant: each request uses its tenant's pool, and access
    /// is checked against that tenant.
    #[cfg(feature = "tenancy")]
    pub fn tenant_router(&self, prefix: &str) -> Router {
        self.mount(prefix, Source::Tenant)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Cache> {
        self.cache.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn mount(&self, prefix: &str, source: Source) -> Router {
        let prefix = prefix.trim_end_matches('/').to_owned();
        let state = Arc::new((self.clone(), source, prefix.clone()));
        let handler = {
            let state = state.clone();
            move |Path(path): Path<HashMap<String, String>>, req: Request| {
                let state = state.clone();
                async move {
                    let (router, source, prefix) = &*state;
                    let table = path.get("dyn_table").cloned().unwrap_or_default();
                    Self::dispatch(router, source, prefix, table, req).await
                }
            }
        };
        Router::new()
            .route(&format!("{prefix}/{{dyn_table}}"), any(handler.clone()))
            .route(&format!("{prefix}/{{dyn_table}}/{{pk}}"), any(handler))
    }

    async fn dispatch(
        &self,
        source: &Source,
        prefix: &str,
        table: String,
        req: Request,
    ) -> Response {
        let (mut parts, body) = req.into_parts();
        let (pool, org) = match pool_of(source, &parts).await {
            Ok(p) => p,
            Err(resp) => return resp,
        };
        if let Some(refused) = self.access.refuse(&mut parts, &pool, &org, &table).await {
            return refused;
        }
        let key = (PoolId::addr_of(&pool), slug(&org), table);
        let router = match self.view_router(&key, &parts, &pool, prefix).await {
            Ok(Some(r)) => r,
            // Refused looks like unknown: no table oracle.
            Ok(None) => return crate::http::error_format::not_found_response(),
            Err(e) if e.is_unknown_table() => {
                return crate::http::error_format::not_found_response()
            }
            Err(e @ DynModelError::InternLimit { .. }) => return ApiError::from(e).into_response(),
            // A resolver's or a view's failure is the server's, never the client's.
            Err(e) => {
                return ApiError::logged(StatusCode::INTERNAL_SERVER_ERROR, "dyn_models", e)
                    .into_response();
            }
        };
        parts.extensions.insert(pinned_request(pool, org));
        let resp = match router.oneshot(Request::from_parts(parts, body)).await {
            Ok(r) => r,
            Err(never) => match never {},
        };
        // The table moved under the view: the next request re-reads it.
        if resp.extensions().get::<StaleSchema>().is_some() {
            let mut cache = self.lock();
            cache.generation += 1;
            cache.entries.remove(&key);
        }
        resp
    }

    /// The mounted router for `key`, resolving it when the resolver hands
    /// back another view than the cached one.
    async fn view_router(
        &self,
        key: &Key,
        parts: &Parts,
        pool: &Pool,
        prefix: &str,
    ) -> Result<Option<Router>, DynModelError> {
        let table = key.2.as_str();
        let (cached, generation) = {
            let cache = self.lock();
            if cache
                .misses
                .get(key)
                .is_some_and(|at| at.elapsed() < MISS_TTL)
            {
                return Ok(None);
            }
            (
                cache.entries.get(key).map(|m| m.view.clone()),
                cache.generation,
            )
        };
        let view = match self
            .resolver
            .resolve(table, parts, pool, cached.as_ref())
            .await
        {
            Ok(Some(view)) => view,
            // A refusal may depend on the caller, who is not in the key: never cached.
            Ok(None) => return Ok(None),
            Err(e) => {
                if e.is_unknown_table() {
                    self.missed(key, generation);
                }
                return Err(e);
            }
        };
        if view.model.check_target(&pool).is_err() || view.model.table() != table {
            return Err(DynModelError::WrongTarget {
                table: table.to_owned(),
            });
        }
        let mut cache = self.lock();
        cache.tick += 1;
        let tick = cache.tick;
        if let Some(m) = cache.entries.get_mut(key).filter(|m| m.view.same(&view)) {
            m.last_used = tick;
            return Ok(Some(m.router.clone()));
        }
        let router = mount_view(&view, &format!("{prefix}/{table}"), &self.throttle)?;
        if self.access == DynAccess::Codenames && !view.has_default_perms() {
            tracing::warn!(
                target: "rustango::dyn_models",
                table,
                "the view sets its own codenames, but the router still requires `{table}.<action>` first; \
                 use `DynAccess::SignedIn` (or `Public` for public reads)"
            );
        }
        // An invalidation ran while this resolved: serve, but keep nothing.
        if cache.generation != generation {
            return Ok(Some(router));
        }
        cache
            .entries
            .retain(|_, m| !m.view.model.target.is_closed());
        while cache.entries.len() >= self.cap {
            let Some(old) = cache
                .entries
                .iter()
                .min_by_key(|(_, m)| m.last_used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            cache.entries.remove(&old);
        }
        cache.entries.insert(
            key.clone(),
            Mounted {
                view,
                router: router.clone(),
                last_used: tick,
            },
        );
        Ok(Some(router))
    }

    /// Remember that `key` names no table, unless an invalidation ran
    /// since `generation` was read: the table may exist by now.
    fn missed(&self, key: &Key, generation: u64) {
        let mut cache = self.lock();
        if cache.generation != generation {
            return;
        }
        cache.entries.remove(key);
        if cache.misses.len() >= MISS_CAP {
            cache.misses.retain(|_, at| at.elapsed() < MISS_TTL);
        }
        // Still full: the oldest go, so a flood cannot clear every entry.
        while cache.misses.len() >= MISS_CAP {
            let Some(old) = cache
                .misses
                .iter()
                .min_by_key(|(_, at)| **at)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            cache.misses.remove(&old);
        }
        cache.misses.insert(key.clone(), Instant::now());
    }

    #[cfg(test)]
    pub(crate) fn cached(&self) -> usize {
        self.lock().entries.len()
    }
}

/// Mount one view; its access is decided before it serves.
fn mount_view(
    view: &DynView,
    path: &str,
    throttle: &Arc<ThrottleStore>,
) -> Result<Router, DynModelError> {
    let vs = view.viewset();
    let gates = vs.gates();
    let routes: Vec<(&str, &crate::auth::access::Gate)> =
        gates.iter().map(|(a, g)| (*a, g)).collect();
    crate::auth::access::decided("DynRouter", view.model.table(), &routes, UNDECIDED_FIX)
        .map_err(|why| DynModelError::Undecided { why })?;
    Ok(vs.router_pinned(path, throttle.clone()))
}

const UNDECIDED_FIX: &str = "give the view codenames (`DynView::permissions`), or `read_only()` \
                             with `public_reads()`";

#[cfg(feature = "tenancy")]
fn slug(org: &ReqOrg) -> Option<String> {
    org.as_ref().map(|o| o.slug.clone())
}

#[cfg(not(feature = "tenancy"))]
fn slug(_: &ReqOrg) -> Option<String> {
    None
}

#[cfg_attr(
    not(feature = "tenancy"),
    allow(clippy::let_unit_value, unused_variables)
)]
fn pinned_request(pool: Pool, org: ReqOrg) -> PinnedRequest {
    PinnedRequest {
        pool,
        #[cfg(feature = "tenancy")]
        org,
    }
}

/// The request's pool, and its tenant.
#[cfg_attr(not(feature = "tenancy"), allow(unused_variables))]
async fn pool_of(source: &Source, parts: &Parts) -> Result<(Pool, ReqOrg), Response> {
    match source {
        #[cfg(feature = "tenancy")]
        Source::Static(pool) => Ok((pool.clone(), None)),
        #[cfg(not(feature = "tenancy"))]
        Source::Static(pool) => Ok((pool.clone(), ())),
        #[cfg(feature = "tenancy")]
        Source::Tenant => {
            use crate::tenancy::extractors::TenantRejection;
            let org = match crate::tenancy::middleware::request_org(parts, &parts.extensions).await
            {
                Some(Ok(Some(org))) => org,
                Some(Ok(None)) => return Err(TenantRejection::NotFound.into_response()),
                Some(Err(e)) => return Err(TenantRejection::from(e).into_response()),
                None => return Err(TenantRejection::MissingContext.into_response()),
            };
            match crate::tenancy::middleware::request_pool(&parts.extensions, &org).await {
                // A schema tenant's pool must name its schema, or nothing would qualify its tables.
                Some(Ok(pool))
                    if org.storage_mode == crate::core::tenant::StorageMode::Schema
                        && crate::sql::tenant_schema_of(&pool).is_none() =>
                {
                    let e = DynModelError::UntaggedTenantPool {
                        tenant: org.slug.clone(),
                    };
                    Err(
                        ApiError::logged(StatusCode::INTERNAL_SERVER_ERROR, "dyn_models", e)
                            .into_response(),
                    )
                }
                Some(Ok(pool)) => Ok((pool, Some(org))),
                Some(Err(e)) => Err(TenantRejection::from(e).into_response()),
                None => Err(TenantRejection::MissingContext.into_response()),
            }
        }
    }
}

/// Refused or unknown tables are one 404; the rest leak no detail.
impl From<DynModelError> for ApiError {
    fn from(e: DynModelError) -> Self {
        match e {
            e if e.is_unknown_table() => Self::not_found("not found"),
            DynModelError::InternLimit { .. } => {
                Self::logged(StatusCode::SERVICE_UNAVAILABLE, "dyn_models", e)
            }
            // Fixed text: the field list is the server's, and the table name is not the client's to learn.
            DynModelError::UnknownField { .. } => Self::bad_request("unknown field"),
            DynModelError::Form(_) | DynModelError::NotFilterable { .. } => {
                Self::bad_request(e.to_string())
            }
            other => Self::logged(StatusCode::INTERNAL_SERVER_ERROR, "dyn_models", other),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Nothing;

    #[async_trait::async_trait]
    impl DynResolve for Nothing {
        async fn resolve(
            &self,
            _: &str,
            _: &Parts,
            _: &Pool,
            _: Option<&DynView>,
        ) -> Result<Option<DynView>, DynModelError> {
            Ok(None)
        }
    }

    fn key(i: usize) -> Key {
        (1, None, format!("t{i}"))
    }

    /// A full miss cache drops its oldest entry, not every entry.
    #[test]
    fn a_full_miss_cache_drops_the_oldest() {
        let r = DynRouter::new(Nothing);
        for i in 0..=MISS_CAP {
            r.missed(&key(i), 0);
        }
        let cache = r.lock();
        assert_eq!(cache.misses.len(), MISS_CAP);
        assert!(!cache.misses.contains_key(&key(0)), "the oldest stayed");
        assert!(cache.misses.contains_key(&key(1)) && cache.misses.contains_key(&key(MISS_CAP)));
    }

    /// A miss read before an invalidation is not kept.
    #[test]
    fn a_miss_from_before_an_invalidation_is_not_kept() {
        let r = DynRouter::new(Nothing);
        r.lock().generation += 1;
        r.missed(&key(0), 0);
        assert!(r.lock().misses.is_empty());
    }
}
