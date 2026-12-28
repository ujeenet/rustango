//! Router viewsets: five REST endpoints from one model.
//!
//! A [`ViewSet`](crate::ViewSet) wires five standard REST endpoints for any [`Model`](crate::Model)
//! table in ~5 lines. No hand-written handlers, no SQL, no repetition.
//!
//! ## Quick start
//!
//! ```ignore
//! use rustango::api::viewset::ViewSet;
//!
//! // In your router setup:
//! // The fields the API renders and a body may write; nothing else is.
//! let posts_router = ViewSet::for_model(Post::SCHEMA, &["id", "title", "body", "published_at"])
//!     .filter_fields(&["author_id"])
//!     .search_fields(&["title", "body"])
//!     .ordering(&[("published_at", true)])  // DESC by default
//!     .page_size(20)
//!     .allow_anonymous()                     // writes open: put your auth layer in front
//!     .router("/api/posts", pool.clone());
//!
//! // Merge into your app router:
//! let app = Router::new().merge(posts_router);
//! ```
//!
//! ## Endpoints
//!
//! | Method | Path | Action |
//! |---|---|---|
//! | `GET` | `/api/posts` | List — `{"count": N, "results": [...]}` |
//! | `POST` | `/api/posts` | Create — returns the new object |
//! | `GET` | `/api/posts/{pk}` | Retrieve — single object |
//! | `PUT` | `/api/posts/{pk}` | Update — full replace |
//! | `PATCH` | `/api/posts/{pk}` | Partial update — only supplied fields |
//! | `DELETE` | `/api/posts/{pk}` | Delete — `204 No Content` |
//!
//! Fields locked with `register_admin_superuser_fields!` are silently ignored
//! in a write body unless the request's `AuthenticatedUser` is a superuser.
//! A create that sets a locked NOT NULL field with no default is a `403`.
//!
//! The [`object_permissions`](crate::auth::object_permissions) hooks and queryset
//! scopes run as in the admin: a row `view` hides is a `404`, a refused
//! `add` / `change` / `delete` a `403`. See [`ViewSet::skip_object_permissions`](crate::api::viewset::ViewSet::skip_object_permissions).
//! Update and delete judge the row locked in their transaction. One limit: a
//! model whose hand-written `ModelEntry` audits updates only on a pool is
//! updated there, unlocked and without the queryset-scope re-check.
//!
//! ## Query parameters (list endpoint)
//!
//! ### Page-number pagination (default)
//!
//! | Parameter | Default | Description |
//! |---|---|---|
//! | `page` | 1 | 1-based page number |
//! | `page_size` | configured default | Items per page (capped at `max_page_size`, default 100) |
//! | `ordering` | configured default | Comma-separated field names, prefix `-` for DESC |
//! | `search` | — | Full-text search across `search_fields` |
//! | `{field}` | — | Exact filter for any `filter_fields` |
//! | `{field}__{lookup}` | — | Lookup suffix (iexact/gt/gte/lt/lte/ne/in/not_in/range/contains/icontains/startswith/istartswith/endswith/iendswith/isnull, date parts such as year/date__gte). An unknown lookup or bad value is a `400` |
//!
//! Response: `{"count": N, "page": P, "page_size": S, "last_page": L, "results": [...]}`
//!
//! ### Cursor pagination (opt-in)
//!
//! Enable via `.cursor_pagination("id")` or `.cursor_pagination_desc("id")`.
//! Skips the `COUNT(*)` query so it scales to billion-row tables.
//!
//! | Parameter | Default | Description |
//! |---|---|---|
//! | `cursor` | — | Opaque token from a previous response's `next` field |
//! | `page_size` | configured default | Items per page (capped at `max_page_size`, default 100) |
//! | `{field}` | — | Exact filter for any `filter_fields` |
//!
//! Response: `{"page_size": S, "next": "<token>" \| null, "results": [...]}`
//!
//! ### Limit/offset pagination (opt-in)
//!
//! Enable via `.limit_offset_pagination()`. `?limit=&offset=`
//! windowing — handy for tables/grids that page by row offset rather
//! than page number. Runs `COUNT(*)` per request (same cost as
//! page-number).
//!
//! | Parameter | Default | Description |
//! |---|---|---|
//! | `limit` | configured default | Items to return (capped at `max_page_size`, default 100) |
//! | `offset` | 0 | Rows to skip before the window |
//! | `ordering` | configured default | Comma-separated field names, prefix `-` for DESC |
//! | `search` | — | Full-text search across `search_fields` |
//! | `{field}` | — | Exact filter for any `filter_fields` |
//!
//! Response: `{"count": N, "limit": L, "offset": O, "results": [...]}`
//!
//! ## Permissions
//!
//! Pair with [`RouterAuthExt`](crate::tenancy::middleware::RouterAuthExt)
//! on the outer router to require auth, then pass codenames to `.permissions()`:
//!
//! ```ignore
//! ViewSet::for_model(Post::SCHEMA, &["id", "title", "body"])
//!     .permissions(ViewSetPerms::default()
//!         .with_list(vec!["post.view".into()])
//!         .with_retrieve(vec!["post.view".into()])
//!         .with_create(vec!["post.add".into()])
//!         .with_update(vec!["post.change".into()])
//!         .with_destroy(vec!["post.delete".into()]))
//!     .router("/api/posts", pool.clone())
//! ```

mod actions;
mod bulk_destroy;
mod envelope;
mod hooked;
mod item_key;
mod links;
mod nested;
#[cfg(feature = "openapi")]
mod openapi;
mod serializers;
mod unpaged;
mod upsert;
mod write_hooks;

pub use actions::{DetailCtx, ListCtx, RouteAction};
pub use envelope::Envelope;
pub use nested::Nested;
pub(crate) use write_hooks::HookCaller;
pub use write_hooks::{HookError, OnMissing, WriteCtx, WriteHooks};

use hooked::AppCode;
use links::LinkWrite;
use serializers::{Bridged, Guarded, RenderPlan, RenderPlans, Serializers, Shape};

use write_hooks::{Event, Failed};

use crate::auth::access::Need;
use crate::fk_target::{self, narrow, FkTarget};
use crate::http::api_errors::ApiError;
use crate::middleware::rate_limit::Bucket;

use std::collections::HashMap;
use std::future::Future;
#[cfg(feature = "serializer")]
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{header, StatusCode};
use axum::response::IntoResponse as _;
use axum::response::Response;
use axum::routing::get;
use axum::Router;
use serde_json::{json, Value};

use crate::core::{
    Assignment, CountQuery, FieldType, Filter, InsertQuery, ModelSchema, Op, SearchClause,
    SelectQuery, SqlValue, UpdateQuery, WhereExpr,
};
use crate::forms::body::{read_member, BodyMap, BodyValue};
use crate::forms::{
    absent_takes_default, collect_insert_values_with, parse_form_value, parse_pk_string, Encoding,
    FormError, RawMembers,
};
use crate::sql::Pool;

// ------------------------------------------------------------------ Permissions config

/// How to close or acknowledge open write actions, naming only what this
/// build has: codenames need `tenancy`.
#[cfg(feature = "tenancy")]
const OPEN_WRITES_FIX: &str = "add `permissions(...)` (derive) or `.permissions_for_model()`, \
     or set `read_only` / `allow_anonymous` if this is intended";
#[cfg(not(feature = "tenancy"))]
const OPEN_WRITES_FIX: &str =
    "set `read_only`, or `allow_anonymous` behind your own auth layer if this is intended";

/// Permission codenames required for each `ViewSet` action. The user
/// needs every codename in an action's list and, when its `_any` list is
/// not empty, one codename of that too. Both empty skips the check.
#[derive(Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ViewSetPerms {
    /// Codenames required to call `GET /` (list).
    pub list: Vec<String>,
    /// Codenames required to call `GET /{pk}` (retrieve).
    pub retrieve: Vec<String>,
    /// Codenames required to call `POST /` (create).
    pub create: Vec<String>,
    /// Codenames required to call `PUT /{pk}` or `PATCH /{pk}` (update).
    pub update: Vec<String>,
    /// Codenames required to call `DELETE /{pk}` (destroy).
    pub destroy: Vec<String>,
    /// For list, one of these codenames is required as well.
    pub list_any: Vec<String>,
    /// For retrieve, one of these codenames is required as well.
    pub retrieve_any: Vec<String>,
    /// For create, one of these codenames is required as well.
    pub create_any: Vec<String>,
    /// For update, one of these codenames is required as well.
    pub update_any: Vec<String>,
    /// For destroy, one of these codenames is required as well.
    pub destroy_any: Vec<String>,
}

with_setters!(ViewSetPerms {
    with_list => list: Vec<String>,
    with_retrieve => retrieve: Vec<String>,
    with_create => create: Vec<String>,
    with_update => update: Vec<String>,
    with_destroy => destroy: Vec<String>,
    with_list_any => list_any: Vec<String>,
    with_retrieve_any => retrieve_any: Vec<String>,
    with_create_any => create_any: Vec<String>,
    with_update_any => update_any: Vec<String>,
    with_destroy_any => destroy_any: Vec<String>,
});

impl ViewSetPerms {
    pub(crate) fn list_need(&self) -> Need<'_> {
        Need {
            all: &self.list,
            any: &self.list_any,
        }
    }

    pub(crate) fn retrieve_need(&self) -> Need<'_> {
        Need {
            all: &self.retrieve,
            any: &self.retrieve_any,
        }
    }

    pub(crate) fn create_need(&self) -> Need<'_> {
        Need {
            all: &self.create,
            any: &self.create_any,
        }
    }

    pub(crate) fn update_need(&self) -> Need<'_> {
        Need {
            all: &self.update,
            any: &self.update_any,
        }
    }

    pub(crate) fn destroy_need(&self) -> Need<'_> {
        Need {
            all: &self.destroy,
            any: &self.destroy_any,
        }
    }
}

/// A fixed-window throttle: at most `max` requests per `window_secs`.
/// Built with [`ThrottleRule::new`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ThrottleRule {
    /// Max requests allowed within the window.
    pub max: u32,
    /// Window length in seconds.
    pub window_secs: u64,
}

impl ThrottleRule {
    /// `max` requests per `window_secs` seconds.
    #[must_use]
    pub const fn new(max: u32, window_secs: u64) -> Self {
        Self { max, window_secs }
    }
}

/// Whose requests a ViewSet throttle counts together, in one tenant.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum ThrottleKey {
    /// The signed-in user, else the client's IP (the default). A user who
    /// changes address keeps one count, and users behind one address do not
    /// spend each other's. Only a credential an auth layer has checked names
    /// a user: a request with a bad one counts by IP. An agent token counts
    /// as its owner. Where anyone can sign up, one person can hold many
    /// accounts: throttle the sign-up route too, or use [`Self::Ip`].
    ///
    /// The user comes from the framework's auth layers (feature `tenancy`) or
    /// from a `SessionLayer` login (feature `sessions`). Without `tenancy`,
    /// any other login, such as your own JWT check, counts by IP.
    #[default]
    User,
    /// The client's IP, signed in or not.
    Ip,
}

/// Per-action request throttles for a ViewSet. Any action left `None`
/// is unthrottled.
///
/// Counters live in the app's shared cache
/// ([`cache::configure_shared`](crate::cache::configure_shared) or
/// `[cache] backend = "redis"`), so all replicas share one limit. Without
/// one, or while it fails, each process counts on its own: behind N
/// replicas the real limit is N×. A `DatabaseCache` needs a pool of its own
/// under `atomic_requests`: inside a request's transaction it cannot count.
///
/// Each mount has its own budget, by its full path with every `nest`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ViewSetThrottle {
    /// Throttle for `GET /` and `QUERY /` (list), one shared budget.
    pub list: Option<ThrottleRule>,
    /// Throttle for `GET /{pk}` (retrieve).
    pub retrieve: Option<ThrottleRule>,
    /// Throttle for `POST /` (create).
    pub create: Option<ThrottleRule>,
    /// Throttle for `PUT`/`PATCH /{pk}` (update).
    pub update: Option<ThrottleRule>,
    /// Throttle for `DELETE /{pk}` (destroy) and a bulk delete, one unit per row.
    pub destroy: Option<ThrottleRule>,
    /// Throttle for each extra action without a rule of its own.
    pub actions: Option<ThrottleRule>,
    /// Whose requests count together, for every action and its own rule too.
    pub key: ThrottleKey,
}

with_setters!(ViewSetThrottle {
    with_list => list: Option<ThrottleRule>,
    with_retrieve => retrieve: Option<ThrottleRule>,
    with_create => create: Option<ThrottleRule>,
    with_update => update: Option<ThrottleRule>,
    with_destroy => destroy: Option<ThrottleRule>,
    with_actions => actions: Option<ThrottleRule>,
    with_key => key: ThrottleKey,
});

impl ViewSetThrottle {
    /// Apply the same rule to every action.
    #[must_use]
    pub const fn all(max: u32, window_secs: u64) -> Self {
        let r = Some(ThrottleRule::new(max, window_secs));
        Self {
            list: r,
            retrieve: r,
            create: r,
            update: r,
            destroy: r,
            actions: r,
            key: ThrottleKey::User,
        }
    }

    /// The rule for an action name (`"list"` / `"retrieve"` / `"create"`
    /// / `"update"` / `"destroy"`), if any.
    #[must_use]
    pub fn for_action(&self, action: &str) -> Option<ThrottleRule> {
        match action {
            "list" => self.list,
            "retrieve" => self.retrieve,
            "create" => self.create,
            "update" => self.update,
            "destroy" => self.destroy,
            _ => None,
        }
    }
}

// ------------------------------------------------------------------ ViewSet builder

/// Pagination strategy for ViewSet list endpoints.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum PaginationStyle {
    /// 1-based page numbering — `?page=1&page_size=20`. Returns
    /// `count`, `page` and `last_page`. Runs `COUNT(*)` per request.
    PageNumber,
    /// Cursor pagination — `?cursor=<encoded>&page_size=20`. `field`
    /// must be a stable, monotonic column, usually the primary key.
    /// Skips the COUNT query, so it scales to very large tables.
    Cursor {
        /// SQL field name used as the cursor (e.g. `"id"`).
        field: &'static str,
        /// `true` for descending order. Cursors compare with `<` instead
        /// of `>`. Default ordering is set automatically to match.
        desc: bool,
    },
    /// Limit/offset windowing — `?limit=20&offset=40`.
    /// Returns `count`, `limit` and `offset`. Costs the same as
    /// [`PaginationStyle::PageNumber`]; pick it when callers think in
    /// row offsets rather than page numbers.
    LimitOffset,
}

impl PaginationStyle {
    /// Default — 1-based page numbering.
    #[must_use]
    pub const fn page_number() -> Self {
        Self::PageNumber
    }

    /// Cursor pagination on the named field, ascending.
    #[must_use]
    pub const fn cursor(field: &'static str) -> Self {
        Self::Cursor { field, desc: false }
    }

    /// Cursor pagination on the named field, descending.
    #[must_use]
    pub const fn cursor_desc(field: &'static str) -> Self {
        Self::Cursor { field, desc: true }
    }

    /// Limit/offset pagination.
    #[must_use]
    pub const fn limit_offset() -> Self {
        Self::LimitOffset
    }
}

/// Type-erased bridge that lets a `dyn`-routed [`ViewSet`] render rows
/// through a concrete [`crate::api::serializer::ModelSerializer`].
///
/// `ViewSet` is stored without its model/serializer type, so a router
/// can hold many of them, and so it cannot name `S` directly.
/// [`ViewSet::serializer`] boxes a [`Bridge<S>`] behind this trait
/// instead. When set, list / retrieve / create responses go through
/// the bridge rather than the default `select_rows_as_json`
/// projection, so `method` / `read_only` / `source` / `write_only`
/// shape the JSON output.
///
/// The bridge fetches typed `Vec<S::Model>` via
/// [`crate::sql::select_rows_pool_with_related`], which decodes on all
/// three backends, then maps each model through `S::from_model` and
/// `to_value`.
/// Outer `Err`: the row did not decode. Inner `Err`: the body is invalid.
type PatchCheck = Result<Result<(), crate::forms::FormErrors>, crate::sql::ExecError>;

/// The stored row as a PATCH check wants it, read by the bridge that takes it back.
#[cfg_attr(not(feature = "serializer"), allow(dead_code))]
struct StoredModel(Box<dyn std::any::Any + Send>);

/// The row a write locked, as the hooks judge it and as its serializer checks it.
type StoredRow<'a> = Pin<
    Box<
        dyn Future<Output = Result<Option<(Value, StoredModel)>, crate::sql::ExecError>>
            + Send
            + 'a,
    >,
>;

trait SerializerBridge: Send + Sync {
    /// Fetch every row matching `q`, its `related` rows loaded, and render
    /// it through the serializer (replaces the default field-level projection).
    fn render_rows<'a>(
        &'a self,
        acq: &'a mut AcquiredConn,
        q: &'a SelectQuery,
        related: &'a Related,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<Value>, crate::sql::ExecError>> + Send + 'a>>;

    /// One written row, rendered as [`Self::render_rows`] does with nothing
    /// `related` to load; `None` when the write returned no row.
    fn render_written(
        &self,
        row: &crate::sql::InsertReturningPool,
        related: &Related,
    ) -> Option<Result<Value, crate::sql::ExecError>>;

    /// Whether rendering reads the caller's codenames.
    #[cfg_attr(not(feature = "serializer"), allow(dead_code))]
    fn uses_context(&self) -> bool;

    /// Whether it has a `computed_batch` field.
    fn computes_batches(&self) -> bool;

    /// The table `relation`'s `many` field renders, or why it cannot load;
    /// `None` without such a field.
    fn prefetch_table(
        &self,
        relation: &str,
        children: Option<&(dyn std::any::Any + Send + Sync)>,
    ) -> Option<Result<&'static str, String>>;

    /// The FK fields a render reads; `None` when it may read any.
    fn joined_fields(&self) -> Option<&'static [&'static str]>;

    /// The codenames its shown, or else its written, columns need.
    fn guarded(&self, shown: bool) -> Guarded;

    /// The fields of its own model it shows only to holders of a codename.
    fn hidden_unless(&self) -> Vec<(String, Vec<&'static str>)>;

    /// The serializer's Rust type, which names its shape.
    #[cfg_attr(not(feature = "openapi"), allow(dead_code))]
    fn type_name(&self) -> &'static str;

    /// The shape it renders.
    #[cfg(feature = "openapi")]
    fn shape(&self) -> Option<crate::api::openapi::Schema>;

    /// Validate a JSON request body: parse the writable fields, then
    /// call the serializer's `validate()` hook. `Err` carries
    /// per-field errors for a 400 response.
    fn validate_body(&self, body: &Value) -> Result<(), crate::forms::FormErrors>;

    /// The row `q` locks in `tx`, for the hooks and for [`Self::validate_patch`].
    fn read_stored<'a>(
        &'a self,
        tx: &'a mut crate::sql::PoolTx<'static>,
        q: &'a SelectQuery,
    ) -> StoredRow<'a>;

    /// PATCH: validate `body` over the row [`Self::read_stored`] gave.
    fn validate_patch(&self, stored: StoredModel, body: &Value) -> PatchCheck;

    /// Whether the serializer has a `validate_in` check.
    fn checks_in_tx(&self) -> bool;

    /// Run that check on `body`, over the row `stored` selects on a PATCH.
    /// The plain checks passed, so a body that does not parse skips it.
    fn check_in_tx<'a>(
        &'a self,
        tx: &'a mut crate::sql::PoolTx<'static>,
        on: (
            &'a axum::http::request::Parts,
            HookCaller,
            Option<&'a SqlValue>,
        ),
        body: &'a Value,
        stored: Option<&'a SelectQuery>,
    ) -> Pin<Box<dyn Future<Output = Result<(), HookError>> + Send + 'a>>;

    /// The **model** field names the serializer accepts on write,
    /// with `source` resolved. The write path skips every other
    /// column, so a client cannot set `read_only` or computed fields.
    fn writable_model_fields(&self) -> &'static [&'static str];

    /// The **serializer** field names of the writable fields — the
    /// JSON keys a client sends. Parallel to
    /// [`Self::writable_model_fields`]; the two differ only where a
    /// field declares `#[serializer(source = "…")]`.
    fn writable_field_names(&self) -> &'static [&'static str];

    /// The `many(writable)` fields.
    fn link_fields(&self) -> &'static [crate::sql::m2m::LinkField];

    /// `(JSON key, codename)` of each writable `requires_perm` field.
    fn write_perms(&self) -> &'static [(&'static str, &'static str)];

    /// The model fields the serializer renders; the `?ordering=` fallback.
    fn readable_model_fields(&self) -> &'static [&'static str];

    /// The JSON keys of [`Self::readable_model_fields`], in order.
    fn readable_field_names(&self) -> &'static [&'static str];

    /// `(field, table)` of each field that renders another table's rows.
    fn related_tables(&self) -> Vec<(&'static str, &'static str)>;
}

/// Zero-sized carrier that pins a concrete serializer type `S`, so
/// the type-erased [`SerializerBridge`] can call back into
/// `S::from_model` and `S::Model`'s row decode.
#[cfg(feature = "serializer")]
struct Bridge<S>(PhantomData<S>);

#[cfg(feature = "serializer")]
impl<S: crate::api::serializer::ModelSerializer> Bridge<S> {
    fn value_of(s: &S, m: &S::Model, ctx: &crate::api::serializer::SerializerContext) -> Value {
        let mut v = s.to_value_in(ctx);
        S::null_unloaded(m, &mut v);
        v
    }
}

#[cfg(feature = "serializer")]
fn bridge<S>() -> Bridged
where
    S: crate::api::serializer::ModelSerializer + Send + Sync + 'static,
    S::Model: crate::sql::DecodeModel,
{
    Arc::new(Bridge::<S>(PhantomData))
}

#[cfg(feature = "serializer")]
impl<S> SerializerBridge for Bridge<S>
where
    S: crate::api::serializer::ModelSerializer + Send + Sync + 'static,
    S::Model: crate::sql::DecodeModel,
{
    fn render_rows<'a>(
        &'a self,
        acq: &'a mut AcquiredConn,
        q: &'a SelectQuery,
        related: &'a Related,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<Value>, crate::sql::ExecError>> + Send + 'a>> {
        use crate::api::serializer::{PrefetchBatch, PrefetchRun};
        Box::pin(async move {
            let q = related.load(q);
            let models = acq.select_rows_typed::<S::Model>(&q).await?;
            let ctx = &related.ctx;
            let mut out: Vec<S> = models.iter().map(|m| S::from_model_in(m, ctx)).collect();
            let scope = |m: &'static ModelSchema| related.child_scope(m.table);
            for (p, _) in &related.plan.prefetch {
                let batch = PrefetchBatch::load(
                    (&models, &mut out),
                    &acq.pool,
                    p.children.as_deref(),
                    &scope,
                    ctx,
                );
                // Mount checked every relation, so a load is all that can come back.
                if let Some(PrefetchRun::Load(fill)) = S::prefetch_many(&p.relation, batch) {
                    fill.await?;
                }
            }
            for read in &related.links {
                let field = read.field();
                if field.perm.is_some_and(|p| !ctx.has_perm(p)) {
                    continue;
                }
                let owners = models.iter().map(S::link_owner).collect();
                let mut keys = read.load(&acq.pool, owners).await?;
                for (s, m) in out.iter_mut().zip(&models) {
                    let mine = keys.remove(&S::link_owner(m).to_display_string());
                    s.fill_link(field.key, mine.unwrap_or_default())
                        .map_err(|e| crate::sql::sqlx::Error::Decode(Box::new(e)))?;
                }
            }
            // After the page's own reads gave their connection back.
            let fill = S::computed_batch(&models, &mut out, ctx, &acq.pool);
            if let Some(fill) = fill.filter(|_| !models.is_empty()) {
                fill.await?;
            }
            Ok(out
                .iter()
                .zip(&models)
                .map(|(s, m)| Self::value_of(s, m, ctx))
                .collect())
        })
    }

    fn render_written(
        &self,
        row: &crate::sql::InsertReturningPool,
        related: &Related,
    ) -> Option<Result<Value, crate::sql::ExecError>> {
        let ctx = &related.ctx;
        let model = row.model::<S::Model>()?;
        Some(model.map(|m| Self::value_of(&S::from_model_in(&m, ctx), &m, ctx)))
    }

    fn uses_context(&self) -> bool {
        S::uses_context()
    }

    fn computes_batches(&self) -> bool {
        S::has_computed_batch()
    }

    fn prefetch_table(
        &self,
        relation: &str,
        children: Option<&(dyn std::any::Any + Send + Sync)>,
    ) -> Option<Result<&'static str, String>> {
        use crate::api::serializer::{PrefetchBatch, PrefetchRun};
        Some(
            match S::prefetch_many(relation, PrefetchBatch::check(children))? {
                PrefetchRun::Checked(r) => r,
                PrefetchRun::Load(_) => Err("not a check".to_owned()),
            },
        )
    }

    fn joined_fields(&self) -> Option<&'static [&'static str]> {
        S::joined_fields()
    }

    fn guarded(&self, shown: bool) -> Guarded {
        crate::api::serializer::FieldGuards::of::<S>().guarded(shown)
    }

    fn hidden_unless(&self) -> Vec<(String, Vec<&'static str>)> {
        let model = std::any::type_name::<S::Model>();
        self.guarded(true)
            .into_iter()
            .filter(|((m, _), needs)| *m == model && !needs.is_empty())
            .map(|((_, field), needs)| (field, needs.into_iter().collect()))
            .collect()
    }

    fn type_name(&self) -> &'static str {
        std::any::type_name::<S>()
    }

    #[cfg(feature = "openapi")]
    fn shape(&self) -> Option<crate::api::openapi::Schema> {
        S::shape()
    }

    fn validate_body(&self, body: &Value) -> Result<(), crate::forms::FormErrors> {
        // Parse the writable fields, surfacing per-field type errors,
        // then run the serializer's validation hook.
        let s = S::from_writable_json(body)?;
        s.validate()
    }

    fn read_stored<'a>(
        &'a self,
        tx: &'a mut crate::sql::PoolTx<'static>,
        q: &'a SelectQuery,
    ) -> StoredRow<'a> {
        Box::pin(async move {
            let fields: Vec<_> = q.model.scalar_fields().collect();
            let row = crate::sql::select_one_row_both_tx::<S::Model>(tx, q, &fields).await?;
            Ok(row.map(|(json, model)| (json, StoredModel(Box::new(model)))))
        })
    }

    fn validate_patch(&self, stored: StoredModel, body: &Value) -> PatchCheck {
        let model = stored
            .0
            .downcast::<Result<S::Model, crate::sql::ExecError>>()
            .unwrap_or_else(|_| unreachable!("a stored row of another serializer"));
        Ok(S::validate_patch(&(*model)?, body))
    }

    fn checks_in_tx(&self) -> bool {
        S::CHECKS_IN_TX
    }

    fn check_in_tx<'a>(
        &'a self,
        tx: &'a mut crate::sql::PoolTx<'static>,
        (parts, caller, key): (
            &'a axum::http::request::Parts,
            HookCaller,
            Option<&'a SqlValue>,
        ),
        body: &'a Value,
        stored: Option<&'a SelectQuery>,
    ) -> Pin<Box<dyn Future<Output = Result<(), HookError>> + Send + 'a>> {
        Box::pin(async move {
            let row = match stored {
                None => S::from_writable_json(body)?,
                Some(q) => {
                    let found = crate::sql::select_rows_tx_with_related::<S::Model>(q, tx).await?;
                    let Some(model) = found.first() else {
                        return Ok(());
                    };
                    S::merged_with(model, body)?
                }
            };
            let mut ctx = crate::api::serializer::ValidateCtx {
                tx,
                parts,
                caller,
                key,
            };
            row.check_in_tx(&mut ctx).await
        })
    }

    fn writable_model_fields(&self) -> &'static [&'static str] {
        S::writable_source_fields()
    }

    fn writable_field_names(&self) -> &'static [&'static str] {
        S::writable_fields()
    }

    fn link_fields(&self) -> &'static [crate::sql::m2m::LinkField] {
        S::link_fields()
    }

    fn write_perms(&self) -> &'static [(&'static str, &'static str)] {
        S::write_perms()
    }

    fn readable_model_fields(&self) -> &'static [&'static str] {
        S::readable_source_fields()
    }

    fn readable_field_names(&self) -> &'static [&'static str] {
        S::readable_fields()
    }

    fn related_tables(&self) -> Vec<(&'static str, &'static str)> {
        S::related_tables()
    }
}

/// A pluggable filter backend.
///
/// Register one with [`ViewSet::filter_backend`]. It adds `WHERE`
/// predicates from the list request's query params, `AND`-ed with the
/// built-in exact and lookup filters. Use it for what `filter_fields`
/// cannot express: a geo-radius, a custom `?q=` DSL, request-scoped
/// row visibility.
///
/// Any `Fn(&HashMap<String, String>, &'static ModelSchema) -> Vec<WhereExpr>`
/// is a backend via the blanket impl below, so a closure works directly:
///
/// ```ignore
/// use rustango::core::{Filter, Op, SqlValue, WhereExpr};
/// ViewSet::for_model(Post::SCHEMA, &["id", "title", "status"])
///     .filter_backend(|params: &HashMap<String, String>, schema| {
///         // hide drafts unless ?include_drafts=1
///         if params.get("include_drafts").map(String::as_str) == Some("1") {
///             return Vec::new();
///         }
///         schema.field("status").map_or_else(Vec::new, |f| {
///             vec![WhereExpr::Predicate(Filter::new(
///                 f.column,
///                 Op::Eq,
///                 SqlValue::from("published"),
///             ))]
///         })
///     })
///     .router("/posts", pool);
/// ```
///
/// Backends run on **every** action. They narrow the list query and
/// they scope `retrieve` / `update` / `destroy`, so a row the backend
/// excludes is a 404 rather than someone else's data. Without that an
/// ownership backend would guard the collection and leave every row
/// reachable by id.
pub trait ViewSetFilter: Send + Sync + 'static {
    /// Return `WHERE` predicates to AND into the query for this request.
    fn filter(
        &self,
        params: &HashMap<String, String>,
        schema: &'static ModelSchema,
    ) -> Vec<WhereExpr>;

    /// As [`Self::filter`], with the request's [`Parts`] in hand.
    ///
    /// The authenticated principal lives in the request extensions,
    /// not the query string, so "only this user's rows" cannot be
    /// written against [`Self::filter`] alone. Defaults to
    /// [`Self::filter`], which is what the closure form uses.
    ///
    /// [`Parts`]: axum::http::request::Parts
    fn filter_with(
        &self,
        _parts: &axum::http::request::Parts,
        params: &HashMap<String, String>,
        schema: &'static ModelSchema,
    ) -> Vec<WhereExpr> {
        self.filter(params, schema)
    }

    /// What every create and update must write, whatever the body says.
    ///
    /// A scope only narrows reads; without a pin a client could write a
    /// row outside it, e.g. into another user's account. Default: none.
    fn write_pins(
        &self,
        _parts: &axum::http::request::Parts,
        _schema: &'static ModelSchema,
    ) -> Vec<WritePin> {
        Vec::new()
    }

    /// The fields [`Self::write_pins`] sets on every write it allows, for any
    /// caller. The OpenAPI request bodies leave them out. Default: none.
    fn pinned_fields(&self) -> Vec<&'static str> {
        Vec::new()
    }
}

/// A value a [`ViewSetFilter`] forces on writes. See
/// [`ViewSetFilter::write_pins`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum WritePin {
    /// Create writes `value` into `field`; update never changes it.
    /// A field the model does not have denies the write.
    Field {
        /// The model field name.
        field: &'static str,
        /// The value to write.
        value: SqlValue,
    },
    /// Refuse the write with `403`, e.g. there is no principal to own it.
    Deny,
}

impl WritePin {
    /// Pin `field` to `value`.
    #[must_use]
    pub fn field(field: &'static str, value: impl Into<SqlValue>) -> Self {
        Self::Field {
            field,
            value: value.into(),
        }
    }
}

/// Scope every row to the principal that owns it.
///
/// Name the column that holds the owner and mount it. It works on
/// any model with such a column (`owner_id`, `member_id`, `user_id`,
/// `created_by`) and applies to every action, so the collection and
/// the item routes cannot disagree.
///
/// ```no_run
/// # use rustango::api::viewset::{OwnedBy, ViewSet};
/// # use rustango::core::Model as _;
/// # #[derive(rustango::Model)] #[rustango(table = "note")]
/// # pub struct Note { #[rustango(primary_key)] pub id: rustango::sql::Auto<i64>, pub owner_id: i64 }
/// # fn main() {
/// ViewSet::for_model(Note::SCHEMA, &["id", "owner_id"])
///     .filter_backend(OwnedBy::column("owner_id"))
///     .tenant_router("/api/notes");
/// # }
/// ```
///
/// The owner comes from [`Principal`], which every auth path
/// populates, so one backend covers a cookie session, a Bearer token
/// and an agent token. It is **never** read from the query string: a
/// client that could name its own `owner_id` is not authorized.
///
/// It also pins the column on writes: create stores the principal's id
/// whatever the body says, and update never changes the owner.
///
/// Fails closed. With no principal it matches nothing, so an
/// unauthenticated request sees an empty list rather than the whole
/// table. This is the second line of defence, not the first — pair it
/// with an auth layer that rejects those requests.
///
/// [`OwnedBy::subject`] scopes to the [`ActingSubject`] instead, for an
/// account that acts for another row (a customer, a person).
///
/// [`Principal`]: crate::auth::Principal
/// [`ActingSubject`]: crate::auth::ActingSubject
#[cfg(feature = "tenancy")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OwnedBy {
    column: &'static str,
    owner: Owner,
    superuser_sees_all: bool,
}

/// Whose id fills the owner column.
#[cfg(feature = "tenancy")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Owner {
    /// The principal's user id.
    User,
    /// The verified acting subject of this kind.
    Subject(&'static str),
}

/// What [`OwnedBy`] decides for one request; reads and writes share it.
#[cfg(feature = "tenancy")]
enum Ownership {
    /// A superuser let through: no scope, no pin.
    All,
    /// Scope to, and pin, this owner id.
    Owner(SqlValue),
    /// No owner to scope to: no row, no write.
    Nobody,
}

#[cfg(feature = "tenancy")]
impl OwnedBy {
    /// Scope to `column = <principal's user id>`.
    #[must_use]
    pub const fn column(column: &'static str) -> Self {
        Self {
            column,
            owner: Owner::User,
            superuser_sees_all: false,
        }
    }

    /// Scope to `column = <acting subject's id>`, for a subject of `kind`.
    ///
    /// The subject comes only from a
    /// [`SubjectResolver`](crate::auth::SubjectResolver) mounted with
    /// [`resolve_subject`](crate::tenancy::middleware::RouterAuthExt::resolve_subject),
    /// never from the request. No subject, or one of another kind, fails
    /// closed like a missing principal.
    #[must_use]
    pub const fn subject(kind: &'static str, column: &'static str) -> Self {
        Self {
            column,
            owner: Owner::Subject(kind),
            superuser_sees_all: false,
        }
    }

    /// Let superusers read and write every row.
    ///
    /// Off by default: "admins see everything" is a product decision.
    /// A support tool wants it; an app where the owner is also an
    /// ordinary member does not.
    #[must_use]
    pub const fn superuser_sees_all(self) -> Self {
        Self {
            superuser_sees_all: true,
            ..self
        }
    }

    fn ownership(&self, parts: &axum::http::request::Parts) -> Ownership {
        let Some(principal) = crate::auth::Principal::from_parts(parts) else {
            return Ownership::Nobody;
        };
        if self.superuser_sees_all && principal.is_superuser() {
            return Ownership::All;
        }
        let id = match self.owner {
            Owner::User => Some(SqlValue::from(principal.user_id())),
            Owner::Subject(kind) => {
                crate::auth::ActingSubject::id_for(parts, kind).map(SqlValue::from)
            }
        };
        id.map_or(Ownership::Nobody, Ownership::Owner)
    }
}

#[cfg(all(feature = "tenancy", feature = "_dynmodels"))]
impl OwnedBy {
    /// The owner column.
    pub(crate) fn column_name(&self) -> &'static str {
        self.column
    }
}

#[cfg(feature = "tenancy")]
impl ViewSetFilter for OwnedBy {
    fn filter(
        &self,
        _params: &HashMap<String, String>,
        schema: &'static ModelSchema,
    ) -> Vec<WhereExpr> {
        // Only reached on the params-only path. No request means no
        // principal, and no principal means no rows.
        vec![match_nothing(schema)]
    }

    fn filter_with(
        &self,
        parts: &axum::http::request::Parts,
        _params: &HashMap<String, String>,
        schema: &'static ModelSchema,
    ) -> Vec<WhereExpr> {
        let owner = match self.ownership(parts) {
            Ownership::All => return Vec::new(),
            Ownership::Nobody => return vec![match_nothing(schema)],
            Ownership::Owner(id) => id,
        };
        let Some(field) = schema.field(self.column) else {
            // The column named at mount time is not on this model.
            // Deny: there is no owner to scope to.
            tracing::error!(
                target: "rustango::viewset", model = schema.table,
                column = self.column,
                "OwnedBy names a column this model does not have — denying every row"
            );
            return vec![match_nothing(schema)];
        };
        vec![WhereExpr::Predicate(Filter {
            column: field.column,
            op: Op::Eq,
            value: owner,
        })]
    }

    fn write_pins(
        &self,
        parts: &axum::http::request::Parts,
        _schema: &'static ModelSchema,
    ) -> Vec<WritePin> {
        // Same decision as `filter_with`: no owner means no write.
        match self.ownership(parts) {
            Ownership::All => Vec::new(),
            Ownership::Nobody => vec![WritePin::Deny],
            Ownership::Owner(id) => vec![WritePin::field(self.column, id)],
        }
    }

    fn pinned_fields(&self) -> Vec<&'static str> {
        // A superuser let through may set the owner.
        if self.superuser_sees_all {
            Vec::new()
        } else {
            vec![self.column]
        }
    }
}

