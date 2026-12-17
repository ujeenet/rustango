//! REST endpoints for tables a resolver names at request time. Each
//! resolved view mounts a [`ViewSet`] once per pool and table; a request
//! the resolver refuses gets the framework's plain 404.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use axum::extract::{Path, Request};
use axum::http::request::Parts;
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::Router;
use tower::ServiceExt as _;

use super::{DynModel, DynModelError};
use crate::api::viewset::{ViewSet, ViewSetPerms};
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

fn owned(names: &[&str]) -> Vec<String> {
    names.iter().map(|&s| s.to_owned()).collect()
}

impl DynView {
    /// # Errors
    /// [`DynModelError::UnknownField`] or [`DynModelError::CredentialField`].
    pub fn new(model: &DynModel, fields: &[&str]) -> Result<Self, DynModelError> {
        model.check_fields(fields)?;
        let [add, change, delete, view] = crate::auth::permissions::model_codenames(model.table());
        Ok(Self {
            model: model.clone(),
            fields: owned(fields),
            filter: Vec::new(),
            search: Vec::new(),
            ordering: None,
            json_paths: Vec::new(),
            perms: ViewSetPerms {
                list: vec![view.clone()],
                retrieve: vec![view],
                create: vec![add],
                update: vec![change],
                destroy: vec![delete],
                ..ViewSetPerms::default()
            },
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
            let paths: Vec<(&str, JsonAs)> =
                self.json_paths.iter().map(|(p, a)| (p.as_str(), *a)).collect();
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

/// One mounted view.
struct Mounted {
    view: DynView,
    router: Router,
    /// The tenant whose pool it is, so a replaced pool's entry goes.
    owner: Option<String>,
    last_used: u64,
}

#[derive(Default)]
struct Cache {
    entries: HashMap<(usize, String), Mounted>,
    tick: u64,
}

/// Serves `{prefix}/{table}` and `{prefix}/{table}/{pk}` for whatever the
/// resolver allows. Cheap to clone; clones share the view cache.
#[derive(Clone)]
pub struct DynRouter {
    resolver: Arc<dyn DynResolve>,
    cache: Arc<Mutex<Cache>>,
    cap: usize,
}

impl std::fmt::Debug for DynRouter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DynRouter").field("cap", &self.cap).finish_non_exhaustive()
    }
}

/// Where a request's pool comes from.
#[derive(Clone)]
enum Source {
    Static(Pool),
    #[cfg(feature = "tenancy")]
    Tenant,
}

impl DynRouter {
    #[must_use]
    pub fn new(resolver: impl DynResolve) -> Self {
        Self {
            resolver: Arc::new(resolver),
            cache: Arc::default(),
            cap: 1024,
        }
    }

    /// Most views kept mounted (default 1024); the least recently used goes.
    #[must_use]
    pub fn cache_cap(mut self, n: usize) -> Self {
        self.cap = n.max(1);
        self
    }

    /// Forget `table`'s view on `pool`: the next request reads the catalog.
    pub fn invalidate(&self, pool: &Pool, table: &str) {
        let addr = PoolId::addr_of(pool);
        self.lock().entries.remove(&(addr, table.to_owned()));
    }

    /// Mount on one pool.
    pub fn router(&self, prefix: &str, pool: impl Into<Pool>) -> Router {
        self.mount(prefix, Source::Static(pool.into()))
    }

    /// Mount per tenant: each request uses its tenant's pool.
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

    async fn dispatch(&self, source: &Source, prefix: &str, table: String, req: Request) -> Response {
        let (parts, body) = req.into_parts();
        let (pool, owner) = match pool_of(source, &parts).await {
            Ok(p) => p,
            Err(resp) => return resp,
        };
        let router = match self.view_router(&table, &parts, &pool, owner, prefix).await {
            Ok(Some(r)) => r,
            Ok(None) => return crate::http::error_format::not_found_response(),
            // Refused looks like unknown: no table oracle.
            Err(e) if e.is_unknown_table() => return crate::http::error_format::not_found_response(),
            Err(e) => return ApiError::from(e).into_response(),
        };
        let resp = match router.oneshot(Request::from_parts(parts, body)).await {
            Ok(r) => r,
            Err(never) => match never {},
        };
        // A 500 may be a dropped or altered table: the next request re-reads it.
        if resp.status().is_server_error() {
            self.invalidate(&pool, &table);
        }
        resp
    }

    /// The mounted router for `table` on `pool`, resolving it when the
    /// resolver hands back another view than the cached one.
    async fn view_router(
        &self,
        table: &str,
        parts: &Parts,
        pool: &Pool,
        owner: Option<String>,
        prefix: &str,
    ) -> Result<Option<Router>, DynModelError> {
        let key = (PoolId::addr_of(pool), table.to_owned());
        let cached = self.lock().entries.get(&key).map(|m| m.view.clone());
        let Some(view) = self
            .resolver
            .resolve(table, parts, pool, cached.as_ref())
            .await?
        else {
            self.lock().entries.remove(&key);
            return Ok(None);
        };
        if view.model.check_target(&pool).is_err() || view.model.table() != table {
            return Err(DynModelError::WrongTarget {
                table: table.to_owned(),
            });
        }
        let mut cache = self.lock();
        cache.tick += 1;
        let tick = cache.tick;
        if let Some(m) = cache.entries.get_mut(&key).filter(|m| m.view.same(&view)) {
            m.last_used = tick;
            return Ok(Some(m.router.clone()));
        }
        let router = mount_view(&view, &format!("{prefix}/{table}"), pool)?;
        // A tenant's replaced pool and closed pools drop out; then the cap.
        cache
            .entries
            .retain(|k, m| {
                (k.0 == key.0 || owner.is_none() || m.owner != owner)
                    && !m.view.model.target.is_closed()
            });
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
            key,
            Mounted {
                view,
                router: router.clone(),
                owner,
                last_used: tick,
            },
        );
        Ok(Some(router))
    }

    #[cfg(test)]
    pub(crate) fn cached(&self) -> usize {
        self.lock().entries.len()
    }
}

/// Mount one view; its access is decided before it serves.
fn mount_view(view: &DynView, path: &str, pool: &Pool) -> Result<Router, DynModelError> {
    let vs = view.viewset();
    let gates = vs.gates();
    let routes: Vec<(&str, &crate::auth::access::Gate)> = gates.iter().map(|(a, g)| (*a, g)).collect();
    crate::auth::access::decided("DynRouter", view.model.table(), &routes, UNDECIDED_FIX)
        .map_err(|why| DynModelError::Undecided { why })?;
    Ok(vs.router(path, pool.clone()))
}

const UNDECIDED_FIX: &str = "give the view codenames (`DynView::permissions`), or `read_only()` \
                             with `public_reads()`";

/// The request's pool, and whose it is.
#[cfg_attr(not(feature = "tenancy"), allow(unused_variables))]
async fn pool_of(source: &Source, parts: &Parts) -> Result<(Pool, Option<String>), Response> {
    match source {
        Source::Static(pool) => Ok((pool.clone(), None)),
        #[cfg(feature = "tenancy")]
        Source::Tenant => {
            use crate::tenancy::extractors::TenantRejection;
            let org = match crate::tenancy::middleware::request_org(parts, &parts.extensions).await {
                Some(Ok(Some(org))) => org,
                Some(Ok(None)) => return Err(TenantRejection::NotFound.into_response()),
                Some(Err(e)) => return Err(TenantRejection::from(e).into_response()),
                None => return Err(TenantRejection::MissingContext.into_response()),
            };
            match crate::tenancy::middleware::request_pool(&parts.extensions, &org).await {
                Some(Ok(pool)) => Ok((pool, Some(org.slug.clone()))),
                Some(Err(e)) => Err(TenantRejection::from(e).into_response()),
                None => Err(TenantRejection::MissingContext.into_response()),
            }
        }
    }
}

/// Refused or unknown tables are one 404; the rest leak no detail.
impl From<DynModelError> for ApiError {
    fn from(e: DynModelError) -> Self {
        use axum::http::StatusCode;
        match e {
            e if e.is_unknown_table() => Self::not_found("not found"),
            DynModelError::InternLimit { .. } => {
                Self::logged(StatusCode::SERVICE_UNAVAILABLE, "dyn_models", e)
            }
            DynModelError::Form(_)
            | DynModelError::UnknownField { .. }
            | DynModelError::NotFilterable { .. } => Self::bad_request(e.to_string()),
            other => Self::logged(StatusCode::INTERNAL_SERVER_ERROR, "dyn_models", other),
        }
    }
}
