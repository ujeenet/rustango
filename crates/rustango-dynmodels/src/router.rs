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

use super::tuning::Step;
use super::{DynModel, DynModelError, DynTuning};
use rustango::__dynmodels::{self as seam, CallerNeed, RequestPin, Throttle};
use rustango::api::viewset::{ViewSet, ViewSetPerms};
use rustango::core::{JsonAs, QueryError};
use rustango::http::api_errors::ApiError;
use rustango::sql::{ExecError, Pool};

/// Picks the view a path name serves. Gets the request's own pool (a
/// tenant's scoped pool under `tenant_router`), never the registry.
#[async_trait::async_trait]
pub trait DynResolve: Send + Sync + 'static {
    /// `None` answers 404 and must read no catalog. `cached` is the view
    /// this router served last for the pool and name: hand it back while
    /// current. If you decide by `req`, it may be another caller's view.
    async fn resolve(
        &self,
        name: &str,
        req: &Parts,
        pool: &Pool,
        cached: Option<&DynView>,
    ) -> Result<Option<DynView>, DynModelError>;

    /// Whether the table of `view` is being changed, or is another one by now.
    /// Asked only after `view` answered with a server error: a `true` makes it a
    /// 503 with `Retry-After`.
    async fn changed_since(&self, _view: &DynView, _pool: &Pool) -> bool {
        false
    }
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
    owned_by: Option<rustango::api::viewset::OwnedBy>,
    /// What `customize` set, run on each `ViewSet` this builds.
    tuning: Vec<Step>,
    /// `customize` set a row filter, so callers may see different rows.
    filters_rows: bool,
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
    ViewSetPerms::default()
        .with_list(vec![view.clone()])
        .with_retrieve(vec![view])
        .with_create(vec![add])
        .with_update(vec![change])
        .with_destroy(vec![delete])
}

fn owned(names: &[&str]) -> Vec<String> {
    names.iter().map(|&s| s.to_owned()).collect()
}