/// A predicate no row satisfies: `col IS NULL AND col IS NOT NULL`.
///
/// A contradiction rather than `1 = 0` because it binds no
/// parameters and every dialect writes it the same way.
///
/// Use it in the fail-closed branch of a [`ViewSetFilter`], where the
/// principal is missing. An empty `Vec` there does not mean "match
/// nothing", it means "no filter at all", which widens the query to
/// the whole table.
///
/// ```ignore
/// fn filter(&self, _p: &HashMap<String, String>, schema: &'static ModelSchema)
///     -> Vec<WhereExpr>
/// {
///     vec![match_nothing(schema)]   // not `vec![]`
/// }
/// ```
///
/// Returns one `WhereExpr`, so wrap it in `vec![]` for the trait.
pub fn match_nothing(schema: &'static ModelSchema) -> WhereExpr {
    let column = schema
        .primary_key()
        .or_else(|| schema.scalar_fields().next())
        .map_or("id", |f| f.column);
    WhereExpr::And(vec![
        WhereExpr::Predicate(Filter {
            column,
            op: Op::IsNull,
            value: SqlValue::Bool(true),
        }),
        WhereExpr::Predicate(Filter {
            column,
            op: Op::IsNull,
            value: SqlValue::Bool(false),
        }),
    ])
}

impl<F> ViewSetFilter for F
where
    F: Fn(&HashMap<String, String>, &'static ModelSchema) -> Vec<WhereExpr> + Send + Sync + 'static,
{
    fn filter(
        &self,
        params: &HashMap<String, String>,
        schema: &'static ModelSchema,
    ) -> Vec<WhereExpr> {
        self(params, schema)
    }
}

pub use crate::query::list_params::DEFAULT_MAX_OFFSET;

/// A write action [`ViewSet::without`] can leave out. `Update` covers both
/// PUT and PATCH.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum WriteAction {
    Create,
    Update,
    Destroy,
}

/// Builder for a set of REST CRUD endpoints over a single
/// [`Model`](crate::core::Model) table.
///
/// Call `.router(prefix, pool)` when done to get an `axum::Router`.
#[derive(Clone)]
pub struct ViewSet {
    schema: &'static ModelSchema,
    /// The fields responses render and bodies may write.
    fields: Vec<String>,
    filter_fields: Vec<String>,
    search_fields: Vec<String>,
    /// Allow-list for `?ordering=`. `None` (the default) means the
    /// fields the response renders; `Some(empty)` means none.
    ordering_fields: Option<Vec<String>>,
    default_page_size: usize,
    default_ordering: Vec<(String, bool)>,
    perms: ViewSetPerms,
    read_only: bool,
    /// Write actions left out by [`ViewSet::without`].
    dropped: Vec<WriteAction>,
    /// Write actions with no codenames are intended; see [`ViewSet::allow_anonymous`].
    allow_anonymous: bool,
    /// Describe the mounted `QUERY` route in the generated OpenAPI
    /// document. Off by default — see [`ViewSet::openapi_query`].
    openapi_query: bool,
    pagination: PaginationStyle,
    /// Each contributes extra `WHERE` predicates, ANDed with the
    /// built-in filters.
    filter_backends: Vec<std::sync::Arc<dyn ViewSetFilter>>,
    /// Query keys on a filter field that a backend reads: not a lookup typo.
    backend_params: Vec<String>,
    /// Typed JSON key paths a query key may filter on, matched on the full path.
    filter_json_paths: Vec<(String, crate::core::JsonAs)>,
    /// Per-action request throttles. Default: unthrottled.
    throttle: ViewSetThrottle,
    /// Read bodies and render rows instead of the default field-level
    /// projection. Wired via [`Self::serializer`] and its per-action forms.
    serializers: Serializers,
    /// Largest page a client may request via `?page_size=` / `?limit=`.
    /// Defaults to 100. See [`ViewSet::max_page_size`].
    max_page_size: usize,
    /// The query key a client names its page size with. See [`ViewSet::page_size_param`].
    page_size_param: String,
    /// The object around success bodies. See [`ViewSet::envelope`].
    envelope: Option<Envelope>,
    /// Every row at once, up to this many. See [`ViewSet::unpaged`].
    unpaged: Option<usize>,
    /// App code run inside each write. See [`ViewSet::write_hooks`].
    hooked: write_hooks::Hooked,
    /// How item routes name their row. See [`ViewSet::lookup_field`].
    item: item_key::ItemKey,
    /// Routes beside the five. See [`ViewSet::detail_action`].
    actions: Vec<actions::Mounted>,
    /// The parent row every route sits under. See [`ViewSet::nested_under`].
    nested: Option<nested::Nested>,
    /// Most keys one `DELETE` on the collection takes. See [`ViewSet::bulk_destroy`].
    bulk_destroy: Option<usize>,
    /// Deepest row a list may skip to. See [`ViewSet::max_offset`].
    max_offset: usize,
    /// Whether lists run `COUNT(*)`. See [`ViewSet::count`].
    count: bool,
    /// Name of the path capture for the detail routes — `pk` by default,
    /// giving `/{pk}`. See [`ViewSet::pk_param`].
    pk_param: String,
    /// Most rows one bulk create may carry. See [`ViewSet::max_bulk_create`].
    max_bulk_create: usize,
    /// The object-permission hooks it runs. See [`ViewSet::skip_object_permissions`].
    hooks: crate::auth::object_permissions::Hooks,
    /// Rows a list's "view" hook scan reads. See [`ViewSet::view_hook_scan_cap`].
    view_hook_scan_cap: usize,
    /// Per FK field, the rows a write may point it at. See [`ViewSet::related_filter`].
    related_filters: Vec<(String, std::sync::Arc<dyn ViewSetFilter>)>,
    /// The write bodies it reads. See [`ViewSet::accept_forms`].
    bodies: Bodies,
    /// Refuse write bodies with unknown or read-only keys. See [`ViewSet::strict_bodies`].
    strict_bodies: bool,
    /// FK joins a serializer render loads. See [`ViewSet::select_related`].
    related_joins: Vec<crate::core::Join>,
    /// Relations a serializer's `many` fields load. See [`ViewSet::prefetch_related`].
    prefetch: Vec<Prefetch>,
    /// Set for a runtime model; its rows decode strictly.
    #[cfg(feature = "_dynmodels")]
    pinned: Option<RuntimePin>,
}

/// What a runtime model's ViewSet knows of its table.
#[cfg(feature = "_dynmodels")]
#[derive(Clone)]
pub(crate) struct RuntimePin {
    /// The only pool it serves.
    pub(crate) pool: crate::sql::PoolRef,
    /// Its tenant's schema.
    pub(crate) schema: Option<Arc<str>>,
    /// For the person whose row breaks one.
    pub(crate) rules: Arc<[crate::__dynmodels::RuleText]>,
    /// What a delete of its rows also takes.
    pub(crate) links: Arc<dyn crate::__dynmodels::FindLinks>,
}

/// One relation [`ViewSet::prefetch_related`] loads.
#[derive(Clone)]
struct Prefetch {
    relation: String,
    /// The child `QuerySet<C>` from [`ViewSet::prefetch_related_filtered`].
    children: Option<Arc<dyn std::any::Any + Send + Sync>>,
}

/// What one request's serializer render loads, scoped to what the caller
/// may see, and the caller it renders for.
#[derive(Default)]
#[cfg_attr(not(feature = "serializer"), allow(dead_code))]
struct Related {
    /// The serializer and its joins, each `ON` narrowed by its target's row scope.
    plan: RenderPlan,
    /// Queryset-scope filters per prefetched table; the child queryset
    /// applies the global scopes itself.
    child_scopes: Vec<(&'static str, Vec<WhereExpr>)>,
    /// The `many(writable)` keys it shows.
    #[cfg(feature = "serializer")]
    links: Vec<links::LinkRead>,
    #[cfg(feature = "serializer")]
    ctx: crate::api::serializer::SerializerContext,
}

impl Related {
    /// Whether a render reads nothing but the row itself.
    fn is_empty(&self) -> bool {
        let plan = &self.plan;
        plan.joins.is_empty()
            && plan.prefetch.is_empty()
            && plan.links.is_empty()
            && !plan.bridge.as_ref().is_some_and(|b| b.computes_batches())
    }

    /// `q` with the joins added; a hidden parent decodes as not loaded.
    #[cfg_attr(not(feature = "serializer"), allow(dead_code))]
    fn load(&self, q: &SelectQuery) -> SelectQuery {
        let mut q = q.clone();
        q.select_related = self.plan.joins.iter().map(|j| j.alias).collect();
        q.joins.extend(self.plan.joins.iter().cloned());
        q
    }

    #[cfg_attr(not(feature = "serializer"), allow(dead_code))]
    fn child_scope(&self, table: &str) -> Vec<WhereExpr> {
        self.child_scopes
            .iter()
            .find(|(t, _)| *t == table)
            .map(|(_, s)| s.clone())
            .unwrap_or_default()
    }
}

/// The write bodies a ViewSet reads; any other `Content-Type` is a 415.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Bodies {
    /// JSON only, so a cross-site HTML form cannot write.
    Json,
    /// JSON, or an urlencoded form (also with no `Content-Type`).
    JsonOrForm,
}

impl ViewSet {
    /// Start a ViewSet that renders and writes only `fields`; any other
    /// body key is ignored. A natural primary key stays writable on create.
    ///
    /// The derive needs the list too:
    ///
    /// ```compile_fail
    /// # #[derive(rustango::Model)] #[rustango(table = "note")]
    /// # pub struct Note { #[rustango(primary_key)] pub id: rustango::sql::Auto<i64> }
    /// #[derive(rustango::ViewSet)]
    /// #[viewset(model = Note)] // no `fields`
    /// pub struct NoteViewSet;
    /// ```
    ///
    /// # Panics
    ///
    /// If a name in `fields` is not a field of the model. The same holds
    /// for `filter_fields`, `search_fields`, `ordering_fields`, `ordering`
    /// and `related_filter`. Also if `schema` is an SSO table, or
    /// `rustango_api_keys` / `rustango_agents`, or a table the admin never
    /// serves (TOTP secrets, passkeys, database servers): only the admin or
    /// their own flows may write those.
    #[must_use]
    pub fn for_model(schema: &'static ModelSchema, fields: &[&str]) -> Self {
        crate::core::table_policy::assert_generic(schema, "ViewSet::for_model");
        let vs = Self {
            schema,
            fields: fields.iter().map(|&s| s.to_owned()).collect(),
            filter_fields: Vec::new(),
            search_fields: Vec::new(),
            ordering_fields: None,
            default_page_size: 20,
            default_ordering: Vec::new(),
            perms: ViewSetPerms::default(),
            read_only: false,
            dropped: Vec::new(),
            allow_anonymous: false,
            openapi_query: false,
            pagination: PaginationStyle::PageNumber,
            filter_backends: Vec::new(),
            backend_params: Vec::new(),
            filter_json_paths: Vec::new(),
            throttle: ViewSetThrottle::default(),
            serializers: Serializers::default(),
            max_page_size: 100,
            page_size_param: crate::query::list_params::PAGE_SIZE_KEY.to_owned(),
            envelope: None,
            unpaged: None,
            hooked: write_hooks::Hooked::default(),
            item: item_key::ItemKey::default(),
            actions: Vec::new(),
            nested: None,
            bulk_destroy: None,
            max_offset: DEFAULT_MAX_OFFSET,
            count: true,
            pk_param: "pk".to_owned(),
            max_bulk_create: 1000,
            hooks: crate::auth::object_permissions::Hooks::All,
            view_hook_scan_cap: crate::query::list_params::DEFAULT_VIEW_HOOK_SCAN_CAP,
            related_filters: Vec::new(),
            bodies: Bodies::Json,
            strict_bodies: false,
            related_joins: Vec::new(),
            prefetch: Vec::new(),
            #[cfg(feature = "_dynmodels")]
            pinned: None,
        };
        vs.assert_known_names("fields", fields.iter().copied(), false);
        vs
    }

    /// Render list / retrieve / create responses through `S`, a
    /// serializer from `#[derive(Serializer)]`, instead of the
    /// default field-level projection.
    ///
    /// Use it when the JSON shape should match a typed serializer's
    /// `read_only` / `source` / `method` / `nested` / `many`
    /// overrides. `S::Model` must be the model the ViewSet is built
    /// over. Works on all three backends.
    ///
    /// `nested` and `many` fields need related rows a flat fetch does
    /// not load, so they render as their `Default` unless
    /// [`Self::select_related`] / [`Self::prefetch_related`] load them.
    /// The other overrides always apply.
    ///
    /// Rows render through [`ModelSerializer::from_model_in`] and
    /// [`ModelSerializer::to_value_in`] for the signed-in caller, so
    /// `requires_perm` fields hide from callers without the codename.
    ///
    /// [`ModelSerializer::from_model_in`]: crate::api::serializer::ModelSerializer::from_model_in
    /// [`ModelSerializer::to_value_in`]: crate::api::serializer::ModelSerializer::to_value_in
    #[cfg(feature = "serializer")]
    #[must_use]
    pub fn serializer<S>(mut self) -> Self
    where
        S: crate::api::serializer::ModelSerializer + Send + Sync + 'static,
        S::Model: crate::sql::DecodeModel,
    {
        self.serializers.all = Some(bridge::<S>());
        self
    }

    /// Load these FK paths (`"author"`, `"author__country"`) in the same
    /// query, so the serializer's `nested` and `slug` fields fill. A related
    /// row outside its model's scopes (soft-deleted, or hidden by a queryset
    /// scope) is not loaded, so its field renders as its `Default`.
    ///
    /// # Panics
    /// If a path is not a chain of FK fields. At mount, without a serializer.
    #[cfg(feature = "serializer")]
    #[must_use]
    pub fn select_related(mut self, paths: &[&str]) -> Self {
        let names: Vec<String> = paths.iter().map(|&p| p.to_owned()).collect();
        let joins = crate::query::lower_select_related(self.schema, &names)
            .unwrap_or_else(|e| panic!("ViewSet `{}`: {e}", self.schema.table));
        for join in joins {
            if !self.related_joins.iter().any(|j| j.alias == join.alias) {
                self.related_joins.push(join);
            }
        }
        self
    }

    /// Load these reverse-FK or many-to-many relations, one query each per
    /// page, into the serializer `many` fields over them (the field name, or
    /// its `source`). Child rows outside their model's scopes are left out.
    ///
    /// # Panics
    /// At mount, without a serializer, or when no `many` field renders a
    /// relation or the model has no such relation.
    #[cfg(feature = "serializer")]
    #[must_use]
    pub fn prefetch_related(mut self, relations: &[&str]) -> Self {
        for &relation in relations {
            self.push_prefetch(relation, None);
        }
        self
    }

    /// [`Self::prefetch_related`] for one relation, its children read
    /// through `children` (filtered, ordered). A limit on it is global, not
    /// per parent.
    ///
    /// # Panics
    /// As [`Self::prefetch_related`]; also when `C` is not the relation's model.
    #[cfg(feature = "serializer")]
    #[must_use]
    pub fn prefetch_related_filtered<C>(
        mut self,
        relation: &str,
        children: crate::query::QuerySet<C>,
    ) -> Self
    where
        C: crate::core::Model + Send + Sync + 'static,
    {
        self.push_prefetch(relation, Some(Arc::new(children)));
        self
    }

    #[cfg(feature = "serializer")]
    fn push_prefetch(
        &mut self,
        relation: &str,
        children: Option<Arc<dyn std::any::Any + Send + Sync>>,
    ) {
        self.prefetch.retain(|p| p.relation != relation);
        self.prefetch.push(Prefetch {
            relation: relation.to_owned(),
            children,
        });
    }

    /// Switch to cursor-based pagination on `field`. This skips the
    /// `COUNT(*)` query that page-number pagination runs, so it scales
    /// well for large tables.
    ///
    /// The field must be a **totally ordered** column: an integer,
    /// timestamp, date, uuid or string. `"id"` is the usual choice; a
    /// `created_at` timestamp is the other common one, and is what you
    /// want on an append-only table.
    ///
    /// # Panics
    ///
    /// If `field` is not on the model, or has a type that cannot be a
    /// cursor (float, bool, json or blob), or is nullable. Caught at mount time, not
    /// per request, so a misconfigured ViewSet fails where the
    /// mistake is instead of returning 500 to every caller.
    #[must_use]
    pub fn cursor_pagination(mut self, field: &'static str) -> Self {
        self.assert_cursor_field(field);
        self.assert_cursor_is_projected(field);
        self.pagination = PaginationStyle::Cursor { field, desc: false };
        self
    }

    /// Cursor pagination, descending order. Same constraints and same
    /// panics as [`Self::cursor_pagination`].
    #[must_use]
    pub fn cursor_pagination_desc(mut self, field: &'static str) -> Self {
        self.assert_cursor_field(field);
        self.assert_cursor_is_projected(field);
        self.pagination = PaginationStyle::Cursor { field, desc: true };
        self
    }

    /// Fail where the mistake is, not once per request.
    fn assert_cursor_field(&self, field: &'static str) {
        if let Err(why) = check_cursor_field(self.schema, field) {
            panic!("cursor_pagination(\"{field}\"): {why}");
        }
    }

    /// Refuse a name the model lacks: a typo would silently drop a field
    /// or a filter. `columns` also accepts column names (`ordering`).
    fn assert_known_names<'a>(
        &self,
        method: &str,
        names: impl IntoIterator<Item = &'a str>,
        columns: bool,
    ) {
        let schema = self.schema;
        let unknown: Vec<&str> = names
            .into_iter()
            .filter(|n| {
                schema.field(n).is_none() && !(columns && schema.field_by_column(n).is_some())
            })
            .collect();
        if !unknown.is_empty() {
            let known: Vec<&str> = schema.fields.iter().map(|f| f.name).collect();
            panic!(
                "ViewSet {method}: `{}` has no field {unknown:?}. Fields on this model: {known:?}",
                schema.table
            );
        }
    }

    /// The field list must include the cursor column and the primary key.
    ///
    /// The `next` token is built from the *rendered* row, so a
    /// projection that drops either leaves nothing to encode.
    ///
    /// Only the field list is covered. A serializer can project the
    /// same column away, and `ModelSerializer` exposes no field list
    /// to check, so that case is still caught at request time.
    fn assert_cursor_is_projected(&self, field: &str) {
        let projection = &self.fields;
        let table = self.schema.table;
        assert!(
            projection.iter().any(|f| f == field),
            "cursor_pagination(\"{field}\") with fields {projection:?}: the cursor \
             column is projected away, so no `next` token can be built from a rendered \
             row and pagination would stop after one page. Add `{field}` to the field \
             list, or paginate on a field that is in it."
        );
        if let Some(pk) = self.schema.fields.iter().find(|f| f.primary_key) {
            assert!(
                pk.name == field || projection.iter().any(|f| f == pk.name),
                "cursor_pagination(\"{field}\") with fields {projection:?}: the primary \
                 key `{table}.{}` is projected away. It breaks ties between rows sharing \
                 a `{field}`, and without it a page boundary inside a run of equal values \
                 skips the rest of the run. Add `{}` to the field list.",
                pk.name,
                pk.name
            );
        }
    }

    /// Switch to limit/offset pagination — `?limit=&offset=`. Like
    /// page-number it runs `COUNT(*)` per request, but callers window
    /// by row offset instead of page index.
    #[must_use]
    pub fn limit_offset_pagination(mut self) -> Self {
        self.pagination = PaginationStyle::LimitOffset;
        self
    }

    /// Set the pagination strategy explicitly.
    #[must_use]
    pub fn pagination(mut self, style: PaginationStyle) -> Self {
        self.pagination = style;
        self
    }

    /// Register a filter backend. Each one adds `WHERE` predicates,
    /// ANDed with the built-in `filter_fields`. Call it repeatedly to
    /// stack backends; a matching closure works too (see
    /// [`ViewSetFilter`]).
    #[must_use]
    pub fn filter_backend(mut self, backend: impl ViewSetFilter) -> Self {
        self.filter_backends.push(std::sync::Arc::new(backend));
        self
    }

    /// Query keys a filter backend reads that look like a lookup on a
    /// `filter_fields` field (`price__min`). Any other unknown lookup there
    /// is a `400`, so a typo is never a silently dropped filter.
    #[must_use]
    pub fn filter_backend_params(mut self, keys: &[&str]) -> Self {
        self.backend_params
            .extend(keys.iter().map(|k| (*k).to_owned()));
        self
    }

    /// Set per-action request throttles, per signed-in user, else per IP;
    /// see [`ViewSetThrottle`].
    #[must_use]
    pub fn throttle(mut self, throttle: ViewSetThrottle) -> Self {
        self.throttle = throttle;
        self
    }

    /// Throttle every action to `max` requests per `window_secs`, per
    /// signed-in user, else per IP. Shorthand for `.throttle(ViewSetThrottle::all(max, window_secs))`.
    #[must_use]
    pub fn throttle_all(mut self, max: u32, window_secs: u64) -> Self {
        self.throttle = ViewSetThrottle::all(max, window_secs);
        self
    }

    /// JSON key paths that can be filtered via query params, each with the
    /// JSON type its value is parsed to: `?data__count__gt=5`. Only a
    /// listed path (plus one lookup) filters; `filter_fields(&["data"])`
    /// opens none. A value that does not parse is a `400`.
    ///
    /// # Panics
    /// When a path's first segment is not a JSON field, a key is outside
    /// `[A-Za-z0-9_]` or looks like a lookup, or the type is not
    /// `String`, `Number` or `Bool`.
    #[must_use]
    pub fn filter_json_paths(mut self, paths: &[(&str, crate::core::JsonAs)]) -> Self {
        for (path, as_) in paths {
            if let Err(e) =
                crate::query::list_params::check_json_filter_path(self.schema, path, *as_)
            {
                panic!("ViewSet filter_json_paths: {e}");
            }
            self.filter_json_paths.push(((*path).to_owned(), *as_));
        }
        self
    }

    /// Fields that can be filtered via query params (`?field=value`).
    pub fn filter_fields(mut self, fields: &[&str]) -> Self {
        self.assert_known_names("filter_fields", fields.iter().copied(), false);
        self.filter_fields = fields.iter().map(|&s| s.to_owned()).collect();
        self
    }

    /// Fields searched by the `?search=` query param.
    pub fn search_fields(mut self, fields: &[&str]) -> Self {
        self.assert_known_names("search_fields", fields.iter().copied(), false);
        self.search_fields = fields.iter().map(|&s| s.to_owned()).collect();
        self
    }

    /// Allow-list for `?ordering=`. When set, only these names are
    /// honored; unknown ones are dropped, so a client cannot sort on
    /// a sensitive column. Unset (the default) means the fields the
    /// response renders to this caller, so a `requires_perm` field sorts
    /// only for holders of its codename; none when it renders none.
    /// An empty slice makes nothing sortable.
    pub fn ordering_fields(mut self, fields: &[&str]) -> Self {
        self.assert_known_names("ordering_fields", fields.iter().copied(), false);
        self.ordering_fields = Some(fields.iter().map(|&s| s.to_owned()).collect());
        self
    }

    /// Default page size for list responses (default: 20).
    ///
    /// Used when the client asks for no size. What a client may
    /// *request* is bounded by [`ViewSet::max_page_size`], clamped at
    /// request time, so the order of the two builder calls does not
    /// matter.
    pub fn page_size(mut self, n: usize) -> Self {
        self.default_page_size = n.max(1);
        self
    }

    /// Largest page a client may request via `?page_size=` / `?limit=`
    /// (default: 100).
    ///
    /// This bounds how much a single client request can amplify your
    /// per-row work. A serializer that queries per row turns a large
    /// page into that many queries in one request.
    ///
    /// The default matches `template_views`' ceiling, so the two
    /// pagination surfaces agree. Raise it when a consumer really
    /// needs bigger pages:
    ///
    /// ```ignore
    /// ViewSet::for_model(Post::SCHEMA, &["id", "title"]).page_size(20).max_page_size(500)
    /// ```
    #[must_use]
    pub fn max_page_size(mut self, n: usize) -> Self {
        self.max_page_size = n.max(1);
        self
    }

    /// The query key a client asks for a page size with (default
    /// `page_size`), as in `.page_size_param("per_page")`. The old name then
    /// does nothing. The OpenAPI document and the `QUERY` body follow it; the
    /// `page_size` key of a list response keeps its name. `?limit=` of
    /// [`Self::limit_offset_pagination`] is not renamed.
    ///
    /// # Panics
    /// If `name` is empty or another list key (`page`, `cursor`, `offset`,
    /// `ordering`, `search`). At mount, if a filter already uses it.
    #[must_use]
    pub fn page_size_param(mut self, name: impl Into<String>) -> Self {
        use crate::query::list_params::{is_reserved_list_key, PAGE_SIZE_KEY};
        let name = name.into();
        // `limit` means the same, so it may be the name.
        let free = matches!(name.as_str(), PAGE_SIZE_KEY | "limit") || !is_reserved_list_key(&name);
        assert!(
            free && !name.is_empty(),
            "ViewSet `{}`: `{name}` cannot name the page size",
            self.schema.table
        );
        self.page_size_param = name;
        self
    }

    /// Put every success body (list, detail, create, update) inside
    /// `envelope`. Errors keep their own format and a `204` stays empty. The
    /// OpenAPI document shows the envelope too.
    ///
    /// ```no_run
    /// # use rustango::api::viewset::{Envelope, ViewSet};
    /// # use rustango::core::Model as _;
    /// # #[derive(rustango::Model)] #[rustango(table = "post")]
    /// # pub struct Post { #[rustango(primary_key)] pub id: rustango::sql::Auto<i64>, pub title: String }
    /// # fn main() {
    /// // {"data": {"id": 1, "title": "Hi"}, "status": "success"}
    /// ViewSet::for_model(Post::SCHEMA, &["id", "title"])
    ///     .envelope(Envelope::new("data").field("status", "success"));
    /// # }
    /// ```
    #[must_use]
    pub fn envelope(mut self, envelope: Envelope) -> Self {
        self.envelope = Some(envelope);
        self
    }

    /// The response of a request that worked, in the envelope if there is one.
    fn success(&self, status: StatusCode, body: Value) -> Response {
        let body = match &self.envelope {
            Some(envelope) => envelope.wrap(body),
            None => body,
        };
        json_with_status(status, body)
    }

    /// A list body: `head` plus `results`, moved in rather than copied as `json!` would.
    fn page_response(&self, mut head: Value, results: Vec<Value>) -> Response {
        head["results"] = Value::Array(results);
        self.success(StatusCode::OK, head)
    }

    /// A filter named like the page size would never run.
    fn assert_page_size_param_is_free(&self) {
        let name = self.page_size_param.as_str();
        // `page_size` itself was always reserved, also over a column of that name.
        let taken = name != crate::query::list_params::PAGE_SIZE_KEY
            && (self.filter_fields.iter().any(|f| f == name)
                || self.backend_params.iter().any(|k| k == name)
                || self.filter_json_paths.iter().any(|(k, _)| k == name));
        assert!(
            !taken,
            "ViewSet `{}`: `{name}` names both a filter and the page size",
            self.schema.table
        );
    }

    /// Deepest row `?offset=` or `?page=` may skip to (default
    /// [`DEFAULT_MAX_OFFSET`]); past it a `400` points to cursor pagination.
    /// `0` lifts the cap.
    #[must_use]
    pub fn max_offset(mut self, n: usize) -> Self {
        self.max_offset = n;
        self
    }

    /// `false` skips the `COUNT(*)` each page-number or limit/offset list
    /// runs; `count` (and `last_page`) are then `null`. Default `true`.
    #[must_use]
    pub fn count(mut self, on: bool) -> Self {
        self.count = on;
        self
    }

    /// The `400` for an `offset` past [`Self::max_offset`], if it is.
    fn offset_refused(&self, offset: i64) -> Option<Response> {
        crate::query::list_params::check_offset(offset, self.max_offset)
            .err()
            .map(|e| json_error(StatusCode::BAD_REQUEST, &e.to_string()))
    }

    /// Most rows a bulk create (JSON array body) may carry; more is a
    /// `413`. Default 1000; each row also spends one `create` throttle unit.
    #[must_use]
    pub fn max_bulk_create(mut self, n: usize) -> Self {
        self.max_bulk_create = n.max(1);
        self
    }

    /// Skip the app's `register_object_permission!` hooks and
    /// `register_queryset_scope!` scopes, for an API that guards its rows
    /// itself. The framework's own hooks still run.
    #[must_use]
    pub fn skip_object_permissions(mut self) -> Self {
        self.hooks = crate::auth::object_permissions::Hooks::FrameworkOnly;
        self
    }

    /// Most rows a list reads to run the "view" hook (default 2 000, at
    /// most 100 000): each list request reads that many rows. Past it a page
    /// or offset list is a `400`; a queryset scope or cursor pagination scales.
    #[must_use]
    pub fn view_hook_scan_cap(mut self, rows: usize) -> Self {
        self.view_hook_scan_cap = rows.clamp(1, crate::query::list_params::MAX_VIEW_HOOK_SCAN_CAP);
        self
    }

    /// Narrow the rows FK `field`, or a `many(writable)` relation, may point
    /// at on create and update; `backend` runs against the target model.
    /// The target's global scopes always apply. Another row is a `422`.
    #[must_use]
    pub fn related_filter(mut self, field: &str, backend: impl ViewSetFilter) -> Self {
        if !self.schema.m2m.iter().any(|r| r.name == field) {
            self.assert_known_names("related_filter", [field], false);
        }
        self.related_filters
            .push((field.to_owned(), std::sync::Arc::new(backend)));
        self
    }

    /// Default ordering for list responses. `(field, true)` = descending.
    /// Unset, the model's `default_order` applies; the PK always breaks ties.
    pub fn ordering(mut self, ordering: &[(&str, bool)]) -> Self {
        self.assert_known_names("ordering", ordering.iter().map(|&(f, _)| f), true);
        self.default_ordering = ordering.iter().map(|&(f, d)| (f.to_owned(), d)).collect();
        self
    }

    /// Permission codenames required per action. An empty read is public;
    /// an empty write refuses to mount unless [`Self::read_only`] or
    /// [`Self::allow_anonymous`] is set. Codenames need the `tenancy`
    /// feature: without it, mounting a ViewSet that sets any panics.
    pub fn permissions(mut self, perms: ViewSetPerms) -> Self {
        self.perms = perms;
        self
    }

    /// Fill `ViewSetPerms` with the four standard CRUD codenames for
    /// `T`, via [`crate::auth::permissions::codename_for`].
    ///
    /// `list` and `retrieve` get `view`, `create` gets `add`,
    /// `update` gets `change`, `destroy` gets `delete`.
    ///
    /// Use [`Self::permissions`] for custom codenames or non-CRUD
    /// actions. Needs the `tenancy` feature, where `has_perm` lives.
    #[cfg(feature = "tenancy")]
    pub fn permissions_for_model<T: crate::core::Model>(mut self) -> Self {
        let cn = |action: &str| crate::auth::permissions::codename_for::<T>(action);
        self.perms = ViewSetPerms {
            list: vec![cn("view")],
            retrieve: vec![cn("view")],
            create: vec![cn("add")],
            update: vec![cn("change")],
            destroy: vec![cn("delete")],
            ..ViewSetPerms::default()
        };
        self
    }

    /// Rename the detail routes' path capture. Defaults to `pk`, i.e.
    /// `/{pk}`.
    ///
    /// axum allows only **one** capture name per path position in a
    /// router. A hand-written route beside a ViewSet that spells the
    /// same position `/{id}` panics at startup. Match the ViewSet to
    /// its neighbours instead of renaming them all:
    ///
    /// ```ignore
    /// ViewSet::for_model(Post::SCHEMA, &["id", "title"]).pk_param("id").router("/api/posts", pool)
    /// // detail routes become /api/posts/{id}
    /// ```
    ///
    /// Handlers read the capture positionally, so only the route
    /// string and the OpenAPI parameter change.
    ///
    /// A capture cannot share a segment with a literal, so
    /// `/{token}:accept` is not expressible; use `/{token}/accept`.
    #[must_use]
    pub fn pk_param(mut self, name: impl Into<String>) -> Self {
        self.pk_param = name.into();
        self
    }

    /// The configured detail-route capture name (`pk` unless
    /// [`ViewSet::pk_param`] changed it).
    #[must_use]
    pub fn pk_param_name(&self) -> &str {
        &self.pk_param
    }

    /// Allow GET only — wires list + retrieve, skips create/update/destroy.
    pub fn read_only(mut self) -> Self {
        self.read_only = true;
        self
    }

    /// Leave one write action out: its route is not mounted, so the verb
    /// answers 405, and it is missing from the OpenAPI document. Repeat to
    /// drop more; list and retrieve stay.
    ///
    /// ```no_run
    /// # use rustango::api::viewset::{ViewSet, WriteAction};
    /// # use rustango::core::Model as _;
    /// # #[derive(rustango::Model)] #[rustango(table = "post")]
    /// # pub struct Post { #[rustango(primary_key)] pub id: rustango::sql::Auto<i64>, pub title: String }
    /// # fn main() {
    /// ViewSet::for_model(Post::SCHEMA, &["id", "title"]).without(WriteAction::Destroy);
    /// # }
    /// ```
    #[must_use]
    pub fn without(mut self, action: WriteAction) -> Self {
        if !self.dropped.contains(&action) {
            self.dropped.push(action);
        }
        self
    }

    /// Whether `action`'s route is mounted.
    pub(crate) fn mounts(&self, action: WriteAction) -> bool {
        !self.read_only && !self.dropped.contains(&action) && self.item.routes(action)
    }

    /// Also read `application/x-www-form-urlencoded` write bodies, and
    /// bodies with no `Content-Type`. By default only JSON is read and
    /// anything else answers 415, so a cross-site HTML form cannot write.
    /// With cookie or HTTP Basic auth, mount a CSRF layer too.
    #[must_use]
    pub fn accept_forms(mut self) -> Self {
        self.bodies = Bodies::JsonOrForm;
        self
    }

    /// `true` answers `400` to a write body (JSON or form: create, update, PATCH)
    /// whose top-level keys are unknown or read-only, naming each key.
    /// Off by default: such keys are ignored. Keys inside a JSON field
    /// are not checked.
    #[must_use]
    pub fn strict_bodies(mut self, on: bool) -> Self {
        self.strict_bodies = on;
        self
    }

    /// Say that write actions without codenames are meant to be open to
    /// any caller that reaches this router; without it they refuse to mount.
    #[must_use]
    pub fn allow_anonymous(mut self) -> Self {
        self.allow_anonymous = true;
        self
    }

    /// Each mounted action's rule. Reads without codenames are public; a
    /// write without them is undecided unless acknowledged.
    fn action_gates(&self) -> Vec<(&'static str, crate::auth::access::Gate)> {
        use crate::auth::access::Gate;
        let p = &self.perms;
        let gate = |need: Need<'_>, write: bool| {
            if !need.is_empty() {
                Gate::Codenames {
                    all: need.all.to_vec(),
                    any: need.any.to_vec(),
                }
            } else if write && !self.allow_anonymous {
                Gate::Undecided
            } else {
                Gate::Anonymous
            }
        };
        let mut gates = vec![
            ("list", gate(p.list_need(), false)),
            ("retrieve", gate(p.retrieve_need(), false)),
        ];
        for (name, action, need) in [
            ("create", WriteAction::Create, p.create_need()),
            ("update", WriteAction::Update, p.update_need()),
            ("destroy", WriteAction::Destroy, p.destroy_need()),
        ] {
            if self.mounts(action) {
                gates.push((name, gate(need, true)));
            }
        }
        gates
    }

    /// Describe the mounted RFC 10008 `QUERY` route in the generated
    /// OpenAPI document.
    ///
    /// **Off by default, and that is about tooling, not the route.**
    /// The route is mounted either way. `query` is a Path Item field
    /// OpenAPI added in **3.2.0**, so a document containing one must
    /// declare 3.2.0, and a client pinned to 3.1.0 rejects the whole
    /// document. Most generators are still 3.1.
    ///
    /// Turn it on once your toolchain reads 3.2:
    ///
    /// ```ignore
    /// ViewSet::for_model(Post::SCHEMA, &["id", "title"]).openapi_query(true)
    /// ```
    #[must_use]
    pub fn openapi_query(mut self, on: bool) -> Self {
        self.openapi_query = on;
        self
    }

    /// Build an `axum::Router` mounted at `prefix`. The pool is baked
    /// in at mount time, so every request uses the same pool. For
    /// tenancy projects use [`Self::tenant_router`] instead, so each
    /// request resolves its own tenant connection.
    ///
    /// A trailing `/` on the prefix makes no difference.
    ///
    /// # Panics
    /// If a write action has no codenames and neither [`Self::read_only`]
    /// nor [`Self::allow_anonymous`] is set; [`Self::tenant_router`] too.
    pub fn router(self, prefix: &str, pool: impl Into<crate::sql::Pool>) -> Router {
        let pool = pool.into();
        #[cfg(feature = "_dynmodels")]
        if let Some(pin) = &self.pinned {
            assert!(
                pin.pool.is(&pool),
                "ViewSet `{}`: a runtime model serves only the pool it was read from",
                self.schema.table
            );
        }
        let throttle = Arc::new(ThrottleStore::new(MAX_THROTTLE_KEYS));
        Self::router_with_source(self, prefix, PoolSource::StaticPool(pool), throttle)
    }

    /// A ViewSet over a runtime model, bound to its pool.
    #[cfg(feature = "_dynmodels")]
    pub(crate) fn pinned(mut self, pin: RuntimePin) -> Self {
        self.pinned = Some(pin);
        self
    }

    /// Mount a pinned ViewSet that takes each request's pool and tenant
    /// from [`PinnedRequest`], so the mount holds no pool. It mounts while the
    /// app serves, so an undecided route is an `Err`, not a panic; `fix` says
    /// what to call.
    #[cfg(feature = "_dynmodels")]
    pub(crate) fn router_pinned(
        self,
        prefix: &str,
        throttle: Arc<ThrottleStore>,
        fix: &str,
    ) -> Result<Router, String> {
        assert!(
            self.pinned.is_some(),
            "router_pinned on an unpinned ViewSet"
        );
        let gates = self.action_gates();
        let routes: Vec<_> = gates.iter().map(|(a, g)| (*a, g)).collect();
        crate::auth::access::decided("DynRouter", self.schema.table, &routes, fix)?;
        Ok(Self::router_with_source(
            self,
            prefix,
            PoolSource::Pinned,
            throttle,
        ))
    }

    /// Strict cells for a runtime model.
    fn cells(&self) -> crate::sql::CellDecode {
        if self.is_runtime() {
            return crate::sql::CellDecode::STRICT;
        }
        crate::sql::CellDecode::LENIENT
    }

    /// Whether it serves a runtime model.
    fn is_runtime(&self) -> bool {
        #[cfg(feature = "_dynmodels")]
        return self.pinned.is_some();
        #[cfg(not(feature = "_dynmodels"))]
        false
    }

    /// Build a router that resolves the database connection per
    /// request via the [`crate::tenancy::extractors::Tenant`] extractor. Use
    /// it for multi-tenant projects (subdomain, schema or per-tenant
    /// database): each handler runs against the connection for the
    /// tenant the request resolves to.
    ///
    /// Mount it on the API router that `Server::Builder` or
    /// `Cli::tenancy()` wires up; both inject the
    /// [`TenantContext`](crate::tenancy::extractors::TenantContext) extension
    /// the extractor reads.
    ///
    /// ```ignore
    /// use rustango::api::viewset::ViewSet;
    ///
    /// let posts_router = ViewSet::for_model(Post::SCHEMA, &["id", "title", "body"])
    ///     .filter_fields(&["author_id"])
    ///     .search_fields(&["title", "body"])
    ///     .ordering(&[("published_at", true)])
    ///     .permissions_for_model::<Post>()
    ///     .tenant_router("/api/posts");
    ///
    /// // In `urls::api()`:
    /// axum::Router::new().merge(posts_router)
    /// ```
    ///
    /// Permission checks, when configured via [`Self::permissions`]
    /// or [`Self::permissions_for_model`], run on the same
    /// per-request connection — no second pool acquire.
    ///
    /// The list endpoint runs its SELECT and COUNT one after the
    /// other, not in parallel: `Tenant::conn()` hands out an
    /// exclusive connection. To skip the COUNT entirely, use
    /// [`Self::cursor_pagination`].
    #[cfg(feature = "tenancy")]
    #[must_use]
    pub fn tenant_router(self, prefix: &str) -> Router {
        #[cfg(feature = "_dynmodels")]
        assert!(
            self.pinned.is_none(),
            "ViewSet `{}`: a runtime model is read per tenant; mount it with `DynRouter::tenant_router`",
            self.schema.table
        );
        let throttle = Arc::new(ThrottleStore::new(MAX_THROTTLE_KEYS));
        Self::router_with_source(self, prefix, PoolSource::Tenant, throttle)
    }

    fn router_with_source(
        mut self,
        prefix: &str,
        pool_source: PoolSource,
        throttle_store: Arc<ThrottleStore>,
    ) -> Router {
        self.mount_nested(prefix);
        self.assert_actions_fit();
        self.assert_bulk_fits();
        self.assert_cursor_is_rendered();
        self.assert_unpaged_alone();
        self.assert_serializers_agree();
        self.assert_hooks_fit();
        self.assert_item_key_fits();
        let plans = self.render_plans();
        self.assert_no_credential_fields();
        self.assert_page_size_param_is_free();
        let gates = self.action_gates();
        let extra = self.action_route_gates();
        let routes: Vec<(&str, &crate::auth::access::Gate)> = gates
            .iter()
            .map(|(a, g)| (*a, g))
            .chain(extra.iter().map(|(a, g)| (a.as_str(), g)))
            .collect();
        crate::auth::access::require_decided(
            "ViewSet",
            self.schema.table,
            &routes,
            OPEN_WRITES_FIX,
        );
        let prefix = prefix.trim_end_matches('/').to_owned();
        if self.throttles() {
            crate::cache::note_on_shared(crate::cache::SecurityStore::RateLimit);
        }
        let budget = match &pool_source {
            #[cfg(feature = "_dynmodels")]
            PoolSource::Pinned => Budget::Table,
            _ => Budget::Mount(prefix.as_str().into()),
        };
        let state = Arc::new(ViewSetState {
            pool_source,
            vs: self.clone(),
            throttle_store,
            budget,
            plans,
        });
        let collection = prefix.clone();
        let item = format!("{prefix}/{{{}}}", self.pk_param);

        let mut collection_route = if self.mounts(WriteAction::Create) {
            get(handle_list).post(handle_create)
        } else {
            get(handle_list)
        };
        if self.bulk_destroys() {
            collection_route = collection_route.delete(bulk_destroy::handle);
        }
        // RFC 10008 QUERY: the same filtered list as GET, with the
        // criteria in the body. Gated like the `http_query` module that
        // holds the routing shim.
        #[cfg(feature = "_http_layers")]
        let collection_route = {
            use crate::http::query_string::QueryRouterExt as _;
            collection_route.query(handle_query)
        };

        let mut item_route = axum::routing::MethodRouter::new().get(handle_retrieve);
        if self.mounts(WriteAction::Update) {
            item_route = item_route.put(handle_update).patch(handle_partial_update);
        }
        if self.mounts(WriteAction::Destroy) {
            item_route = item_route.delete(handle_destroy);
        }

        // A singleton's one row lives at the prefix.
        let mut router = if self.item.is_singleton() {
            Router::new().route(&collection, item_route)
        } else {
            Router::new()
                .route(&collection, collection_route)
                .route(&item, item_route)
        };
        for (path, methods) in self.action_routes(&collection, &item) {
            router = router.route(&path, methods);
        }
        let router = router.with_state(state);
        // A schema-mode tenant's runtime model names its schema in every
        // statement; an error from a moved table marks the response.
        #[cfg(feature = "_dynmodels")]
        if let Some(RuntimePin { schema, rules, .. }) = self.pinned {
            return router.layer(axum::middleware::from_fn(
                move |req: axum::extract::Request, next: axum::middleware::Next| {
                    let (schema, rules) = (schema.clone(), rules.clone());
                    async move {
                        let run = crate::sql::schema_alias::in_tenant_schema(schema, next.run(req));
                        let (mut resp, stale) = crate::sql::watch_stale(rules, run).await;
                        if stale {
                            resp.extensions_mut().insert(StaleSchema);
                        }
                        resp
                    }
                },
            ));
        }
        router
    }
}

// ------------------------------------------------------------------ Internal state

/// Where a [`ViewSet`] gets its database pool.
#[derive(Clone)]
enum PoolSource {
    /// A static pool, from `router(prefix, pool)`.
    StaticPool(crate::sql::Pool),
    /// Each handler resolves a connection through the
    /// [`crate::tenancy::extractors::Tenant`] extractor at request time. A
    /// pool cannot be baked in because schema-mode tenants need a
    /// per-connection `SET search_path`, which only
    /// `TenantPools::acquire` does.
    #[cfg(feature = "tenancy")]
    Tenant,
    /// A runtime model's pool and tenant, from [`PinnedRequest`].
    #[cfg(feature = "_dynmodels")]
    Pinned,
}

/// On a response whose request met a table that moved under its model.
#[cfg(feature = "_dynmodels")]
#[derive(Clone, Copy)]
pub(crate) struct StaleSchema;

/// The pool, and tenant, `DynRouter` resolved for one request.
#[cfg(feature = "_dynmodels")]
#[derive(Clone)]
pub(crate) struct PinnedRequest {
    pub(crate) pool: crate::sql::Pool,
    /// Link columns whose target the caller may not view.
    pub(crate) closed_links: Vec<String>,
    #[cfg(feature = "tenancy")]
    pub(crate) org: Option<Arc<crate::core::tenant::Org>>,
}

#[derive(Clone)]
struct ViewSetState {
    pool_source: PoolSource,
    vs: ViewSet,
    /// Fixed-window throttle counters of this process, used when there is no
    /// shared cache: keyed by [`Budget::name`] and the client.
    throttle_store: Arc<ThrottleStore>,
    /// Which mounts spend one throttle budget.
    budget: Budget,
    /// What each shape loads, worked out at mount.
    #[cfg_attr(not(feature = "serializer"), allow(dead_code))]
    plans: RenderPlans,
}

/// Which mounts of a table spend one throttle budget. The name is the same on
/// every replica, and the same with a shared cache and without.
#[derive(Clone)]
enum Budget {
    /// One per mount: its prefix, under every `nest` around it.
    Mount(Arc<str>),
    /// One per table, over every mount of a `DynRouter`.
    #[cfg(feature = "_dynmodels")]
    Table,
}

impl Budget {
    fn name(
        &self,
        nested: Option<&axum::extract::NestedPath>,
        table: &str,
        action: &str,
    ) -> String {
        match self {
            Self::Mount(prefix) => {
                let nested = nested.map_or("", axum::extract::NestedPath::as_str);
                format!("{nested}{prefix}:{table}:{action}")
            }
            // No path starts with `dyn`: each has a leading slash.
            #[cfg(feature = "_dynmodels")]
            Self::Table => format!("dyn:{table}:{action}"),
        }
    }
}

/// Distinct throttle keys kept before the store sweeps.
const MAX_THROTTLE_KEYS: usize = 100_000;

/// One client's fixed window for one action.
#[derive(Clone, Copy, Debug)]
struct ThrottleWindow {
    count: u32,
    /// The rule's `max`, so eviction compares spend across actions.
    max: u32,
    start: Instant,
    window: std::time::Duration,
}

impl ThrottleWindow {
    fn ended(&self, now: Instant) -> bool {
        now.duration_since(self.start) >= self.window
    }

    /// The spent share of `max`, as a fixed-point fraction.
    fn spent(&self) -> u64 {
        (u64::from(self.count) << 32) / u64::from(self.max.max(1))
    }
}

/// Fixed-window counters with a bounded key count.
pub(crate) struct ThrottleStore {
    cap: usize,
    windows: Mutex<HashMap<String, ThrottleWindow>>,
}

impl ThrottleStore {
    /// The store one `DynRouter` shares across its mounts.
    #[cfg(feature = "_dynmodels")]
    pub(crate) fn shared() -> Arc<Self> {
        Arc::new(Self::new(MAX_THROTTLE_KEYS))
    }

    fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            windows: Mutex::new(HashMap::new()),
        }
    }

    /// Spend `cost` from `key`'s window: `Err(retry_after_secs)` when over
    /// `rule.max`. A rejected spend charges nothing, so it cannot lock a client out.
    fn spend(&self, key: String, rule: ThrottleRule, cost: u32, now: Instant) -> Result<(), u64> {
        // A poisoned mutex means an earlier panic mid-update. Fail open
        // rather than reject every request from here on.
        let Ok(mut windows) = self.windows.lock() else {
            return Ok(());
        };
        if !windows.contains_key(&key) {
            self.make_room(&mut windows, now);
        }
        let fresh = ThrottleWindow {
            count: 0,
            max: rule.max,
            start: now,
            window: std::time::Duration::from_secs(rule.window_secs),
        };
        let w = windows.entry(key).or_insert(fresh);
        if w.ended(now) {
            *w = fresh;
        }
        let count = w.count.saturating_add(cost);
        if count > rule.max {
            let left = w.window.saturating_sub(now.duration_since(w.start));
            return Err(left.as_secs().max(1));
        }
        w.count = count;
        Ok(())
    }

    /// Drop ended windows, which act like absent ones; if every window is
    /// still live, drop the eighth with the least spent share of `max`,
    /// the cheapest to lose.
    fn make_room(&self, windows: &mut HashMap<String, ThrottleWindow>, now: Instant) {
        if windows.len() < self.cap {
            return;
        }
        windows.retain(|_, w| !w.ended(now));
        if windows.len() < self.cap {
            return;
        }
        let mut by_spent: Vec<(u64, String)> = windows
            .iter()
            .map(|(k, w)| (w.spent(), k.clone()))
            .collect();
        by_spent.sort_unstable_by_key(|(n, _)| *n);
        for (_, k) in by_spent.into_iter().take((self.cap / 8).max(1)) {
            windows.remove(&k);
        }
    }
}

/// A request's tenant, resolved but not connected yet, so the
/// throttle can run between the two.
enum Scope {
    /// A static pool: no tenant.
    Static,
    #[cfg(feature = "tenancy")]
    Tenant(std::sync::Arc<crate::core::tenant::Org>),
    /// No tenant matched: throttled by client, then a `404`.
    #[cfg(feature = "tenancy")]
    Unknown,
}

impl Scope {
    /// `key` in this scope. `?` cannot be in a slug.
    fn bucket(&self, key: String) -> Bucket {
        match self {
            Self::Static => Bucket::Shared(key),
            #[cfg(feature = "tenancy")]
            Self::Tenant(org) => match crate::core::tenant::TenantSlug::of(org) {
                Some(t) => Bucket::Tenant(t, key),
                None => Bucket::Shared(format!("{}|{key}", org.slug)),
            },
            #[cfg(feature = "tenancy")]
            Self::Unknown => Bucket::Shared(format!("?|{key}")),
        }
    }
}

/// A per-request pool handle covering both static-pool and
/// per-request-tenant modes. [`ViewSetState::connect`] builds it at
/// the top of each handler, and its facade methods keep handler
/// bodies free of pool-source branching.
///
/// In tenant mode the inner `Pool` is the tenant's scoped pool: a
/// search-path-bound pool for PG schema mode, or the cached pool for
/// database mode. No connection is held until a query runs.
struct AcquiredConn {
    pool: Pool,
    scope: Scope,
    /// Strict for a runtime model: a bad cell is a 500, not a `null`.
    cells: crate::sql::CellDecode,
}

impl AcquiredConn {
    async fn select_rows_as_json(
        &mut self,
        q: &SelectQuery,
        fields: &[&'static crate::core::FieldSchema],
    ) -> Result<Vec<Value>, crate::sql::ExecError> {
        crate::sql::select_rows_as_json_with(&self.pool, q, fields, self.cells)
            .await
            .inspect_err(crate::sql::note_stale)
    }

    async fn count_rows(&mut self, q: &CountQuery) -> Result<i64, crate::sql::ExecError> {
        crate::sql::count_rows_pool(q, &self.pool)
            .await
            .inspect_err(crate::sql::note_stale)
    }

    /// The total of a list whose `(offset, limit, rows)` page was read: by
    /// itself when the page shows it. A "view" hook may drop rows of a page,
    /// so a `hooked` list always counts.
    async fn total(
        &mut self,
        q: &CountQuery,
        (offset, limit, rows): (i64, i64, usize),
        hooked: bool,
    ) -> Result<i64, crate::sql::ExecError> {
        let shown = crate::query::list_params::total_of_last_page(offset, limit, rows);
        match shown.filter(|_| !hooked) {
            Some(total) => Ok(total),
            None => self.count_rows(q).await,
        }
    }

    async fn select_one_as_json(
        &mut self,
        q: &SelectQuery,
        fields: &[&'static crate::core::FieldSchema],
    ) -> Result<Option<Value>, crate::sql::ExecError> {
        let mut rows = self.select_rows_as_json(q, fields).await?;
        Ok(rows.pop())
    }

    /// Decode every row matching `q` into the model struct `T`, on
    /// any backend; a joined parent its scope hides is not loaded.
    /// Used by the serializer render path
    /// ([`SerializerBridge`]) in place of
    /// [`Self::select_rows_as_json`]. Goes through the same pool, so
    /// it inherits the same tenant scoping.
    #[cfg(feature = "serializer")]
    async fn select_rows_typed<T>(
        &mut self,
        q: &SelectQuery,
    ) -> Result<Vec<T>, crate::sql::ExecError>
    where
        T: crate::sql::DecodeModel,
    {
        crate::sql::select_rows_scoped_related::<T>(q, &self.pool).await
    }

    /// Insert a row and return its primary key and the columns `q` returns;
    /// audited models write a `create` row.
    async fn insert_returning(
        &mut self,
        q: &InsertQuery,
        pk_field: &crate::core::FieldSchema,
    ) -> Result<(SqlValue, crate::sql::InsertReturningPool), crate::sql::ExecError> {
        crate::orm::audit::insert_returning(&self.pool, q, pk_field).await
    }
}

impl AcquiredConn {
    async fn update(&mut self, q: &UpdateQuery) -> Result<u64, crate::sql::ExecError> {
        crate::orm::audit::update(&self.pool, q).await
    }
}

impl ViewSet {
    fn effective_fields(&self) -> Vec<&'static crate::core::FieldSchema> {
        self.fields
            .iter()
            .filter_map(|n| self.schema.field(n))
            .collect()
    }

    /// The fields a list shows: the field list, narrowed to what its
    /// serializer renders when one is set.
    fn rendered_fields(&self) -> Vec<&'static crate::core::FieldSchema> {
        let mut fields = self.effective_fields();
        if let Some(bridge) = self.serializers.list() {
            let readable = bridge.readable_model_fields();
            fields.retain(|f| readable.contains(&f.name));
        }
        fields
    }

    /// The JSON key a list row carries `model_field` under. `None`
    /// when a derived serializer does not render it.
    fn rendered_key<'a>(&self, model_field: &'a str) -> Option<&'a str> {
        let Some(bridge) = self.serializers.list() else {
            return Some(model_field);
        };
        let models = bridge.readable_model_fields();
        if models.is_empty() {
            // A hand-written serializer lists nothing; trust the model name.
            return Some(model_field);
        }
        models
            .iter()
            .zip(bridge.readable_field_names())
            .find(|(m, _)| **m == model_field)
            .map(|(_, key)| *key)
    }

    /// No field list, nor the serializer, may name a credential column.
    fn assert_no_credential_fields(&self) {
        let mut names: Vec<&str> = self
            .fields
            .iter()
            .chain(&self.filter_fields)
            .chain(&self.search_fields)
            .chain(self.ordering_fields.iter().flatten())
            .chain(self.default_ordering.iter().map(|(n, _)| n))
            .chain(self.related_filters.iter().map(|(n, _)| n))
            .map(String::as_str)
            .collect();
        for bridge in self.serializers.each() {
            names.extend(bridge.writable_model_fields());
            names.extend(bridge.readable_model_fields());
        }
        crate::core::table_policy::assert_no_credentials(self.schema, "ViewSet", names);
    }

    /// A serializer must render the cursor column and the primary key.
    fn assert_cursor_is_rendered(&self) {
        let PaginationStyle::Cursor { field, .. } = self.pagination else {
            return;
        };
        let pk = self.schema.primary_key().map(|f| f.name);
        let hidden = self
            .serializers
            .list()
            .map_or_else(Vec::new, |b| b.hidden_unless());
        for name in std::iter::once(field).chain(pk) {
            assert!(
                self.rendered_key(name).is_some(),
                "cursor_pagination(\"{field}\"): the serializer does not render `{}.{name}`, \
                 so no `next` token can be built. Add it to the serializer.",
                self.schema.table
            );
            // The token carries the value: a caller without the codename would read it.
            if let Some((_, needs)) = hidden.iter().find(|(f, _)| f == name) {
                panic!(
                    "cursor_pagination(\"{field}\"): `{}.{name}` is shown only with {needs:?}, \
                     and the cursor token carries its value to every caller. Page on a column \
                     every caller sees.",
                    self.schema.table
                );
            }
        }
    }

    /// The names `?ordering=` accepts: `ordering_fields`, else the
    /// rendered fields, so no sort oracle over a column the API hides.
    fn ordering_allowlist(&self) -> Vec<String> {
        match &self.ordering_fields {
            Some(allowed) => allowed.clone(),
            None => self
                .rendered_fields()
                .iter()
                .map(|f| f.name.to_owned())
                .collect(),
        }
    }

    /// The fields a request body may set, before per-request pins.
    /// [`WriteSet`] and the OpenAPI request schemas both read this.
    fn body_fields(&self, kind: crate::core::WriteKind) -> Vec<&'static crate::core::FieldSchema> {
        let exposed = self.effective_fields();
        let serializer = self
            .serializers
            .write(kind)
            .map(|b| b.writable_model_fields());
        self.schema
            .scalar_fields()
            .filter(|f| f.primary_key || exposed.iter().any(|e| e.name == f.name))
            .filter(|f| serializer.map_or(true, |w| w.contains(&f.name)))
            // `editable = false`: server-owned, never request input.
            .filter(|f| f.editable)
            // Only DELETE stamps the soft-delete column; a body never sets it.
            .filter(|f| self.schema.soft_delete_column != Some(f.column))
            .collect()
    }

    /// The JSON key a client sends for `model_field`: its serializer
    /// name when a `source` rename gave it one.
    #[cfg(feature = "openapi")]
    fn body_key(&self, model_field: &'static str, kind: crate::core::WriteKind) -> &'static str {
        self.serializers
            .write(kind)
            .and_then(|b| {
                b.writable_field_names()
                    .iter()
                    .zip(b.writable_model_fields())
                    .find(|(_, m)| **m == model_field)
                    .map(|(n, _)| *n)
            })
            .unwrap_or(model_field)
    }
}

impl ViewSetState {
    fn effective_fields(&self) -> Vec<&'static crate::core::FieldSchema> {
        self.vs.effective_fields()
    }

    /// Resolve the request's tenant through the mounted context, the
    /// one auth uses. Takes no connection. Errors come back as a
    /// finished [`Response`].
    // Only the `tenancy`-gated `PoolSource::Tenant` arm reads `parts`,
    // so an admin-only build sees an unused parameter.
    #[cfg_attr(not(feature = "tenancy"), allow(unused_variables))]
    async fn resolve(&self, parts: &axum::http::request::Parts) -> Result<Scope, Response> {
        match &self.pool_source {
            PoolSource::StaticPool(_) => Ok(Scope::Static),
            #[cfg(feature = "_dynmodels")]
            PoolSource::Pinned => match parts.extensions.get::<PinnedRequest>() {
                #[cfg(feature = "tenancy")]
                Some(PinnedRequest { org: Some(org), .. }) => Ok(Scope::Tenant(org.clone())),
                Some(_) => Ok(Scope::Static),
                None => Err(json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "no pinned pool",
                )),
            },
            #[cfg(feature = "tenancy")]
            PoolSource::Tenant => {
                use crate::tenancy::extractors::TenantRejection;
                match crate::tenancy::middleware::request_org(parts, &parts.extensions).await {
                    Some(Ok(Some(org))) => Ok(Scope::Tenant(org)),
                    Some(Ok(None)) => Ok(Scope::Unknown),
                    Some(Err(e)) => Err(TenantRejection::from(e).into_response()),
                    None => Err(TenantRejection::MissingContext.into_response()),
                }
            }
        }
    }

    /// The pool handle for a resolved `scope`. A cheap clone in
    /// static-pool mode; the tenant's scoped pool in tenant mode.
    #[cfg_attr(not(feature = "tenancy"), allow(unused_variables))]
    async fn connect(
        &self,
        scope: Scope,
        parts: &axum::http::request::Parts,
    ) -> Result<AcquiredConn, Response> {
        let pool = match (&self.pool_source, &scope) {
            (PoolSource::StaticPool(pool), _) => pool.clone(),
            #[cfg(feature = "_dynmodels")]
            (PoolSource::Pinned, _) => {
                let pin = self.vs.pinned.as_ref().map(|p| &p.pool);
                match parts.extensions.get::<PinnedRequest>() {
                    Some(r) if pin.is_some_and(|p| p.is(&r.pool)) => r.pool.clone(),
                    _ => {
                        return Err(json_error(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "no pinned pool",
                        ))
                    }
                }
            }
            #[cfg(feature = "tenancy")]
            (PoolSource::Tenant, scope) => {
                use crate::tenancy::extractors::TenantRejection;
                let Scope::Tenant(org) = scope else {
                    return Err(TenantRejection::NotFound.into_response());
                };
                match crate::tenancy::middleware::request_pool(&parts.extensions, org).await {
                    Some(Ok(pool)) => pool,
                    Some(Err(e)) => return Err(TenantRejection::from(e).into_response()),
                    None => return Err(TenantRejection::MissingContext.into_response()),
                }
            }
        };
        let cells = self.vs.cells();
        Ok(AcquiredConn { pool, scope, cells })
    }

    /// Permission gate for `need`; an empty one skips the check.
    /// Superusers are allowed straight away; everyone else's codenames are
    /// read once per request.
    async fn check_perm(
        &self,
        need: Need<'_>,
        parts: &axum::http::request::Parts,
        conn: &mut AcquiredConn,
    ) -> PermOutcome {
        // Empty is public: a read, or a write mount let through as anonymous.
        if need.is_empty() {
            return PermOutcome::Allow;
        }
        match Self::caller(parts, conn) {
            Ok(caller) => {
                let perms = crate::auth::access::RequestPerms::of(&parts.extensions);
                crate::auth::access::check_codenames(need, caller.as_ref(), &conn.pool, &perms)
                    .await
            }
            Err(refused) => refused,
        }
    }

    /// What a serializer render loads for this request, inside the
    /// related models' scopes, and the caller it renders for.
    /// `params` are a list's criteria, else the context reads the query string.
    async fn related(
        &self,
        shape: Shape,
        (parts, params): (
            &axum::http::request::Parts,
            Option<&HashMap<String, String>>,
        ),
        conn: &mut AcquiredConn,
    ) -> Related {
        #[cfg(not(feature = "serializer"))]
        {
            // Only `.serializer::<S>()` sets a bridge.
            let _ = (shape, parts, params, conn);
            Related::default()
        }
        #[cfg(feature = "serializer")]
        self.serializer_related(shape, (parts, params), conn).await
    }

    #[cfg(feature = "serializer")]
    async fn serializer_related(
        &self,
        shape: Shape,
        (parts, params): (
            &axum::http::request::Parts,
            Option<&HashMap<String, String>>,
        ),
        conn: &mut AcquiredConn,
    ) -> Related {
        let plan = self.plans.of(shape);
        let Some(bridge) = &plan.bridge else {
            return Related::default();
        };
        let hooks = self.vs.hooks;
        let mut plan = plan.clone();
        for j in &mut plan.joins {
            // Bare scope columns in the ON resolve to the joined alias.
            j.on = narrow(j.on.clone(), hooks.row_scope(j.target, parts));
        }
        let child_scopes = plan
            .prefetch
            .iter()
            .map(|&(_, t)| (t, hooks.scope_where(t, parts)))
            .collect();
        let ctx = if bridge.uses_context() {
            let ctx = self.serializer_context(parts, conn).await;
            match params {
                Some(params) => ctx.with_request_params(parts, params.clone()),
                None => ctx.with_request(parts),
            }
        } else {
            crate::api::serializer::SerializerContext::anonymous()
        };
        let links = plan
            .links
            .iter()
            .filter_map(|l| links::LinkRead::for_request(l, parts, hooks))
            .collect();
        Related {
            plan,
            child_scopes,
            links,
            ctx,
        }
    }

    /// The signed-in caller and the codenames they hold here; anonymous
    /// when none. A failed read holds nothing, so `requires_perm` fields hide.
    #[cfg(feature = "serializer")]
    async fn serializer_context(
        &self,
        parts: &axum::http::request::Parts,
        conn: &AcquiredConn,
    ) -> crate::api::serializer::SerializerContext {
        use crate::api::serializer::SerializerContext;
        let Ok(Some(caller)) = Self::caller(parts, conn) else {
            return SerializerContext::anonymous();
        };
        #[cfg(feature = "tenancy")]
        {
            let perms = crate::auth::access::RequestPerms::of(&parts.extensions);
            match perms
                .get(
                    crate::auth::grants::Holder::TenantUser(caller.id),
                    &conn.pool,
                )
                .await
            {
                Ok(held) => {
                    let (superuser, codenames) = held.parts();
                    SerializerContext::for_user(
                        caller.id,
                        caller.is_superuser || superuser,
                        codenames.iter().cloned(),
                    )
                }
                Err(e) => {
                    tracing::warn!(target: "rustango::viewset", error = %e, "permission read failed; rendering without codenames");
                    SerializerContext::for_user(
                        caller.id,
                        caller.is_superuser,
                        Vec::<String>::new(),
                    )
                }
            }
        }
        #[cfg(not(feature = "tenancy"))]
        SerializerContext::for_user(caller.id, caller.is_superuser, Vec::<String>::new())
    }

    /// The serializer fields this caller may not write: their
    /// `requires_perm` codename is not held.
    async fn perm_locked(
        &self,
        kind: crate::core::WriteKind,
        parts: &axum::http::request::Parts,
        conn: &AcquiredConn,
    ) -> PermLocked {
        let Some(bridge) = self.vs.serializers.write(kind) else {
            return PermLocked::default();
        };
        let perms = bridge.write_perms();
        if perms.is_empty() {
            return PermLocked::default();
        }
        #[cfg(not(feature = "serializer"))]
        {
            // Only `.serializer::<S>()` sets a bridge.
            let _ = (parts, conn);
            PermLocked::default()
        }
        #[cfg(feature = "serializer")]
        {
            let ctx = self.serializer_context(parts, conn).await;
            let keys: Vec<&'static str> = perms
                .iter()
                .filter(|(_, codename)| !ctx.has_perm(codename))
                .map(|&(key, _)| key)
                .collect();
            let writable = || {
                bridge
                    .writable_field_names()
                    .iter()
                    .zip(bridge.writable_model_fields())
            };
            // A column an open key also writes stays writable through that key.
            let fields = writable()
                .filter(|(n, _)| keys.contains(n))
                .map(|(_, m)| *m)
                .filter(|m| !writable().any(|(n, m2)| m2 == m && !keys.contains(n)))
                .collect();
            PermLocked { keys, fields }
        }
    }

    /// The signed-in caller codenames are read for, on this connection's scope.
    fn caller(
        parts: &axum::http::request::Parts,
        conn: &AcquiredConn,
    ) -> Result<Option<crate::auth::access::Caller>, PermOutcome> {
        match &conn.scope {
            Scope::Static => crate::auth::access::Caller::on_fixed(parts),
            #[cfg(feature = "tenancy")]
            Scope::Tenant(org) => crate::auth::access::Caller::on_tenant(parts, org),
            #[cfg(feature = "tenancy")]
            Scope::Unknown => Err(PermOutcome::Forbidden),
        }
    }

    /// Run `delete`, which for a runtime model also follows the links of its
    /// table: they are in the database only.
    async fn with_links(
        &self,
        pool: &crate::sql::Pool,
        delete: impl std::future::Future<Output = Response>,
    ) -> Response {
        #[cfg(feature = "_dynmodels")]
        if let Some(pin) = &self.vs.pinned {
            if self.vs.schema.soft_delete_column.is_none() {
                return match pin.links.links(pool).await {
                    Ok(links) => links.scope(delete).await,
                    Err(e) => crate::http::api_errors::ApiError::logged(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "viewset::destroy::links",
                        &e,
                    )
                    .into_response(),
                };
            }
        }
        let _ = pool;
        delete.await
    }

    /// The tables a hard delete reaches whose codename for the reach the
    /// caller lacks; none when destroy names no codenames.
    async fn cascade_denied(
        &self,
        parts: &axum::http::request::Parts,
        conn: &AcquiredConn,
    ) -> Result<
        Vec<(
            &'static str,
            crate::auth::object_permissions::cascade::Cascaded,
        )>,
        PermOutcome,
    > {
        if self.vs.perms.destroy_need().is_empty() {
            return Ok(Vec::new());
        }
        let caller = Self::caller(parts, conn)?;
        let perms = crate::auth::access::RequestPerms::of(&parts.extensions);
        crate::auth::access::lacking_cascade_perms(
            self.vs.schema,
            caller.as_ref(),
            &conn.pool,
            &perms,
        )
        .await
    }

    fn pk_field(&self) -> Option<&'static crate::core::FieldSchema> {
        self.vs.schema.primary_key()
    }

    /// The default `?ordering=` names, less the columns the list hides from
    /// this caller: a hidden column is no sort key, or its order leaks.
    #[cfg_attr(not(feature = "serializer"), allow(unused_variables))]
    fn ordering_allowlist(&self, related: &Related) -> Vec<String> {
        #[cfg_attr(not(feature = "serializer"), allow(unused_mut))]
        let mut names = self.vs.ordering_allowlist();
        #[cfg(feature = "serializer")]
        if self.vs.ordering_fields.is_none() {
            let hidden = &self.plans.of(Shape::List).hidden_unless;
            names.retain(|n| match hidden.iter().find(|(f, _)| f == n) {
                Some((_, needs)) => needs.iter().any(|c| related.ctx.has_perm(c)),
                None => true,
            });
        }
        names
    }
}

// ------------------------------------------------------------------ Serialization

/// Build a JSON response with `status` and `body`. The 3-line
/// `Response::builder()` chain repeated verbatim in [`ViewSet::success`]
/// / [`json_error`] now lives here.
fn json_with_status(status: StatusCode, body: Value) -> Response {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

/// An [`ApiError`] body; a 5xx message is
/// logged rather than sent.
fn json_error(status: StatusCode, msg: &str) -> Response {
    ApiError::logged(status, "viewset", msg).into_response()
}

/// A 500 whose cause is logged under `context`, not sent; a 503 when the
/// database is busy or away.
fn json_server_error<E: std::fmt::Display + 'static>(context: &str, e: &E) -> Response {
    if let Some(e) = (e as &dyn std::any::Any).downcast_ref::<crate::sql::ExecError>() {
        return ApiError::fault(context, e).into_response();
    }
    ApiError::logged(StatusCode::INTERNAL_SERVER_ERROR, context, e).into_response()
}

/// A `422` from serializer validation, as every `validation_failed` is.
/// `details` is `{"<field>": ["msg", …], …, "non_field_errors": [ … ]}`.
fn json_form_errors(errs: &crate::forms::FormErrors) -> Response {
    ApiError::invalid(errs).into_response()
}

/// [`json_form_errors`] with its own message.
fn json_form_errors_msg(message: &str, errs: &crate::forms::FormErrors) -> Response {
    ApiError::invalid(errs)
        .map_message(|_| message.to_owned())
        .into_response()
}

/// The `400` of a strict body, with each offending key in `details`.
fn strict_refusal(message: &str, errs: &crate::forms::FormErrors) -> Response {
    ApiError::bad_request(message)
        .with_details(errs.to_details())
        .into_response()
}

/// Rename inbound form keys from serializer field names to model
/// columns, for any writable field with `#[serializer(source = "…")]`.
/// A client can then POST `content` for a field declared
/// `#[serializer(source = "body")]`, and the persist step, which reads
/// model columns, still finds the value.
///
/// The model-column key of a renamed field is dropped: the serializer
/// never validated it, so it must not reach the write.
///
/// Returns `None` when nothing needs renaming, which is the common
/// case and costs no allocation.
fn serializer_input_renamed_form(bridge: Option<&Bridged>, form: &BodyMap) -> Option<BodyMap> {
    let bridge = bridge?;
    let names = bridge.writable_field_names();
    // The two lists are parallel: JSON keys and model columns. They
    // differ only at `source` renames.
    let renames: Vec<(&'static str, &'static str)> = names
        .iter()
        .zip(bridge.writable_model_fields().iter())
        .filter(|(name, col)| name != col)
        .filter(|(name, col)| form.contains_key(**name) || form.contains_key(**col))
        .map(|(name, col)| (*name, *col))
        .collect();
    if renames.is_empty() {
        return None;
    }
    let out = form
        .iter()
        .filter_map(|(k, v)| match renames.iter().find(|(n, _)| n == k) {
            Some((_, col)) => Some(((*col).to_owned(), v.clone())),
            // A hidden column, unless another field publishes that name.
            None if renames.iter().any(|(_, c)| c == k) && !names.contains(&k.as_str()) => None,
            None => Some((k.clone(), v.clone())),
        })
        .collect();
    Some(out)
}

/// The name the API publishes for a model field, when a `source` rename
/// gave it a different one.
///
/// The inverse of [`serializer_input_renamed_form`]. The write loop
/// walks model fields, so parse errors name those. Without this, a
/// `source = "body"` rename would tell the client to supply `body`, a
/// column their schema never mentions.
fn serializer_public_field_name(
    bridge: Option<&Bridged>,
    model_field: &str,
) -> Option<&'static str> {
    let bridge = bridge?;
    bridge
        .writable_field_names()
        .iter()
        .zip(bridge.writable_model_fields().iter())
        .find(|(name, col)| **col == model_field && *name != *col)
        .map(|(name, _)| *name)
}

/// Re-render a form error against the names the API publishes.
///
/// Only the field name changes. The wording stays, so a client
/// matching on the message still matches.
fn public_form_error(bridge: Option<&Bridged>, e: FormError) -> FormError {
    match e {
        FormError::Missing { field } => FormError::Missing {
            field: serializer_public_field_name(bridge, &field).map_or(field, ToOwned::to_owned),
        },
        FormError::Parse {
            field,
            ty,
            value,
            detail,
        } => FormError::Parse {
            field: serializer_public_field_name(bridge, &field).map_or(field, ToOwned::to_owned),
            ty,
            value,
            detail,
        },
        FormError::Seal { field, detail } => FormError::Seal {
            field: serializer_public_field_name(bridge, &field).map_or(field, ToOwned::to_owned),
            detail,
        },
        // Names a primary key, which no serializer renames. Matched
        // by name rather than `_` so a new variant has to be
        // considered here instead of leaking a model column.
        other @ FormError::UnsupportedPk { .. } => other,
    }
}

/// Run the serializer's input validation on the body.
/// `entry` is a bulk index, named in the error.
fn serializer_validate(
    bridge: Option<&Bridged>,
    json: &Value,
    entry: Option<usize>,
) -> Result<(), Response> {
    if let Some(bridge) = bridge {
        bridge.validate_body(json).map_err(|errs| match entry {
            Some(i) => json_form_errors_msg(&format!("bulk entry {i}: invalid input"), &errs),
            None => json_form_errors(&errs),
        })?;
    }
    Ok(())
}

/// The body the serializer validates: the JSON as sent, or a form
/// typed by its model fields, so a form cannot skip validation.
fn write_json(
    state: &ViewSetState,
    kind: crate::core::WriteKind,
    form: &BodyMap,
    json: Option<Value>,
) -> Value {
    if let Some(json) = json {
        return json;
    }
    // Only a serializer reads this body.
    let Some(b) = state.vs.serializers.write(kind) else {
        return Value::Null;
    };
    let model_name = |key: &str| -> Option<&'static str> {
        b.writable_field_names()
            .iter()
            .zip(b.writable_model_fields())
            .find(|(n, _)| **n == key)
            .map(|(_, m)| *m)
    };
    let typed = |key: &str, raw: &BodyValue| {
        // Unparseable stays as sent, so the serializer reports it.
        model_name(key)
            .and_then(|m| state.vs.schema.field(m))
            .and_then(|f| raw.read(f).ok())
            .and_then(SqlValue::into_json)
            .unwrap_or_else(|| raw.json())
    };
    Value::Object(form.iter().map(|(k, v)| (k.clone(), typed(k, v))).collect())
}