impl DynView {
    /// # Errors
    /// [`DynModelError::UnknownField`], [`DynModelError::CredentialField`], or
    /// [`DynModelError::NoSinglePrimaryKey`] for a table without one.
    pub fn new(model: &DynModel, fields: &[&str]) -> Result<Self, DynModelError> {
        model.key()?;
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
            tuning: Vec::new(),
            filters_rows: false,
            version: 0,
        })
    }

    /// `?field=` filters.
    ///
    /// # Errors
    /// An unknown, credential or not filterable field.
    pub fn filter_fields(mut self, fields: &[&str]) -> Result<Self, DynModelError> {
        self.model.check_sortable(fields)?;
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
        self.model.check_sortable(fields)?;
        self.ordering = Some(owned(fields));
        Ok(self)
    }

    /// JSON key paths a query string may filter on, each read as `as_`.
    ///
    /// # Errors
    /// [`DynModelError::JsonPath`] for a path the ViewSet would refuse.
    pub fn filter_json_paths(mut self, paths: &[(&str, JsonAs)]) -> Result<Self, DynModelError> {
        for (path, as_) in paths {
            seam::check_json_path(self.model.schema(), path, *as_).map_err(|why| {
                DynModelError::JsonPath {
                    path: (*path).to_owned(),
                    why,
                }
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
    pub fn owned_by(mut self, by: rustango::api::viewset::OwnedBy) -> Result<Self, DynModelError> {
        self.model.field_named(seam::owner_column(&by))?;
        self.owned_by = Some(by);
        Ok(self)
    }

    /// Set how the view pages, and more: see [`DynTuning`]. Call it again to
    /// add to what an earlier call set.
    ///
    /// ```no_run
    /// # use rustango_dynmodels::{DynModelError, DynView};
    /// fn events(view: DynView) -> Result<DynView, DynModelError> {
    ///     view.customize(|t| t.cursor_pagination_desc("id").page_size(50))
    /// }
    /// ```
    ///
    /// # Errors
    /// The first wrong field name in the hook.
    pub fn customize(
        mut self,
        hook: impl FnOnce(&mut DynTuning) -> &mut DynTuning,
    ) -> Result<Self, DynModelError> {
        let mut tuning = DynTuning::new(&self.model, &self.fields);
        hook(&mut tuning);
        self.filters_rows |= tuning.filters_rows;
        self.tuning.extend(tuning.finish()?);
        Ok(self)
    }

    /// The model it serves.
    #[must_use]
    pub fn model(&self) -> &DynModel {
        &self.model
    }

    /// The columns a caller reads, and whether it hides rows from some callers.
    #[cfg(feature = "tables")]
    pub(crate) fn shows(&self) -> (&[String], bool) {
        #[cfg(feature = "tenancy")]
        let owned = self.owned_by.is_some();
        #[cfg(not(feature = "tenancy"))]
        let owned = false;
        (&self.fields, self.filters_rows || owned)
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

    /// The same view in everything it serves. No `..`: a new field must be
    /// compared too, or one caller gets another's view.
    fn same(&self, other: &Self) -> bool {
        let Self {
            model,
            fields,
            filter,
            search,
            ordering,
            json_paths,
            perms,
            read_only,
            #[cfg(feature = "tenancy")]
            owned_by,
            tuning,
            filters_rows,
            version,
        } = self;
        // A hook has no equality, so only a clone's hooks are the same.
        let same_tuning = tuning.len() == other.tuning.len()
            && tuning
                .iter()
                .zip(&other.tuning)
                .all(|(a, b)| Arc::ptr_eq(a, b));
        #[cfg(feature = "tenancy")]
        let same_owner = *owned_by == other.owned_by;
        #[cfg(not(feature = "tenancy"))]
        let same_owner = true;
        std::ptr::eq(model.schema(), other.model.schema())
            && model.pin.same(&other.model.pin)
            && *fields == other.fields
            && *filter == other.filter
            && *search == other.search
            && *ordering == other.ordering
            && *json_paths == other.json_paths
            && *perms == other.perms
            && *read_only == other.read_only
            && same_owner
            && same_tuning
            && *filters_rows == other.filters_rows
            && *version == other.version
    }

    /// The codenames `new` set, which `DynAccess::Codenames` checks up front.
    fn has_default_perms(&self) -> bool {
        self.perms == default_perms(self.model.table())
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
        self.tuning.iter().fold(vs, |vs, step| step(vs))
    }
}

/// One mounted view. It holds no pool: each request brings its own.
struct Mounted {
    view: DynView,
    /// `router` has its full path, so it answers under this prefix only.
    prefix: String,
    router: Router,
    last_used: u64,
}

/// Pool address, tenant slug, table.
type Key = (usize, Option<String>, String);

/// How long a name that resolved to nothing answers 404 without a resolve.
const MISS_TTL: Duration = Duration::from_secs(5);
const MISS_CAP: usize = 4096;
/// Different views kept for one table and prefix, for a resolver that decides per caller.
const VIEWS_PER_TABLE: usize = 8;

#[derive(Default)]
struct Cache {
    entries: HashMap<Key, Vec<Mounted>>,
    misses: HashMap<Key, Instant>,
    tick: u64,
    /// Bumped by every invalidation, so a resolve that raced one is not kept.
    generation: u64,
}

impl Cache {
    fn mounted(&self) -> usize {
        self.entries.values().map(Vec::len).sum()
    }

    /// The view of `key` served last.
    fn latest(&self, key: &Key) -> Option<&DynView> {
        let views = self.entries.get(key)?;
        let m = views.iter().max_by_key(|m| m.last_used)?;
        Some(&m.view)
    }

    /// Keep `new`; past a cap the least recently used view goes.
    fn keep(&mut self, key: &Key, new: Mounted, cap: usize) {
        self.retain(|m| !m.view.model.pin.is_closed());
        let views = self.entries.entry(key.clone()).or_default();
        let prefix = new.prefix.clone();
        views.push(new);
        let here = || views.iter().filter(|m| m.prefix == prefix);
        if here().count() > VIEWS_PER_TABLE {
            let oldest = here().map(|m| m.last_used).min();
            views.retain(|m| Some(m.last_used) != oldest);
        }
        while self.mounted() > cap {
            // Each use has its own tick, so this drops one view.
            let oldest = self.entries.values().flatten().map(|m| m.last_used).min();
            self.retain(|m| Some(m.last_used) != oldest);
        }
    }

    fn retain(&mut self, keep: impl Fn(&Mounted) -> bool) {
        self.entries.retain(|_, views| {
            views.retain(&keep);
            !views.is_empty()
        });
    }
}

/// Who reaches the resolver. Checked before any catalog read, so a caller
/// it refuses costs no resolve; the view's own codenames still apply after.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum DynAccess {
    /// The codename [`DynView::new`] sets for the request's action:
    /// `{table}.view`, `add`, `change` or `delete`. A signed-in caller without
    /// it gets a 403, or a 404 when they may not view the table either.
    #[default]
    Codenames,
    /// Any signed-in caller; for views with other codenames.
    SignedIn,
    /// Anyone, for `public_reads` views: the resolver runs for every caller.
    Public,
}

impl DynAccess {
    /// The refusal for a caller this level does not let through.
    async fn refuse(self, parts: &mut Parts, pin: &RequestPin, table: &str) -> Option<Response> {
        match self {
            Self::Public => None,
            Self::SignedIn => pin.refusal(parts, CallerNeed::SignedIn).await,
            Self::Codenames => pin.refusal_on(parts, table, action(&parts.method)).await,
        }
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

fn writes(method: &axum::http::Method) -> bool {
    matches!(action(method), "add" | "change")
}

/// The links of `model` to a table whose `{table}.view` the caller lacks. The
/// admin closes the same ones.
async fn closed_links(model: &DynModel, pin: &RequestPin, parts: &mut Parts) -> Vec<String> {
    let mut closed = Vec::new();
    for link in &model.links.relations {
        let view = format!("{}.view", link.to);
        let need = CallerNeed::Codename(&view);
        if pin.refusal(parts, need).await.is_some() {
            closed.push(link.column.clone());
        }
    }
    closed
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
    throttle: Throttle,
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

impl DynRouter {
    #[must_use]
    pub fn new(resolver: impl DynResolve) -> Self {
        Self {
            resolver: Arc::new(resolver),
            cache: Arc::default(),
            access: DynAccess::default(),
            cap: 1024,
            throttle: Throttle::new(),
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
        let addr = seam::pool_addr(pool);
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
        let mut pin = match pin_of(source, &parts).await {
            Ok(p) => p,
            Err(resp) => return resp,
        };
        if let Some(refused) = self.access.refuse(&mut parts, &pin, &table).await {
            return refused;
        }
        let key = (
            seam::pool_addr(pin.pool()),
            pin.slug().map(str::to_owned),
            table,
        );
        let (router, view) = match self.view_router(&key, &parts, pin.pool(), prefix).await {
            Ok(Some(found)) => found,
            // Refused looks like unknown: no table oracle.
            Ok(None) => return seam::not_found(),
            Err(e) if e.is_unknown_table() => return seam::not_found(),
            Err(
                e @ (DynModelError::InternLimit { .. }
                | DynModelError::TenantLimit { .. }
                | DynModelError::Busy { .. }
                | DynModelError::HalfDone { .. }
                | DynModelError::UnknownFormat { .. }),
            ) => return ApiError::from(e).into_response(),
            // A resolver's or a view's failure is the server's, never the client's.
            Err(e) => {
                return ApiError::logged(StatusCode::INTERNAL_SERVER_ERROR, LOG, e).into_response();
            }
        };
        // Its own check would say 403 to who may not even view it.
        if self.access != DynAccess::Codenames && view.has_default_perms() {
            let codenames = DynAccess::Codenames;
            if let Some(refused) = codenames.refuse(&mut parts, &pin, &key.2).await {
                return refused;
            }
        }
        if self.access == DynAccess::Codenames && writes(&parts.method) {
            pin.close_links(closed_links(&view.model, &pin, &mut parts).await);
        }
        let pool = pin.pool().clone();
        let answer = pin.serve(router, Request::from_parts(parts, body)).await;
        // The table moved under the view: the next request re-reads it.
        if answer.stale {
            let mut cache = self.lock();
            cache.generation += 1;
            cache.entries.remove(&key);
        }
        let failed = answer.response.status() == StatusCode::INTERNAL_SERVER_ERROR;
        if failed && self.resolver.changed_since(&view, &pool).await {
            return ApiError::from(DynModelError::Busy { table: key.2 }).into_response();
        }
        answer.response
    }

    /// The mounted router for `key`, resolving it when the resolver hands
    /// back another view than the cached one.
    async fn view_router(
        &self,
        key: &Key,
        parts: &Parts,
        pool: &Pool,
        prefix: &str,
    ) -> Result<Option<(Router, DynView)>, DynModelError> {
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
            (cache.latest(key).cloned(), cache.generation)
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
        if view.model.on(pool).is_err() || view.model.table() != table {
            return Err(DynModelError::WrongTarget {
                table: table.to_owned(),
            });
        }
        let mut cache = self.lock();
        cache.tick += 1;
        let tick = cache.tick;
        let mut views = cache.entries.get_mut(key).into_iter().flatten();
        if let Some(m) = views.find(|m| m.prefix == prefix && m.view.same(&view)) {
            m.last_used = tick;
            return Ok(Some((m.router.clone(), view)));
        }
        let router = mount_view(&view, &format!("{prefix}/{table}"), &self.throttle)?;
        if self.access == DynAccess::Codenames && !view.has_default_perms() {
            tracing::warn!(
                target: "rustango_dynmodels",
                table,
                "the view sets its own codenames, but the router still requires `{table}.<action>` first; \
                 use `DynAccess::SignedIn` (or `Public` for public reads)"
            );
        }
        // An invalidation ran while this resolved: serve, but keep nothing.
        if cache.generation != generation {
            return Ok(Some((router, view)));
        }
        let new = Mounted {
            view: view.clone(),
            prefix: prefix.to_owned(),
            router: router.clone(),
            last_used: tick,
        };
        cache.keep(key, new, self.cap);
        Ok(Some((router, view)))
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
        self.lock().mounted()
    }
}

/// Mount one view; its access is decided before it serves.
fn mount_view(view: &DynView, path: &str, throttle: &Throttle) -> Result<Router, DynModelError> {
    seam::mount(view.viewset(), path, throttle, UNDECIDED_FIX)
        .map_err(|why| DynModelError::Undecided { why })
}

const UNDECIDED_FIX: &str = "give the view codenames (`DynView::permissions`), or `read_only()` \
                             with `public_reads()`";

/// What logged errors name as their place.
const LOG: &str = "rustango_dynmodels";

/// The request's pool and its tenant.
#[cfg_attr(
    not(feature = "tenancy"),
    allow(unused_variables, clippy::unused_async)
)]
async fn pin_of(source: &Source, parts: &Parts) -> Result<RequestPin, Response> {
    match source {
        Source::Static(pool) => Ok(RequestPin::fixed(pool.clone())),
        #[cfg(feature = "tenancy")]
        Source::Tenant => RequestPin::tenant(parts).await.map_err(refused),
    }
}

#[cfg(feature = "tenancy")]
pub(crate) fn refused(why: seam::RequestRefused) -> Response {
    match why {
        seam::RequestRefused::Answer(resp) => resp,
        seam::RequestRefused::Untagged { tenant } => {
            let e = DynModelError::UntaggedTenantPool { tenant };
            ApiError::logged(StatusCode::INTERNAL_SERVER_ERROR, LOG, e).into_response()
        }
    }
}

/// Refused or unknown tables are one 404; the rest leak no detail.
impl From<DynModelError> for ApiError {
    fn from(e: DynModelError) -> Self {
        match e {
            e if e.is_unknown_table() => Self::not_found("not found"),
            // A moment later the change is over.
            e if e.table_changed() => {
                Self::logged(StatusCode::SERVICE_UNAVAILABLE, LOG, e).with_retry_after(1)
            }
            DynModelError::InternLimit { .. }
            | DynModelError::TenantLimit { .. }
            | DynModelError::UnknownFormat { .. }
            | DynModelError::TooSlow { .. } => {
                Self::logged(StatusCode::SERVICE_UNAVAILABLE, LOG, e)
            }
            // Fixed text: the field list is the server's, and the table name is not the client's to learn.
            DynModelError::UnknownField { .. } => Self::bad_request("unknown field"),
            DynModelError::Form(_)
            | DynModelError::NotFilterable { .. }
            | DynModelError::ReadOnly { .. } => Self::bad_request(e.to_string()),
            DynModelError::BrokenRule { columns, why } => seam::broken_rule_answer(&columns, why),
            DynModelError::StillReferenced { .. } => seam::still_referenced_answer(),
            DynModelError::Deleted { .. } => {
                Self::conflict("the row with this key is deleted; restore it first")
            }
            DynModelError::Row { row, why } => {
                seam::with_prefix((*why).into(), &format!("row {row}: "))
            }
            DynModelError::Query(q) => refused_query(&q),
            DynModelError::Exec(e) => match *e {
                ExecError::Query(q) => refused_query(&q),
                e => seam::database_answer(LOG, &e),
            },
            DynModelError::Forbidden { why, .. } => Self::forbidden(why),
            // Without the table name.
            DynModelError::Totals { why, .. } => Self::bad_request(why.to_string()),
            other => Self::logged(StatusCode::INTERNAL_SERVER_ERROR, LOG, other),
        }
    }
}

/// A value that a field refuses is the client's, any other wrong query ours.
fn refused_query(e: &QueryError) -> ApiError {
    let answer = seam::refused_value_answer(e);
    answer.unwrap_or_else(|| ApiError::logged(StatusCode::INTERNAL_SERVER_ERROR, LOG, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whatever shapes a view makes it another one; a clone stays the same.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn a_view_is_the_same_only_when_everything_is() {
        let pool = rustango::testkit::matrix::sqlite_file_pool().await;
        let ddl = "CREATE TABLE dyn_same (id INTEGER PRIMARY KEY, name VARCHAR(9), meta JSON)";
        rustango::sql::raw_execute_pool(ddl, Vec::new(), &pool)
            .await
            .unwrap();
        let table = crate::DynIdent::new("dyn_same").unwrap();
        let model = DynModel::reflect(&table, &pool).await.unwrap();
        let base = || DynView::new(&model, &["id", "name", "meta"]).unwrap();
        let path = |as_| base().filter_json_paths(&[("meta__a", as_)]).unwrap();
        let page = |n| base().customize(|t| t.page_size(n)).unwrap();
        let views = [
            base(),
            DynView::new(&model, &["id", "name"]).unwrap(),
            base().filter_fields(&["name"]).unwrap(),
            base().search_fields(&["name"]).unwrap(),
            base().ordering_fields(&["name"]).unwrap(),
            path(JsonAs::Number),
            path(JsonAs::String),
            base().permissions(ViewSetPerms::default().with_list(vec!["x".into()])),
            base().public_reads(),
            base().read_only(),
            #[cfg(feature = "tenancy")]
            base()
                .owned_by(rustango::api::viewset::OwnedBy::column("id"))
                .unwrap(),
            page(5),
            page(9),
            base().with_version(1),
        ];
        for (i, a) in views.iter().enumerate() {
            for (j, b) in views.iter().enumerate() {
                assert_eq!(a.same(&b.clone()), i == j, "views {i} and {j}");
            }
        }
        assert!(base().same(&base()), "built twice alike");
    }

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