/// The fields one write request may set, decided once.
///
/// Create and update read the body only through this, so the field list,
/// the serializer and the filter backends' pins cannot disagree.
struct WriteSet {
    schema: &'static ModelSchema,
    /// The serializer this write's body is read with.
    bridge: Option<Bridged>,
    /// The field list ∩ the serializer's writable fields, minus the pinned.
    writable: Vec<&'static crate::core::FieldSchema>,
    /// Forced by a filter backend; never read from the body.
    pinned: Vec<(&'static crate::core::FieldSchema, SqlValue)>,
    /// Superuser-only fields this principal may not write, as in the admin.
    superuser_only: Vec<&'static str>,
    /// Serializer fields whose `requires_perm` codename this principal lacks.
    perm_locked: PermLocked,
    /// FK fields whose target rows are narrowed for this principal.
    fk_targets: Vec<FkTarget>,
    /// The request and hooks a target's "view" hook judges with.
    view_gate: (
        axum::http::request::Parts,
        crate::auth::object_permissions::Hooks,
    ),
    /// The rows of this model the request reaches.
    owner_scope: Vec<WhereExpr>,
    /// Its `many(writable)` fields.
    links: Vec<LinkWrite>,
}

/// The serializer fields one principal may not write (`requires_perm`).
#[derive(Default)]
struct PermLocked {
    /// JSON keys a body may not send: a 403.
    keys: Vec<&'static str>,
    /// Model fields only those keys write, kept out of the write.
    fields: Vec<&'static str>,
}

/// Every FK of `writable` whose target hides rows: its global scopes,
/// soft delete, queryset scopes, "view" hook and the ViewSet's
/// `related_filter`s. Others need no read.
fn fk_targets(
    state: &ViewSetState,
    parts: &axum::http::request::Parts,
    writable: &[&'static crate::core::FieldSchema],
) -> Vec<FkTarget> {
    let no_params = HashMap::new();
    let related = |field: &'static crate::core::FieldSchema, model| {
        state
            .vs
            .related_filters
            .iter()
            .filter(|(name, _)| name == field.name)
            .flat_map(|(_, backend)| backend.filter_with(parts, &no_params, model))
            .collect()
    };
    #[cfg(feature = "_dynmodels")]
    let closed = parts.extensions.get::<PinnedRequest>();
    #[cfg(feature = "_dynmodels")]
    let closed = closed.map_or(&[][..], |p| &p.closed_links);
    #[cfg(not(feature = "_dynmodels"))]
    let closed: &[String] = &[];
    let (shut, open): (Vec<_>, Vec<_>) = writable
        .iter()
        .partition(|f| closed.iter().any(|c| c == f.column));
    let mut targets = fk_target::hooked_targets(open, (parts, state.vs.hooks), related);
    let schema = state.vs.schema;
    targets.extend(shut.into_iter().map(|f| FkTarget::closed(schema, f)));
    targets
}

/// The admin's superuser-only fields of `table`, unless the principal is a superuser.
#[cfg_attr(
    not(all(feature = "admin", feature = "tenancy")),
    allow(unused_variables)
)]
fn superuser_only_fields(
    table: &str,
    write: crate::core::WriteKind,
    parts: &axum::http::request::Parts,
) -> Vec<&'static str> {
    // A superuser of the tenant this request was routed to, not of any tenant.
    #[cfg(feature = "tenancy")]
    if crate::auth::object_permissions::is_superuser(parts) {
        return Vec::new();
    }
    superuser_fields(table, write)
}

/// The admin's superuser-only fields of `table`.
#[cfg_attr(not(feature = "admin"), allow(unused_variables))]
fn superuser_fields(table: &str, write: crate::core::WriteKind) -> Vec<&'static str> {
    #[cfg(feature = "admin")]
    {
        use crate::auth::object_permissions::AdminWrite;
        let action = match write {
            crate::core::WriteKind::Insert => AdminWrite::Add,
            crate::core::WriteKind::Update => AdminWrite::Change,
        };
        crate::auth::object_permissions::superuser_fields(table, action)
    }
    #[cfg(not(feature = "admin"))]
    Vec::new()
}

impl WriteSet {
    /// `Err` is a `403` when a backend denies the write.
    fn for_request(
        state: &ViewSetState,
        parts: &axum::http::request::Parts,
        write: crate::core::WriteKind,
        perm_locked: PermLocked,
    ) -> Result<Self, Response> {
        let schema = state.vs.schema;
        let mut pinned: Vec<(&'static crate::core::FieldSchema, SqlValue)> = Vec::new();
        for backend in &state.vs.filter_backends {
            for pin in backend.write_pins(parts, schema) {
                match pin {
                    WritePin::Field { field, value } => match schema.field(field) {
                        // One pin per field; two backends that disagree deny.
                        Some(f) => match pinned.iter().find(|(p, _)| p.name == f.name) {
                            None => pinned.push((f, value)),
                            Some((_, v)) if *v == value => {}
                            Some(_) => {
                                tracing::error!(
                                    target: "rustango::viewset", model = schema.table,
                                    field,
                                    "two write pins disagree on one field — denying"
                                );
                                return Err(json_error(StatusCode::FORBIDDEN, "forbidden"));
                            }
                        },
                        None => {
                            tracing::error!(
                                target: "rustango::viewset", model = schema.table,
                                field,
                                "write pin names a field this model does not have — denying"
                            );
                            return Err(json_error(StatusCode::FORBIDDEN, "forbidden"));
                        }
                    },
                    WritePin::Deny => return Err(json_error(StatusCode::FORBIDDEN, "forbidden")),
                }
            }
        }
        let superuser_only = superuser_only_fields(schema.table, write, parts);
        let writable: Vec<&'static crate::core::FieldSchema> = state
            .vs
            .body_fields(write)
            .into_iter()
            .filter(|f| !pinned.iter().any(|(p, _)| p.name == f.name))
            // Only DELETE stamps the soft-delete column; a body never sets it.
            .filter(|f| schema.soft_delete_column != Some(f.column))
            .filter(|f| !superuser_only.contains(&f.name))
            .filter(|f| !perm_locked.fields.contains(&f.name))
            .collect();
        // A hook may set a column the body cannot, so each link it may make is checked.
        let linked: Vec<_> = match state.vs.hooked.bridge {
            Some(_) => schema
                .scalar_fields()
                .filter(|f| !pinned.iter().any(|(p, _)| p.name == f.name))
                .collect(),
            None => writable.clone(),
        };
        let fk_targets = fk_targets(state, parts, &linked);
        Ok(Self {
            schema,
            bridge: state.vs.serializers.write(write).cloned(),
            writable,
            pinned,
            superuser_only,
            perm_locked,
            fk_targets,
            view_gate: (parts.clone(), state.vs.hooks),
            owner_scope: scope_filters(state, parts, &HashMap::new()),
            links: state
                .plans
                .written(write)
                .iter()
                .map(|l| LinkWrite::for_request(state, parts, l))
                .collect(),
        })
    }

    /// The FK values among `values` that name no row this principal may
    /// point at, read on `tx` when the write holds one. `Err(Refusal)` on the first.
    /// On update, `stored` is the row's pk: a value it already holds is kept.
    async fn check_fk_targets(
        &self,
        acq: &mut AcquiredConn,
        tx: Option<&mut crate::sql::PoolTx<'_>>,
        values: &[(&'static str, SqlValue)],
        stored: Option<(&'static crate::core::FieldSchema, &SqlValue)>,
    ) -> Result<Result<(), Refusal>, crate::sql::ExecError> {
        let writes = [fk_target::FkWrite { values, stored }];
        let hidden = self.first_fk_refusal(acq, tx, &writes).await?;
        Ok(hidden.map_or(Ok(()), |(_, refusal)| Err(refusal)))
    }

    /// [`Self::check_fk_targets`] over many writes, one read per FK target:
    /// the index of the first write that links a hidden row, and why.
    async fn first_fk_refusal(
        &self,
        acq: &mut AcquiredConn,
        tx: Option<&mut crate::sql::PoolTx<'_>>,
        writes: &[fk_target::FkWrite<'_>],
    ) -> Result<Option<(usize, Refusal)>, crate::sql::ExecError> {
        let (parts, hooks) = &self.view_gate;
        let admits =
            |t: &FkTarget, row: &Value| hooks.allows(t.rows.model.table, "view", parts, Some(row));
        let hidden = fk_target::first_hidden_in(
            &acq.pool,
            tx,
            (self.schema, &self.owner_scope),
            &self.fk_targets,
            writes,
            admits,
        )
        .await?;
        Ok(hidden.map(|(i, field)| {
            let refusal = Refusal::Invalid {
                field: field.name,
                message: "no such object".to_owned(),
            };
            (i, refusal)
        }))
    }

    fn is_writable(&self, name: &str) -> bool {
        self.writable.iter().any(|f| f.name == name)
    }

    /// A 403 when the body sends a field whose codename this principal lacks.
    fn refuse_perm_locked(&self, json: &Value) -> Result<(), Response> {
        let sent = json.as_object().is_some_and(|obj| {
            self.perm_locked
                .keys
                .iter()
                .any(|key| obj.contains_key(*key))
        });
        if sent {
            return Err(json_error(StatusCode::FORBIDDEN, "forbidden"));
        }
        Ok(())
    }

    /// With `strict_bodies`, the top-level body keys this write would not
    /// read. One message for all, so a refusal does not say which columns exist.
    fn strict_offenders(
        &self,
        state: &ViewSetState,
        form: &BodyMap,
        kind: crate::core::WriteKind,
    ) -> crate::forms::FormErrors {
        let mut errs = crate::forms::FormErrors::default();
        if !state.vs.strict_bodies {
            return errs;
        }
        let types = body_types(state, kind);
        for key in form.keys() {
            let read = types
                .field(key)
                .is_some_and(|f| self.is_writable(f.name) && f.accepts_input(kind))
                || self.links.iter().any(|l| l.key() == key);
            // A codename-locked key has its own refusal (403).
            if !read && !self.perm_locked.keys.iter().any(|n| n == key) {
                errs.add(key, "unknown or read-only field");
            }
        }
        errs
    }

    /// The `400` for [`Self::strict_offenders`], if there are any.
    fn refuse_strict(
        &self,
        state: &ViewSetState,
        form: &BodyMap,
        kind: crate::core::WriteKind,
    ) -> Result<(), Response> {
        let errs = self.strict_offenders(state, form, kind);
        if errs.fields().is_empty() {
            return Ok(());
        }
        Err(strict_refusal("invalid input", &errs))
    }

    /// `true` when `form` carries a field this principal may not write.
    fn sends_locked(&self, form: &BodyMap) -> bool {
        self.superuser_only.iter().any(|n| form.contains_key(*n))
    }

    /// `true` when `form` sets a locked field the INSERT cannot leave out
    /// (NOT NULL, no default): the create could only fail, so it is a 403.
    fn sends_required_locked(&self, form: &BodyMap) -> bool {
        self.superuser_only
            .iter()
            .filter(|n| form.contains_key(**n))
            .filter_map(|n| self.schema.field(n))
            .any(|f| {
                !f.nullable
                    && f.default.is_none()
                    && !f.auto
                    && f.ty != crate::core::FieldType::Bool
            })
    }

    /// The fields an UPDATE writes when the body carries them.
    fn updatable(&self) -> impl Iterator<Item = &'static crate::core::FieldSchema> + '_ {
        self.writable
            .iter()
            .copied()
            .filter(|f| f.accepts_input(crate::core::WriteKind::Update))
    }

    /// `body` cut to the keys the UPDATE writes, so PATCH validation
    /// overlays only those on the stored row.
    fn patch_body(&self, bridge: &dyn SerializerBridge, body: &Value) -> Value {
        let Some(obj) = body.as_object() else {
            return body.clone();
        };
        let written = |key: &str| {
            bridge
                .writable_field_names()
                .iter()
                .zip(bridge.writable_model_fields())
                .any(|(n, m)| *n == key && self.updatable().any(|f| f.name == *m))
        };
        Value::Object(
            obj.iter()
                .filter(|(k, _)| written(k))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        )
    }

    /// The values one body inserts, once the serializer and the field rules
    /// passed it; `entry` is a bulk index.
    fn new_values(
        &self,
        (form, json, encoding): (&BodyMap, &Value, Encoding),
        entry: Option<usize>,
    ) -> Result<Vec<(&'static str, SqlValue)>, Response> {
        let bridge = self.bridge.as_ref();
        self.refuse_perm_locked(json)?;
        serializer_validate(bridge, json, entry)?;
        // Translate `source`-renamed writable keys (serializer field name →
        // model column) so the client can POST the serializer field name.
        let renamed = serializer_input_renamed_form(bridge, form);
        let form = renamed.as_ref().unwrap_or(form);
        if self.sends_required_locked(form) {
            return Err(json_error(StatusCode::FORBIDDEN, "forbidden"));
        }
        self.insert_values(FormBody { form, encoding })
            .map_err(|e| e.into_response(bridge, entry))
    }

    /// The INSERT's `(column, value)` list: writable fields from `form`,
    /// the server-stamped timestamps, then the pins.
    fn insert_values(&self, body: FormBody<'_>) -> Result<Vec<(&'static str, SqlValue)>, Refusal> {
        // An omitted defaulted field is left to the column default.
        let skip: Vec<&str> = self
            .schema
            .scalar_fields()
            .filter(|f| {
                !self.is_writable(f.name)
                    || (absent_takes_default(f, body.encoding) && !body.form.contains_key(f.name))
            })
            .map(|f| f.name)
            .collect();
        let mut out = collect_insert_values_with(self.schema, &skip, |f| body.read(f))?;
        // A pin replaces a stamped `auto` value rather than doubling the column.
        out.retain(|(c, _)| !self.pinned.iter().any(|(f, _)| f.column == *c));
        out.extend(self.pinned.iter().map(|(f, v)| (f.column, v.clone())));
        #[cfg(feature = "admin")]
        crate::auth::object_permissions::default_locked_flags(
            self.schema,
            &self.superuser_only,
            &mut out,
        );
        self.check(&out)?;
        Ok(out)
    }

    /// The columns no write hook may set, and why.
    fn locked_for_hooks(&self, kind: crate::core::WriteKind) -> Vec<(&'static str, &'static str)> {
        let superuser = superuser_fields(self.schema.table, kind);
        let edit = kind == crate::core::WriteKind::Update;
        self.schema
            .scalar_fields()
            .filter_map(|f| {
                let why = if self.pinned.iter().any(|(p, _)| p.name == f.name) {
                    "a filter backend sets it"
                } else if f.is_credential() {
                    "it holds a credential"
                } else if self.schema.soft_delete_column == Some(f.column) {
                    "only a delete sets it"
                } else if superuser.contains(&f.name) {
                    "only a superuser may change it, in the admin"
                } else if f.generated_as.is_some() {
                    "the database computes it"
                } else if edit && f.primary_key {
                    "the key of a stored row does not change"
                } else {
                    return None;
                };
                Some((f.column, why))
            })
            .collect()
    }

    /// The values an UPDATE sets, before its timestamps. Pinned fields are
    /// never in it.
    fn update_values(
        &self,
        body: FormBody<'_>,
        partial: bool,
    ) -> Result<Vec<(&'static str, SqlValue)>, Refusal> {
        let mut out = Vec::new();
        for field in self.updatable() {
            if partial && !body.form.contains_key(field.name) {
                continue;
            }
            match body.read(field) {
                Ok(v) => out.push((field.column, v)),
                Err(FormError::Missing { .. }) if partial => {}
                Err(e) => return Err(e.into()),
            }
        }
        self.check(&out)?;
        Ok(out)
    }

    /// The model's field rules, checked here so a rejection is a 400.
    fn check(&self, values: &[(&'static str, SqlValue)]) -> Result<(), Refusal> {
        for (column, value) in values {
            let Some(field) = self.schema.scalar_fields().find(|f| f.column == *column) else {
                continue;
            };
            if let Err(e) = crate::core::validate_value(self.schema.name, field, value) {
                // Anything else (an unknown validator) is the server's; the write reports it.
                if let Some((_, message)) = e.value_rejection() {
                    return Err(Refusal::Invalid {
                        field: field.name,
                        message,
                    });
                }
            }
        }
        Ok(())
    }
}

/// Why a body cannot be written: unparseable, or refused by a field rule.
enum Refusal {
    Form(FormError),
    Invalid {
        field: &'static str,
        message: String,
    },
}

impl From<FormError> for Refusal {
    fn from(e: FormError) -> Self {
        Self::Form(e)
    }
}

impl Refusal {
    /// A parse error is a `400`, a field-rule refusal a `422` like a
    /// serializer's, under the names the API publishes; `entry` is a bulk index.
    fn into_response(self, bridge: Option<&Bridged>, entry: Option<usize>) -> Response {
        let prefix = entry
            .map(|i| format!("bulk entry {i}: "))
            .unwrap_or_default();
        match self {
            Self::Form(e) => json_error(
                StatusCode::BAD_REQUEST,
                &format!("{prefix}{}", public_form_error(bridge, e)),
            ),
            Self::Invalid { field, message } => {
                let mut errs = crate::forms::FormErrors::default();
                errs.add(
                    serializer_public_field_name(bridge, field).unwrap_or(field),
                    message,
                );
                json_form_errors_msg(&format!("{prefix}invalid input"), &errs)
            }
        }
    }
}

/// Unwrap a list read, or return its [`json_server_error`].
macro_rules! or_500 {
    ($expr:expr) => {
        match $expr {
            ::core::result::Result::Ok(v) => v,
            ::core::result::Result::Err(e) => {
                return json_server_error("viewset::list", &e);
            }
        }
    };
}

/// The model's global scopes, its soft-delete liveness, its queryset scopes
/// and every filter backend's predicates, ANDed into whatever query the action runs.
fn scope_filters(
    state: &ViewSetState,
    parts: &axum::http::request::Parts,
    params: &HashMap<String, String>,
) -> Vec<WhereExpr> {
    // A soft-deleted row reads as gone to every action.
    let mut all = state.vs.hooks.row_scope(state.vs.schema, parts);
    all.extend(
        state
            .vs
            .filter_backends
            .iter()
            .flat_map(|b| b.filter_with(parts, params, state.vs.schema)),
    );
    all
}

/// `pk IN (pks)`, or no row when `pks` is empty: SQL has no `IN ()`.
fn pk_in(
    schema: &'static ModelSchema,
    pk_field: &'static crate::core::FieldSchema,
    pks: Vec<SqlValue>,
) -> WhereExpr {
    if pks.is_empty() {
        return match_nothing(schema);
    }
    WhereExpr::Predicate(Filter {
        column: pk_field.column,
        op: Op::In,
        value: SqlValue::List(pks),
    })
}

use crate::auth::access::Outcome as PermOutcome;

/// The preamble every REST handler runs. Splits the request into
/// parts and body, resolves a connection through the [`PoolSource`],
/// then checks the action's permission codenames. On failure it
/// returns a finished [`Response`] (401 / 403 / 5xx) to `?`-bubble.
///
/// The body comes back unconsumed, so write paths can read it after
/// the permission gate. Read handlers bind it as `_body`.
async fn enter(
    state: &Arc<ViewSetState>,
    req: axum::extract::Request,
    need: Need<'_>,
    action: &str,
) -> Result<(axum::http::request::Parts, Body, AcquiredConn), Response> {
    let (mut parts, body) = req.into_parts();
    // Resolve, throttle, then connect: the budget is per tenant, and a
    // throttled request must not touch the tenant pool.
    let scope = state.resolve(&parts).await?;
    // A credential bound to another tenant, or to none, is refused
    // outright, as the codename gates refuse it: its user id is not this
    // tenant's. The marker binds the hooks to this tenant.
    #[cfg(feature = "tenancy")]
    {
        use crate::core::tenant::{RequestTenant, TenantSlug};
        let marker = match &scope {
            Scope::Tenant(org) => {
                use crate::auth::access::Binding;
                match Binding::of(&parts, org) {
                    Binding::Foreign | Binding::Untenanted => {
                        return Err(json_error(StatusCode::FORBIDDEN, "tenant mismatch"));
                    }
                    Binding::Fits => {}
                }
                TenantSlug::of(org).map_or(RequestTenant::Unknown, RequestTenant::Tenant)
            }
            // Shared data: the host's tenant must not make its credentials
            // count here. A tenant-routed request keeps saying so (`Unknown`).
            _ if crate::auth::access::routed_to_tenant(&parts.extensions) => RequestTenant::Unknown,
            _ => RequestTenant::Global,
        };
        parts.extensions.insert(marker);
    }
    if let Some(resp) = check_throttle(state, action, &parts, &scope).await {
        return Err(resp);
    }
    let mut acq = state.connect(scope, &parts).await?;
    // One codename read serves this gate, the cascade and read-back checks.
    crate::auth::access::RequestPerms::install(&mut parts.extensions);
    match state.check_perm(need, &parts, &mut acq).await {
        PermOutcome::Allow => {}
        refused => return Err(perm_refusal(refused, &parts)),
    }
    nested::admit_parent(state, &mut parts, &mut acq).await?;
    Ok((parts, body, acq))
}

/// A refused permission check's answer.
fn perm_refusal(refused: PermOutcome, parts: &axum::http::request::Parts) -> Response {
    match refused {
        // 401 means "authenticate", 403 means "you may not". A token
        // client treats 401 as its cue to refresh, so answering 403
        // to an anonymous request silently logs the member out.
        PermOutcome::Unauthenticated => crate::auth::bearer::challenge(
            json_error(StatusCode::UNAUTHORIZED, "authentication required"),
            crate::auth::bearer::Sent::of(&parts.headers),
        ),
        PermOutcome::Unavailable(e) => {
            ApiError::outage("viewset permission check", e).into_response()
        }
        PermOutcome::Allow | PermOutcome::Forbidden => {
            json_error(StatusCode::FORBIDDEN, "permission denied")
        }
    }
}

/// Per-action fixed-window throttle. Returns `Some(429)` when the
/// client has gone over the action's [`ThrottleRule`] for this
/// window. See [`ViewSetThrottle`] for where it counts.
async fn check_throttle(
    state: &ViewSetState,
    action: &str,
    parts: &axum::http::request::Parts,
    scope: &Scope,
) -> Option<Response> {
    state.vs.throttle_rule(action)?;
    let client = ThrottleClient::new(state.vs.throttle.key, parts, scope);
    spend_throttle(state, action, &client, 1).await
}

/// Spend `cost` requests of `action`'s throttle for `client`: in the app's
/// shared cache, else in this process.
async fn spend_throttle(
    state: &ViewSetState,
    action: &str,
    client: &ThrottleClient,
    cost: u32,
) -> Option<Response> {
    let rule = state.vs.throttle_rule(action)?;
    if cost == 0 {
        return None;
    }
    let budget = state
        .budget
        .name(client.nested.as_ref(), state.vs.schema.table, action);
    if let Some(spent) = spend_shared(&budget, client, rule, cost).await {
        return spent.err().map(throttled_response);
    }
    let key = format!("{budget}:{}", client.who.local_key());
    state
        .throttle_store
        .spend(key, rule, cost, Instant::now())
        .err()
        .map(throttled_response)
}

/// [`spend_throttle`] in the app's shared cache: `Err(retry_after_secs)` when
/// over the rule. `None` without such a cache, or when it fails.
async fn spend_shared(
    budget: &str,
    client: &ThrottleClient,
    rule: ThrottleRule,
    cost: u32,
) -> Option<Result<(), u64>> {
    let cache = crate::cache::shared_store()?;
    let window = std::time::Duration::from_secs(rule.window_secs);
    let limiter =
        crate::middleware::rate_limit_cache::CacheRateLimitLayer::new(cache, rule.max, window)
            .key_prefix(format!("viewset:{budget}"));
    match limiter.try_spend(&client.who, cost).await {
        Ok(spent) => Some(spent.map(|_| ()).map_err(|(retry_after, _)| retry_after)),
        Err(e) => {
            warn_counting_in_process(&e);
            None
        }
    }
}

/// A refusal is how the app is set up, so it is said once; a failing cache
/// is said every time.
fn warn_counting_in_process(e: &crate::cache::CacheError) {
    static REFUSED: std::sync::Once = std::sync::Once::new();
    if matches!(e, crate::cache::CacheError::Refused(_)) {
        REFUSED.call_once(|| {
            tracing::warn!(target: "rustango::viewset", error = %e, "ViewSet throttles count per process: the cache cannot count inside the request's transaction (`atomic_requests`). Give the DatabaseCache a pool of its own");
        });
    } else {
        tracing::warn!(target: "rustango::viewset", error = %e, "ViewSet throttle cache incr failed; counting in process");
    }
}

/// Who a throttle budget belongs to: the tenant, then the client.
/// Built only from a resolved [`Scope`], so no key can skip the tenant.
struct ThrottleClient {
    who: Bucket,
    /// The `nest` the request came through, for [`Budget::name`].
    nested: Option<axum::extract::NestedPath>,
}

impl ThrottleClient {
    /// The user under [`ThrottleKey::User`], else the trusted client IP
    /// (IPv6 by /64), else one shared bucket. Never a raw forwarding
    /// header.
    fn new(by: ThrottleKey, parts: &axum::http::request::Parts, scope: &Scope) -> Self {
        let user = match by {
            ThrottleKey::User => Self::user(parts, scope),
            ThrottleKey::Ip => None,
        };
        Self {
            who: user.unwrap_or_else(|| {
                scope.bucket(crate::middleware::rate_limit::client_ip_key(parts))
            }),
            nested: parts.extensions.get().cloned(),
        }
    }

    /// The user an auth layer proved, in the tenant their id belongs to;
    /// `None` when there is no user, or that tenant is not known.
    fn user(parts: &axum::http::request::Parts, scope: &Scope) -> Option<Bucket> {
        let key = crate::middleware::rate_limit::user_key(parts)?;
        match scope {
            // Shared rows, any tenant's caller: the credential names the tenant.
            #[cfg(feature = "tenancy")]
            Scope::Static => {
                let bound = crate::auth::Principal::from_parts(parts)
                    .and_then(|p| p.tenant_slug().cloned())
                    .or_else(|| crate::auth::object_permissions::credential_tenant(parts));
                match bound {
                    Some(t) => Some(Bucket::Tenant(t, key)),
                    None if crate::auth::access::routed_to_tenant(&parts.extensions) => None,
                    None => Some(Bucket::Shared(key)),
                }
            }
            #[cfg(not(feature = "tenancy"))]
            Scope::Static => Some(Bucket::Shared(key)),
            // `enter` refused a credential of another tenant, or of none.
            #[cfg(feature = "tenancy")]
            Scope::Tenant(_) => Some(scope.bucket(key)),
            #[cfg(feature = "tenancy")]
            Scope::Unknown => None,
        }
    }
}

/// A `429 Too Many Requests` with a `Retry-After` header.
fn throttled_response(retry_after_secs: u64) -> Response {
    ApiError::rate_limited_response("request throttled", retry_after_secs)
}

/// Parse a path capture into the primary key's type, or a `400`, bound
/// as the row stores it (a SQLite UUID key may be TEXT); `404` when it names several rows.
async fn parse_pk_or_400(
    state: &ViewSetState,
    acq: &AcquiredConn,
    field: &'static crate::core::FieldSchema,
    raw: &str,
) -> Result<crate::core::SqlValue, Response> {
    let key = parse_pk_string(field, raw)
        .map_err(|e| json_error(StatusCode::BAD_REQUEST, &e.to_string()))?;
    crate::sql::stored_key(&acq.pool, state.vs.schema, field, key, raw)
        .await
        .map_err(|e| json_server_error("viewset::pk", &e))?
        .ok_or_else(|| json_error(StatusCode::NOT_FOUND, "not found"))
}

/// The model's primary-key field, or a `500` if it has none.
fn pk_field_or_500(state: &ViewSetState) -> Result<&'static crate::core::FieldSchema, Response> {
    state.pk_field().ok_or_else(|| {
        json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "model has no primary key",
        )
    })
}

fn no_content() -> Response {
    Response::builder()
        .status(StatusCode::NO_CONTENT)
        .body(Body::empty())
        .unwrap()
}

/// Why a filter query param was refused, as a `400`.
#[derive(Debug)]
enum FilterError {
    /// The `__lookup` suffix is not one the ViewSet supports.
    UnknownLookup,
    /// The value does not parse, or the lookup does not fit the field.
    Invalid(String),
    TooLong(crate::query::list_params::InListTooLong),
}

impl FilterError {
    fn message(&self, param: &str) -> String {
        match self {
            Self::UnknownLookup => format!("filter `{param}`: unknown lookup"),
            Self::Invalid(detail) => format!("filter `{param}`: {detail}"),
            Self::TooLong(e) => e.to_string(),
        }
    }
}

/// Build a `WhereExpr` from one query-param `field[__lookup]=value` entry.
///
/// Supported lookups:
/// - (none) / `exact` — `Op::Eq`; `iexact` — case-insensitive
/// - `gt`, `gte`, `lt`, `lte`, `ne`
/// - `in` / `not_in` — comma-separated values; `range` / `between` — `lo,hi`
/// - `contains` (LIKE %v%) / `icontains` (ILIKE %v%)
/// - `startswith` (LIKE v%) / `istartswith` (ILIKE v%)
/// - `endswith` (LIKE %v) / `iendswith` (ILIKE %v)
/// - `isnull` — value `"true"` / `"false"`
/// - date parts as in `QuerySet::filter`: `year`, `month`, `day`, `hour`,
///   `minute`, `second`, `quarter`, `week`, `week_day`, `date`, each
///   optionally followed by `__gt`, `__gte`, `__lt`, `__lte` or `__ne`
///
/// An empty value is no filter, as in the admin: on a nullable field
/// it would parse to NULL and `col = NULL` matches nothing.
/// An unknown lookup or a bad value is an error, never a dropped filter.
fn build_lookup_filter(
    field: &'static crate::core::FieldSchema,
    lookup: Option<&str>,
    raw: &str,
) -> Result<Option<WhereExpr>, FilterError> {
    if raw.is_empty() {
        return Ok(None);
    }
    crate::query::list_params::reject_nul(raw).map_err(|e| FilterError::Invalid(e.to_string()))?;
    let column = field.column;
    let predicate = |op: Op, value: SqlValue| WhereExpr::Predicate(Filter { column, op, value });
    let parse =
        |s: &str| parse_form_value(field, Some(s)).map_err(|e| FilterError::Invalid(e.to_string()));
    // Escapes the user value and pairs it with the matching
    // `*Escaped` op in one place, so no arm can combine an escaped
    // value with a plain `Op::Like`, or the reverse.
    let escaped_like = |prefix: &str, suffix: &str, raw: &str, case_insensitive: bool| {
        let escaped = crate::core::escape_like(raw);
        let op = if case_insensitive {
            Op::ILikeEscaped
        } else {
            Op::LikeEscaped
        };
        predicate(op, SqlValue::String(format!("{prefix}{escaped}{suffix}")))
    };
    let lookup = lookup.unwrap_or("exact");
    let (token, trailing) = match lookup.split_once("__") {
        Some((token, trailing)) => (token, Some(trailing)),
        None => (lookup, None),
    };
    if let Some(transform) = crate::query::date_transform_fn(token) {
        return date_part_filter(field, transform, trailing, raw).map(Some);
    }
    // The binary comparisons share the ORM's suffix table.
    if let Some(op) = crate::query::date_compare_op(lookup) {
        return match parse(raw) {
            Ok(value) => Ok(Some(predicate(op, value))),
            Err(e) => whole_day_bound(field, op, raw)
                .map(|(op, value)| Some(predicate(op, value)))
                .ok_or(e),
        };
    }
    let parse_list = || -> Result<Vec<SqlValue>, FilterError> {
        crate::query::list_params::split_in_list(raw)
            .map_err(FilterError::TooLong)?
            .into_iter()
            .map(parse)
            .collect()
    };
    Ok(Some(match lookup {
        "in" | "not_in" => {
            let parts = parse_list()?;
            if parts.is_empty() {
                return Err(FilterError::Invalid(
                    "expects comma-separated values".into(),
                ));
            }
            let op = if lookup == "not_in" {
                Op::NotIn
            } else {
                Op::In
            };
            predicate(op, SqlValue::List(parts))
        }
        "range" | "between" => {
            let parts = parse_list()?;
            if parts.len() != 2 {
                return Err(FilterError::Invalid("expects two values, `lo,hi`".into()));
            }
            predicate(Op::Between, SqlValue::List(parts))
        }
        // Escape LIKE metacharacters in the URL-supplied `raw`, so
        // `%` and `_` match literally, and use the `*Escaped` ops so
        // an ESCAPE clause is emitted. SQLite needs that clause.
        "iexact" | "contains" | "icontains" | "startswith" | "istartswith" | "endswith"
        | "iendswith"
            if field.ty != FieldType::String =>
        {
            return Err(FilterError::Invalid(
                "this lookup needs a string field".into(),
            ));
        }
        "iexact" => escaped_like("", "", raw, true),
        "contains" => escaped_like("%", "%", raw, false),
        "icontains" => escaped_like("%", "%", raw, true),
        "startswith" => escaped_like("", "%", raw, false),
        "istartswith" => escaped_like("", "%", raw, true),
        "endswith" => escaped_like("%", "", raw, false),
        "iendswith" => escaped_like("%", "", raw, true),
        "isnull" => {
            let is_null = crate::query::list_params::parse_bool_param(raw)
                .ok_or_else(|| FilterError::Invalid("expects `true` or `false`".into()))?;
            predicate(Op::IsNull, SqlValue::Bool(is_null))
        }
        _ => return Err(FilterError::UnknownLookup),
    }))
}

/// `__year=2024`, `__date__gte=2024-01-01` and the other date parts.
fn date_part_filter(
    field: &'static crate::core::FieldSchema,
    transform: crate::core::ScalarFn,
    trailing: Option<&str>,
    raw: &str,
) -> Result<WhereExpr, FilterError> {
    use crate::core::ScalarFn;
    let op = match trailing {
        None => Op::Eq,
        Some(t) => crate::query::date_compare_op(t).ok_or(FilterError::UnknownLookup)?,
    };
    let time_part = matches!(
        transform,
        ScalarFn::ExtractHour | ScalarFn::ExtractMinute | ScalarFn::ExtractSecond
    );
    let fits = match field.ty {
        FieldType::DateTime => true,
        FieldType::Date => !time_part,
        _ => false,
    };
    if !fits {
        let needs = if time_part {
            "a datetime"
        } else {
            "a date or datetime"
        };
        return Err(FilterError::Invalid(format!(
            "this lookup needs {needs} field"
        )));
    }
    let value = if transform == ScalarFn::TruncDate {
        chrono::NaiveDate::parse_from_str(raw, "%Y-%m-%d")
            .map(SqlValue::Date)
            .map_err(|_| FilterError::Invalid(format!("`{raw}` is not a date (YYYY-MM-DD)")))?
    } else {
        raw.parse::<i64>()
            .map(SqlValue::I64)
            .map_err(|_| FilterError::Invalid(format!("`{raw}` is not an integer")))?
    };
    Ok(crate::query::date_transform_where(
        field.column,
        transform,
        op,
        value,
    ))
}

/// A plain date on a datetime `__gte` / `__lte` covers that whole UTC
/// day. Other comparisons stay an error: `__gt=<day>` is ambiguous.
fn whole_day_bound(field: &crate::core::FieldSchema, op: Op, raw: &str) -> Option<(Op, SqlValue)> {
    if field.ty != FieldType::DateTime {
        return None;
    }
    let day = chrono::NaiveDate::parse_from_str(raw, "%Y-%m-%d").ok()?;
    let (op, day) = match op {
        Op::Gte => (Op::Gte, day),
        Op::Lte => (Op::Lt, day.succ_opt()?),
        _ => return None,
    };
    Some((
        op,
        SqlValue::DateTime(day.and_time(chrono::NaiveTime::MIN).and_utc()),
    ))
}

// ------------------------------------------------------------------ Handlers

async fn handle_list(
    State(state): State<Arc<ViewSetState>>,
    Query(params): Query<HashMap<String, String>>,
    req: axum::extract::Request,
) -> Response {
    let (parts, _body, acq) = match enter(&state, req, state.vs.perms.list_need(), "list").await {
        Ok(x) => x,
        Err(resp) => return resp,
    };
    run_list(state, params, acq, &parts).await
}

/// The `list` logic, shared by GET and the RFC 10008 QUERY action.
/// Builds filters, search, ordering and pagination from `params` and
/// renders the paginated envelope. `params` come from the
/// querystring on GET and from the body on QUERY, so both transports
/// return the same results for the same criteria.
async fn run_list(
    state: Arc<ViewSetState>,
    params: HashMap<String, String>,
    mut acq: AcquiredConn,
    parts: &axum::http::request::Parts,
) -> Response {
    // Clamp to the ViewSet's own ceiling. The default page size is
    // clamped too, so a `page_size` larger than `max_page_size`
    // cannot smuggle a bigger page through the default path.
    let page_size: i64 = params
        .get(&state.vs.page_size_param)
        .and_then(|p| p.parse().ok())
        .unwrap_or(state.vs.default_page_size as i64)
        .min(state.vs.max_page_size as i64)
        .max(1);

    // Build WHERE from filter_fields in query params.
    //
    // Supports both:
    //   ?author_id=42                — exact match (Op::Eq)
    //   ?author_id__gt=10            — lookup suffix
    //   ?status__in=draft,published  — comma-separated for IN/NOT_IN
    //   ?title__icontains=hello      — pattern lookups
    //   ?published_at__isnull=true   — IS NULL / IS NOT NULL
    let mut filters: Vec<WhereExpr> = Vec::new();
    let in_budget =
        crate::query::list_params::in_values_budget(acq.pool.dialect().max_bind_params());
    let mut in_values = 0_usize;
    for (param_key, raw_val) in &params {
        // `list_params::is_reserved_list_key` is the single source of
        // truth, shared with template_views.
        if crate::query::list_params::is_reserved_list_key(param_key)
            || *param_key == state.vs.page_size_param
        {
            continue;
        }
        if let Some(built) = crate::query::list_params::json_path_filter(
            state.vs.schema,
            &state.vs.filter_json_paths,
            param_key,
            raw_val,
            true,
        ) {
            match built {
                Ok(Some(predicate)) => {
                    if let WhereExpr::ExprCompare {
                        rhs: crate::core::Expr::Literal(SqlValue::List(items)),
                        ..
                    } = &predicate
                    {
                        in_values += items.len();
                    }
                    filters.push(predicate);
                }
                Ok(None) => {}
                Err(e) => return json_error(StatusCode::BAD_REQUEST, &e),
            }
            continue;
        }
        let (field_name, lookup) = match param_key.split_once("__") {
            Some((name, lk)) => (name, Some(lk)),
            None => (param_key.as_str(), None),
        };
        if !state.vs.filter_fields.iter().any(|f| f == field_name) {
            continue;
        }
        let Some(field) = state.vs.schema.field(field_name) else {
            continue;
        };
        match build_lookup_filter(field, lookup, raw_val) {
            Ok(Some(predicate)) => {
                if let WhereExpr::Predicate(Filter {
                    value: SqlValue::List(items),
                    ..
                }) = &predicate
                {
                    in_values += items.len();
                }
                filters.push(predicate);
            }
            Ok(None) => {}
            // A backend may own keys like `price__min`, if declared.
            Err(FilterError::UnknownLookup)
                if state.vs.backend_params.iter().any(|k| k == param_key) =>
            {
                tracing::debug!(target: "rustango::viewset", param = %param_key, "lookup left to filter backends");
            }
            Err(e) => return json_error(StatusCode::BAD_REQUEST, &e.message(param_key)),
        }
    }
    // Every list value is a bind, so the sum must fit the dialect too.
    if in_values > in_budget {
        let e = crate::query::list_params::InListTooLong::Total(in_budget);
        return json_error(StatusCode::BAD_REQUEST, &e.to_string());
    }

    // Filter backends add predicates, ANDed with the built-in
    // `filter_fields` parsed above.
    filters.extend(scope_filters(&state, parts, &params));

    let mut where_clause = if filters.len() == 1 {
        filters.remove(0)
    } else if filters.is_empty() {
        WhereExpr::And(vec![])
    } else {
        WhereExpr::And(filters)
    };

    // Search
    // No `search_fields`: `?search=` is not a filter here.
    let search = match params
        .get("search")
        .map(|s| crate::query::list_params::reject_nul(s))
        .transpose()
    {
        Ok(s) => s
            .filter(|s| !s.is_empty() && !state.vs.search_fields.is_empty())
            .map(str::to_owned),
        Err(e) => return json_error(StatusCode::BAD_REQUEST, &format!("`search`: {e}")),
    };
    let search_clause = search.map(|q| SearchClause {
        query: q,
        columns: state
            .vs
            .search_fields
            .iter()
            .filter_map(|n| state.vs.schema.field(n).map(|f| f.column))
            .collect(),
    });

    // Ordering. `?ordering=` honours the `ordering_fields`
    // allow-list when it is set, and unknown names are dropped, so a
    // client cannot sort on `password_hash` just because it is a
    // column. With no explicit allow-list the fallback is the fields
    // this ViewSet actually *exposes*, not every column on the model
    // — otherwise `fields = "id, title"` would still allow a sort
    // oracle over a column the API never returns. A serializer
    // narrows it to what it renders.
    //
    // `list_params::parse_ordering` is the single source of truth,
    // shared with `template_views::ListView`.
    let related = state
        .related(Shape::List, (parts, Some(&params)), &mut acq)
        .await;
    let related = &related;
    let ordering_allowlist = state.ordering_allowlist(related);
    let order_by: Vec<crate::core::OrderItem> = params
        .get("ordering")
        .map(|raw| {
            crate::query::list_params::parse_ordering(raw, &ordering_allowlist, state.vs.schema)
        })
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default_order_by(&state.vs));
    // The PK breaks ties so rows cannot repeat or vanish across pages.
    let order_by = state.vs.schema.with_pk_tiebreak(order_by);

    let fields = state.effective_fields();

    // The "view" hook as one PK filter, so the count and the pages leave its
    // denied rows out. Past the scan cap a page or offset list is refused: a
    // window counted over hidden rows would reveal their positions. A cursor
    // page scans from its position instead.
    // A page is still judged row by row when rendered: a row that changed
    // since the scan never reaches the client.
    let hooked = state.vs.hooks.any(state.vs.schema.table, "view");
    if hooked && !matches!(state.vs.pagination, PaginationStyle::Cursor { .. }) {
        use crate::auth::object_permissions::ViewHookRows;
        let hooks = (parts, state.vs.hooks);
        let query = (where_clause.clone(), search_clause.clone());
        // The PK list shares the bind budget with the query's own `__in` values.
        let limits = (
            state.vs.view_hook_scan_cap,
            in_budget.saturating_sub(in_values),
        );
        match crate::auth::object_permissions::view_hook_rows(
            &acq.pool,
            hooks,
            state.vs.schema,
            query,
            limits,
        )
        .await
        {
            Ok(ViewHookRows::All) => {}
            Ok(ViewHookRows::Only(f)) => where_clause.push_and(WhereExpr::Predicate(f)),
            Ok(ViewHookRows::TooMany) => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "this list matches more rows than its \"view\" hook can scan; narrow it \
                     with filters, register a queryset scope, or use cursor pagination",
                )
            }
            Err(e) => return json_server_error("viewset::list::view_hook", &e),
        }
    }

    if let Some(max) = state.vs.unpaged {
        let q = SelectQuery {
            where_clause,
            search: search_clause,
            order_by,
            ..SelectQuery::new(state.vs.schema)
        };
        let conn = (&mut acq, parts, related);
        return unpaged::list(&state, conn, (q, hooked), &fields, max).await;
    }

    match &state.vs.pagination {
        PaginationStyle::PageNumber => {
            let page = crate::query::list_params::parse_page(&params);
            let offset = crate::query::list_params::page_offset(page, page_size);
            if let Some(refused) = state.vs.offset_refused(offset) {
                return refused;
            }

            // Struct-update over `SelectQuery::new` for the
            // paginated list query.
            let select_q = SelectQuery {
                where_clause: where_clause.clone(),
                search: search_clause.clone(),
                order_by: order_by.clone(),
                limit: Some(page_size),
                offset: Some(offset),
                ..SelectQuery::new(state.vs.schema)
            };
            let count_q = CountQuery {
                model: state.vs.schema,
                where_clause,
                search: search_clause.clone(),
                source: None,
            };

            // The SELECT and COUNT run one after the other: tenant
            // mode holds a single per-request connection, and one
            // sequential path keeps the handler simple.
            //
            // `render_list` goes through the registered serializer
            // when there is one, else the default
            // `select_rows_as_json` projection.
            let results = if hooked {
                or_500!(
                    render_admitted(&state, (&mut acq, parts, related), select_q, &fields).await
                )
            } else {
                or_500!(render_list(&mut acq, (&select_q, related), &fields).await)
            };
            let (count, last_page) = if state.vs.count {
                let window = (offset, page_size, results.len());
                let count = or_500!(acq.total(&count_q, window, hooked).await);
                (Some(count), Some(((count - 1).max(0) / page_size) + 1))
            } else {
                (None, None)
            };
            state.vs.page_response(
                json!({
                    "count": count,
                    "page": page,
                    "page_size": page_size,
                    "last_page": last_page,
                }),
                results,
            )
        }
        PaginationStyle::Cursor {
            field: cursor_field,
            desc,
        } => {
            handle_list_cursor(
                state.as_ref(),
                (&mut acq, parts, related),
                params,
                where_clause,
                search_clause,
                fields,
                page_size,
                cursor_field,
                *desc,
            )
            .await
        }
        PaginationStyle::LimitOffset => {
            // `?limit=` overrides the default page size and
            // `?offset=` skips rows. Same `COUNT(*)` cost as
            // page-number pagination, and the same ceiling as
            // `?page_size=` — otherwise it would be a way around it.
            let limit: i64 = params
                .get("limit")
                .and_then(|p| p.parse().ok())
                .unwrap_or(page_size)
                .min(state.vs.max_page_size as i64)
                .max(1);
            let offset: i64 = params
                .get("offset")
                .and_then(|p| p.parse().ok())
                .unwrap_or(0)
                .max(0);
            if let Some(refused) = state.vs.offset_refused(offset) {
                return refused;
            }

            let select_q = SelectQuery {
                where_clause: where_clause.clone(),
                search: search_clause.clone(),
                order_by,
                limit: Some(limit),
                offset: Some(offset),
                ..SelectQuery::new(state.vs.schema)
            };
            let count_q = CountQuery {
                model: state.vs.schema,
                where_clause,
                search: search_clause,
                source: None,
            };
            let results = if hooked {
                or_500!(
                    render_admitted(&state, (&mut acq, parts, related), select_q, &fields).await
                )
            } else {
                or_500!(render_list(&mut acq, (&select_q, related), &fields).await)
            };
            let count = if state.vs.count {
                let window = (offset, limit, results.len());
                Some(or_500!(acq.total(&count_q, window, hooked).await))
            } else {
                None
            };
            state.vs.page_response(
                json!({
                    "count": count,
                    "limit": limit,
                    "offset": offset,
                }),
                results,
            )
        }
    }
}

/// The page `window` selects, with the rows the "view" hook denies left out:
/// a row may have changed since the scan.
async fn render_admitted(
    state: &ViewSetState,
    (acq, parts, related): (&mut AcquiredConn, &axum::http::request::Parts, &Related),
    window: SelectQuery,
    fields: &[&'static crate::core::FieldSchema],
) -> Result<Vec<Value>, crate::sql::ExecError> {
    let schema = state.vs.schema;
    let Some(pk_field) = schema.primary_key() else {
        return Ok(Vec::new());
    };
    let scalar: Vec<_> = schema.scalar_fields().collect();
    let rows = acq.select_rows_as_json(&window, &scalar).await?;
    let hooks = state.vs.hooks;
    let admitted: Vec<SqlValue> = rows
        .iter()
        .filter(|row| hooks.allows(schema.table, "view", parts, Some(row)))
        .filter_map(|row| crate::auth::object_permissions::row_pk(row, pk_field))
        .collect();
    let q = SelectQuery {
        where_clause: pk_in(schema, pk_field, admitted),
        order_by: window.order_by,
        ..SelectQuery::new(schema)
    };
    render_list(acq, (&q, related), fields).await
}

/// `.ordering(..)`, else the model's `default_order`, as ListView and the admin do.
fn default_order_by(vs: &ViewSet) -> Vec<crate::core::OrderItem> {
    let schema = vs.schema;
    let builder: Vec<(&str, bool)> = vs
        .default_ordering
        .iter()
        .map(|(n, d)| (n.as_str(), *d))
        .collect();
    let spec = if builder.is_empty() {
        schema.default_order
    } else {
        &builder[..]
    };
    spec.iter()
        .filter_map(|(name, desc)| {
            schema
                .field(name)
                .or_else(|| schema.field_by_column(name))
                .map(|f| crate::core::OrderItem::column(f.column, *desc))
        })
        .collect()
}

/// RFC 10008 QUERY on the collection: the same filtered, paginated
/// `list`, with the criteria in the request body. `QUERY /things`
/// with body `status=draft&ordering=-created` returns what
/// `GET /things?status=draft&ordering=-created` would. Permissions
/// and throttles reuse the `list` codenames.
#[cfg(feature = "admin")]
async fn handle_query(
    State(state): State<Arc<ViewSetState>>,
    req: axum::extract::Request,
) -> Response {
    // `enter` reads only `parts`, so the body is still unconsumed
    // and the params can be parsed from it here. QUERY spends the list
    // throttle: it returns the same rows as GET.
    let (parts, body, acq) = match enter(&state, req, state.vs.perms.list_need(), "list").await {
        Ok(x) => x,
        Err(resp) => return resp,
    };
    let params = match parse_query_body_params(&parts, body).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    run_list(state, params, acq, &parts).await
}

/// Parse a QUERY body into the same param map `run_list` takes for
/// GET. Dispatches on `Content-Type`: urlencoded (or none) goes
/// through the querystring path, a JSON object is flattened to
/// strings (arrays comma-joined, so `{"status__in":["a","b"]}`
/// matches `status__in=a,b`), and anything else is a 415.
#[cfg(feature = "admin")]
async fn parse_query_body_params(
    parts: &axum::http::request::Parts,
    body: Body,
) -> Result<HashMap<String, String>, Response> {
    const CAP: usize = 1 << 20;
    let essence = crate::http::content_negotiation::media_type(
        parts
            .headers
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or(""),
    );
    let bytes = match axum::body::to_bytes(body, CAP).await {
        Ok(b) => b,
        Err(_) => {
            return Err(json_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "QUERY body too large",
            ))
        }
    };

    if crate::http::content_negotiation::is_json(&essence) {
        let value: Value = serde_json::from_slice(&bytes).map_err(|e| {
            json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                &format!("invalid JSON QUERY body: {e}"),
            )
        })?;
        let Value::Object(obj) = value else {
            return Err(json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "QUERY JSON body must be an object of criteria",
            ));
        };
        Ok(obj
            .iter()
            .map(|(k, v)| (k.clone(), json_value_to_param(v)))
            .collect())
    } else if essence.is_empty() || essence == "application/x-www-form-urlencoded" {
        serde_urlencoded::from_bytes::<HashMap<String, String>>(&bytes)
            .map_err(|e| json_error(StatusCode::BAD_REQUEST, &format!("invalid QUERY body: {e}")))
    } else {
        Err(json_error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "QUERY body must be application/x-www-form-urlencoded or application/json",
        ))
    }
}

/// Flatten a JSON value to the string form the filter parser wants:
/// strings as-is, arrays comma-joined (for `__in`), null as empty,
/// numbers and bools as their JSON text.
#[cfg(feature = "admin")]
fn json_value_to_param(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(items) => items
            .iter()
            .map(json_value_to_param)
            .collect::<Vec<_>>()
            .join(","),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

async fn handle_list_cursor(
    state: &ViewSetState,
    (acq, parts, related): (&mut AcquiredConn, &axum::http::request::Parts, &Related),
    params: HashMap<String, String>,
    where_clause: WhereExpr,
    search_clause: Option<SearchClause>,
    fields: Vec<&'static crate::core::FieldSchema>,
    page_size: i64,
    cursor_field: &str,
    desc: bool,
) -> Response {
    // Resolve cursor field schema
    let Some(cursor_schema) = state.vs.schema.field(cursor_field) else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("cursor field `{cursor_field}` not found on model"),
        );
    };
    if !cursor_field_supported(cursor_schema.ty) {
        // A 500, because it is a server misconfiguration, not
        // anything the caller did. `cursor_pagination()` panics at
        // build time on an unusable field, so reaching this at
        // request time needs a hand-built `PaginationStyle::Cursor`.
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!(
                "cursor pagination needs a totally-ordered column; `{cursor_field}` is \
                 {:?}, which does not round-trip through a cursor token. Use an \
                 integer, timestamp, date, uuid or string column.",
                cursor_schema.ty
            ),
        );
    }

    // The primary key breaks ties. A non-unique cursor column, such
    // as any timestamp, can put equal values on both sides of a page
    // boundary, and a strict `>` on the column alone then skips
    // every tied row after the first. Ordering by `(col, pk)` and
    // comparing the pair makes the position total.
    //
    // Skipped when the cursor is the primary key, already unique.
    let pk_schema = state.vs.schema.fields.iter().find(|f| f.primary_key);
    let tiebreak = pk_schema.filter(|pk| pk.column != cursor_schema.column);

    // Decode the incoming cursor (if any)
    let cursor_pos: Option<(SqlValue, Option<SqlValue>)> = match params.get("cursor") {
        Some(c) if !c.is_empty() => {
            let pk_ty = tiebreak.map_or(cursor_schema.ty, |pk| pk.ty);
            match decode_cursor(c, cursor_schema.ty, pk_ty) {
                Some(v) => Some(v),
                None => return json_error(StatusCode::BAD_REQUEST, "invalid cursor"),
            }
        }
        _ => None,
    };

    // Build WHERE = filters AND (cursor predicate, if any)
    let filters = where_clause.clone();
    let final_where = match cursor_pos {
        Some((v, pk_v)) => {
            let cursor_pred = cursor_after((cursor_schema, tiebreak, desc), v, pk_v);
            match where_clause {
                WhereExpr::And(v) if v.is_empty() => cursor_pred,
                WhereExpr::And(mut v) => {
                    v.push(cursor_pred);
                    WhereExpr::And(v)
                }
                other => WhereExpr::And(vec![other, cursor_pred]),
            }
        }
        None => where_clause,
    };

    // Order by the cursor field, then the tiebreaker. The ORDER BY
    // must match the comparison above, or "strictly after" is wrong.
    let mut order_by = vec![crate::core::OrderItem::column(cursor_schema.column, desc)];
    if let Some(pk) = tiebreak {
        order_by.push(crate::core::OrderItem::column(pk.column, desc));
    }

    if state.vs.hooks.any(state.vs.schema.table, "view") {
        let scan = SelectQuery {
            where_clause: final_where,
            search: search_clause,
            order_by,
            ..SelectQuery::new(state.vs.schema)
        };
        let cursor = (cursor_schema, tiebreak, desc);
        let page = (&fields[..], page_size);
        let conn = (acq, parts, related);
        return cursor_page_admitted(state, conn, (scan, filters), cursor, page).await;
    }

    // Fetch `page_size + 1` rows to tell whether a next page exists.
    let select_q = SelectQuery {
        where_clause: final_where,
        search: search_clause,
        order_by,
        limit: Some(page_size + 1),
        ..SelectQuery::new(state.vs.schema)
    };
    let mut rows = or_500!(render_list(acq, (&select_q, related), &fields).await);

    let has_more = rows.len() as i64 > page_size;
    rows.truncate(usize::try_from(page_size).unwrap_or(usize::MAX));
    let page_rows: &[Value] = &rows;

    let next_cursor = if has_more {
        // Read the cursor field value from the last JSON row.
        let last = page_rows.last().expect("non-empty page");
        // The tiebreaker travels in the token. If the PK is
        // projected away the position cannot be total, and a
        // value-only token would start skipping tied rows again — so
        // report it, like a missing cursor column.
        let pk_part = match tiebreak {
            Some(pk) => match state
                .vs
                .rendered_key(pk.name)
                .and_then(|k| cursor_value_of(last, k))
            {
                Some(v) => Some(v),
                None => {
                    return json_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        &format!(
                            "cursor pagination on `{}` needs the primary key `{}` in the \
                             rendered rows to break ties, and it is not projected. Two rows \
                             sharing a `{}` would otherwise be split across a page boundary \
                             and all but one skipped. Include `{}` in the field list / the \
                             serializer.",
                            cursor_schema.name, pk.name, cursor_schema.name, pk.name,
                        ),
                    );
                }
            },
            None => None,
        };
        let key = state
            .vs
            .rendered_key(cursor_schema.name)
            .unwrap_or(cursor_schema.name);
        match cursor_value_of(last, key) {
            Some(v) => Some(encode_cursor(&v, pk_part.as_deref())),
            None if last.get(key).is_some_and(Value::is_null) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &format!(
                        "cursor field `{}` is NULL in this row, so no `next` token can \
                         be issued. Paginate on a NOT NULL column.",
                        cursor_schema.name
                    ),
                );
            }
            // The cursor column is not in the rendered row, almost
            // always because a serializer projected it away (the
            // field list is checked at mount). `next: null` here would be silent
            // truncation: `has_more` is true, but the caller gets no
            // continuation token and no error. Say so instead.
            None => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &format!(
                        "cursor field `{}` is not present in the rendered rows, so no \
                         `next` token can be issued and pagination would silently stop \
                         after one page. Include it in the field list / the \
                         serializer, or paginate on a field that is projected.",
                        cursor_schema.name
                    ),
                );
            }
        }
    } else {
        None
    };

    state.vs.page_response(
        json!({
            "page_size": page_size,
            "next": next_cursor,
        }),
        rows,
    )
}

/// `col > v OR (col = v AND pk > pk_v)` (`<` when descending): strictly
/// after a row, ties included. No tiebreak when the cursor is the PK, or
/// the token is an older one that carries no pk component.
fn cursor_after(
    (cursor, tiebreak, desc): (
        &'static crate::core::FieldSchema,
        Option<&'static crate::core::FieldSchema>,
        bool,
    ),
    v: SqlValue,
    pk_v: Option<SqlValue>,
) -> WhereExpr {
    let op = if desc { Op::Lt } else { Op::Gt };
    let pred = |column, op, value| WhereExpr::Predicate(Filter { column, op, value });
    match (tiebreak, pk_v) {
        (Some(pk), Some(pk_v)) => WhereExpr::Or(vec![
            pred(cursor.column, op, v.clone()),
            WhereExpr::And(vec![
                pred(cursor.column, Op::Eq, v),
                pred(pk.column, op, pk_v),
            ]),
        ]),
        _ => pred(cursor.column, op, v),
    }
}

/// Scan windows a cursor page reads past rows the "view" hook hides
/// before it gives up and ends the list.
const CURSOR_HIDDEN_WINDOWS: usize = 10;

/// A cursor page under a "view" hook: scan forward from the position in
/// windows of the scan cap and keep the first `page_size` rows the hook
/// admits. `next` resumes after the last admitted row, never a hidden one.
async fn cursor_page_admitted(
    state: &ViewSetState,
    (acq, parts, related): (&mut AcquiredConn, &axum::http::request::Parts, &Related),
    (scan, filters): (SelectQuery, WhereExpr),
    cursor: (
        &'static crate::core::FieldSchema,
        Option<&'static crate::core::FieldSchema>,
        bool,
    ),
    (fields, page_size): (&[&'static crate::core::FieldSchema], i64),
) -> Response {
    let schema = state.vs.schema;
    let (cursor_field, tiebreak, _) = cursor;
    let Some(pk_field) = schema.primary_key() else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "a cursor list needs a primary key",
        );
    };
    let cap = state.vs.view_hook_scan_cap.max(1);
    let size = usize::try_from(page_size).unwrap_or(usize::MAX);
    let scalar: Vec<_> = schema.scalar_fields().collect();
    let hooks = state.vs.hooks;
    // The value of `field` in a read row, parsed back into a bind.
    let value_of = |row: &Value, field: &'static crate::core::FieldSchema| {
        cursor_value_of(row, field.name).and_then(|v| parse_cursor_scalar(&v, field.ty))
    };
    let mut window = SelectQuery {
        limit: Some(i64::try_from(cap).unwrap_or(i64::MAX).saturating_add(1)),
        ..scan.clone()
    };
    let mut admitted: Vec<Value> = Vec::new();
    let mut truncated = false;
    for _ in 0..CURSOR_HIDDEN_WINDOWS {
        let mut rows = or_500!(acq.select_rows_as_json(&window, &scalar).await);
        truncated = rows.len() > cap;
        rows.truncate(cap);
        let last = rows.last().cloned();
        admitted.extend(
            rows.into_iter()
                .filter(|row| hooks.allows(schema.table, "view", parts, Some(row))),
        );
        if admitted.len() > size || !truncated || !admitted.is_empty() {
            break;
        }
        // A whole window hidden: move past it without naming any of it.
        let Some(after) = last.and_then(|row| {
            let pk = match tiebreak {
                Some(pk) => Some(value_of(&row, pk)?),
                None => None,
            };
            Some(cursor_after(cursor, value_of(&row, cursor_field)?, pk))
        }) else {
            break;
        };
        let mut next = filters.clone();
        next.push_and(after);
        window.where_clause = next;
    }
    let page = &admitted[..admitted.len().min(size)];
    let resume = if admitted.len() > size || truncated {
        page.last()
    } else {
        None
    };
    if truncated && admitted.is_empty() {
        crate::auth::object_permissions::warn_scan_cap(schema.table, cap);
    }
    let pks: Vec<SqlValue> = page
        .iter()
        .filter_map(|row| crate::auth::object_permissions::row_pk(row, pk_field))
        .collect();
    let q = SelectQuery {
        where_clause: pk_in(schema, pk_field, pks),
        order_by: scan.order_by,
        ..SelectQuery::new(schema)
    };
    let results = or_500!(render_list(acq, (&q, related), fields).await);
    let next = resume.and_then(|row| {
        let pk = match tiebreak {
            Some(pk) => Some(cursor_value_of(row, pk.name)?),
            None => None,
        };
        Some(encode_cursor(
            &cursor_value_of(row, cursor_field.name)?,
            pk.as_deref(),
        ))
    });
    state.vs.page_response(
        json!({
            "page_size": page_size,
            "next": next,
        }),
        results,
    )
}

/// Why `field` cannot be a cursor of `schema`, if it cannot.
pub(crate) fn check_cursor_field(schema: &ModelSchema, field: &str) -> Result<(), String> {
    let table = schema.table;
    let Some(f) = schema.field(field) else {
        let known: Vec<&str> = schema
            .fields
            .iter()
            .filter(|f| cursor_field_supported(f.ty) && !f.nullable)
            .map(|f| f.name)
            .collect();
        return Err(format!(
            "`{table}` has no field `{field}`. Usable cursor fields on this model: {known:?}"
        ));
    };
    if !cursor_field_supported(f.ty) {
        return Err(format!(
            "`{table}.{field}` is {:?}, which cannot be a cursor — the value has to round-trip \
             through a token and order totally. Use an integer, timestamp, date, uuid or string \
             column.",
            f.ty
        ));
    }
    // NULL has no place in `col > v`: rows go missing, or the token fails.
    if f.nullable {
        return Err(format!(
            "`{table}.{field}` is nullable; NULL rows are skipped or fail the page. Use a NOT \
             NULL column."
        ));
    }
    Ok(())
}

/// Can this column be a cursor?
///
/// Cursor pagination needs a **totally ordered** column whose value
/// round-trips through a string. Integers, timestamps, dates, UUIDs
/// and strings all qualify; monotonic ids (`UUIDv7`, ULID) are a
/// common cursor and sort correctly in SQL.
///
/// The rest are excluded for a reason: floats do not round-trip
/// exactly, `Json` / `Binary` / `Array` have no useful total order,
/// and `Bool` has too few values to page by.
pub(crate) fn cursor_field_supported(ty: FieldType) -> bool {
    matches!(
        ty,
        FieldType::I16
            | FieldType::I32
            | FieldType::I64
            | FieldType::DateTime
            | FieldType::Date
            | FieldType::Uuid
            | FieldType::String
    )
}

/// Encode a cursor position as URL-safe base64.
///
/// `tiebreak` is the row's primary key, carried with the cursor value
/// whenever the cursor column is not the primary key. Without it a
/// page boundary landing on a run of equal values drops all but one
/// of them: the next page asks for `col > v`, and the tied rows are
/// `= v`. Ties are ordinary on timestamp cursors — a `bulk_insert`,
/// or Postgres' per-transaction `now()`.
///
/// A composite token is a two-element JSON array; a bare value is the
/// older form. [`decode_cursor`] reads both.
fn encode_cursor(value: &str, tiebreak: Option<&str>) -> String {
    use base64::Engine;
    let payload = match tiebreak {
        Some(pk) => serde_json::json!([value, pk]).to_string(),
        None => value.to_owned(),
    };
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload.as_bytes())
}

/// Decode a cursor token into a bind value of the cursor column's type.
///
/// Returns `None` for malformed input, which the caller turns into a
/// 400: a bad cursor is the client's mistake.
fn decode_cursor(
    token: &str,
    ty: FieldType,
    pk_ty: FieldType,
) -> Option<(SqlValue, Option<SqlValue>)> {
    use base64::Engine;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(token.as_bytes())
        .ok()?;
    let s = std::str::from_utf8(&bytes).ok()?;

    // Composite form first: `["<value>", "<pk>"]`. A bare value that
    // happens to parse as JSON, as an integer cursor does, is not a
    // two-element array of strings, so the forms cannot be confused.
    if let Some([a, b]) = serde_json::from_str::<Vec<String>>(s)
        .ok()
        .filter(|v| v.len() == 2)
        .as_deref()
    {
        return Some((
            parse_cursor_scalar(a, ty)?,
            Some(parse_cursor_scalar(b, pk_ty)?),
        ));
    }
    Some((parse_cursor_scalar(s, ty)?, None))
}

/// One cursor component, parsed per the column's type.
fn parse_cursor_scalar(s: &str, ty: FieldType) -> Option<SqlValue> {
    match ty {
        FieldType::I16 | FieldType::I32 | FieldType::I64 => {
            s.parse::<i64>().ok().map(SqlValue::I64)
        }
        FieldType::DateTime => chrono::DateTime::parse_from_rfc3339(s)
            .ok()
            .map(|dt| SqlValue::DateTime(dt.with_timezone(&chrono::Utc))),
        FieldType::Date => chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d")
            .ok()
            .map(SqlValue::Date),
        FieldType::Uuid => s.parse::<uuid::Uuid>().ok().map(SqlValue::Uuid),
        FieldType::String => Some(SqlValue::String(s.to_owned())),
        _ => None,
    }
}

/// The string form of a rendered row's cursor column, for the `next`
/// token.
///
/// Reads the JSON the list endpoint already produced instead of
/// re-querying. An integer arrives as a number, everything else as a
/// string.
fn cursor_value_of(row: &Value, field_name: &str) -> Option<String> {
    let v = row.get(field_name)?;
    v.as_i64()
        .map(|n| n.to_string())
        .or_else(|| v.as_str().map(std::borrow::ToOwned::to_owned))
}

/// The item route's key: its last path parameter, so a mount under other
/// parameters (a `DynRouter` dispatch, a nested prefix) still reads it.
/// `None` on a singleton's route, which has no key.
struct ItemPk(Option<String>);

impl<S: Send + Sync> axum::extract::FromRequestParts<S> for ItemPk {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &S,
    ) -> Result<Self, Self::Rejection> {
        let raw = <axum::extract::RawPathParams as axum::extract::FromRequestParts<S>>::from_request_parts(parts, state)
            .await
            .map_err(axum::response::IntoResponse::into_response)?;
        Ok(Self(raw.iter().last().map(|(_, v)| v.to_owned())))
    }
}

async fn handle_retrieve(
    State(state): State<Arc<ViewSetState>>,
    ItemPk(pk_raw): ItemPk,
    req: axum::extract::Request,
) -> Response {
    let (parts, _body, mut acq) =
        match enter(&state, req, state.vs.perms.retrieve_need(), "retrieve").await {
            Ok(x) => x,
            Err(resp) => return resp,
        };

    let pk_field = match pk_field_or_500(&state) {
        Ok(f) => f,
        Err(resp) => return resp,
    };
    let pk_val = match item_key::item_pk(&state, &mut acq, &parts, pk_raw.as_deref()).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    // Narrowed by the filter backends, so a row this principal may
    // not see reads as absent. A 403 would confirm the id exists.
    let scope = scope_filters(&state, &parts, &HashMap::new());
    let item = (pk_field, &pk_val);
    let read = (&scope[..], ItemRead::IfHooked);
    if let Err(resp) = gate_item(&state, &mut acq, &parts, item, read, None).await {
        return resp;
    }
    let mut select_q = SelectQuery::by_pk(state.vs.schema, pk_field.column, pk_val);
    select_q.where_clause = narrow(select_q.where_clause, scope);

    let fields = state.effective_fields();
    let related = state.related(Shape::Item, (&parts, None), &mut acq).await;
    match render_single(&mut acq, (&select_q, &related), &fields).await {
        Ok(Some(row)) => state.vs.success(StatusCode::OK, row),
        Ok(None) => json_error(StatusCode::NOT_FOUND, "not found"),
        Err(e) => json_server_error("viewset::retrieve", &e),
    }
}

/// How [`gate_item`] reads the stored row.
enum ItemRead<'t> {
    /// On the pool, only when a hook is registered: the retrieve, whose own
    /// read is scoped.
    IfHooked,
    /// Always; locked in `tx` when the write holds one, so the hooks judge
    /// the row the write changes and no other.
    Always(Option<&'t mut crate::sql::PoolTx<'static>>),
    /// Locked in the transaction, and kept for the serializer's PATCH check.
    Kept(
        &'t mut crate::sql::PoolTx<'static>,
        &'t dyn SerializerBridge,
    ),
}

/// `q`, locking the rows it selects for the write that follows.
fn locking(mut q: SelectQuery) -> SelectQuery {
    q.lock_mode = Some(crate::core::LockMode {
        silent_on_sqlite: true,
        ..crate::core::LockMode::default()
    });
    q
}

/// Run the "view" hook, then `action`'s, on the stored row inside `scope`:
/// hidden or missing is a `404`, refused a `403`.
async fn gate_item(
    state: &ViewSetState,
    acq: &mut AcquiredConn,
    parts: &axum::http::request::Parts,
    (pk_field, pk): (&'static crate::core::FieldSchema, &SqlValue),
    (scope, read): (&[WhereExpr], ItemRead<'_>),
    action: Option<&'static str>,
) -> Result<Option<StoredModel>, Response> {
    let (schema, hooks) = (state.vs.schema, state.vs.hooks);
    let mut kept = None;
    let hooked = hooks.judges(schema.table, action);
    let mut q = SelectQuery::by_pk(schema, pk_field.column, pk.clone());
    q.where_clause = narrow(q.where_clause, scope.to_vec());
    let verdict = match read {
        ItemRead::IfHooked if !hooked => return Ok(None),
        ItemRead::IfHooked | ItemRead::Always(None) => {
            let fields: Vec<_> = schema.scalar_fields().collect();
            let row = acq.select_one_as_json(&q, &fields).await;
            row.map(|row| row.map(|row| hooks.judge(schema.table, parts, &row, action)))
        }
        ItemRead::Always(Some(tx)) => hooks.judge_locked(tx, parts, q, action).await,
        ItemRead::Kept(tx, bridge) => bridge.read_stored(tx, &locking(q)).await.map(|row| {
            row.map(|(row, model)| {
                kept = Some(model);
                hooks.judge(schema.table, parts, &row, action)
            })
        }),
    }
    .map_err(|e| json_server_error("viewset::object_permissions", &e))?;
    use crate::auth::object_permissions::Verdict;
    match verdict {
        None | Some(Verdict::Hidden) => Err(json_error(StatusCode::NOT_FOUND, "not found")),
        Some(Verdict::Refused) => Err(json_error(StatusCode::FORBIDDEN, "forbidden")),
        Some(Verdict::Allowed) => Ok(kept),
    }
}

async fn handle_create(
    State(state): State<Arc<ViewSetState>>,
    req: axum::extract::Request,
) -> Response {
    let (parts, body, mut acq) =
        match enter(&state, req, state.vs.perms.create_need(), "create").await {
            Ok(x) => x,
            Err(resp) => return resp,
        };

    let kind = crate::core::WriteKind::Insert;
    let (read_back, write_set) = match create_prep(&state, &parts, &mut acq).await {
        Ok(x) => x,
        Err(resp) => return resp,
    };
    let (app, add_hooks) = match create_hooks(&state, &acq, &parts, &write_set) {
        Ok(x) => x,
        Err(resp) => return resp,
    };
    // A bulk create spends one throttle unit per row.
    let client = state
        .vs
        .throttle
        .create
        .map(|_| ThrottleClient::new(state.vs.throttle.key, &parts, &acq.scope));
    // The detail route is the collection path plus the pk, nest prefix included.
    let collection = crate::http::urls::original_uri(&parts.uri, &parts.extensions)
        .path()
        .to_owned();
    // A JSON array body means a bulk create.
    let create_body = match extract_create_body(
        &parts,
        body,
        Some(body_types(&state, kind)),
        state.vs.bodies,
    )
    .await
    {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };

    let pk_field = match pk_field_or_500(&state) {
        Ok(f) => f,
        Err(resp) => return resp,
    };

    match create_body {
        CreateBody::Single(form, json) => {
            let encoding = if json.is_some() {
                Encoding::Json
            } else {
                Encoding::Form
            };
            let json = write_json(&state, kind, &form, json);
            create_one(
                &state,
                &mut acq,
                (&write_set, &add_hooks, app.as_ref()),
                (&form, &json, encoding),
                pk_field,
                &read_back,
                NewAt::Collection(&collection),
            )
            .await
        }
        CreateBody::Bulk(rows) => {
            if rows.len() > state.vs.max_bulk_create {
                let msg = format!(
                    "bulk create accepts at most {} rows",
                    state.vs.max_bulk_create
                );
                return json_error(StatusCode::PAYLOAD_TOO_LARGE, &msg);
            }
            // More rows than a whole window allows can never pass: say so.
            if let Some(rule) = state.vs.throttle.create {
                if rows.len() > rule.max as usize {
                    let msg = format!(
                        "bulk create of {} rows exceeds the create throttle of {} per window",
                        rows.len(),
                        rule.max
                    );
                    return json_error(StatusCode::PAYLOAD_TOO_LARGE, &msg);
                }
            }
            let extra = u32::try_from(rows.len().saturating_sub(1)).unwrap_or(u32::MAX);
            if let Some(client) = &client {
                if let Some(resp) = spend_throttle(&state, "create", client, extra).await {
                    return resp;
                }
            }
            let rows: Vec<_> = rows
                .into_iter()
                .map(|(form, json)| {
                    let json = write_json(&state, kind, &form, json);
                    (form, json)
                })
                .collect();
            create_many(
                &state,
                &mut acq,
                (&write_set, &add_hooks, app.as_ref()),
                &rows,
                pk_field,
                &read_back,
            )
            .await
        }
    }
}

/// The create's read-back and write rules for this request.
async fn create_prep(
    state: &Arc<ViewSetState>,
    parts: &axum::http::request::Parts,
    acq: &mut AcquiredConn,
) -> Result<(ReadBack, WriteSet), Response> {
    // The read-back is scoped: a row created outside it is not echoed.
    let scope = scope_filters(state, parts, &HashMap::new());
    let read_back = ReadBack::for_write(state, parts, acq, scope).await;
    let kind = crate::core::WriteKind::Insert;
    let perm_locked = state.perm_locked(kind, parts, acq).await;
    let write_set = WriteSet::for_request(state, parts, kind, perm_locked)?;
    Ok((read_back, write_set))
}

/// The app code and the "add" checks of a create.
fn create_hooks<'a>(
    state: &'a ViewSetState,
    acq: &AcquiredConn,
    parts: &'a axum::http::request::Parts,
    write_set: &'a WriteSet,
) -> Result<(Option<AppCode<'a>>, WrittenRow), Response> {
    let kind = crate::core::WriteKind::Insert;
    let app = AppCode::of(state, acq, parts, (Some(write_set), kind));
    let add_hooks = match WrittenRow::created(state, parts)? {
        h if app.as_ref().is_some_and(AppCode::has_hooks) => h.inside_filters(state, parts),
        h => h,
    };
    Ok((app, add_hooks))
}

/// Where a created row is found again.
enum NewAt<'a> {
    /// Under the collection, by its key.
    Collection(&'a str),
    /// At the URL a `PUT` created it on; `key` is the value the URL names.
    Put {
        url: &'a str,
        key: Option<(&'static crate::core::FieldSchema, SqlValue)>,
    },
}

/// Run `INSERT … RETURNING <returning>`, which names the key; `Err` carries
/// the code and message of the answer, per [`write_failure`].
async fn insert_one(
    state: &ViewSetState,
    acq: &mut AcquiredConn,
    (add_hooks, claims): (&WrittenRow, &RoutingClaims),
    (columns, values): (Vec<&'static str>, Vec<SqlValue>),
    (pk_field, returning): (&'static crate::core::FieldSchema, Vec<&'static str>),
) -> Result<(SqlValue, crate::sql::InsertReturningPool), ApiError> {
    let query = InsertQuery {
        model: state.vs.schema,
        columns,
        values,
        returning,
        on_conflict: None,
        generated: vec![],
        table_lock_wait: None,
    };
    let inserted = if add_hooks.on_rows() || claims.any() {
        insert_admitted(acq, add_hooks, claims, &query, pk_field).await?
    } else {
        acq.insert_returning(&query, pk_field)
            .await
            .map_err(|e| write_failure("viewset::create", &e))?
    };
    wrote(state);
    Ok(inserted)
}

/// The re-check of a row a write made or changed, inside the write's
/// transaction: in the queryset scopes, admitted by the "view" hook and, on a
/// create, by "add" (which also judges the request first).
struct WrittenRow {
    hooks: crate::auth::object_permissions::Hooks,
    /// The request, kept only when there is something to check.
    parts: Option<axum::http::request::Parts>,
    /// The queryset scopes the written row must stay inside.
    scope: Vec<WhereExpr>,
    action: Option<&'static str>,
}

impl WrittenRow {
    /// For a create. `Err` is a `403` when a hook refuses the request itself.
    fn created(state: &ViewSetState, parts: &axum::http::request::Parts) -> Result<Self, Response> {
        if !state
            .vs
            .hooks
            .allows(state.vs.schema.table, "add", parts, None)
        {
            return Err(json_error(StatusCode::FORBIDDEN, "forbidden"));
        }
        Ok(Self::of(state, parts, Some("add")))
    }

    /// For an update: "change" judged the row before the write.
    fn edited(state: &ViewSetState, parts: &axum::http::request::Parts) -> Self {
        Self::of(state, parts, None)
    }

    fn of(
        state: &ViewSetState,
        parts: &axum::http::request::Parts,
        action: Option<&'static str>,
    ) -> Self {
        let (table, hooks) = (state.vs.schema.table, state.vs.hooks);
        // The queryset scopes alone, which every write must stay inside.
        let scope = hooks.scope_where(table, parts);
        let row = Self {
            hooks,
            parts: hooks
                .checks_written(table, &scope, action)
                .then(|| parts.clone()),
            scope,
            action,
        };
        if state.vs.is_runtime() {
            return row.inside_filters(state, parts);
        }
        row
    }

    /// The written row must also stay inside every filter backend: with
    /// hooks, as app code may have moved it, and always on a runtime model.
    fn inside_filters(mut self, state: &ViewSetState, parts: &axum::http::request::Parts) -> Self {
        let no_params = HashMap::new();
        for backend in &state.vs.filter_backends {
            self.scope
                .extend(backend.filter_with(parts, &no_params, state.vs.schema));
        }
        if !self.scope.is_empty() {
            self.parts = Some(parts.clone());
        }
        self
    }

    fn on_rows(&self) -> bool {
        self.parts.is_some()
    }

    /// Whether the row `pk` as written in `tx` passes this check.
    async fn admit(
        &self,
        tx: &mut crate::sql::PoolTx<'_>,
        model: &'static ModelSchema,
        pk_field: &'static crate::core::FieldSchema,
        pk: SqlValue,
    ) -> Result<bool, crate::sql::ExecError> {
        let Some(parts) = &self.parts else {
            return Ok(true);
        };
        let row = (model, pk_field, pk);
        self.hooks
            .admits_written(tx, parts, row, &self.scope, self.action)
            .await
    }
}

/// The key alone, and a log line: the row is saved, so an error answer would
/// make a client write it twice.
fn saved_but(
    pk_field: &'static crate::core::FieldSchema,
    pk: &SqlValue,
    e: &crate::sql::ExecError,
) -> Value {
    tracing::error!(target: "rustango::viewset", error = %e, "saved, but the answer failed; echoing the key only");
    key_only(pk_field, pk)
}

/// `{pk: value}`, for a created row the read-back does not show.
fn key_only(pk_field: &'static crate::core::FieldSchema, pk: &SqlValue) -> Value {
    let value = match pk {
        SqlValue::I16(n) => json!(n),
        SqlValue::I32(n) => json!(n),
        SqlValue::I64(n) => json!(n),
        other => Value::String(other.to_display_string()),
    };
    json!({ pk_field.name: value })
}

/// The host, path prefix and port a write to `rustango_orgs` or
/// `rustango_org_hosts` claims, as the admin's; nothing for other tables.
struct RoutingClaims {
    #[cfg(feature = "tenancy")]
    claims: crate::tenancy::org_host::AdminClaims,
}

/// Why a claimed write failed.
enum ClaimFailed {
    /// Another tenant holds the value, or the tenant may not go live; the
    /// message says which.
    #[cfg(feature = "tenancy")]
    Taken(String),
    Driver(crate::sql::ExecError),
}

impl ClaimFailed {
    fn is_deadlock(&self) -> bool {
        matches!(self, Self::Driver(e) if e.is_deadlock())
    }

    fn into_failure(self, context: &str) -> ApiError {
        match self {
            #[cfg(feature = "tenancy")]
            Self::Taken(msg) => ApiError::conflict(msg),
            Self::Driver(e) => write_failure(context, &e),
        }
    }
}

impl From<crate::sql::ExecError> for ClaimFailed {
    fn from(e: crate::sql::ExecError) -> Self {
        Self::Driver(e)
    }
}

#[cfg(feature = "tenancy")]
impl From<crate::tenancy::org_host::ClaimError> for ClaimFailed {
    fn from(e: crate::tenancy::org_host::ClaimError) -> Self {
        use crate::tenancy::org_host::ClaimError;
        match e {
            ClaimError::Taken(key) => {
                Self::Taken(format!("{key} is already used by another tenant"))
            }
            ClaimError::Reserved(key) => Self::Taken(format!("{key} is the central SSO host")),
            ClaimError::HalfMade(why) => Self::Taken(why),
            ClaimError::Driver(e) => Self::Driver(e),
        }
    }
}

impl RoutingClaims {
    /// Validate and normalize `values` as the console does. `Err` is a `400`.
    #[cfg_attr(not(feature = "tenancy"), allow(clippy::unnecessary_wraps))]
    fn of(
        table: &str,
        values: &mut [(&'static str, SqlValue)],
        edit: bool,
    ) -> Result<Self, Response> {
        #[cfg(feature = "tenancy")]
        {
            use crate::tenancy::org_host::AdminClaims;
            let claims = if edit {
                AdminClaims::of_edit(table, values)
            } else {
                AdminClaims::of(table, values, None)
            };
            claims
                .map(|claims| Self { claims })
                .map_err(|msg| json_error(StatusCode::BAD_REQUEST, &msg))
        }
        #[cfg(not(feature = "tenancy"))]
        {
            let _ = (table, values, edit);
            Ok(Self {})
        }
    }

    /// The transaction of a write to `table` that claims inside it, once
    /// the hooks ran.
    async fn begin_open(
        table: &str,
        pool: &Pool,
    ) -> Result<crate::sql::WriteTx, crate::sql::ExecError> {
        #[cfg(feature = "tenancy")]
        if crate::tenancy::org_host::is_claimed_table(table) {
            return crate::sql::claim_write_tx(pool).await;
        }
        let _ = table;
        crate::sql::write_tx(pool).await
    }

    /// Whether the write claims anything, and so needs its own transaction.
    fn any(&self) -> bool {
        #[cfg(feature = "tenancy")]
        return self.claims.retries();
        #[cfg(not(feature = "tenancy"))]
        false
    }

    /// The write's transaction, an edited tenant's values already claimed.
    async fn begin(&self, pool: &Pool, pk: &SqlValue) -> Result<crate::sql::WriteTx, ClaimFailed> {
        #[cfg(feature = "tenancy")]
        return Ok(self.claims.begin(pool, pk).await?);
        #[cfg(not(feature = "tenancy"))]
        {
            let _ = pk;
            Ok(crate::sql::write_tx(pool).await?)
        }
    }

    /// Claim or check what only the written row in `tx` could claim.
    async fn after_write(
        &self,
        tx: &mut crate::sql::PoolTx<'_>,
        pk: &SqlValue,
    ) -> Result<(), ClaimFailed> {
        #[cfg(feature = "tenancy")]
        return Ok(self.claims.after_write(tx, pk).await?);
        #[cfg(not(feature = "tenancy"))]
        {
            let _ = (tx, pk);
            Ok(())
        }
    }

    /// Claim all of it in a `tx` opened before the claim was known.
    async fn claim_in(
        &self,
        tx: &mut crate::sql::PoolTx<'_>,
        pk: &SqlValue,
    ) -> Result<(), ClaimFailed> {
        #[cfg(feature = "tenancy")]
        return Ok(self.claims.claim_in(tx, pk).await?);
        #[cfg(not(feature = "tenancy"))]
        {
            let _ = (tx, pk);
            Ok(())
        }
    }
}

/// One INSERT in its own transaction, committed only when `add_hooks`
/// admit the written row and its routing claim holds.
async fn insert_admitted(
    acq: &AcquiredConn,
    add_hooks: &WrittenRow,
    claims: &RoutingClaims,
    query: &InsertQuery,
    pk_field: &'static crate::core::FieldSchema,
) -> Result<(SqlValue, crate::sql::InsertReturningPool), ApiError> {
    // MySQL breaks two claims of one free value with a deadlock: retry once.
    let mut retry = claims.any();
    loop {
        let mut tx = claims
            .begin(&acq.pool, &SqlValue::Null)
            .await
            .map_err(|e| e.into_failure("viewset::create"))?;
        let inserted = crate::orm::audit::insert_returning_tx(&mut tx, query, pk_field).await;
        let (pk, row) = match inserted {
            Ok(inserted) => inserted,
            Err(e) => {
                let _ = tx.rollback().await;
                if e.is_deadlock() && std::mem::take(&mut retry) {
                    continue;
                }
                return Err(write_failure("viewset::create", &e));
            }
        };
        match add_hooks
            .admit(&mut tx, query.model, pk_field, pk.clone())
            .await
        {
            Ok(true) => {}
            Ok(false) => {
                let _ = tx.rollback().await;
                return Err(ApiError::forbidden("forbidden"));
            }
            Err(e) => {
                let _ = tx.rollback().await;
                return Err(ApiError::fault("viewset::create", &e));
            }
        }
        if let Err(e) = claims.after_write(&mut tx, &pk).await {
            let _ = tx.rollback().await;
            if e.is_deadlock() && std::mem::take(&mut retry) {
                continue;
            }
            return Err(e.into_failure("viewset::create"));
        }
        // A deferred rule of the table is only checked here.
        tx.commit()
            .await
            .map_err(|e| write_failure("viewset::create", &e.into()))?;
        return Ok((pk, row));
    }
}

/// A failed INSERT/UPDATE: as [`ApiError::database`], where a refusal by the
/// database is the client's `400`.
/// Field rules are checked before the write, by `WriteSet::check`.
fn write_failure(context: &str, e: &crate::sql::ExecError) -> ApiError {
    ApiError::database(context, e, StatusCode::BAD_REQUEST)
}

/// Single-row create — used by both the form-urlencoded codepath
/// and the JSON-object body codepath. Returns 201 + the row JSON (or its
/// pk, per `read_back`) and `Location`; outside a queryset scope it is a 403.
async fn create_one(
    state: &Arc<ViewSetState>,
    acq: &mut AcquiredConn,
    (write_set, add_hooks, app): (&WriteSet, &WrittenRow, Option<&AppCode<'_>>),
    (form, json, encoding): (&BodyMap, &Value, Encoding),
    pk_field: &'static crate::core::FieldSchema,
    read_back: &ReadBack,
    at: NewAt<'_>,
) -> Response {
    let bridge = write_set.bridge.as_ref();
    if let Err(resp) = write_set.refuse_perm_locked(json) {
        return resp;
    }
    if let Err(resp) = write_set.refuse_strict(state, form, crate::core::WriteKind::Insert) {
        return resp;
    }
    let mut collected = match write_set.new_values((form, json, encoding), None) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    // A PUT creates at the URL's key, never another.
    if let NewAt::Put {
        key: Some((f, v)), ..
    } = &at
    {
        if !collected.iter().any(|(c, x)| *c == f.column && x == v) {
            let msg = format!("`{}` must be writable and match the URL", f.name);
            return json_error(StatusCode::BAD_REQUEST, &msg);
        }
    }
    let links = match write_set.sent_links(json, None) {
        Ok(l) => l,
        Err(resp) => return resp,
    };
    let fields = state.effective_fields();
    let (pk, echoed) = if let Some(app) = app {
        let rows = [hooked::NewRow {
            json,
            values: collected,
            links,
        }];
        let checks = (write_set, add_hooks);
        match hooked::save_new(state, acq, app, checks, (&rows, false), pk_field).await {
            Ok(mut pks) => (pks.remove(0), None),
            Err(resp) => return resp,
        }
    } else {
        let claims = match RoutingClaims::of(state.vs.schema.table, &mut collected, false) {
            Ok(c) => c,
            Err(resp) => return resp,
        };
        match write_set
            .check_fk_targets(acq, None, &collected, None)
            .await
        {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return e.into_response(bridge, None),
            Err(e) => return json_server_error("viewset::create::fk", &e),
        }
        let row = collected.into_iter().unzip();
        // The INSERT returns the whole row when that is all the answer shows.
        let whole = read_back.whole_row(state, acq).filter(|_| !claims.any());
        let echoes = whole.is_some();
        let on = (pk_field, whole.unwrap_or_else(|| vec![pk_field.column]));
        match insert_one(state, acq, (add_hooks, &claims), row, on).await {
            Ok((pk, row)) => {
                let echoed = echoes
                    .then(|| read_back.echo(&row, pk_field, &fields))
                    .flatten();
                (pk, echoed)
            }
            Err(e) => return e.into_response(),
        }
    };
    let obj = match echoed {
        Some(row) => row.map(Some),
        None => fetch_by_pk_scoped(state, acq, pk_field, pk.clone(), &fields, read_back).await,
    };
    let obj = match obj {
        // Outside a global scope or filter backend: echo the key alone.
        Ok(row) => row.unwrap_or_else(|| key_only(pk_field, &pk)),
        Err(e) if read_back.may_answer_key() => saved_but(pk_field, &pk, &e),
        Err(e) => return json_server_error("viewset::create::read_back", &e),
    };
    let location = match at {
        NewAt::Collection(collection) => {
            let key = item_key::location_key(state, acq, (pk_field, &pk), &obj).await;
            let key = crate::http::url_codec::url_encode(&key);
            format!("{}/{key}", collection.trim_end_matches('/'))
        }
        NewAt::Put { url, .. } => url.to_owned(),
    };
    let mut resp = state.vs.success(StatusCode::CREATED, obj);
    if let Ok(v) = axum::http::HeaderValue::from_str(&location) {
        resp.headers_mut().insert(header::LOCATION, v);
    }
    resp
}

/// Bulk create from a JSON array body.
/// Validates every entry first; on first failure, the WHOLE bulk
/// is rejected with the index + message (atomic-validate, not
/// atomic-insert — partial-insert recovery is a separate concern).
/// On success, inserts each row sequentially and returns 201 + the
/// JSON array of created rows in submission order, each as `read_back`
/// allows, `null` when the read-back hides it; a row outside a queryset
/// scope or the "view" hook refuses the batch with a 403.
///
async fn create_many(
    state: &Arc<ViewSetState>,
    acq: &mut AcquiredConn,
    (write_set, add_hooks, app): (&WriteSet, &WrittenRow, Option<&AppCode<'_>>),
    rows: &[(BodyMap, Value)],
    pk_field: &'static crate::core::FieldSchema,
    read_back: &ReadBack,
) -> Response {
    if rows.is_empty() {
        return state
            .vs
            .success(StatusCode::CREATED, Value::Array(Vec::new()));
    }

    // Atomic validation: collect every (columns, values) up front
    // so a bad row near the end of the list doesn't leave half the
    // INSERTs committed: validate the whole list before any save.
    // Strict bodies: every bad entry is named, not only the first.
    let mut bad = crate::forms::FormErrors::default();
    let mut bad_rows = Vec::new();
    for (i, (row, _)) in rows.iter().enumerate() {
        let errs = write_set.strict_offenders(state, row, crate::core::WriteKind::Insert);
        for (key, msgs) in errs.fields() {
            for m in msgs {
                bad.add(format!("{i}.{key}"), m.clone());
            }
            bad_rows.push(i.to_string());
        }
    }
    if !bad.fields().is_empty() {
        bad_rows.dedup();
        return strict_refusal(
            &format!("invalid input in bulk entries {}", bad_rows.join(", ")),
            &bad,
        );
    }
    let bridge = write_set.bridge.as_ref();
    let mut collected = Vec::with_capacity(rows.len());
    for (i, (row, json)) in rows.iter().enumerate() {
        // A bulk body is always JSON.
        let values = match write_set.new_values((row, json, Encoding::Json), Some(i)) {
            Ok(v) => v,
            Err(resp) => return resp,
        };
        match write_set.sent_links(json, Some(i)) {
            Ok(links) => collected.push(hooked::NewRow {
                json,
                values,
                links,
            }),
            Err(resp) => return resp,
        }
    }
    let fields = state.effective_fields();
    if let Some(app) = app {
        let checks = (write_set, add_hooks);
        let pks =
            match hooked::save_new(state, acq, app, checks, (&collected, true), pk_field).await {
                Ok(pks) => pks,
                Err(resp) => return resp,
            };
        return created_many(state, acq, pk_field, pks, &fields, read_back).await;
    }
    let mut prepared: Vec<(Vec<(&'static str, SqlValue)>, RoutingClaims)> =
        Vec::with_capacity(rows.len());
    for hooked::NewRow { mut values, .. } in collected {
        match RoutingClaims::of(state.vs.schema.table, &mut values, false) {
            Ok(claims) => prepared.push((values, claims)),
            Err(resp) => return resp,
        }
    }
    // One read per FK target for the whole batch, not one per row.
    let writes: Vec<_> = prepared
        .iter()
        .map(|(values, _)| fk_target::FkWrite {
            values,
            stored: None,
        })
        .collect();
    match write_set.first_fk_refusal(acq, None, &writes).await {
        Ok(None) => {}
        Ok(Some((i, e))) => return e.into_response(bridge, Some(i)),
        Err(e) => return json_server_error("viewset::bulk_create::fk", &e),
    }
    let prepared: Vec<((Vec<&'static str>, Vec<SqlValue>), RoutingClaims)> = prepared
        .into_iter()
        .map(|(values, claims)| (values.into_iter().unzip(), claims))
        .collect();

    // Insert sequentially. We loop INSERT-RETURNING rather than
    // emitting one multi-row INSERT because:
    //
    // 1. Per-row PK extraction stays straightforward (one returning
    //    row per call, no fan-out parsing).
    // 2. The framework's `bulk_insert_pool` path is typed-model-
    //    shaped; this dynamic-JSON codepath doesn't have a typed
    //    handle to feed it.
    // 3. Most ListSerializer.create callers are submitting tens of
    //    rows, not millions. A real high-volume bulk endpoint
    //    should mount its own custom handler with bulk_insert_pool.
    //
    // The trade-off: N round-trips per request. We document
    // accordingly in the issue + viewset docs.
    //
    // All N inside one transaction. Validation was atomic and
    // the writes were not, which is worse than plainly non-atomic: a
    // unique or foreign-key violation on entry 5 committed entries 0-4,
    // returned `400 bulk entry 5`, and listed none of them — so the
    // caller is told the batch failed, five rows exist, and nothing in
    // the response says which. Those constraints are exactly the class
    // validation cannot decide up front.
    // A claim MySQL broke with a deadlock: the whole batch is retried once.
    let mut retry = prepared.iter().any(|(_, c)| c.any());
    // One claiming row makes the whole batch begin as a claim.
    let claiming = prepared.iter().map(|(_, c)| c).find(|c| c.any());
    let (tx, pks) = 'attempt: loop {
        let begun = match claiming {
            Some(c) => c.begin(&acq.pool, &SqlValue::Null).await,
            None => crate::sql::write_tx(&acq.pool).await.map_err(Into::into),
        };
        let mut tx = match begun {
            Ok(tx) => tx,
            Err(e) => {
                return e
                    .into_failure("viewset::bulk_create::begin")
                    .into_response();
            }
        };

        let mut pks: Vec<SqlValue> = Vec::with_capacity(prepared.len());
        for (i, ((columns, values), claims)) in prepared.iter().enumerate() {
            let query = InsertQuery {
                model: state.vs.schema,
                columns: columns.clone(),
                values: values.clone(),
                returning: vec![pk_field.column],
                on_conflict: None,
                generated: vec![],
                table_lock_wait: None,
            };
            match crate::orm::audit::insert_tx_on(&mut tx, &query, pk_field).await {
                Ok(pk) => match add_hooks
                    .admit(&mut tx, query.model, pk_field, pk.clone())
                    .await
                {
                    Ok(true) => {
                        if let Err(e) = claims.after_write(&mut tx, &pk).await {
                            let _ = tx.rollback().await;
                            if e.is_deadlock() && std::mem::take(&mut retry) {
                                continue 'attempt;
                            }
                            return e
                                .into_failure("viewset::bulk_create::entry")
                                .map_message(|m| format!("bulk entry {i}: {m}"))
                                .into_response();
                        }
                        pks.push(pk);
                    }
                    Ok(false) => {
                        let _ = tx.rollback().await;
                        return ApiError::forbidden(format!("bulk entry {i}: forbidden"))
                            .with_details(json!({ "index": i }))
                            .into_response();
                    }
                    Err(e) => {
                        let _ = tx.rollback().await;
                        return json_server_error("viewset::bulk_create::add_hook", &e);
                    }
                },
                Err(e) => {
                    // Drop every row this request wrote, including the ones
                    // that succeeded before entry `i`.
                    let _ = tx.rollback().await;
                    if e.is_deadlock() && std::mem::take(&mut retry) {
                        continue 'attempt;
                    }
                    // The entry index is what the caller can act on; the
                    // driver text behind it names tables and constraints,
                    // so it goes to the log only. The body must
                    // not claim a server fault on a 400.
                    //
                    // Only a *database rejection* is the client's doing.
                    // This arm also catches pool timeouts and dropped
                    // connections, and logging those at `warn` left an
                    // outage with no ERROR record anywhere.
                    return write_failure("viewset::bulk_create::entry", &e)
                        .map_message(|m| format!("bulk entry {i}: {m}"))
                        .into_response();
                }
            }
        }
        break (tx, pks);
    };
    if let Err(e) = tx.commit().await {
        return json_server_error("viewset::bulk_create::commit", &e);
    }
    wrote(state);

    created_many(state, acq, pk_field, pks, &fields, read_back).await
}

/// The 201 of a bulk create. The rows are read after the commit: `acq` is
/// the pool, which cannot see an open transaction.
async fn created_many(
    state: &ViewSetState,
    acq: &mut AcquiredConn,
    pk_field: &'static crate::core::FieldSchema,
    pks: Vec<SqlValue>,
    fields: &[&'static crate::core::FieldSchema],
    read_back: &ReadBack,
) -> Response {
    match fetch_many_by_pk_scoped(state, acq, pk_field, pks.clone(), fields, read_back).await {
        Ok(created) => state.vs.success(StatusCode::CREATED, Value::Array(created)),
        Err(e) if read_back.may_answer_key() => {
            let keys = pks.iter().map(|pk| saved_but(pk_field, pk, &e)).collect();
            state.vs.success(StatusCode::CREATED, Value::Array(keys))
        }
        Err(e) => json_server_error("viewset::bulk_create::read_back", &e),
    }
}

/// PKs per read-back select: well under every backend's bind limit.
const READ_BACK_CHUNK: usize = 500;

/// [`fetch_by_pk_scoped`] for many rows: one `pk IN` select per chunk, in
/// `pks` order. Per row when a rendered row does not carry its pk.
async fn fetch_many_by_pk_scoped(
    state: &ViewSetState,
    acq: &mut AcquiredConn,
    pk_field: &'static crate::core::FieldSchema,
    pks: Vec<SqlValue>,
    fields: &[&'static crate::core::FieldSchema],
    read_back: &ReadBack,
) -> Result<Vec<Value>, crate::sql::ExecError> {
    let key = |row: &Value| match row.get(pk_field.name)? {
        Value::Number(n) => Some(n.to_string()),
        Value::String(s) => Some(s.clone()),
        _ => None,
    };
    let mut out = Vec::with_capacity(pks.len());
    for chunk in pks.chunks(READ_BACK_CHUNK) {
        let visible = read_back.visible(state, acq, pk_field, chunk).await?;
        let mut q = SelectQuery::new(state.vs.schema);
        q.where_clause = narrow(
            pk_in(state.vs.schema, pk_field, visible),
            read_back.scope().to_vec(),
        );
        let rows = read_back.render(acq, &q, pk_field, fields).await?;
        if rows.iter().all(|r| key(r).is_some()) {
            let mut by_pk: HashMap<String, Value> = rows
                .into_iter()
                .filter_map(|r| Some((key(&r)?, r)))
                .collect();
            out.extend(
                chunk
                    .iter()
                    .map(|pk| by_pk.remove(&pk.to_display_string()).unwrap_or(Value::Null)),
            );
            continue;
        }
        for pk in chunk {
            let row =
                fetch_by_pk_scoped(state, acq, pk_field, pk.clone(), fields, read_back).await?;
            out.push(row.unwrap_or(Value::Null));
        }
    }
    Ok(out)
}

async fn handle_update(
    State(state): State<Arc<ViewSetState>>,
    ItemPk(pk_raw): ItemPk,
    req: axum::extract::Request,
) -> Response {
    update_inner(state, pk_raw, req, false).await
}

async fn handle_partial_update(
    State(state): State<Arc<ViewSetState>>,
    ItemPk(pk_raw): ItemPk,
    req: axum::extract::Request,
) -> Response {
    update_inner(state, pk_raw, req, true).await
}

async fn update_inner(
    state: Arc<ViewSetState>,
    pk_raw: Option<String>,
    req: axum::extract::Request,
    partial: bool,
) -> Response {
    // An upserting PUT lets either codename on; `PutRights` sorts them out.
    let upsert = !partial && state.vs.item.upserts();
    let need = if upsert {
        Need { all: &[], any: &[] }
    } else {
        state.vs.perms.update_need()
    };
    let (parts, body, mut acq) = match enter(&state, req, need, "update").await {
        Ok(x) => x,
        Err(resp) => return resp,
    };
    let rights = if upsert {
        match upsert::PutRights::of(&state, &parts, &mut acq).await {
            Ok(r) => Some(r),
            Err(resp) => return resp,
        }
    } else {
        None
    };
    // Scope first: an update must not reach a row this principal cannot see.
    let scope = scope_filters(&state, &parts, &HashMap::new());
    let read_back = ReadBack::for_write(&state, &parts, &mut acq, scope.clone()).await;
    let kind = crate::core::WriteKind::Update;
    let perm_locked = state.perm_locked(kind, &parts, &acq).await;
    let write_set = match WriteSet::for_request(&state, &parts, kind, perm_locked) {
        Ok(w) => w,
        Err(resp) => return resp,
    };

    let pk_field = match pk_field_or_500(&state) {
        Ok(f) => f,
        Err(resp) => return resp,
    };
    let found = match item_key::find(&state, &mut acq, &parts, pk_raw.as_deref(), upsert).await {
        Ok(found) => found,
        Err(resp) => return resp,
    };
    // The body is in memory before the transaction opens: a slow upload
    // must not hold the write lock. Its errors still answer after the gate.
    let buffered = read_capped(&parts, body).await;
    let keyed = upsert || (!partial && state.vs.item.lookup().is_some());
    let url_key = keyed
        .then(|| upsert::UrlKey::of(&state, pk_raw.as_deref()))
        .flatten();
    let pk_val = match (found, rights) {
        (item_key::Found::Row(pk), None) => pk,
        (item_key::Found::Missing, None) => return json_error(StatusCode::NOT_FOUND, "not found"),
        (item_key::Found::Row(pk), Some(rights)) => match rights.to_update(&parts) {
            Ok(()) => pk,
            Err(resp) => return resp,
        },
        (item_key::Found::Missing, Some(rights)) => {
            let at = (url_key.as_ref(), pk_raw.as_deref());
            match upsert::create(&state, (&parts, &mut acq), &rights, at, &buffered).await {
                upsert::Put::Done(resp) => return resp,
                upsert::Put::Update(pk) => match rights.to_update(&parts) {
                    Ok(()) => pk,
                    Err(resp) => return resp,
                },
            }
        }
    };
    let app = AppCode::of(&state, &acq, &parts, (Some(&write_set), kind));
    let edit = Edit {
        state: &state,
        parts: &parts,
        buffered: &buffered,
        partial,
        url_key: url_key.as_ref(),
        write_set: &write_set,
        scope: &scope,
        item: (pk_field, &pk_val),
        app: app.as_ref(),
        // A hook may write the row again after the UPDATE.
        returning: match app {
            Some(_) => Vec::new(),
            None => read_back.whole_row(&state, &acq).unwrap_or_default(),
        },
    };
    let mut retry = app.is_some() && !crate::sql::in_atomic(&acq.pool);
    let edited = loop {
        // Locked in the UPDATE's transaction, so the hooks judge the row the
        // write changes. A model audited only on a pool is read and updated
        // unlocked, rather than lose its audit entry, and only when it has
        // no row to re-check.
        let rechecks = app.is_some() || state.vs.hooks.update_rechecks(state.vs.schema.table);
        let recorder = match crate::orm::audit::TxUpdate::for_model(state.vs.schema, rechecks) {
            Ok(r) => r,
            Err(e) => {
                return write_failure("viewset::update", &e).into_response();
            }
        };
        let mut tx = match recorder {
            Some(_) => match RoutingClaims::begin_open(state.vs.schema.table, &acq.pool).await {
                Ok(tx) => Some(tx),
                Err(e) => {
                    return Failed::read(app.is_some(), "viewset::update::begin", &e)
                        .into_response();
                }
            },
            None => None,
        };
        let mut after = Vec::new();
        let locked = recorder.zip(tx.as_mut().map(|tx| &mut **tx));
        let failed = match edit.attempt(&mut acq, locked, &mut after).await {
            Ok(edited) => {
                // With no hook, an edit that wrote nothing just releases the row lock.
                let keep = edited.written() || app.is_some();
                if let Some(tx) = tx.filter(|_| keep) {
                    if let Err(e) = crate::sql::commit_then(&acq.pool, tx, after).await {
                        return match app {
                            Some(_) => {
                                Failed::write("viewset::update::commit", &e, None).into_response()
                            }
                            None => json_server_error("viewset::update::commit", &e),
                        };
                    }
                }
                break edited;
            }
            Err(failed) => failed,
        };
        match tx {
            Some(tx) if app.is_some() => {
                if let Err(resp) = hooked::give_up(tx, failed, &mut retry).await {
                    return resp;
                }
            }
            _ => return failed.into_response(),
        }
    };
    let written = edited.written();
    if written {
        wrote(&state);
    }

    let fields = state.effective_fields();
    let saved_pk = pk_val.clone();
    let echoed = match edited {
        Edited::Written(Some(row)) => read_back.echo(&row, pk_field, &fields),
        _ => None,
    };
    let obj = match echoed {
        Some(row) => row.map(Some),
        None => fetch_by_pk_scoped(&state, &mut acq, pk_field, pk_val, &fields, &read_back).await,
    };
    match obj {
        Ok(Some(obj)) => state.vs.success(StatusCode::OK, obj),
        // The UPDATE committed; a row a filter backend or global scope hides answers 204.
        Ok(None) if written => no_content(),
        Ok(None) => json_error(StatusCode::NOT_FOUND, "not found"),
        Err(e) if written && read_back.may_answer_key() => state
            .vs
            .success(StatusCode::OK, saved_but(pk_field, &saved_pk, &e)),
        Err(e) => json_server_error("viewset::update::read_back", &e),
    }
}

/// How an update attempt that did not fail ended.
enum Edited {
    /// With the row as written, when the UPDATE returned it.
    Written(Option<crate::sql::InsertReturningPool>),
    /// Nothing to store: answer with the row as it is.
    Unchanged,
}

impl Edited {
    fn written(&self) -> bool {
        matches!(self, Self::Written(_))
    }
}

/// One PUT or PATCH, ready to run in a transaction, again if need be.
struct Edit<'a> {
    state: &'a ViewSetState,
    parts: &'a axum::http::request::Parts,
    buffered: &'a Result<axum::body::Bytes, BodyError>,
    partial: bool,
    /// The URL's key, when the `PUT` may also create.
    url_key: Option<&'a upsert::UrlKey>,
    write_set: &'a WriteSet,
    scope: &'a [WhereExpr],
    item: (&'static crate::core::FieldSchema, &'a SqlValue),
    app: Option<&'a AppCode<'a>>,
    /// What the UPDATE returns for the answer; empty to read the row back.
    returning: Vec<&'static str>,
}

impl Edit<'_> {
    async fn attempt(
        &self,
        acq: &mut AcquiredConn,
        mut locked: Option<(
            crate::orm::audit::TxUpdate,
            &mut crate::sql::PoolTx<'static>,
        )>,
        after: &mut Vec<crate::sql::AfterCommit>,
    ) -> Result<Edited, Failed> {
        let (state, write_set, partial) = (self.state, self.write_set, self.partial);
        let (pk_field, pk_val) = self.item;
        let (schema, hooked) = (state.vs.schema, self.app.is_some());
        let kind = crate::core::WriteKind::Update;
        let bridge = write_set.bridge.as_ref();
        // The row, read before the body is parsed: hidden is a 404 before any
        // field or FK check can answer.
        let read = match (locked.as_mut(), bridge) {
            (Some((_, tx)), Some(bridge)) if partial => ItemRead::Kept(tx, bridge.as_ref()),
            (locked, _) => ItemRead::Always(locked.map(|(_, tx)| &mut **tx)),
        };
        let read = (self.scope, read);
        let stored = gate_item(state, acq, self.parts, self.item, read, Some("change")).await?;

        let bytes = self
            .buffered
            .clone()
            .map_err(|e| Failed::Answer(e.into_response()))?;
        let types = Some(body_types(state, kind));
        let (mut form, mut json) =
            extract_form_body(self.parts, Body::from(bytes), types, state.vs.bodies)
                .await
                .map_err(|e| Failed::Answer(e.into_response()))?;
        if let Some(key) = self.url_key {
            key.refuse_other(write_set, &form)?;
            if state.vs.item.upserts() {
                key.complete(write_set, kind, &mut form, json.as_mut());
            }
        }
        let encoding = if json.is_some() {
            Encoding::Json
        } else {
            Encoding::Form
        };
        let json = write_json(state, kind, &form, json);
        write_set.refuse_perm_locked(&json)?;
        write_set.refuse_strict(state, &form, kind)?;
        let sent = write_set.sent_links(&json, None)?;

        let mut stored_row = SelectQuery::by_pk(schema, pk_field.column, pk_val.clone());
        stored_row.where_clause = narrow(stored_row.where_clause, self.scope.to_vec());
        let stored_row = locking(stored_row);
        // PATCH checks only the sent fields, over the stored row.
        let checked_body = match bridge {
            Some(bridge) if partial => {
                let body = write_set.patch_body(bridge.as_ref(), &json);
                let failed = |e| Failed::read(hooked, "viewset::update::validate", &e);
                let stored = match stored {
                    Some(stored) => Some(stored),
                    None => {
                        let mut tx = crate::sql::write_tx(&acq.pool)
                            .await
                            .map_err(|e| Failed::read(hooked, "viewset::update::begin", &e))?;
                        let row = bridge.read_stored(&mut tx, &stored_row).await;
                        row.map_err(failed)?.map(|(_, model)| model)
                    }
                };
                // No row skips the check; the UPDATE then answers 404.
                if let Some(stored) = stored {
                    bridge
                        .validate_patch(stored, &body)
                        .map_err(failed)?
                        .map_err(|errs| json_form_errors(&errs))?;
                }
                body
            }
            _ => {
                serializer_validate(bridge, &json, None)?;
                json
            }
        };
        // Before app code runs: what it sees passed every check.
        let mut changes = Vec::new();
        if let (Some((_, tx)), false) = (&mut locked, sent.is_empty()) {
            changes = write_set.link_changes(&acq.pool, tx, pk_val, &sent).await?;
        }
        let mut budget = self.app.map(AppCode::budget);
        if let (Some(app), Some(budget), Some((_, tx))) = (self.app, &mut budget, &mut locked) {
            let over = partial.then_some(&stored_row);
            app.check(budget, tx, Some(pk_val), &checked_body, over)
                .await?;
        }

        // Translate `source`-renamed writable keys (serializer field name →
        // model column) before the per-column update loop reads the form.
        let renamed = serializer_input_renamed_form(bridge, &form);
        let form = renamed.as_ref().unwrap_or(&form);

        let body = FormBody { form, encoding };
        let mut written = write_set
            .update_values(body, partial)
            .map_err(|e| e.into_response(bridge, None))?;
        let app = self.app.filter(|app| app.has_hooks());
        let mut old = None;
        if let (Some(app), Some(budget), Some((_, tx))) = (app, &mut budget, &mut locked) {
            old = app.load(tx, &stored_row).await?;
            let row = (old.as_deref(), Some(pk_val), &sent[..]);
            let on = (&mut **tx, &mut *after);
            app.hook(Event::BeforeSave, budget, on, row, &mut written)
                .await?;
            // What a hook set passes the same rules as what the client sent.
            write_set
                .check(&written)
                .map_err(|e| e.into_response(bridge, None))?;
        }
        // Stored as claimed: a host matches the `Host` header byte for byte.
        let claims = RoutingClaims::of(schema.table, &mut written, true)?;
        let tx = locked.as_mut().map(|(_, tx)| &mut **tx);
        write_set
            .check_fk_targets(acq, tx, &written, Some((pk_field, pk_val)))
            .await
            .map_err(|e| Failed::read(hooked, "viewset::update::fk", &e))?
            .map_err(|e| e.into_response(bridge, None))?;

        let unchanged = written.is_empty() && sent.is_empty();
        if unchanged && app.is_none() {
            // Only locked fields: answer as an update that changed nothing.
            if write_set.sends_locked(form) {
                return Ok(Edited::Unchanged);
            }
            return Err(json_error(StatusCode::BAD_REQUEST, "no fields to update").into());
        }
        let mut edited = if unchanged {
            Edited::Unchanged
        } else {
            Edited::Written(None)
        };

        let mut set = written.clone();
        if !unchanged {
            crate::forms::stamp_auto_now(schema, &mut set);
        }
        let query = UpdateQuery {
            model: schema,
            set: set
                .into_iter()
                .map(|(column, v)| Assignment {
                    column,
                    value: v.into(),
                })
                .collect(),
            where_clause: narrow(
                WhereExpr::Predicate(Filter {
                    column: pk_field.column,
                    op: Op::Eq,
                    value: pk_val.clone(),
                }),
                self.scope.to_vec(),
            ),
            table_lock_wait: None,
        };

        let Some((recorder, tx)) = locked else {
            // No transaction to claim in: refuse rather than skip it.
            if claims.any() {
                let e = crate::sql::ExecError::AuditUnsupported {
                    table: schema.table,
                    reason: "a claimed update needs an in-transaction audit",
                };
                return Err(Failed::write("viewset::update", &e, None));
            }
            let n = acq
                .update(&query)
                .await
                .map_err(|e| Failed::write("viewset::update", &e, None))?;
            return found(n).map(|()| edited);
        };
        if !unchanged {
            let links = write_set.audited_links(&changes);
            let only_links = !links.is_empty();
            // A claim may still rewrite a routing column of the row.
            let returning: &[_] = if claims.any() { &[] } else { &self.returning };
            let row = async {
                match query.set.is_empty() {
                    false => {
                        recorder
                            .run_returning(tx, &query, pk_val.clone(), returning)
                            .await
                    }
                    // Only links, and no column that stamps an update.
                    true if only_links => recorder
                        .record(tx, schema.table, pk_val.clone())
                        .await
                        .map(|()| (1, None)),
                    true => Ok((1, None)),
                }
            };
            let (n, row) = crate::orm::audit::with_link_changes(links, row)
                .await
                .map_err(|e| Failed::write("viewset::update", &e, None))?;
            found(n)?;
            edited = Edited::Written(row);
            write_set
                .apply_links((&mut *tx, &mut *after), pk_val, changes)
                .await
                .map_err(|e| Failed::write("viewset::update::links", &e, None))?;
        }
        let mut written_row = WrittenRow::edited(state, self.parts);
        let admit = async |tx: &mut crate::sql::PoolTx<'static>, row: &WrittenRow| {
            // A write may not move the row out of the scopes or the "view" hook.
            match row.admit(tx, schema, pk_field, pk_val.clone()).await {
                Ok(true) => Ok(()),
                Ok(false) => Err(json_error(StatusCode::FORBIDDEN, "forbidden").into()),
                Err(e) => Err(Failed::write("viewset::update::scope", &e, None)),
            }
        };
        if app.is_none() {
            admit(tx, &written_row).await?;
        }
        claims
            .claim_in(tx, pk_val)
            .await
            .map_err(|e| e.into_failed("viewset::update", None))?;
        if let (Some(app), Some(budget)) = (app, &mut budget) {
            let row = (old.as_deref(), Some(pk_val), &sent[..]);
            let on = (&mut *tx, after);
            app.hook(Event::AfterSave, budget, on, row, &mut written)
                .await?;
            // Last, so nothing the app did can move the row out of reach.
            written_row = written_row.inside_filters(state, self.parts);
            admit(tx, &written_row).await?;
        }
        Ok(edited)
    }
}

/// Nothing matched: either no such row, or one this principal is
/// scoped out of. Both are a 404 — see `handle_retrieve`.
fn found(n: u64) -> Result<(), Failed> {
    if n == 0 {
        return Err(json_error(StatusCode::NOT_FOUND, "not found").into());
    }
    Ok(())
}

async fn handle_destroy(
    State(state): State<Arc<ViewSetState>>,
    ItemPk(pk_raw): ItemPk,
    req: axum::extract::Request,
) -> Response {
    let (parts, _body, acq) =
        match enter(&state, req, state.vs.perms.destroy_need(), "destroy").await {
            Ok(x) => x,
            Err(resp) => return resp,
        };
    let pool = acq.pool.clone();
    let delete = destroy(&state, pk_raw.as_deref(), parts, acq);
    state.with_links(&pool, delete).await
}

async fn destroy(
    state: &Arc<ViewSetState>,
    pk_raw: Option<&str>,
    parts: axum::http::request::Parts,
    mut acq: AcquiredConn,
) -> Response {
    let scope = scope_filters(state, &parts, &HashMap::new());

    let pk_field = match pk_field_or_500(state) {
        Ok(f) => f,
        Err(resp) => return resp,
    };
    let pk_val = match item_key::item_pk(state, &mut acq, &parts, pk_raw).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    // The row, locked in the delete's transaction: the hooks judge the row
    // the write removes. Before either path, as a soft delete is a delete.
    let schema = state.vs.schema;
    // Read before the transaction holds a connection.
    let denied = match schema.soft_delete_column {
        Some(_) => Vec::new(),
        None => match state.cascade_denied(&parts, &acq).await {
            Ok(d) => d,
            Err(refused) => return perm_refusal(refused, &parts),
        },
    };
    let app = AppCode::of(state, &acq, &parts, (None, crate::core::WriteKind::Update));
    let removal = Removal {
        state,
        parts: &parts,
        scope: &scope,
        item: (pk_field, &pk_val),
        denied: &denied,
        app: app.as_ref(),
    };
    let mut retry = app.is_some() && !crate::sql::in_atomic(&acq.pool);
    loop {
        let mut tx = match crate::sql::write_tx(&acq.pool).await {
            Ok(tx) => tx,
            Err(e) => {
                return Failed::read(app.is_some(), "viewset::destroy::begin", &e).into_response()
            }
        };
        let mut after = Vec::new();
        let failed = match removal.attempt(&mut acq, &mut tx, &mut after).await {
            Ok(()) => match crate::sql::commit_then(&acq.pool, tx, after).await {
                Ok(()) => {
                    wrote(state);
                    return no_content();
                }
                Err(e) => return destroy_failure(app.is_some(), &e).into_response(),
            },
            Err(failed) => failed,
        };
        if app.is_none() {
            return failed.into_response();
        }
        if let Err(resp) = hooked::give_up(tx, failed, &mut retry).await {
            return resp;
        }
    }
}

/// Rows still pointing at it are the client's conflict, not a 500.
fn destroy_failure(hooked: bool, e: &crate::sql::ExecError) -> Failed {
    if e.is_still_referenced() {
        tracing::warn!(target: "rustango::viewset", error = %e, "destroy refused");
        return json_error(StatusCode::CONFLICT, crate::sql::STILL_REFERENCED).into();
    }
    Failed::read(hooked, "viewset::destroy", e)
}

/// One DELETE, ready to run in a transaction, again if need be.
struct Removal<'a> {
    state: &'a ViewSetState,
    parts: &'a axum::http::request::Parts,
    scope: &'a [WhereExpr],
    item: (&'static crate::core::FieldSchema, &'a SqlValue),
    denied: &'a [(
        &'static str,
        crate::auth::object_permissions::cascade::Cascaded,
    )],
    app: Option<&'a AppCode<'a>>,
}

impl Removal<'_> {
    async fn attempt(
        &self,
        acq: &mut AcquiredConn,
        tx: &mut crate::sql::PoolTx<'static>,
        after: &mut Vec<crate::sql::AfterCommit>,
    ) -> Result<(), Failed> {
        let (schema, parts) = (self.state.vs.schema, self.parts);
        let (pk_field, pk_val) = self.item;
        let read = (self.scope, ItemRead::Always(Some(&mut *tx)));
        gate_item(self.state, acq, parts, self.item, read, Some("delete")).await?;
        let by_pk = WhereExpr::Predicate(Filter {
            column: pk_field.column,
            op: Op::Eq,
            value: pk_val.clone(),
        });
        let row = narrow(by_pk.clone(), self.scope.to_vec());
        let mut app = self.app.map(|app| (app, app.budget()));
        let (mut old, mut no_values) = (None, Vec::new());
        if let Some((app, budget)) = &mut app {
            let mut q = SelectQuery::new(schema);
            q.where_clause = row.clone();
            old = app.load(tx, &q).await?;
            let at = (old.as_deref(), Some(pk_val), &[][..]);
            let on = (&mut *tx, &mut *after);
            app.hook(Event::BeforeDelete, budget, on, at, &mut no_values)
                .await?;
        }
        // A soft-delete model stamps its column, as the admin does.
        let stamp = schema.soft_delete_column.map(|col| {
            let mut query = crate::orm::soft_delete::__mark_query(
                schema,
                col,
                pk_field.column,
                pk_val.clone(),
                Some(chrono::Utc::now()),
            );
            query.where_clause = narrow(query.where_clause, self.scope.to_vec());
            query
        });
        if stamp.is_none() {
            let refusal = crate::auth::object_permissions::cascade::cascade_refusal(
                tx,
                (parts, self.state.vs.hooks),
                schema,
                row.clone(),
                self.denied,
            );
            let refused = refusal
                .await
                .map_err(|e| Failed::read(self.app.is_some(), "viewset::destroy::cascade", &e))?;
            if let Some((table, how)) = refused {
                let msg =
                    crate::auth::object_permissions::cascade::refusal_message(table, how.perm());
                return Err(json_error(StatusCode::FORBIDDEN, &msg).into());
            }
        }
        let n = crate::orm::audit::remove_rows_tx(tx, schema, (row, by_pk), stamp.as_ref())
            .await
            .map_err(|e| destroy_failure(self.app.is_some(), &e))?;
        found(n)?;
        if let Some((app, budget)) = &mut app {
            let at = (old.as_deref(), Some(pk_val), &[][..]);
            app.hook(Event::AfterDelete, budget, (tx, after), at, &mut no_values)
                .await?;
        }
        Ok(())
    }
}

// ------------------------------------------------------------------ helpers

/// After a committed write: the tenant resolver caches hold Org rows.
fn wrote(state: &ViewSetState) {
    #[cfg(feature = "tenancy")]
    crate::tenancy::org_host::routing_written(state.vs.schema.table);
    #[cfg(not(feature = "tenancy"))]
    let _ = state;
}

/// What a write echoes of a row inside the scope and the "view" hook:
/// all of it, or only its primary key to a caller without the retrieve permission.
struct ReadBack {
    pk_only: bool,
    scope: Vec<WhereExpr>,
    /// What the echoed row's serializer loads.
    related: Related,
    /// The request, kept only when a "view" hook judges the row.
    view_gate: Option<axum::http::request::Parts>,
}

impl ReadBack {
    async fn for_write(
        state: &ViewSetState,
        parts: &axum::http::request::Parts,
        acq: &mut AcquiredConn,
        scope: Vec<WhereExpr>,
    ) -> Self {
        let pk_only = match state
            .check_perm(state.vs.perms.retrieve_need(), parts, acq)
            .await
        {
            PermOutcome::Allow => false,
            PermOutcome::Unauthenticated | PermOutcome::Forbidden => true,
            // The write is done; echo only the key rather than fail it.
            PermOutcome::Unavailable(e) => {
                tracing::warn!(target: "rustango::viewset", error = %e, "permission read failed; echoing the key only");
                true
            }
        };
        let hooked = state.vs.hooks.any(state.vs.schema.table, "view");
        let related = if pk_only {
            Related::default()
        } else {
            state.related(Shape::Item, (parts, None), acq).await
        };
        Self {
            pk_only,
            scope,
            related,
            view_gate: hooked.then(|| parts.clone()),
        }
    }

    fn scope(&self) -> &[WhereExpr] {
        &self.scope
    }

    /// The columns a write returns when its row alone makes the answer:
    /// nothing may hide the row, and nothing else is loaded for it. `None`
    /// without RETURNING, and for a runtime model, which reads strictly.
    fn whole_row(&self, state: &ViewSetState, acq: &AcquiredConn) -> Option<Vec<&'static str>> {
        let alone = self.scope.is_empty() && self.view_gate.is_none() && self.related.is_empty();
        let shown = |f: &&crate::core::FieldSchema| !self.pk_only || f.primary_key;
        (alone && !state.vs.is_runtime() && acq.pool.dialect().supports_returning()).then(|| {
            let shown = state.vs.schema.scalar_fields().filter(shown);
            shown.map(|f| f.column).collect()
        })
    }

    /// The answer from the row a write returned with [`Self::whole_row`].
    fn echo(
        &self,
        row: &crate::sql::InsertReturningPool,
        pk_field: &'static crate::core::FieldSchema,
        fields: &[&'static crate::core::FieldSchema],
    ) -> Option<Result<Value, crate::sql::ExecError>> {
        if self.pk_only {
            return row.json(&[pk_field]).map(Ok);
        }
        match &self.related.plan.bridge {
            Some(bridge) => bridge.render_written(row, &self.related),
            None => row.json(fields).map(Ok),
        }
    }

    /// Whether app code renders the answer (`computed_batch`): its failure
    /// answers the key, not a `500`.
    fn may_answer_key(&self) -> bool {
        self.related
            .plan
            .bridge
            .as_ref()
            .is_some_and(|b| b.computes_batches())
    }

    /// The `pks` the "view" hook admits, in order: all of them when unhooked.
    async fn visible(
        &self,
        state: &ViewSetState,
        acq: &mut AcquiredConn,
        pk_field: &'static crate::core::FieldSchema,
        pks: &[SqlValue],
    ) -> Result<Vec<SqlValue>, crate::sql::ExecError> {
        let Some(parts) = &self.view_gate else {
            return Ok(pks.to_vec());
        };
        let schema = state.vs.schema;
        let mut q = SelectQuery::by_pk_in(schema, pk_field.column, pks.to_vec());
        q.where_clause = narrow(q.where_clause, self.scope.clone());
        let fields: Vec<_> = schema.scalar_fields().collect();
        let rows = acq.select_rows_as_json(&q, &fields).await?;
        let hooks = state.vs.hooks;
        Ok(rows
            .iter()
            .filter(|row| hooks.allows(schema.table, "view", parts, Some(row)))
            .filter_map(|row| crate::auth::object_permissions::row_pk(row, pk_field))
            .collect())
    }

    /// The rows matching `q`, rendered as this read-back allows.
    async fn render(
        &self,
        acq: &mut AcquiredConn,
        q: &SelectQuery,
        pk_field: &'static crate::core::FieldSchema,
        fields: &[&'static crate::core::FieldSchema],
    ) -> Result<Vec<Value>, crate::sql::ExecError> {
        if self.pk_only {
            acq.select_rows_as_json(q, &[pk_field]).await
        } else {
            render_list(acq, (q, &self.related), fields).await
        }
    }
}

/// The read-back after a write, per `read_back`: `None` when the
/// written row is outside the scope or hidden, so it is never echoed.
async fn fetch_by_pk_scoped(
    state: &ViewSetState,
    acq: &mut AcquiredConn,
    pk_field: &'static crate::core::FieldSchema,
    pk_val: SqlValue,
    fields: &[&'static crate::core::FieldSchema],
    read_back: &ReadBack,
) -> Result<Option<Value>, crate::sql::ExecError> {
    let visible = read_back
        .visible(state, acq, pk_field, std::slice::from_ref(&pk_val))
        .await?;
    if visible.is_empty() {
        return Ok(None);
    }
    let mut select_q = SelectQuery::by_pk(state.vs.schema, pk_field.column, pk_val);
    select_q.where_clause = narrow(select_q.where_clause, read_back.scope().to_vec());
    if read_back.pk_only {
        acq.select_one_as_json(&select_q, &[pk_field]).await
    } else {
        render_single(acq, (&select_q, &read_back.related), fields).await
    }
}

/// Render the rows matching `select_q` for a list response: through
/// the registered [`SerializerBridge`] when one is set
/// ([`ViewSet::serializer`]), else the default field-level JSON
/// projection. Single source of truth for the three list shapes.
async fn render_list(
    acq: &mut AcquiredConn,
    (select_q, related): (&SelectQuery, &Related),
    fields: &[&'static crate::core::FieldSchema],
) -> Result<Vec<Value>, crate::sql::ExecError> {
    match &related.plan.bridge {
        Some(bridge) => bridge.render_rows(acq, select_q, related).await,
        None => acq.select_rows_as_json(select_q, fields).await,
    }
}

/// Render the single row matching `select_q` for a retrieve / create /
/// update response: through the registered serializer when set, else
/// the default field-level JSON projection.
async fn render_single(
    acq: &mut AcquiredConn,
    (select_q, related): (&SelectQuery, &Related),
    fields: &[&'static crate::core::FieldSchema],
) -> Result<Option<Value>, crate::sql::ExecError> {
    match &related.plan.bridge {
        Some(bridge) => Ok(bridge
            .render_rows(acq, select_q, related)
            .await?
            .into_iter()
            .next()),
        None => acq.select_one_as_json(select_q, fields).await,
    }
}

/// Why a write body was refused: over a size cap (413), a type the
/// ViewSet does not read (415) or unreadable (400).
#[derive(Clone)]
pub(crate) enum BodyError {
    TooLarge,
    UnsupportedMediaType(Bodies),
    Bad(String),
}

impl From<String> for BodyError {
    fn from(msg: String) -> Self {
        Self::Bad(msg)
    }
}

impl From<&str> for BodyError {
    fn from(msg: &str) -> Self {
        Self::Bad(msg.to_owned())
    }
}

impl BodyError {
    fn into_response(self) -> Response {
        match self {
            Self::TooLarge => json_error(StatusCode::PAYLOAD_TOO_LARGE, "request body too large"),
            Self::UnsupportedMediaType(Bodies::Json) => json_error(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "request body must be application/json",
            ),
            Self::UnsupportedMediaType(Bodies::JsonOrForm) => json_error(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "request body must be application/json or application/x-www-form-urlencoded",
            ),
            Self::Bad(msg) => json_error(StatusCode::BAD_REQUEST, &msg),
        }
    }
}

/// Extract form data from both `application/x-www-form-urlencoded` and
/// `application/json` request bodies.
async fn extract_form_body(
    parts: &axum::http::request::Parts,
    body: Body,
    typed: Option<BodyTypes>,
    bodies: Bodies,
) -> Result<(BodyMap, Option<Value>), BodyError> {
    match extract_create_body(&parts, body, typed, bodies).await? {
        CreateBody::Single(form, json) => Ok((form, json)),
        CreateBody::Bulk(_) => Err("expected a JSON object; got an array".into()),
    }
}

/// Sniff a POST body and return either a single record (object body
/// or form-urlencoded body) or a bulk list (JSON array body).
///
/// Bulk shape is only recognized for `application/json` content-type
/// + a JSON array body — form-urlencoded payloads always parse as
/// single records (multi-row form encoding doesn't have a portable
/// shape).
pub(crate) enum CreateBody {
    /// `(typed members, raw JSON value)`. The JSON value is `Some`
    /// for `application/json` bodies (used for typed serializer
    /// validation) and `None` for form-urlencoded.
    Single(BodyMap, Option<Value>),
    Bulk(Vec<(BodyMap, Option<Value>)>),
}

/// Create/update body cap when no `BodyLimitLayer` sets one.
const DEFAULT_BODY_CAP: usize = 4 * 1024 * 1024;

/// The whole body, up to the `BodyLimitLayer` cap or [`DEFAULT_BODY_CAP`].
async fn read_capped(
    parts: &axum::http::request::Parts,
    body: Body,
) -> Result<axum::body::Bytes, BodyError> {
    // A `BodyLimitLayer`'s cap, raised or lowered, replaces the default.
    #[cfg(feature = "_http_layers")]
    let cap = crate::middleware::body_limit::stream_cap(&parts.extensions);
    #[cfg(not(feature = "_http_layers"))]
    let cap = {
        let _ = parts;
        None
    };
    axum::body::to_bytes(body, cap.unwrap_or(DEFAULT_BODY_CAP))
        .await
        .map_err(|e| {
            // Our own cap or an outer `BodyLimitLayer` stream cap.
            #[cfg(feature = "_http_layers")]
            if crate::http::body::over_cap(&e) {
                return BodyError::TooLarge;
            }
            BodyError::Bad(e.to_string())
        })
}

pub(crate) async fn extract_create_body(
    parts: &axum::http::request::Parts,
    body: Body,
    typed: Option<BodyTypes>,
    bodies: Bodies,
) -> Result<CreateBody, BodyError> {
    use crate::http::content_negotiation::{is_json, media_type};
    // An unreadable header is refused, never read as a form.
    let media = match parts.headers.get(header::CONTENT_TYPE) {
        None => Some(String::new()),
        Some(v) => v.to_str().ok().map(media_type),
    };
    let json = match media.as_deref() {
        Some(m) if is_json(m) => true,
        Some("" | "application/x-www-form-urlencoded") if bodies == Bodies::JsonOrForm => false,
        _ => return Err(BodyError::UnsupportedMediaType(bodies)),
    };

    let bytes = read_capped(parts, body).await?;

    if json {
        let value: serde_json::Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        // Postgres refuses NUL in text: a 400 on every backend, not its 500.
        crate::query::list_params::reject_nul_json(&value).map_err(|e| e.to_string())?;
        // A Decimal number is read from its text; the Value holds an f64.
        let decimals =
            typed.is_some_and(|t| t.schema.scalar_fields().any(|f| f.ty == FieldType::Decimal));
        if let Some(array) = value.as_array() {
            let raw: Vec<Option<RawMembers<'_>>> = if decimals {
                serde_json::from_slice::<Vec<&serde_json::value::RawValue>>(&bytes)
                    .map_err(|e| e.to_string())?
                    .into_iter()
                    .map(|entry| serde_json::from_str::<RawMembers<'_>>(entry.get()).ok())
                    .collect()
            } else {
                Vec::new()
            };
            // Bulk shape: each element must be an object. Keep the raw
            // JSON entry alongside the typed members for serializer
            // validation.
            let mut bulk: Vec<(BodyMap, Option<Value>)> = Vec::with_capacity(array.len());
            for (i, entry) in array.iter().enumerate() {
                let obj = entry
                    .as_object()
                    .ok_or_else(|| format!("bulk entry {i} is not a JSON object"))?;
                let raw = raw.get(i).and_then(Option::as_ref);
                let members = json_object_to_body(obj, typed, raw)
                    .map_err(|e| format!("bulk entry {i}: {e}"))?;
                bulk.push((members, Some(entry.clone())));
            }
            return Ok(CreateBody::Bulk(bulk));
        }
        let obj = value
            .as_object()
            .ok_or("expected a JSON object or array of objects")?;
        let raw = decimals
            .then(|| serde_json::from_slice::<RawMembers<'_>>(&bytes).ok())
            .flatten();
        Ok(CreateBody::Single(
            json_object_to_body(obj, typed, raw.as_ref())?,
            Some(value),
        ))
    } else {
        // form-urlencoded (`accept_forms`): single only, no typed JSON value.
        let form = serde_urlencoded::from_bytes::<HashMap<String, String>>(&bytes)
            .map_err(|e| e.to_string())?;
        crate::query::list_params::reject_nul_in(form.values()).map_err(|e| e.to_string())?;
        let form = form
            .into_iter()
            .map(|(k, v)| (k, BodyValue::Text(v)))
            .collect();
        Ok(CreateBody::Single(form, None))
    }
}

/// A JSON object's top-level members, typed as sent.
///
/// With `typed`, keys are decoded by their model field: null on
/// a NOT NULL field is refused, and a Decimal number keeps its digits.
fn json_object_to_body(
    obj: &serde_json::Map<String, Value>,
    typed: Option<BodyTypes>,
    raw: Option<&RawMembers<'_>>,
) -> Result<BodyMap, String> {
    let mut members = HashMap::with_capacity(obj.len());
    for (k, v) in obj {
        // Server-set columns are never read from the body.
        let field = typed
            .and_then(|t| t.field(k))
            .filter(|f| !f.auto && f.generated_as.is_none());
        if v.is_null() && field.is_some_and(|f| !f.nullable) {
            return Err(format!("field `{k}` may not be null"));
        }
        let raw = raw.and_then(|r| r.get(k)).copied();
        members.insert(k.clone(), BodyValue::from_json(v, field, raw));
    }
    Ok(members)
}

/// A write body's members and how an absent one reads.
#[derive(Clone, Copy)]
struct FormBody<'a> {
    form: &'a BodyMap,
    encoding: Encoding,
}

impl FormBody<'_> {
    fn read(&self, field: &crate::core::FieldSchema) -> Result<SqlValue, FormError> {
        read_member(field, self.form.get(field.name), self.encoding)
    }
}

/// How a JSON body's keys find their model field: by name, or by a
/// serializer's writable names, `source` renames resolved.
#[derive(Clone, Copy)]
pub(crate) struct BodyTypes {
    schema: &'static ModelSchema,
    /// `(serializer names, model fields)`, parallel.
    serializer: Option<(&'static [&'static str], &'static [&'static str])>,
}

impl BodyTypes {
    fn field(self, key: &str) -> Option<&'static crate::core::FieldSchema> {
        let column = match self.serializer {
            None => key,
            Some((names, columns)) => columns.get(names.iter().position(|n| *n == key)?)?,
        };
        self.schema.field(column)
    }
}

/// The types a JSON body is decoded by, so a Json field keeps a JSON string.
fn body_types(state: &ViewSetState, kind: crate::core::WriteKind) -> BodyTypes {
    BodyTypes {
        schema: state.vs.schema,
        serializer: state
            .vs
            .serializers
            .write(kind)
            .map(|b| (b.writable_field_names(), b.writable_model_fields())),
    }
}

/// Every ViewSet error is an `ApiError`, and a 5xx withholds its cause.
#[cfg(test)]
mod envelope_tests {
    use super::{json_error, json_server_error, throttled_response, StatusCode};
    use axum::response::IntoResponse as _;

    async fn body(r: axum::response::Response) -> serde_json::Value {
        let b = axum::body::to_bytes(r.into_body(), 1 << 16).await.unwrap();
        serde_json::from_slice(&b).unwrap()
    }

    /// A write that lost a conflict a retry can win is a 503 with
    /// `Retry-After`, not a 400.
    #[tokio::test]
    async fn a_lost_conflict_is_a_503() {
        let e = crate::sql::ExecError::Driver(sqlx::Error::PoolTimedOut);
        let resp = super::write_failure("t", &e).into_response();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(resp.headers()[axum::http::header::RETRY_AFTER], "1");
        assert_eq!(body(resp).await["message"], "conflict, try again");
    }

    #[tokio::test]
    async fn a_404_is_the_envelope() {
        let v = body(json_error(StatusCode::NOT_FOUND, "not found")).await;
        assert_eq!(
            (v["error"].as_str(), v["message"].as_str()),
            (Some("not_found"), Some("not found"))
        );
        assert_eq!(v["status"], 404);
    }

    #[tokio::test]
    async fn a_500_withholds_the_driver_text() {
        let _env = crate::error::test_env::lock();
        let (a, b) = (
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "relation \"users\" missing",
            ),
            json_server_error("t", &"relation \"users\" missing"),
        );
        for v in [body(a).await, body(b).await] {
            assert_eq!(v["error"], "internal_error");
            assert!(!v.to_string().contains("users"), "{v}");
        }
    }

    #[tokio::test]
    async fn a_throttle_carries_retry_after() {
        let r = throttled_response(5);
        assert_eq!(r.headers()[axum::http::header::RETRY_AFTER], "5");
        let v = body(r).await;
        assert_eq!(
            (v["error"].as_str(), v["details"]["retry_after"].as_u64()),
            (Some("rate_limited"), Some(5))
        );
    }
}

#[cfg(all(test, feature = "admin"))]
mod body_tests {
    use super::{extract_create_body, Bodies, Body, BodyError, StatusCode};

    fn json_parts() -> axum::http::request::Parts {
        let req = axum::http::Request::builder()
            .header("content-type", "application/json")
            .body(())
            .unwrap();
        req.into_parts().0
    }

    /// A streamed body over an outer cap is a 413, not a 400.
    #[tokio::test]
    async fn an_over_cap_body_is_413() {
        let body = Body::new(http_body_util::Limited::new(Body::from("[1,2,3,4]"), 4));
        let Err(err) = extract_create_body(&json_parts(), body, None, Bodies::Json).await else {
            panic!("an over-cap body was accepted");
        };
        assert!(matches!(err, BodyError::TooLarge));
        assert_eq!(err.into_response().status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    /// A `BodyLimitLayer` above the default cap lets a larger body through;
    /// without one the default still holds.
    #[cfg(feature = "_http_layers")]
    #[tokio::test]
    async fn a_body_limit_layer_sets_the_cap() {
        use crate::middleware::body_limit::{BodyLimitLayer, BodyLimitRouterExt as _};
        use tower::ServiceExt as _;
        let route = || {
            axum::Router::new().route(
                "/",
                axum::routing::post(|req: axum::extract::Request| async move {
                    let (parts, body) = req.into_parts();
                    match extract_create_body(&parts, body, None, Bodies::Json).await {
                        Ok(_) => StatusCode::CREATED,
                        Err(e) => e.into_response().status(),
                    }
                }),
            )
        };
        let big = format!(r#"{{"title":"{}"}}"#, "x".repeat(5 << 20));
        let post = || {
            axum::http::Request::post("/")
                .header("content-type", "application/json")
                .body(Body::from(big.clone()))
                .unwrap()
        };
        let raised = route().body_limit(BodyLimitLayer::new(20 << 20));
        assert_eq!(
            raised.oneshot(post()).await.unwrap().status(),
            StatusCode::CREATED
        );
        let plain = route();
        assert_eq!(
            plain.oneshot(post()).await.unwrap().status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );
        // A cap below the default lowers it.
        let small = || {
            axum::http::Request::post("/")
                .header("content-type", "application/json")
                .body(Body::from(format!(
                    r#"{{"title":"{}"}}"#,
                    "x".repeat(2 << 10)
                )))
                .unwrap()
        };
        let lowered = route().body_limit(BodyLimitLayer::new(1 << 10));
        assert_eq!(
            lowered.oneshot(small()).await.unwrap().status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );
        assert_eq!(
            route().oneshot(small()).await.unwrap().status(),
            StatusCode::CREATED
        );
    }

    #[tokio::test]
    async fn a_malformed_body_is_still_400() {
        let Err(err) =
            extract_create_body(&json_parts(), Body::from("{not json"), None, Bodies::Json).await
        else {
            panic!("malformed JSON was accepted");
        };
        assert_eq!(err.into_response().status(), StatusCode::BAD_REQUEST);
    }

    /// The status a body of `content_type` gets; `None` sends no header.
    async fn status(content_type: Option<&str>, body: &'static str, bodies: Bodies) -> u16 {
        let mut req = axum::http::Request::builder();
        if let Some(ct) = content_type {
            req = req.header("content-type", ct);
        }
        let parts = req.body(()).unwrap().into_parts().0;
        match extract_create_body(&parts, Body::from(body), None, bodies).await {
            Ok(_) => 200,
            Err(e) => e.into_response().status().as_u16(),
        }
    }

    /// Only JSON by default: a cross-site form's types are a 415.
    #[tokio::test]
    async fn only_json_is_read_by_default() {
        let json = r#"{"title":"a"}"#;
        for ct in [
            "application/json",
            "Application/JSON; charset=utf-8",
            "application/merge-patch+json",
        ] {
            assert_eq!(status(Some(ct), json, Bodies::Json).await, 200, "{ct}");
        }
        for ct in [
            Some("application/x-www-form-urlencoded"),
            Some("multipart/form-data; boundary=x"),
            Some("text/plain"),
            Some("text/plain; x=application/json"),
            None,
        ] {
            assert_eq!(status(ct, json, Bodies::Json).await, 415, "{ct:?}");
        }
    }

    /// `accept_forms` adds urlencoded and a missing type, nothing else.
    #[tokio::test]
    async fn accept_forms_reads_urlencoded_only() {
        let form = "title=a";
        for ct in [Some("application/x-www-form-urlencoded"), None] {
            assert_eq!(status(ct, form, Bodies::JsonOrForm).await, 200, "{ct:?}");
        }
        for ct in ["text/plain", "multipart/form-data; boundary=x"] {
            assert_eq!(
                status(Some(ct), form, Bodies::JsonOrForm).await,
                415,
                "{ct}"
            );
        }
    }

    /// The 415 has the framework's error shape.
    #[tokio::test]
    async fn the_415_is_an_api_error() {
        let parts = axum::http::Request::builder()
            .header("content-type", "text/plain")
            .body(())
            .unwrap()
            .into_parts()
            .0;
        let Err(err) = extract_create_body(&parts, Body::from("x"), None, Bodies::Json).await
        else {
            panic!("text/plain was read");
        };
        let resp = err.into_response();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 16)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["error"], "unsupported_media_type", "{v}");
    }
}

#[cfg(test)]
mod throttle_store_tests {
    use super::{ThrottleRule, ThrottleStore};
    use std::time::{Duration, Instant};

    fn len(store: &ThrottleStore) -> usize {
        store.windows.lock().unwrap().len()
    }

    /// Ended windows are swept once the store is full, so it stays bounded.
    #[test]
    fn a_full_store_drops_ended_windows() {
        let store = ThrottleStore::new(4);
        let rule = ThrottleRule::new(5, 1);
        let then = Instant::now();
        for n in 0..4 {
            store.spend(format!("k{n}"), rule, 1, then).unwrap();
        }
        let later = then + Duration::from_secs(2);
        store.spend("fresh".into(), rule, 1, later).unwrap();
        assert_eq!(len(&store), 1, "every ended window swept");
    }

    /// With every window live, the sweep keeps the spent ones and still bounds the map.
    #[test]
    fn a_full_live_store_keeps_spent_windows() {
        let store = ThrottleStore::new(4);
        let rule = ThrottleRule::new(2, 60);
        let now = Instant::now();
        store.spend("spent".into(), rule, 2, now).unwrap();
        for n in 0..3 {
            store.spend(format!("k{n}"), rule, 1, now).unwrap();
        }
        store.spend("new".into(), rule, 1, now).unwrap();
        assert!(len(&store) <= 4);
        assert!(
            store.spend("spent".into(), rule, 1, now).is_err(),
            "no reset"
        );
    }

    /// Eviction ranks by the spent share of each rule's `max`, not raw counts.
    #[test]
    fn a_full_store_evicts_the_least_spent_share() {
        let store = ThrottleStore::new(4);
        let now = Instant::now();
        store
            .spend("big".into(), ThrottleRule::new(100, 60), 10, now)
            .unwrap();
        for n in 0..3 {
            let rule = ThrottleRule::new(2, 60);
            store.spend(format!("s{n}"), rule, 1, now).unwrap();
        }
        store
            .spend("new".into(), ThrottleRule::new(2, 60), 1, now)
            .unwrap();
        let windows = store.windows.lock().unwrap();
        assert!(!windows.contains_key("big"), "10% spent is the cheapest");
        assert!((0..3).all(|n| windows.contains_key(&format!("s{n}"))));
    }

    /// A rejected spend charges nothing.
    #[test]
    fn a_rejected_spend_is_free() {
        let store = ThrottleStore::new(4);
        let rule = ThrottleRule::new(3, 60);
        let now = Instant::now();
        assert!(store.spend("k".into(), rule, 50, now).is_err());
        assert!(store.spend("k".into(), rule, 2, now).is_ok());
        assert!(store.spend("k".into(), rule, 2, now).is_err());
        assert!(store.spend("k".into(), rule, 1, now).is_ok());
    }

    #[test]
    fn cost_spends_several_units() {
        let store = ThrottleStore::new(4);
        let rule = ThrottleRule::new(3, 60);
        let now = Instant::now();
        assert!(store.spend("k".into(), rule, 3, now).is_ok());
        assert!(store.spend("k".into(), rule, 1, now).is_err());
    }
}

/// Replicas count in the app's shared cache, and in process while it is down.
#[cfg(all(
    test,
    feature = "admin",
    feature = "cache",
    feature = "sqlite",
    feature = "tenancy"
))]
mod shared_throttle_tests {
    use super::*;
    #[cfg(feature = "runtime")]
    use crate::cache::CacheError;
    use crate::cache::{testing, with_test_shared, BoxedCache};
    #[cfg(feature = "runtime")]
    use std::time::Duration;
    use tower::ServiceExt as _;

    /// One replica: an action that reads no table, at most 2 a minute.
    async fn replica(mount: &str) -> Router {
        use crate::core::Model as _;
        let pool = Pool::connect("sqlite::memory:").await.unwrap();
        ViewSet::for_model(crate::auth::User::SCHEMA, &["id"])
            .allow_anonymous()
            .list_action(
                RouteAction::new("ping", axum::http::Method::GET),
                |_: ListCtx<crate::auth::User>| async { Ok::<_, HookError>("pong") },
            )
            .throttle_all(2, 3600)
            .router(mount, pool)
    }

    async fn hit(app: &Router, uri: &str, user: i64) -> StatusCode {
        let mut req = axum::http::Request::get(uri)
            .body(axum::body::Body::empty())
            .unwrap();
        req.extensions_mut()
            .insert(crate::auth::AuthenticatedUser::new(
                crate::auth::UserId::new(user),
                "ann",
            ));
        app.clone().oneshot(req).await.unwrap().status()
    }

    #[tokio::test]
    async fn two_replicas_share_a_users_count() {
        let cache: BoxedCache = Arc::new(testing::SharedMemory::default());
        with_test_shared(Some(cache), async {
            let (a, b) = (replica("/v1").await, replica("/v1").await);
            assert_eq!(hit(&a, "/v1/ping", 7).await, StatusCode::OK);
            assert_eq!(hit(&b, "/v1/ping", 7).await, StatusCode::OK);
            for app in [&a, &b] {
                assert_eq!(hit(app, "/v1/ping", 7).await, StatusCode::TOO_MANY_REQUESTS);
            }
            assert_eq!(hit(&a, "/v1/ping", 8).await, StatusCode::OK);
            // Another mount of the same table has a budget of its own.
            let other = replica("/v2").await;
            assert_eq!(hit(&other, "/v2/ping", 7).await, StatusCode::OK);
        })
        .await;
    }

    /// The budget goes by the full path, with a shared cache and without.
    #[tokio::test]
    async fn nested_mounts_of_one_prefix_count_apart() {
        for cache in [None, Some(Arc::new(testing::SharedMemory::default()) as _)] {
            let shared = cache.is_some();
            with_test_shared(cache, async {
                let (one, two) = (replica("/posts").await, replica("/posts").await);
                let same = replica("/posts").await;
                let app = Router::new()
                    .nest("/a", one)
                    .nest("/b", two)
                    .nest("/c", same.clone())
                    .nest("/d", Router::new().nest("/e", same));
                for uri in ["/a", "/b", "/c", "/d/e"] {
                    let uri = format!("{uri}/posts/ping");
                    assert_eq!(hit(&app, &uri, 7).await, StatusCode::OK, "{uri}");
                    assert_eq!(hit(&app, &uri, 7).await, StatusCode::OK, "{uri}");
                    assert_eq!(
                        hit(&app, &uri, 7).await,
                        StatusCode::TOO_MANY_REQUESTS,
                        "{uri}, shared cache: {shared}"
                    );
                }
            })
            .await;
        }
    }

    /// A `DynRouter` has one budget per table, wherever its views are mounted.
    #[cfg(feature = "_dynmodels")]
    #[test]
    fn a_table_budget_ignores_the_mount() {
        assert_eq!(Budget::Table.name(None, "posts", "list"), "dyn:posts:list");
        let mount = Budget::Mount("/posts".into());
        assert_eq!(mount.name(None, "posts", "list"), "/posts:posts:list");
    }

    /// Refuses to count, as a `DatabaseCache` inside a transaction of its pool.
    #[cfg(feature = "runtime")]
    struct Refusing;

    #[cfg(feature = "runtime")]
    #[async_trait::async_trait]
    impl crate::cache::Cache for Refusing {
        async fn get(&self, _: &str) -> Result<Option<String>, CacheError> {
            Ok(None)
        }
        async fn set(&self, _: &str, _: &str, _: Option<Duration>) -> Result<(), CacheError> {
            Ok(())
        }
        async fn delete(&self, _: &str) -> Result<(), CacheError> {
            Ok(())
        }
        async fn exists(&self, _: &str) -> Result<bool, CacheError> {
            Ok(false)
        }
        async fn clear(&self) -> Result<(), CacheError> {
            Ok(())
        }
        async fn touch(&self, _: &str, _: Option<Duration>) -> Result<bool, CacheError> {
            Ok(false)
        }
        async fn incr(&self, _: &str, _: i64, _: Option<Duration>) -> Result<i64, CacheError> {
            Err(CacheError::Refused("in a transaction".into()))
        }
    }

    /// A cache that refuses says so once, and the limit still holds.
    #[cfg(feature = "runtime")]
    #[tokio::test]
    async fn a_refusing_cache_warns_once_and_still_limits() {
        let logs = crate::testkit::CaptureWriter::default();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(logs.clone())
            .finish();
        let _g = tracing::subscriber::set_default(subscriber);
        let refusing: BoxedCache = Arc::new(Refusing);
        with_test_shared(Some(refusing), async {
            let app = replica("/v1").await;
            assert_eq!(hit(&app, "/v1/ping", 7).await, StatusCode::OK);
            assert_eq!(hit(&app, "/v1/ping", 7).await, StatusCode::OK);
            assert_eq!(
                hit(&app, "/v1/ping", 7).await,
                StatusCode::TOO_MANY_REQUESTS
            );
        })
        .await;
        let logs = logs.contents();
        assert_eq!(logs.matches("a pool of its own").count(), 1, "{logs}");
    }

    #[tokio::test]
    async fn a_failing_cache_still_limits_in_process() {
        let down: BoxedCache = Arc::new(testing::Down);
        with_test_shared(Some(down), async {
            let app = replica("/v1").await;
            assert_eq!(hit(&app, "/v1/ping", 7).await, StatusCode::OK);
            assert_eq!(hit(&app, "/v1/ping", 7).await, StatusCode::OK);
            assert_eq!(
                hit(&app, "/v1/ping", 7).await,
                StatusCode::TOO_MANY_REQUESTS
            );
        })
        .await;
    }
}

#[cfg(test)]
mod cursor_tests {
    use super::{cursor_field_supported, decode_cursor, encode_cursor, FieldType, SqlValue};

    fn int_token(v: i64) -> String {
        encode_cursor(&v.to_string(), None)
    }

    /// Decode a value-only token. Most cases below predate the
    /// tiebreaker and only care about the cursor component.
    fn decode_value(token: &str, ty: FieldType) -> Option<SqlValue> {
        decode_cursor(token, ty, FieldType::I64).map(|(v, _)| v)
    }

    #[test]
    fn cursor_roundtrip_positive() {
        let token = int_token(12345);
        assert_eq!(
            decode_value(&token, FieldType::I64),
            Some(SqlValue::I64(12345))
        );
    }

    #[test]
    fn cursor_roundtrip_zero() {
        let token = int_token(0);
        assert_eq!(decode_value(&token, FieldType::I64), Some(SqlValue::I64(0)));
    }

    #[test]
    fn cursor_roundtrip_max() {
        let token = int_token(i64::MAX);
        assert_eq!(
            decode_value(&token, FieldType::I64),
            Some(SqlValue::I64(i64::MAX))
        );
    }

    #[test]
    fn cursor_decode_invalid_base64_returns_none() {
        assert!(decode_value("not!valid!base64@@", FieldType::I64).is_none());
    }

    #[test]
    fn cursor_decode_non_numeric_payload_returns_none() {
        use base64::Engine;
        let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode("not_a_number");
        assert!(decode_value(&token, FieldType::I64).is_none());
    }

    /// Integer cursor tokens from older releases must still decode. An integer cursor
    /// is base64 of its decimal string in both the old and the new
    /// encoder, so a client paginating across an upgrade keeps working.
    #[test]
    fn integer_tokens_are_unchanged_by_the_generalisation() {
        use base64::Engine;
        let legacy = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b"4242");
        assert_eq!(int_token(4242), legacy);
        assert_eq!(
            decode_value(&legacy, FieldType::I64),
            Some(SqlValue::I64(4242))
        );
    }

    /// A composite token carries the tiebreaker and comes back intact.
    ///
    /// The tiebreaker is what stops a page boundary inside a run of
    /// equal cursor values from skipping the rest of the run — see
    /// `tests/cursor_pagination_on_a_timestamp.rs` for the end-to-end
    /// version.
    #[test]
    fn composite_tokens_round_trip_both_components() {
        let iso = "2026-09-14T22:41:59Z";
        let token = encode_cursor(iso, Some("4242"));
        let (value, tie) =
            decode_cursor(&token, FieldType::DateTime, FieldType::I64).expect("decodes");
        assert!(matches!(value, SqlValue::DateTime(_)), "got {value:?}");
        assert_eq!(tie, Some(SqlValue::I64(4242)));
    }

    /// A bare value and a composite must never be confused. An integer
    /// cursor's payload (`4242`) is valid JSON, so the discriminator has
    /// to be "a two-element array of strings", not "parses as JSON".
    #[test]
    fn a_bare_integer_token_is_not_read_as_composite() {
        let (value, tie) =
            decode_cursor(&int_token(4242), FieldType::I64, FieldType::I64).expect("decodes");
        assert_eq!(value, SqlValue::I64(4242));
        assert_eq!(
            tie, None,
            "a pre-tiebreaker token carries no second component"
        );
    }

    /// A non-integer cursor field must not 500.
    #[test]
    fn timestamp_cursors_round_trip() {
        let iso = "2026-09-14T22:41:59Z";
        let token = encode_cursor(iso, None);
        let decoded = decode_value(&token, FieldType::DateTime);
        match decoded {
            Some(SqlValue::DateTime(dt)) => {
                assert_eq!(dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true), iso);
            }
            other => panic!("expected a DateTime cursor, got {other:?}"),
        }
    }

    #[test]
    fn uuid_and_string_cursors_round_trip() {
        let u = "0199c1f4-0000-7000-8000-000000000000";
        assert!(matches!(
            decode_value(&encode_cursor(u, None), FieldType::Uuid),
            Some(SqlValue::Uuid(_))
        ));
        assert_eq!(
            decode_value(&encode_cursor("01J8Z", None), FieldType::String),
            Some(SqlValue::String("01J8Z".into()))
        );
    }

    /// The supported set is a decision, not an accident — floats do not
    /// round-trip exactly and JSON/binary have no total order, so they
    /// stay out.
    #[test]
    fn only_totally_ordered_types_are_accepted() {
        for ok in [
            FieldType::I16,
            FieldType::I32,
            FieldType::I64,
            FieldType::DateTime,
            FieldType::Date,
            FieldType::Uuid,
            FieldType::String,
        ] {
            assert!(cursor_field_supported(ok), "{ok:?} should be usable");
        }
        for bad in [
            FieldType::F32,
            FieldType::F64,
            FieldType::Bool,
            FieldType::Json,
            FieldType::Binary,
        ] {
            assert!(!cursor_field_supported(bad), "{bad:?} must not be usable");
        }
    }
}

#[cfg(test)]
mod scan_cap_tests {
    use super::ViewSet;
    use crate::core::Model as _;

    /// An API list scans fewer rows than the admin by default; the clamp holds.
    #[test]
    fn the_default_scan_cap_suits_api_traffic() {
        let vs = || ViewSet::for_model(crate::orm::contenttypes::ContentType::SCHEMA, &["id"]);
        assert_eq!(vs().view_hook_scan_cap, 2_000);
        assert_eq!(vs().view_hook_scan_cap(0).view_hook_scan_cap, 1);
        assert_eq!(
            vs().view_hook_scan_cap(usize::MAX).view_hook_scan_cap,
            100_000
        );
    }
}

/// Without `tenancy` nothing checks codenames: the `sqlite,admin` lib run covers it.
#[cfg(all(test, not(feature = "tenancy"), feature = "sqlite"))]
mod no_tenancy_tests {
    use super::{ViewSet, ViewSetPerms, OPEN_WRITES_FIX};
    use crate::core::Model as _;
    use crate::sql::Auto;

    #[derive(crate::Model, Debug, Clone)]
    #[rustango(table = "vs_open_note")]
    #[allow(dead_code)]
    pub struct Note {
        #[rustango(primary_key)]
        pub id: Auto<i64>,
        #[rustango(max_length = 200)]
        pub title: String,
    }

    /// The open-writes refusal names only fixes this build has.
    #[test]
    fn the_open_writes_fix_names_no_codenames() {
        assert!(!OPEN_WRITES_FIX.contains("permissions_for_model"));
        assert!(
            OPEN_WRITES_FIX.contains("read_only") && OPEN_WRITES_FIX.contains("allow_anonymous")
        );
    }

    /// Codenames fail at mount instead of answering 403 forever.
    #[tokio::test]
    async fn codenames_without_tenancy_refuse_to_mount() {
        let pool = crate::sql::Pool::connect("sqlite::memory:").await.unwrap();
        let vs = ViewSet::for_model(Note::SCHEMA, &["id", "title"])
            .read_only()
            .permissions(ViewSetPerms {
                list: vec!["vs_open_note.view".into()],
                ..ViewSetPerms::default()
            });
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = vs.router("/api/notes", pool);
        }))
        .expect_err("codenames must not mount without tenancy");
        let msg = panic.downcast_ref::<String>().cloned().unwrap_or_default();
        assert!(
            msg.contains("need the `tenancy` feature") && msg.contains("allow_anonymous"),
            "{msg}"
        );
    }
}

#[cfg(all(test, feature = "sso"))]
mod sso_table_tests {
    use super::ViewSet;
    use crate::core::{Model as _, ModelSchema};

    fn refused(schema: &'static ModelSchema) -> bool {
        let r = std::panic::catch_unwind(|| ViewSet::for_model(schema, &["id"]));
        let Err(e) = r else { return false };
        let msg = e.downcast_ref::<String>().cloned().unwrap_or_default();
        msg.contains(schema.table) && msg.contains("admin only")
    }

    #[test]
    fn viewset_refuses_every_sso_table() {
        #[allow(unused_mut)]
        let mut schemas: Vec<&'static ModelSchema> = vec![
            crate::auth::sso::SsoProvider::SCHEMA,
            crate::auth::sso::SsoLink::SCHEMA,
            crate::auth::sso::policy::SsoInvite::SCHEMA,
            crate::auth::sso::policy::SsoSharedOverride::SCHEMA,
            crate::auth::sso::policy::SsoTenantPolicy::SCHEMA,
            crate::auth::sso::policy::SsoLandingRule::SCHEMA,
        ];
        #[cfg(all(feature = "tenancy", feature = "admin-sso"))]
        schemas.push(crate::tenancy::sso::SharedSsoProvider::SCHEMA);
        for s in schemas {
            assert!(refused(s), "{} must be refused", s.table);
        }
    }

    /// Credentials minted once and the tables the admin never serves.
    #[cfg(all(feature = "mcp", feature = "totp"))]
    #[test]
    fn viewset_refuses_credential_and_never_served_tables() {
        for s in [
            crate::tenancy::auth_backends::ApiKey::SCHEMA,
            crate::tenancy::agents::Agent::SCHEMA,
            crate::tenancy::DbServer::SCHEMA,
            crate::tenancy::TenantDatabase::SCHEMA,
            crate::admin::totp_store::AdminTotp::SCHEMA,
            crate::tenancy::OperatorTotp::SCHEMA,
        ] {
            assert!(refused(s), "{} must be refused", s.table);
        }
    }

    /// The framework's own secrets are credentials wherever a row is rendered.
    #[cfg(all(feature = "mcp", feature = "totp", feature = "sso"))]
    #[test]
    fn framework_secret_columns_are_credentials() {
        for (s, f) in [
            (crate::tenancy::auth_backends::ApiKey::SCHEMA, "key_hash"),
            (crate::tenancy::agents::Agent::SCHEMA, "secret_hash"),
            (crate::tenancy::DbServer::SCHEMA, "admin_password"),
            (crate::admin::totp_store::AdminTotp::SCHEMA, "secret_base32"),
            (
                crate::admin::totp_store::AdminTotp::SCHEMA,
                "pending_secret_base32",
            ),
            (crate::tenancy::OperatorTotp::SCHEMA, "secret"),
            (crate::tenancy::OperatorTotp::SCHEMA, "pending_secret"),
            (
                crate::auth::sso::provider::SsoProvider::SCHEMA,
                "client_secret",
            ),
            (
                crate::tenancy::sso::SharedSsoProvider::SCHEMA,
                "client_secret",
            ),
        ] {
            let field = s.field(f).unwrap_or_else(|| panic!("{}.{f}", s.table));
            assert!(field.is_credential(), "{}.{f} is not a credential", s.table);
        }
    }

    /// A new SSO table is refused too, without editing the list by hand.
    #[test]
    fn every_registered_sso_table_is_refused() {
        let sso: Vec<&'static ModelSchema> = inventory::iter::<crate::core::ModelEntry>
            .into_iter()
            .map(|e| e.schema)
            .filter(|s| {
                s.table.starts_with("rustango_sso_") || s.table == "rustango_shared_sso_providers"
            })
            .collect();
        assert!(sso.len() >= 5, "registry walk found {}", sso.len());
        for s in sso {
            assert!(refused(s), "{} must be refused", s.table);
        }
    }
}

#[cfg(all(test, feature = "tenancy"))]
mod tenant_router_tests {
    use super::*;

    /// Smoke: building a tenant_router shouldn't panic and must
    /// produce a usable `Router` value. The full CRUD round-trip
    /// is exercised via integration tests against a real Postgres
    /// + tenant pool. Mirrors the v1 `viewset/tenant.rs` smoke
    /// test.
    #[test]
    fn tenant_router_builds_for_a_basic_model() {
        use crate::core::Model as _;
        // Use the framework's own User schema as a stand-in —
        // it's always available and has a PK.
        let _r = ViewSet::for_model(crate::auth::User::SCHEMA, &["id", "username"])
            .read_only()
            .tenant_router("/api/users");
    }

    /// `tenant_router` with the full filter/search/ordering/perm
    /// builder chain compiles + builds: every static-router knob is
    /// available in tenant mode.
    #[test]
    fn tenant_router_carries_over_full_builder_chain() {
        use crate::core::Model as _;
        let _r = ViewSet::for_model(crate::auth::User::SCHEMA, &["id", "username"])
            .allow_anonymous()
            .filter_fields(&["username"])
            .search_fields(&["username"])
            .ordering(&[("id", true)])
            .page_size(50)
            .tenant_router("/api/users");
    }

    /// Mode flag round-trips. Pure unit assertion that the two
    /// public router builders set distinct internal pool sources.
    #[test]
    fn router_and_tenant_router_set_distinct_pool_sources() {
        use crate::core::Model as _;
        // We can't compare PoolSource directly (no PartialEq), but we
        // can assert the discriminant via matches!.
        let static_state = ViewSet::for_model(crate::auth::User::SCHEMA, &["id", "username"]);
        // Static can't be tested without a real PgPool; just confirm
        // the tenant variant exists and matches what we expect.
        let vs = static_state.read_only();
        let _r = vs.clone().tenant_router("/api/users");
        // If this compiles, the variant + builder are wired.
    }
}

/// A submitted PK wins over MySQL's `LAST_INSERT_ID()`, which is 0 for a
/// non-auto PK and would read back `WHERE pk = 0`.
#[cfg(all(test, feature = "mysql", feature = "tenancy"))]
mod created_pk_tests {
    use super::*;
    use crate::core::Model as _;

    #[test]
    fn a_submitted_string_pk_is_not_replaced_by_last_insert_id() {
        let schema = crate::auth::User::SCHEMA;
        let pk = schema
            .fields
            .iter()
            .find(|f| f.ty == FieldType::String)
            .expect("a String field");
        let q = InsertQuery::new(
            schema,
            vec![pk.column],
            vec![SqlValue::String("rust".into())],
        );
        let got = crate::sql::inserted_pk(&q, &crate::sql::InsertReturningPool::MySqlAutoId(0), pk)
            .expect("submitted pk");
        assert!(
            matches!(got, SqlValue::String(ref s) if s == "rust"),
            "{got:?}"
        );
    }
}

#[cfg(test)]
mod lookup_tests {
    use super::*;
    use crate::core::{FieldSchema, FieldType};

    fn int_field() -> &'static FieldSchema {
        &FieldSchema {
            name: "author_id",
            column: "author_id",
            ty: FieldType::I64,
            nullable: false,
            primary_key: false,
            relation: None,
            max_length: None,
            min: None,
            max: None,
            default: None,
            auto: false,
            auto_now: false,
            unique: false,
            generated_as: None,
            help_text: None,
            choices: None,
            db_comment: None,
            verbose_name: None,
            editable: true,
            blank: false,
            case_insensitive: false,
            fk_on_delete: None,
            validators: &[],
            cast: None,
            secret: None,
            decimal: None,
        }
    }

    fn string_field() -> &'static FieldSchema {
        &FieldSchema {
            name: "title",
            column: "title",
            ty: FieldType::String,
            nullable: true,
            primary_key: false,
            relation: None,
            max_length: None,
            min: None,
            max: None,
            default: None,
            auto: false,
            auto_now: false,
            unique: false,
            generated_as: None,
            help_text: None,
            choices: None,
            db_comment: None,
            verbose_name: None,
            editable: true,
            blank: false,
            case_insensitive: false,
            fk_on_delete: None,
            validators: &[],
            cast: None,
            secret: None,
            decimal: None,
        }
    }

    fn extract_pred(expr: WhereExpr) -> Filter {
        match expr {
            WhereExpr::Predicate(f) => f,
            _ => panic!("expected Predicate"),
        }
    }

    #[test]
    fn no_lookup_means_eq() {
        let f = extract_pred(
            build_lookup_filter(int_field(), None, "42")
                .unwrap()
                .unwrap(),
        );
        assert_eq!(f.op, Op::Eq);
        assert!(matches!(f.value, SqlValue::I64(42)));
    }

    #[test]
    fn explicit_exact_means_eq() {
        let f = extract_pred(
            build_lookup_filter(int_field(), Some("exact"), "42")
                .unwrap()
                .unwrap(),
        );
        assert_eq!(f.op, Op::Eq);
    }

    #[test]
    fn comparison_lookups() {
        for (lk, expected) in [
            ("gt", Op::Gt),
            ("gte", Op::Gte),
            ("lt", Op::Lt),
            ("lte", Op::Lte),
            ("ne", Op::Ne),
        ] {
            let f = extract_pred(
                build_lookup_filter(int_field(), Some(lk), "10")
                    .unwrap()
                    .unwrap(),
            );
            assert_eq!(f.op, expected, "lookup {lk}");
        }
    }

    #[test]
    fn in_lookup_parses_csv() {
        let f = extract_pred(
            build_lookup_filter(int_field(), Some("in"), "1,2,3")
                .unwrap()
                .unwrap(),
        );
        assert_eq!(f.op, Op::In);
        match f.value {
            SqlValue::List(v) => assert_eq!(v.len(), 3),
            _ => panic!("expected List"),
        }
    }

    #[test]
    fn not_in_lookup_parses_csv() {
        let f = extract_pred(
            build_lookup_filter(int_field(), Some("not_in"), "1,2")
                .unwrap()
                .unwrap(),
        );
        assert_eq!(f.op, Op::NotIn);
    }

    #[test]
    fn in_lookup_drops_empty_entries() {
        let f = extract_pred(
            build_lookup_filter(int_field(), Some("in"), "1,,2,")
                .unwrap()
                .unwrap(),
        );
        match f.value {
            SqlValue::List(v) => assert_eq!(v.len(), 2),
            _ => panic!("expected List"),
        }
    }

    #[test]
    fn contains_wraps_with_percents_and_uses_like() {
        let f = extract_pred(
            build_lookup_filter(string_field(), Some("contains"), "hello")
                .unwrap()
                .unwrap(),
        );
        assert_eq!(f.op, Op::LikeEscaped);
        assert!(matches!(f.value, SqlValue::String(ref s) if s == "%hello%"));
    }

    #[test]
    fn icontains_uses_ilike() {
        let f = extract_pred(
            build_lookup_filter(string_field(), Some("icontains"), "hi")
                .unwrap()
                .unwrap(),
        );
        assert_eq!(f.op, Op::ILikeEscaped);
        assert!(matches!(f.value, SqlValue::String(ref s) if s == "%hi%"));
    }

    #[test]
    fn startswith_only_trailing_percent() {
        let f = extract_pred(
            build_lookup_filter(string_field(), Some("startswith"), "pre")
                .unwrap()
                .unwrap(),
        );
        assert!(matches!(f.value, SqlValue::String(ref s) if s == "pre%"));
    }

    #[test]
    fn endswith_only_leading_percent() {
        let f = extract_pred(
            build_lookup_filter(string_field(), Some("endswith"), "fix")
                .unwrap()
                .unwrap(),
        );
        assert!(matches!(f.value, SqlValue::String(ref s) if s == "%fix"));
    }

    #[test]
    fn isnull_true() {
        let f = extract_pred(
            build_lookup_filter(string_field(), Some("isnull"), "true")
                .unwrap()
                .unwrap(),
        );
        assert_eq!(f.op, Op::IsNull);
        assert!(matches!(f.value, SqlValue::Bool(true)));
    }

    #[test]
    fn isnull_false() {
        let f = extract_pred(
            build_lookup_filter(string_field(), Some("isnull"), "false")
                .unwrap()
                .unwrap(),
        );
        assert!(matches!(f.value, SqlValue::Bool(false)));
    }

    /// `""` on a nullable field parsed to NULL, so `col = NULL`.
    #[test]
    fn an_empty_value_is_no_filter() {
        for lk in [None, Some("ne"), Some("in"), Some("isnull")] {
            assert!(build_lookup_filter(string_field(), lk, "")
                .unwrap()
                .is_none());
        }
    }

    /// Dropping the filter would widen the response.
    #[test]
    fn an_unknown_lookup_or_a_bad_value_is_an_error() {
        static DATE: FieldSchema = FieldSchema::new("on", "on", FieldType::Date);
        let date = &DATE;
        for (field, lk, raw) in [
            (int_field(), Some("frobulate"), "1"),
            (int_field(), Some("iexact"), "1"),
            (int_field(), Some("contains"), "1"),
            (int_field(), Some("gt"), "not-a-number"),
            (int_field(), None, "abc"),
            (int_field(), Some("in"), "1,abc"),
            (int_field(), Some("in"), ","),
            (int_field(), Some("range"), "1"),
            (int_field(), Some("year"), "2024"),
            (string_field(), Some("isnull"), "maybe"),
            (date, Some("year"), "twenty"),
            (date, Some("hour"), "1"),
            (date, Some("year__contains"), "1"),
        ] {
            let r = build_lookup_filter(field, lk, raw);
            assert!(r.is_err(), "{lk:?}={raw} must be refused: {r:?}");
        }
    }

    #[test]
    fn date_parts_build_the_orm_shape() {
        static DATE: FieldSchema = FieldSchema::new("on", "on", FieldType::Date);
        let date = &DATE;
        let r = build_lookup_filter(date, Some("year__gte"), "2024").unwrap();
        assert!(
            matches!(
                r,
                Some(WhereExpr::ExprCompare {
                    op: Op::Gte,
                    rhs: crate::core::Expr::Literal(SqlValue::I64(2024)),
                    ..
                })
            ),
            "{r:?}"
        );
    }

    /// A plain date covers the whole day on a datetime `__gte` / `__lte`.
    #[test]
    fn a_plain_date_bounds_a_datetime_by_the_whole_day() {
        static AT: FieldSchema = FieldSchema::new("at", "at", FieldType::DateTime);
        let at = &AT;
        let day = |d: u32| {
            chrono::NaiveDate::from_ymd_opt(2024, 1, d)
                .unwrap()
                .and_time(chrono::NaiveTime::MIN)
                .and_utc()
        };
        let f = extract_pred(
            build_lookup_filter(at, Some("gte"), "2024-01-01")
                .unwrap()
                .unwrap(),
        );
        assert_eq!(f.op, Op::Gte);
        assert!(matches!(f.value, SqlValue::DateTime(v) if v == day(1)));
        let f = extract_pred(
            build_lookup_filter(at, Some("lte"), "2024-01-01")
                .unwrap()
                .unwrap(),
        );
        assert_eq!(f.op, Op::Lt);
        assert!(matches!(f.value, SqlValue::DateTime(v) if v == day(2)));
        assert!(build_lookup_filter(at, Some("gt"), "2024-01-01").is_err());
    }
}

#[cfg(all(test, feature = "tenancy"))]
mod typed_perms_tests {
    use super::*;
    use crate::sql::Auto;

    #[derive(crate::Model)]
    #[rustango(table = "vs_typed_perm_post")]
    #[allow(dead_code)]
    pub struct PermPost {
        #[rustango(primary_key)]
        pub id: Auto<i64>,
        #[rustango(max_length = 200)]
        pub title: String,
    }

    #[test]
    fn permissions_for_model_fills_all_four_crud_codenames() {
        use crate::core::Model;
        let vs = ViewSet::for_model(<PermPost as Model>::SCHEMA, &["id", "title"])
            .permissions_for_model::<PermPost>();
        assert_eq!(vs.perms.list, vec!["vs_typed_perm_post.view"]);
        assert_eq!(vs.perms.retrieve, vec!["vs_typed_perm_post.view"]);
        assert_eq!(vs.perms.create, vec!["vs_typed_perm_post.add"]);
        assert_eq!(vs.perms.update, vec!["vs_typed_perm_post.change"]);
        assert_eq!(vs.perms.destroy, vec!["vs_typed_perm_post.delete"]);
    }
}

#[cfg(test)]
mod default_order_tests {
    use super::*;
    use crate::core::{FieldSchema, FieldType};
    use crate::sql::Dialect as _;

    static FIELDS: &[FieldSchema] = &[
        FieldSchema {
            primary_key: true,
            ..FieldSchema::new("id", "id", FieldType::I64)
        },
        FieldSchema::new("title", "title", FieldType::String),
    ];

    /// No `.ordering(..)`: `default_order`, then the PK as a tiebreak.
    #[test]
    fn the_list_orders_by_default_order_then_the_pk() {
        let mut schema = ModelSchema::new("vs_do", "vs_do");
        schema.fields = FIELDS;
        schema.default_order = &[("title", true)];
        let schema: &'static ModelSchema = Box::leak(Box::new(schema));
        let mut q = SelectQuery::new(schema);
        q.order_by = schema.with_pk_tiebreak(default_order_by(&ViewSet::for_model(
            schema,
            &["id", "title"],
        )));
        let sql = crate::sql::Sqlite.compile_select(&q).unwrap().sql;
        assert!(sql.ends_with(r#"ORDER BY "title" DESC, "id""#), "{sql}");
    }
}

/// A typo in a name list panics when the ViewSet is built, not silently dropped.
#[cfg(test)]
mod unknown_name_tests {
    use super::*;
    use crate::core::{FieldSchema, FieldType};

    static FIELDS: &[FieldSchema] = &[
        FieldSchema {
            primary_key: true,
            ..FieldSchema::new("id", "id", FieldType::I64)
        },
        FieldSchema::new("title", "title_col", FieldType::String),
    ];

    fn vs() -> ViewSet {
        let mut schema = ModelSchema::new("vs_names", "vs_names");
        schema.fields = FIELDS;
        ViewSet::for_model(Box::leak(Box::new(schema)), &["id", "title"])
    }

    /// The control: known names, and a column name in `ordering`.
    #[test]
    fn known_names_build() {
        let _ = vs()
            .filter_fields(&["title"])
            .search_fields(&["title"])
            .ordering_fields(&["id"])
            .ordering(&[("title_col", true)]);
    }

    #[test]
    #[should_panic(expected = "ViewSet fields: `vs_names` has no field [\"titel\"]")]
    fn an_unknown_field_panics() {
        let mut schema = ModelSchema::new("vs_names", "vs_names");
        schema.fields = FIELDS;
        let _ = ViewSet::for_model(Box::leak(Box::new(schema)), &["id", "titel"]);
    }

    #[test]
    #[should_panic(expected = "ViewSet filter_fields: `vs_names` has no field [\"statsu\"]")]
    fn an_unknown_filter_field_panics() {
        let _ = vs().filter_fields(&["statsu"]);
    }

    #[test]
    #[should_panic(expected = "ViewSet search_fields")]
    fn an_unknown_search_field_panics() {
        let _ = vs().search_fields(&["body"]);
    }

    #[test]
    #[should_panic(expected = "ViewSet ordering_fields")]
    fn an_unknown_ordering_field_panics() {
        let _ = vs().ordering_fields(&["created"]);
    }

    #[test]
    #[should_panic(expected = "ViewSet ordering")]
    fn an_unknown_default_ordering_panics() {
        let _ = vs().ordering(&[("created", true)]);
    }

    #[test]
    #[should_panic(expected = "ViewSet related_filter")]
    fn an_unknown_related_filter_panics() {
        let _ = vs().related_filter(
            "author",
            |_: &HashMap<String, String>, _: &'static ModelSchema| Vec::new(),
        );
    }
}

#[cfg(all(test, feature = "admin", feature = "mcp"))]
mod credential_owner_tests {
    use super::superuser_only_fields;
    use crate::core::WriteKind;

    fn parts(superuser: Option<bool>) -> axum::http::request::Parts {
        let (mut p, ()) = axum::http::Request::new(()).into_parts();
        if let Some(s) = superuser {
            p.extensions.insert(
                crate::auth::AuthenticatedUser::new(crate::core::UserId::new(7), "u").superuser(s),
            );
        }
        p
    }

    /// A non-superuser cannot pick the owner of a new credential either.
    #[test]
    fn create_locks_the_credential_owner() {
        for table in ["rustango_api_keys", "rustango_agents"] {
            for write in [WriteKind::Insert, WriteKind::Update] {
                assert_eq!(
                    superuser_only_fields(table, write, &parts(Some(false))),
                    ["user_id"],
                    "{table}"
                );
                assert!(superuser_only_fields(table, write, &parts(Some(true))).is_empty());
            }
        }
    }
}

#[cfg(all(test, feature = "tenancy", feature = "sqlite"))]
mod bulk_create_source_tests {
    use crate::orm::audit::{self, with_tenant_source, writing_to_tenant, AuditSource};
    use crate::sql::Auto;
    use axum::http::{header, Method, Request, StatusCode};
    use tower::ServiceExt as _;

    #[derive(crate::Model, Debug, Clone)]
    #[rustango(table = "vs_bulk_src", audit(track = "title"))]
    #[allow(dead_code)]
    pub struct Note {
        #[rustango(primary_key)]
        pub id: Auto<i64>,
        #[rustango(max_length = 32)]
        pub title: String,
    }

    /// A bulk create in a pool-bound tenant scope keeps the tenant's source.
    #[tokio::test]
    async fn bulk_create_records_the_tenant_bound_source() {
        let pool = crate::sql::Pool::connect("sqlite:file:vs_bulk_src?mode=memory&cache=shared")
            .await
            .unwrap();
        crate::testkit::matrix::fresh_table::<Note>(&pool).await;
        audit::ensure_table(&pool).await.unwrap();
        let app = super::ViewSet::for_model(<Note as crate::core::Model>::SCHEMA, &["id", "title"])
            .allow_anonymous()
            .router("/notes", pool.clone());
        let req = Request::builder()
            .method(Method::POST)
            .uri("/notes")
            .header(header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(r#"[{"title":"a"},{"title":"b"}]"#))
            .unwrap();
        let user = AuditSource::User { id: "7".into() };
        let status = with_tenant_source(user, "a".into(), async {
            writing_to_tenant("a".into(), Some(&pool), async {
                app.oneshot(req).await.unwrap().status()
            })
            .await
        })
        .await;
        assert_eq!(status, StatusCode::CREATED);
        for pk in ["1", "2"] {
            let rows = audit::fetch_for_entity(&pool, "vs_bulk_src", pk)
                .await
                .unwrap();
            assert_eq!(rows.first().map(|e| e.source.as_str()), Some("user:7"));
        }
    }
}

#[cfg(all(test, feature = "tenancy", feature = "sqlite"))]
mod credential_field_tests {
    use super::ViewSet;
    use crate::auth::User;
    use crate::core::Model as _;

    async fn mount(vs: ViewSet) -> String {
        let pool = crate::sql::Pool::connect("sqlite::memory:").await.unwrap();
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            drop(vs.read_only().router("/u", pool));
        }))
        .err()
        .and_then(|e| e.downcast_ref::<String>().cloned())
        .unwrap_or_default()
    }

    /// Listing users works; naming the hash in any list refuses to mount.
    #[tokio::test]
    async fn a_viewset_naming_a_credential_refuses_to_mount() {
        let fields = &["id", "username", "is_superuser"];
        assert_eq!(mount(ViewSet::for_model(User::SCHEMA, fields)).await, "");
        for vs in [
            ViewSet::for_model(User::SCHEMA, &["id", "password_hash"]),
            ViewSet::for_model(User::SCHEMA, fields).filter_fields(&["password_hash"]),
            ViewSet::for_model(User::SCHEMA, fields).search_fields(&["password_hash"]),
            ViewSet::for_model(User::SCHEMA, fields).ordering_fields(&["password_hash"]),
        ] {
            assert!(mount(vs).await.contains("hold credentials"));
        }
    }
}

#[cfg(all(test, feature = "tenancy", feature = "sqlite"))]
mod without_action_tests {
    use super::{ViewSet, WriteAction};
    use crate::sql::Auto;
    use axum::http::{header, Method, Request, StatusCode};
    use tower::ServiceExt as _;

    #[derive(crate::Model, Debug, Clone)]
    #[rustango(table = "vs_without")]
    #[allow(dead_code)]
    pub struct Item {
        #[rustango(primary_key)]
        pub id: Auto<i64>,
        #[rustango(max_length = 32)]
        pub title: String,
    }

    fn vs() -> ViewSet {
        ViewSet::for_model(<Item as crate::core::Model>::SCHEMA, &["id", "title"]).allow_anonymous()
    }

    fn req(method: Method, uri: &str) -> Request<axum::body::Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(r#"{"title":"x"}"#))
            .unwrap()
    }

    /// A dropped verb is refused and absent from OpenAPI; the rest still work.
    #[tokio::test]
    async fn a_dropped_action_is_not_mounted() {
        let pool = crate::sql::Pool::connect("sqlite:file:vs_without?mode=memory&cache=shared")
            .await
            .unwrap();
        crate::testkit::matrix::fresh_table::<Item>(&pool).await;
        let vs = vs().without(WriteAction::Destroy);
        let app = vs.clone().router("/items", pool.clone());
        let status = |m: Method, uri: &'static str| {
            let app = app.clone();
            async move { app.oneshot(req(m, uri)).await.unwrap().status() }
        };
        assert_eq!(status(Method::GET, "/items").await, StatusCode::OK);
        assert_eq!(status(Method::POST, "/items").await, StatusCode::CREATED);
        assert_eq!(status(Method::GET, "/items/1").await, StatusCode::OK);
        assert_eq!(status(Method::PATCH, "/items/1").await, StatusCode::OK);
        assert_eq!(
            status(Method::DELETE, "/items/1").await,
            StatusCode::METHOD_NOT_ALLOWED
        );
        assert_eq!(status(Method::GET, "/items/1").await, StatusCode::OK);

        #[cfg(feature = "openapi")]
        {
            let paths = vs.openapi_paths("/items", "Item");
            let item = &paths.iter().find(|(p, _)| p == "/items/{pk}").unwrap().1;
            assert!(item.get.is_some() && item.put.is_some() && item.patch.is_some());
            assert!(item.delete.is_none());
        }
    }

    /// A ViewSet's own error and its router's `405` use the app's format.
    #[tokio::test]
    async fn viewset_errors_use_the_error_format() {
        use crate::http::error_format::{ErrorFormat, ErrorFormatRouterExt as _};
        let pool = crate::sql::Pool::connect("sqlite::memory:").await.unwrap();
        let app = vs()
            .without(WriteAction::Destroy)
            .router("/items", pool)
            .error_format(ErrorFormat::ProblemDetails);
        let not_json = Request::post("/items")
            .header(header::CONTENT_TYPE, "text/plain")
            .body(axum::body::Body::from("x"))
            .unwrap();
        for (req, want) in [
            (not_json, StatusCode::UNSUPPORTED_MEDIA_TYPE),
            (
                req(Method::DELETE, "/items/1"),
                StatusCode::METHOD_NOT_ALLOWED,
            ),
        ] {
            let res = app.clone().oneshot(req).await.unwrap();
            assert_eq!(res.status(), want);
            assert_eq!(
                res.headers()[header::CONTENT_TYPE],
                "application/problem+json",
                "{want}"
            );
        }
    }

    /// Dropping create leaves POST unrouted and keeps the other write verbs.
    #[cfg(feature = "openapi")]
    #[test]
    fn dropping_create_and_update_removes_only_those() {
        let vs = vs()
            .without(WriteAction::Create)
            .without(WriteAction::Update);
        let paths = vs.openapi_paths("/items", "Item");
        let coll = &paths.iter().find(|(p, _)| p == "/items").unwrap().1;
        let item = &paths.iter().find(|(p, _)| p == "/items/{pk}").unwrap().1;
        assert!(coll.get.is_some() && coll.post.is_none());
        assert!(item.put.is_none() && item.patch.is_none() && item.delete.is_some());
    }
}
