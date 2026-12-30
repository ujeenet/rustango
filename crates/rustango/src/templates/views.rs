//! Generic class-based views for HTML templates.
//!
//! Sibling of [`crate::api::viewset`] for the JSON/API side. Each view is a
//! data structure that builds a Tera-rendered axum `Router` over a
//! `#[derive(Model)]` schema:
//!
//! | View | What it does | Template default |
//! |------|--------------|------------------|
//! | [`ListView`] | Paginated list — `?page=N` query param | `<table>_list.html` |
//! | [`DetailView`] | Single row by primary key — `/{pk}` | `<table>_detail.html` |
//! | [`CreateView`] | GET empty form / POST insert / 303 to `success_url` | `<table>_form.html` |
//! | [`UpdateView`] | GET prefilled form / POST update / 303 | `<table>_form.html` |
//! | [`DeleteView`] | GET confirm / POST delete / 303 | `<table>_confirm_delete.html` |
//!
//! ## Quick start
//!
//! ```ignore
//! use rustango::templates::views::ListView;
//! use std::sync::Arc;
//!
//! let mut tera = rustango::templates::extensions::html_tera();
//! tera.add_raw_template("post_list.html", r#"
//!     {% for post in object_list %}
//!         <h2>{{ post.title }}</h2>
//!         <p>{{ post.body }}</p>
//!     {% endfor %}
//!     {% if has_prev %}<a href="?page={{ page - 1 }}">prev</a>{% endif %}
//!     {% if has_next %}<a href="?page={{ page + 1 }}">next</a>{% endif %}
//! "#).unwrap();
//!
//! let app = ListView::for_model(Post::SCHEMA)
//!     .page_size(20)
//!     .order_by("created_at", true)   // DESC
//!     .allow_anonymous()              // a public page; see "Access" below
//!     .router("/posts", Arc::new(tera), pool);
//! ```
//!
//! ## Tera context
//!
//! Every view stamps a consistent context shape so templates port
//! cleanly between views:
//!
//! - `object_list: Vec<Map<String, Value>>` — the page's rows as JSON
//!   (`null` for SQL nulls; columns named after the field's `column`)
//! - `page: i64` — 1-indexed current page
//! - `page_size: i64`
//! - `total: i64` — total matching rows across every page
//! - `total_pages: i64`
//! - `has_next: bool`
//! - `has_prev: bool`
//!
//! ## Access
//!
//! A model view refuses to mount until one call says who may use it:
//! `allow_anonymous()`, or with `tenancy` `login_required()`,
//! `permissions(..)` or `permissions_for_model()`.
//!
//! ## Pool capture vs per-tenant resolution
//!
//! Each view ships two router constructors:
//!
//! - `.router(prefix, tera, pool)` — single-tenant, captures a
//!   `PgPool` at mount time. Mirrors the original
//!   `ViewSet::router`.
//! - `.tenant_router(prefix, tera)` — multi-tenant, resolves a
//!   per-request connection via the
//!   [`crate::tenancy::extractors::Tenant`] extractor. Mirrors
//!   `viewset::ViewSet::tenant_router`. Available behind the
//!   combined `template_views` + `tenancy` features.
//!
//! Same builder API across both flavors; pick whichever matches
//! the project's connection-management strategy. Templates port
//! between them without edits.
//!
//! [`ListView`]: crate::templates::views::ListView
//! [`DetailView`]: crate::templates::views::DetailView
//! [`CreateView`]: crate::templates::views::CreateView
//! [`UpdateView`]: crate::templates::views::UpdateView
//! [`DeleteView`]: crate::templates::views::DeleteView

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::request::Parts;
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use serde_json::Value;
use tera::{Context, Tera};

use crate::auth::access::Gate;
use crate::core::{FieldSchema, Filter, ModelSchema, Op, SelectQuery, SqlValue, WhereExpr};
use crate::sql::Pool;
use crate::sql::{count_rows_pool, select_one_row_as_json, select_rows_as_json};
use crate::text::tera_adapter::json_to_tera;

/// [`stored_pk`], returning `404` from the handler when the value does not parse.
macro_rules! pk_or_404 {
    ($pool:expr, $schema:expr, $field:expr, $raw:expr) => {
        match $crate::templates::views::stored_pk($pool, $schema, $field, $raw).await {
            Ok(Some(v)) => v,
            Ok(None) => return not_found(),
            Err(e) => return read_failed("read key", &e),
        }
    };
}

/// Panic on a table whose write claims a host, path prefix or port: these
/// views do not check that another tenant holds it. The admin and a ViewSet do.
fn refuse_routing_table(schema: &ModelSchema, who: &str) {
    #[cfg(feature = "tenancy")]
    assert!(
        !crate::tenancy::org_host::is_claimed_table(schema.table),
        "{who}::for_model: a write to `{}` must claim its host; use a ViewSet, the admin \
         or the operator console",
        schema.table
    );
    #[cfg(not(feature = "tenancy"))]
    let _ = (schema, who);
}

/// The rows of `model` this request reaches: global scopes, live rows
///  and the queryset scopes, as a ViewSet's.
fn row_scope(model: &'static ModelSchema, parts: &Parts) -> Vec<WhereExpr> {
    #[cfg(feature = "admin")]
    return crate::auth::object_permissions::Hooks::All.row_scope(model, parts);
    #[cfg(not(feature = "admin"))]
    {
        let _ = parts;
        model.global_scope_exprs(&[])
    }
}

/// The rows a template view may read or write: [`row_scope`] ANDed in.
trait Visible {
    fn visible(self, parts: &Parts) -> Self;
}

macro_rules! impl_visible {
    ($($ty:ty),*) => {$(
        impl Visible for $ty {
            fn visible(mut self, parts: &Parts) -> Self {
                for scope in row_scope(self.model, parts) {
                    self.where_clause.push_and(scope);
                }
                self
            }
        }
    )*};
}
impl_visible!(
    SelectQuery,
    crate::core::CountQuery,
    crate::core::UpdateQuery,
    crate::core::DeleteQuery
);

/// Open the write's transaction and judge the row `q` selects, locked in it,
/// when a hook is registered: the write then changes the row the hooks saw.
/// Missing or hidden by "view" is a 404, refused by `action`'s hook a 403.
async fn lock_row(
    pool: &Pool,
    parts: &Parts,
    q: SelectQuery,
    action: Option<&'static str>,
) -> Result<crate::sql::WriteTx, Response> {
    let tx = crate::sql::write_tx(pool)
        .await
        .map_err(|e| read_failed("begin write", &e))?;
    #[cfg(feature = "admin")]
    let mut tx = tx;
    #[cfg(feature = "admin")]
    {
        use crate::auth::object_permissions::Hooks;
        if Hooks::All.judges(q.model.table, action) {
            let judged = match Hooks::All.judge_locked(&mut tx, parts, q, action).await {
                Ok(v) => verdict(v),
                Err(e) => Err(read_failed("query row", &e)),
            };
            if let Err(resp) = judged {
                let _ = tx.rollback().await;
                return Err(resp);
            }
        }
    }
    #[cfg(not(feature = "admin"))]
    let _ = (parts, q, action);
    Ok(tx)
}

/// The re-check of the row a write made or changed, in its transaction: in
/// the queryset scopes, admitted by the "view" hook and `action`'s, as a
/// ViewSet checks it.
struct WrittenCheck {
    scope: Vec<WhereExpr>,
    action: Option<&'static str>,
}

impl WrittenCheck {
    /// For a create: the "add" hook judges the request first, a 403.
    /// `None` when there is nothing to check.
    fn created(model: &'static ModelSchema, parts: &Parts) -> Result<Option<Self>, Response> {
        #[cfg(feature = "admin")]
        if !crate::auth::object_permissions::Hooks::All.allows(model.table, "add", parts, None) {
            return Err(refused());
        }
        Ok(Self::of(model, parts, Some("add")))
    }

    /// `None` when there is nothing to check; "change" judged an edit before it.
    fn of(
        model: &'static ModelSchema,
        parts: &Parts,
        action: Option<&'static str>,
    ) -> Option<Self> {
        #[cfg(feature = "admin")]
        {
            use crate::auth::object_permissions::Hooks;
            let scope = Hooks::All.scope_where(model.table, parts);
            Hooks::All
                .checks_written(model.table, &scope, action)
                .then_some(Self { scope, action })
        }
        #[cfg(not(feature = "admin"))]
        {
            let _ = (model, parts, action);
            None
        }
    }

    /// Whether the row `pk` as written in `tx` passes this check.
    async fn admits(
        &self,
        tx: &mut crate::sql::PoolTx<'_>,
        parts: &Parts,
        row: (&'static ModelSchema, &'static FieldSchema, SqlValue),
    ) -> Result<bool, crate::sql::ExecError> {
        #[cfg(feature = "admin")]
        return crate::auth::object_permissions::Hooks::All
            .admits_written(tx, parts, row, &self.scope, self.action)
            .await;
        #[cfg(not(feature = "admin"))]
        {
            let _ = (&self.scope, self.action, tx, parts, row);
            Ok(true)
        }
    }
}

fn refused() -> Response {
    crate::http::api_errors::ApiError::forbidden("permission denied").into_response()
}

/// Missing and hidden alike: one body, so a hidden row cannot be told apart.
fn not_found() -> Response {
    crate::http::api_errors::ApiError::not_found("not found").into_response()
}

/// A bad request, in the app's error format.
fn bad_request(message: impl Into<String>) -> Response {
    crate::http::api_errors::ApiError::bad_request(message).into_response()
}

/// Missing or hidden is a 404, refused a 403.
#[cfg(feature = "admin")]
fn verdict(v: Option<crate::auth::object_permissions::Verdict>) -> Result<(), Response> {
    use crate::auth::object_permissions::Verdict;
    match v {
        None | Some(Verdict::Hidden) => Err(not_found()),
        Some(Verdict::Refused) => Err(refused()),
        Some(Verdict::Allowed) => Ok(()),
    }
}

/// The row an item view shows, `fields` of it: inside [`row_scope`] and
/// judged by the "view" hook, and `action`'s. One read: when hooked,
/// the whole row is judged and the same row rendered.
async fn item_object(
    pool: &Pool,
    parts: &Parts,
    (schema, lookup): (&'static ModelSchema, &'static FieldSchema),
    raw: &str,
    fields: &[&'static FieldSchema],
    action: Option<&'static str>,
) -> Result<Value, Response> {
    let key = match stored_pk(pool, schema, lookup, raw).await {
        Ok(Some(v)) => v,
        Ok(None) => return Err(not_found()),
        Err(e) => return Err(read_failed("read key", &e)),
    };
    let q = SelectQuery::by_pk(schema, lookup.column, key).visible(parts);
    #[cfg(feature = "admin")]
    {
        use crate::auth::object_permissions::Hooks;
        if Hooks::All.judges(schema.table, action) {
            let all: Vec<_> = schema.scalar_fields().collect();
            let row = select_one_row_as_json(&q, &all, pool)
                .await
                .map_err(|e| read_failed("query row", &e))?;
            let judged = row
                .as_ref()
                .map(|r| Hooks::All.judge(schema.table, parts, r, action));
            verdict(judged)?;
            let mut row = row.unwrap_or_default();
            if let Value::Object(m) = &mut row {
                m.retain(|k, _| fields.iter().any(|f| f.name == k));
            }
            return Ok(row);
        }
    }
    #[cfg(not(feature = "admin"))]
    let _ = action;
    match select_one_row_as_json(&q, fields, pool).await {
        Ok(Some(r)) => Ok(r),
        Ok(None) => Err(not_found()),
        Err(e) => Err(read_failed("query row", &e)),
    }
}

/// The "view" hook over every row `where_clause` matches, ANDed in as one PK
/// filter so the page and its total leave hidden rows out (see the ViewSet's list).
async fn hide_from_list(
    pool: &Pool,
    parts: &Parts,
    (model, cap): (&'static ModelSchema, usize),
    where_clause: &mut WhereExpr,
) -> Result<(), Response> {
    #[cfg(feature = "admin")]
    {
        use crate::auth::object_permissions::{view_hook_rows, Hooks, ViewHookRows};
        let budget = crate::query::list_params::in_values_budget(pool.dialect().max_bind_params());
        let query = (where_clause.clone(), None);
        match view_hook_rows(pool, (parts, Hooks::All), model, query, (cap, budget)).await {
            Ok(ViewHookRows::All) => Ok(()),
            Ok(ViewHookRows::Only(f)) => {
                where_clause.push_and(WhereExpr::Predicate(f));
                Ok(())
            }
            Ok(ViewHookRows::TooMany) => Err(bad_request(
                "this list matches more rows than its \"view\" hook can scan; narrow it \
                 with filters, register a queryset scope, or raise view_hook_scan_cap",
            )),
            Err(e) => Err(read_failed("view hook rows", &e)),
        }
    }
    #[cfg(not(feature = "admin"))]
    {
        let _ = (pool, parts, model, cap, where_clause);
        Ok(())
    }
}

// ============================================================== ListView

// ============================================================== Bulk actions

/// Future returned by a [`ListView`] bulk action handler. Mirrors
/// the shape `admin::AdminActionFuture` uses so handlers feel
/// consistent across the framework. Errors render as a 400 response
/// with the supplied string in the body.
pub type BulkActionFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>>;

/// Handler closure for a bulk action mounted on the static-pool
/// [`ListView::router`] path. Receives the captured `&Pool` and
/// the parsed list of selected primary keys (already type-coerced
/// from the form's `_selected_action` strings).
pub type BulkActionFn =
    Arc<dyn for<'a> Fn(&'a Pool, &'a [SqlValue]) -> BulkActionFuture<'a> + Send + Sync>;

/// Handler for a bulk action that runs in the write's transaction, wired
/// via [`ListView::action_tx`]: it gets the selected rows locked and judged
/// in `tx`. An `Err` rolls the transaction back.
pub type BulkActionTxFn = Arc<
    dyn for<'a> Fn(&'a mut crate::sql::PoolTx<'static>, &'a [SqlValue]) -> BulkActionFuture<'a>
        + Send
        + Sync,
>;

/// Tenant-mode counterpart — runs against the per-request tenant
/// connection from [`crate::tenancy::extractors::Tenant::conn`]. Wired via
/// [`ListView::tenant_action`].
/// PG-only by signature (takes `&mut PgConnection`). Sqlite/
/// MySQL tenants get the tri-dialect `Pool`-based variant
/// [`TenantBulkActionPoolFn`] below.
#[cfg(all(feature = "tenancy", feature = "postgres"))]
pub type TenantBulkActionFn = Arc<
    dyn for<'a> Fn(&'a mut crate::sql::sqlx::PgConnection, &'a [SqlValue]) -> BulkActionFuture<'a>
        + Send
        + Sync,
>;

/// Tri-dialect tenant-mode bulk-action handler — runs against the
/// per-request tenant `Pool` from [`crate::tenancy::extractors::Tenant::pool`]
/// so the handler works on Postgres, MySQL, and SQLite tenants
/// uniformly. Wired via [`ListView::tenant_action_pool`].
///
/// A bulk action that accepted only `&mut PgConnection` would be a
/// PG-only feature in tenancy projects.
#[cfg(feature = "tenancy")]
pub type TenantBulkActionPoolFn =
    Arc<dyn for<'a> Fn(&'a Pool, &'a [SqlValue]) -> BulkActionFuture<'a> + Send + Sync>;

/// One registered bulk action. The framework ships
/// `delete_selected` as a built-in when [`ListView::bulk_actions`]
/// is enabled; user-defined actions wire in via
/// [`ListView::action`] (static pool) or
/// [`ListView::tenant_action`] (per-request tenant connection).
#[derive(Clone)]
pub struct BulkAction {
    pub name: String,
    pub label: String,
    pub handler: BulkActionHandler,
}

/// Either a static-pool handler or a tenant-mode handler. Built up
/// by the builder methods and dispatched in the matching POST
/// handler. Mixing kinds on the same `ListView` doesn't make sense
/// (the router only mounts one handler shape), so the wrong-kind
/// case surfaces a clear runtime error rather than corrupting the
/// connection.
#[derive(Clone)]
#[non_exhaustive]
pub enum BulkActionHandler {
    Pool(BulkActionFn),
    /// Runs in the write's transaction, on either router's pool.
    Tx(BulkActionTxFn),
    #[cfg(all(feature = "tenancy", feature = "postgres"))]
    Tenant(TenantBulkActionFn),
    /// Tri-dialect tenant-mode handler (Pool-based).
    #[cfg(feature = "tenancy")]
    TenantPool(TenantBulkActionPoolFn),
}

/// Render a paginated list of rows for `M`.
///
/// See the [module docs] for the Tera context shape and template
/// defaults.
///
/// [module docs]: crate::templates::views
#[derive(Clone)]
pub struct ListView {
    schema: &'static ModelSchema,
    template: String,
    page_size: i64,
    /// Hard cap on `?page_size=N` URL overrides. Default 100.
    max_page_size: i64,
    /// Deepest row `?page=N` may skip to; see [`Self::max_offset`].
    max_offset: usize,
    /// Rows a list's "view" hook scan reads. See [`ListView::view_hook_scan_cap`].
    view_hook_scan_cap: usize,
    fields: Option<Vec<String>>,
    order_by: Vec<(String, bool)>,
    filter_fields: Vec<String>,
    /// Typed JSON key paths, matched on the full path; see [`ListView::filter_json_paths`].
    filter_json_paths: Vec<(String, crate::core::JsonAs)>,
    search_fields: Vec<String>,
    /// Allowlist for `?ordering=col` / `?ordering=-col` overrides.
    /// Empty = no override allowed; the builder-side `order_by`
    /// is the only ordering applied.
    ordering_fields: Vec<String>,
    /// When `true`, the list endpoint accepts POSTs that carry an
    /// `action` form field plus `_selected_action[]` PK values, and
    /// dispatches to the handler registered under that action name.
    /// Built-in `delete_selected` is always included when on; user
    /// actions stack via [`Self::action`] /
    /// [`Self::tenant_action`].
    bulk_actions_enabled: bool,
    /// User-registered actions (not including the built-in
    /// `delete_selected`).
    actions: Vec<BulkAction>,
    /// When `true`, the built-in `delete_selected` action shows a
    /// confirmation page (selected rows + a "Confirm delete" button)
    /// before actually firing the DELETE. Custom actions registered
    /// via [`Self::action`] / [`Self::tenant_action`] are not gated by
    /// this flag: only `delete_selected` is confirmed by default.
    /// Default off — confirmations only mount when the user opts in
    /// via [`Self::with_delete_confirmation`].
    confirm_delete: bool,
    /// Tera template name for the bulk-delete confirmation page.
    /// Default `<table>_confirm_bulk_delete.html`. Override via
    /// [`Self::with_delete_confirmation_template`].
    confirm_delete_template: Option<String>,
    /// When `true`, every FK column on the schema gets a sibling
    /// `<column>_display` field stamped into each row's JSON,
    /// resolved against the FK target model's `#[rustango(display =
    /// "...")]` value. Templates render
    /// `{{ row.author_id_display | default(value=row.author_id) }}`
    /// to show "Ada Lovelace" instead of `42`. Default off — the
    /// resolution adds one extra `SELECT pk, display FROM <target>
    /// WHERE pk = ANY(...)` per FK column per page, which is
    /// usually cheap but isn't free. Opt in via
    /// [`Self::with_fk_display`].
    fk_display: bool,
    /// `context_object_name`. Binds the row
    /// list under a custom Tera variable in addition to the
    /// default `object_list`. Empty (the default) skips the
    /// extra binding.
    context_object_name: String,
    access: ViewAccess,
}

/// `cbv_setters!(name1, name2, …)` — declarative emitter for the
/// byte-identical builder setters duplicated across every CBV impl
/// block.
///
/// Each name expands to one `pub fn` with `#[must_use]`, the same
/// signature, body, and inline doc that the hand-written copies had.
/// Supported names:
///
/// * `template` — Tera template-name override.
/// * `fields` — column allowlist for context-projection.
/// * `success_url` — post-POST redirect target.
/// * `context_object_name` — Tera context alias for the rendered
///   object / object list.
///
/// Unknown names fail at macro-expand time with a clear span. Add a
/// new arm when a setter genuinely belongs to ≥2 CBV impls and is
/// behaviourally byte-identical across them — over-fitting individual
/// setters into the macro is worse than the duplication it replaces.
macro_rules! cbv_setters {
    ($($name:ident),+ $(,)?) => {
        $( cbv_setters!(@one $name); )+
    };

    (@one template) => {
        /// Override the Tera template name. Default is the CBV's
        /// auto-derived template path (`<app>/<model>_<view>.html`).
        #[must_use]
        pub fn template(mut self, name: impl Into<String>) -> Self {
            self.template = name.into();
            self
        }
    };

    (@one fields) => {
        /// Restrict the columns rendered into the Tera context.
        /// Default (`None`) renders every scalar field.
        #[must_use]
        pub fn fields(mut self, names: &[&str]) -> Self {
            self.fields = Some(names.iter().map(|s| (*s).to_owned()).collect());
            self
        }
    };

    (@one success_url) => {
        /// URL the browser is redirected to after a successful POST.
        /// Default `/`. Typical: the list view's URL (`/posts`).
        /// `CreateView`, `UpdateView` and `DeleteView` also take a
        /// `register_url!` name, checked when the router is built.
        #[must_use]
        pub fn success_url(mut self, url: impl Into<String>) -> Self {
            self.success_url = url.into();
            self
        }
    };

    (@one context_object_name) => {
        /// Alias name for the rendered object / object list in the
        /// Tera context. Default is the model name's lowercase.
        #[must_use]
        pub fn context_object_name(mut self, name: impl Into<String>) -> Self {
            self.context_object_name = name.into();
            self
        }
    };
}

// ============================================================== access

/// The calls that decide who may use a view, in this build.
#[cfg(feature = "tenancy")]
const VIEW_ACCESS_FIX: &str = "call `.permissions_for_model()`, `.permissions(..)` or \
     `.login_required()`, or `.allow_anonymous()` if this is intended";
#[cfg(not(feature = "tenancy"))]
const VIEW_ACCESS_FIX: &str =
    "call `.allow_anonymous()` behind your own auth layer if this is intended";

/// Who may use a view: `read` gates `GET`, `write` every other method.
#[derive(Clone, Default)]
struct ViewAccess {
    read: Gate,
    write: Gate,
}

impl ViewAccess {
    fn both(gate: Gate) -> Self {
        Self {
            read: gate.clone(),
            write: gate,
        }
    }

    /// `<table>.<action>` codenames for the view's reads and writes.
    #[cfg(feature = "tenancy")]
    fn for_model(schema: &ModelSchema, read: &[&str], write: &[&str]) -> Self {
        let codenames = |actions: &[&str]| {
            actions
                .iter()
                .map(|a| format!("{}.{a}", schema.table))
                .collect()
        };
        Self {
            read: Gate::codenames(codenames(read)),
            write: Gate::codenames(codenames(write)),
        }
    }
}

/// `cbv_access!(read actions, write actions)` — the access setters every
/// view has; `permissions_for_model` names the codenames per method.
macro_rules! cbv_access {
    ([$($read:literal),+], [$($write:literal),+]) => {
        /// Serve any caller that reaches this router, behind your own auth
        /// layer if it needs one. Without an access call the view refuses to mount.
        #[must_use]
        pub fn allow_anonymous(mut self) -> Self {
            self.access = ViewAccess::both(Gate::Anonymous);
            self
        }

        /// Serve only a signed-in user: `401` otherwise. The user comes from
        /// `require_auth` / `optional_auth`, or the session cookie.
        #[cfg(feature = "tenancy")]
        #[must_use]
        pub fn login_required(mut self) -> Self {
            self.access = ViewAccess::both(Gate::SignedIn);
            self
        }

        /// Serve only a signed-in user holding every codename; superusers pass.
        #[cfg(feature = "tenancy")]
        #[must_use]
        pub fn permissions(mut self, codenames: &[&str]) -> Self {
            let codenames = codenames.iter().map(|&c| c.to_owned()).collect();
            self.access = ViewAccess::both(Gate::codenames(codenames));
            self
        }

        #[doc = concat!(
            "Require the model's codenames: `GET` needs ",
            $("`<table>.", $read, "` "),+,
            "and a write needs ",
            $("`<table>.", $write, "` "),+,
            "."
        )]
        #[cfg(feature = "tenancy")]
        #[must_use]
        pub fn permissions_for_model(mut self) -> Self {
            self.access = ViewAccess::for_model(self.schema, &[$($read),+], &[$($write),+]);
            self
        }
    };
}

/// What a view's `POST` may do.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Writes {
    /// No `POST` route.
    No,
    /// Create or edit rows.
    Edits,
    /// Delete rows: the gate also reads the caller's `delete` codenames on
    /// the tables a delete cascades into.
    Deletes,
}

impl Writes {
    /// A ListView posts only bulk actions, `delete_selected` among them.
    fn deletes(bulk: bool) -> Self {
        if bulk {
            Self::Deletes
        } else {
            Self::No
        }
    }
}

/// Refuse a view nobody decided access for, then check its gate before
/// every handler. `pool` is `None` on a tenant router: the request's
/// tenant pool reads the codenames. A browser gets a refusal, and any other
/// JSON error of the view, as an error page.
fn guarded(
    router: Router<()>,
    surface: &str,
    schema: &'static ModelSchema,
    access: ViewAccess,
    writes: Writes,
    pool: Option<Pool>,
) -> Router<()> {
    let mut routes = vec![("GET", &access.read)];
    if writes != Writes::No {
        routes.push(("POST", &access.write));
    }
    crate::auth::access::require_decided(surface, schema.table, &routes, VIEW_ACCESS_FIX);
    let deletes = (writes == Writes::Deletes).then_some(schema);
    let state = Arc::new(GateState {
        access,
        pool,
        deletes,
    });
    router.route_layer(axum::middleware::from_fn_with_state(state, gate_request))
}

struct GateState {
    access: ViewAccess,
    pool: Option<Pool>,
    /// The model a `POST` may hard-delete rows of.
    deletes: Option<&'static ModelSchema>,
}

/// The tables a delete reaches whose codename for the reach the caller
/// lacks, set by a codename gate. Absent: the gate named no codenames.
#[cfg(feature = "admin")]
#[derive(Clone)]
struct CascadeDenied(
    Vec<(
        &'static str,
        crate::auth::object_permissions::cascade::Cascaded,
    )>,
);

/// [`CascadeDenied`] of this request; empty when the gate set none.
#[cfg(feature = "admin")]
fn cascade_denied(
    parts: &Parts,
) -> &[(
    &'static str,
    crate::auth::object_permissions::cascade::Cascaded,
)] {
    parts
        .extensions
        .get::<CascadeDenied>()
        .map_or(&[], |d| d.0.as_slice())
}

async fn gate_request(
    State(g): State<Arc<GateState>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    crate::http::error_pages::with_page_words(gated_answer(&g, req, next).await)
}

async fn gated_answer(
    g: &GateState,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let read = matches!(
        *req.method(),
        axum::http::Method::GET | axum::http::Method::HEAD
    );
    let gate = if read {
        &g.access.read
    } else {
        &g.access.write
    };
    if *gate == Gate::Anonymous {
        return next.run(req).await;
    }
    let (mut parts, body) = req.into_parts();
    let deletes = g.deletes.filter(|_| !read);
    let outcome = match view_outcome(gate, &mut parts, g.pool.as_ref(), deletes).await {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    match outcome.refusal() {
        Some(resp) => resp,
        None => {
            next.run(axum::extract::Request::from_parts(parts, body))
                .await
        }
    }
}

/// The gate's answer for this request: the caller from an auth layer, or
/// on a tenant route the session cookie; codenames from the pool the view reads.
/// A codename gate on a request that `deletes` also sets [`CascadeDenied`].
#[cfg(feature = "tenancy")]
async fn view_outcome(
    gate: &Gate,
    parts: &mut Parts,
    pool: Option<&Pool>,
    deletes: Option<&'static ModelSchema>,
) -> Result<crate::auth::access::Outcome, Response> {
    use crate::auth::access::Caller;
    use axum::extract::FromRequestParts as _;
    let (caller, pool) = match pool {
        // No cookie fallback: a session belongs to a tenant, this pool to none.
        Some(p) => (Caller::on_fixed(parts), p.clone()),
        None => {
            let t = crate::tenancy::extractors::TenantScope::from_request_parts(parts, &())
                .await
                .map_err(IntoResponse::into_response)?;
            let caller = Caller::signed_in(parts, &t.org)
                .await
                .map(|s| s.map(|s| s.caller));
            (caller, t.pool().clone())
        }
    };
    let caller = match caller {
        Ok(caller) => caller,
        Err(refused) => return Ok(refused),
    };
    let perms = crate::auth::access::RequestPerms::install(&mut parts.extensions);
    let outcome = gate.check(caller.as_ref(), &pool, &perms).await;
    if let (crate::auth::access::Outcome::Allow, Gate::Codenames { .. }, Some(model)) =
        (&outcome, gate, deletes)
    {
        match crate::auth::access::lacking_cascade_perms(model, caller.as_ref(), &pool, &perms)
            .await
        {
            Ok(denied) => {
                parts.extensions.insert(CascadeDenied(denied));
            }
            Err(unavailable) => return Ok(unavailable),
        }
    }
    Ok(outcome)
}

/// Only `allow_anonymous` exists without `tenancy`, and it skips the gate.
#[cfg(not(feature = "tenancy"))]
async fn view_outcome(
    _gate: &Gate,
    _parts: &mut Parts,
    _pool: Option<&Pool>,
    _deletes: Option<&'static ModelSchema>,
) -> Result<crate::auth::access::Outcome, Response> {
    Ok(crate::auth::access::Outcome::Forbidden)
}

impl ListView {
    /// Refuse to mount when a field list names a credential column.
    fn refuse_credentials(&self, who: &str) {
        let names = self
            .fields
            .iter()
            .flatten()
            .chain(&self.filter_fields)
            .chain(&self.search_fields)
            .chain(&self.ordering_fields)
            .chain(self.order_by.iter().map(|(n, _)| n))
            .map(String::as_str);
        crate::core::table_policy::assert_no_credentials(self.schema, who, names);
    }

    /// Start a `ListView` for the given schema. Defaults: template
    /// name `<table>_list.html`, page size 20, max page size 100,
    /// no `ORDER BY`, all fields included, no filters, no search,
    /// no `?ordering=` override.
    ///
    /// # Panics
    /// On a table only the admin or its own flow serves (API keys, SSO, TOTP).
    #[must_use]
    pub fn for_model(schema: &'static ModelSchema) -> Self {
        crate::core::table_policy::assert_generic(schema, "ListView::for_model");
        Self {
            schema,
            template: format!("{}_list.html", schema.table),
            page_size: 20,
            max_page_size: 100,
            max_offset: crate::query::list_params::DEFAULT_MAX_OFFSET,
            view_hook_scan_cap: crate::query::list_params::DEFAULT_VIEW_HOOK_SCAN_CAP,
            fields: None,
            order_by: Vec::new(),
            filter_fields: Vec::new(),
            filter_json_paths: Vec::new(),
            search_fields: Vec::new(),
            ordering_fields: Vec::new(),
            bulk_actions_enabled: false,
            actions: Vec::new(),
            confirm_delete: false,
            confirm_delete_template: None,
            fk_display: false,
            context_object_name: String::new(),
            access: ViewAccess::default(),
        }
    }

    // `template`, `context_object_name`, `fields` are
    // byte-identical setters across the CBV impls; emitted via
    // `cbv_setters!`.
    cbv_setters!(template, context_object_name, fields);
    cbv_access!(["view"], ["view", "change", "delete"]);

    /// Default page size — clamped to `≥ 1`. Default 20. Users can
    /// override per-request via `?page_size=N`, clamped to
    /// `[1, max_page_size]`.
    #[must_use]
    pub fn page_size(mut self, n: usize) -> Self {
        self.page_size = i64::try_from(n).unwrap_or(20).max(1);
        self
    }

    /// Hard cap on `?page_size=N` URL overrides. Default 100.
    /// Prevents a hostile client from issuing `?page_size=999999` and
    /// dragging the database into a giant scan. Clamped to `≥ 1`.
    #[must_use]
    pub fn max_page_size(mut self, n: usize) -> Self {
        self.max_page_size = i64::try_from(n).unwrap_or(100).max(1);
        self
    }

    /// Deepest row `?page=N` may skip to (default
    /// [`DEFAULT_MAX_OFFSET`](crate::query::list_params::DEFAULT_MAX_OFFSET)); past
    /// it the view answers `400`. `0` lifts the cap.
    #[must_use]
    pub fn max_offset(mut self, n: usize) -> Self {
        self.max_offset = n;
        self
    }

    /// Most rows a list reads to run the "view" hook (default 2 000, at
    /// most 100 000): each list request reads that many rows. Past it the
    /// list is a `400`; a queryset scope scales.
    #[must_use]
    pub fn view_hook_scan_cap(mut self, rows: usize) -> Self {
        self.view_hook_scan_cap = rows.clamp(1, crate::query::list_params::MAX_VIEW_HOOK_SCAN_CAP);
        self
    }

    /// `(page, page_size, offset)` for `params`, or the `400` for a page
    /// past [`Self::max_offset`].
    fn page_window(&self, params: &HashMap<String, String>) -> Result<(i64, i64, i64), Response> {
        let page = crate::query::list_params::parse_page(params);
        let page_size = resolve_page_size(self.page_size, self.max_page_size, params);
        let offset = crate::query::list_params::page_offset(page, page_size);
        crate::query::list_params::check_offset(offset, self.max_offset)
            .map(|offset| (page, page_size, offset))
            .map_err(|e| bad_request(e.to_string()))
    }

    /// Add an `ORDER BY` clause. Call multiple times for tie-breakers.
    #[must_use]
    pub fn order_by(mut self, column: impl Into<String>, desc: bool) -> Self {
        self.order_by.push((column.into(), desc));
        self
    }

    /// Allow `?ordering=col` / `?ordering=-col` URL overrides on
    /// these fields. Without this, the ordering set via
    /// [`Self::order_by`] is fixed. With it, users (or sortable
    /// table headers in templates) can switch the active sort.
    ///
    /// Each name resolves against the schema by Rust field name OR
    /// SQL column name; unmatched names are silently dropped at
    /// request time so a typo in the URL doesn't 400. Mirrors the
    /// `filter_fields` / `search_fields` allowlist shape — bare
    /// names plus the `-` desc prefix.
    ///
    /// The active ordering string is stamped into the Tera context
    /// as `ordering`, so templates can render sortable headers:
    ///
    /// ```html
    /// {# Click to toggle asc/desc — `ordering` carries the active spec #}
    /// <a href="?ordering={% if ordering == 'title' %}-{% endif %}title">Title</a>
    /// ```
    #[must_use]
    pub fn ordering_fields(mut self, names: &[&str]) -> Self {
        self.ordering_fields = names.iter().map(|s| (*s).to_owned()).collect();
        self
    }

    /// Allow exact-match filtering on these fields via URL query
    /// parameters: `GET /posts?author_id=42&status=published` runs
    /// `WHERE author_id = '42' AND status = 'published'` (when both
    /// are in the allowlist; unknown query params are silently
    /// ignored rather than rejected).
    ///
    /// Mirrors `viewset::ViewSet::filter_fields` but without the
    /// `__lookup` syntax (just exact match) — keeps
    /// the ListView surface minimal. Projects that want
    /// `__gt` / `__in` / `__icontains` build their own filters in
    /// a hand-rolled handler.
    ///
    /// Each name resolves against the schema by Rust field name OR
    /// SQL column name; unmatched names are silently dropped at
    /// request time so a typo here doesn't crash startup.
    #[must_use]
    pub fn filter_fields(mut self, names: &[&str]) -> Self {
        self.filter_fields = names.iter().map(|s| (*s).to_owned()).collect();
        self
    }

    /// JSON key paths that can be filtered with `?data__status=open`, each
    /// with the JSON type its value is parsed to (exact match only). Only a
    /// listed path filters; a value that does not parse is a `400`.
    ///
    /// # Panics
    /// As [`crate::api::viewset::ViewSet::filter_json_paths`].
    #[must_use]
    pub fn filter_json_paths(mut self, paths: &[(&str, crate::core::JsonAs)]) -> Self {
        for (path, as_) in paths {
            if let Err(e) =
                crate::query::list_params::check_json_filter_path(self.schema, path, *as_)
            {
                panic!("ListView filter_json_paths: {e}");
            }
            self.filter_json_paths.push(((*path).to_owned(), *as_));
        }
        self
    }

    /// Enable text search across these fields via the `?search=...`
    /// query parameter: `GET /posts?search=rustango` runs
    /// `WHERE title ILIKE '%rustango%' OR body ILIKE '%rustango%'`
    /// against the listed fields. Mirrors
    /// `viewset::ViewSet::search_fields`.
    ///
    /// Each name should be a `FieldType::String` field; non-string
    /// fields would need a `::text` cast on the SQL side and aren't
    /// handled today (they're silently dropped, matching the viewset).
    #[must_use]
    pub fn search_fields(mut self, names: &[&str]) -> Self {
        self.search_fields = names.iter().map(|s| (*s).to_owned()).collect();
        self
    }

    // `fields` is emitted via `cbv_setters!` at the top of this impl.

    /// Enable bulk actions. Mounts a `POST
    /// <prefix>` route alongside the existing `GET`. The list
    /// endpoint stamps a `bulk_actions` array into the Tera context
    /// (`[{name, label}, ...]`) so templates can render an action
    /// dropdown. The built-in `delete_selected` is always included
    /// when on; register more via [`Self::action`] (static pool) or
    /// [`Self::tenant_action`].
    ///
    /// Form shape the POST handler expects:
    /// - `action`: the name of one registered action
    /// - `_selected_action`: one or more values, each a row's PK
    /// - `_csrf`: the CSRF token (`{{ csrf_input | safe }}`); the
    ///   router rejects a POST without it
    ///
    /// Successful action runs return `303 See Other` to the same
    /// prefix so a refresh after the redirect doesn't replay the
    /// action.
    ///
    /// ## Destructive-action UX (built-in `delete_selected`)
    ///
    /// **The current implementation runs every action immediately
    /// on POST — no confirmation step.** The safe flow for a
    /// destructive action is select rows → submit → "are you sure?"
    /// page → confirm → delete, and this skips the middle page.
    /// Until a `confirm_template` builder lands, the recommended
    /// pattern is:
    ///
    /// 1. Add a `<confirm>` JS handler in the template:
    ///    `<form onsubmit="return confirmDestructive(this)">`
    /// 2. Or wrap the destructive action with a custom action
    ///    handler that spawns its own confirmation route via
    ///    [`Self::action`] and only calls the framework's
    ///    `delete_selected` after confirmation.
    ///
    /// 3. Or set [`Self::with_delete_confirmation`], which renders a
    ///    confirmation page before `delete_selected` runs.
    ///
    /// A custom action gets only the selected PKs the model's global
    /// scopes let through.
    ///
    /// ```rust,ignore
    /// ListView::for_model(Post::SCHEMA)
    ///     .bulk_actions(true)               // enables built-in delete_selected
    ///     .action("publish_selected", "Publish selected", Arc::new(|pool, pks| {
    ///         Box::pin(async move {
    ///             Post::objects()
    ///                 .filter("id__in", SqlValue::List(pks.to_vec()))
    ///                 .update()
    ///                 .set("status", "published")
    ///                 .execute(pool).await
    ///                 .map(|_| ()).map_err(|e| e.to_string())
    ///         })
    ///     }))
    ///     .router("/posts", tera, pool)
    /// ```
    #[must_use]
    pub fn bulk_actions(mut self, on: bool) -> Self {
        self.bulk_actions_enabled = on;
        self
    }

    /// Register a custom static-pool bulk action. Pair with
    /// [`Self::bulk_actions`] to actually mount the POST handler.
    /// Use [`Self::tenant_action`] inside tenancy projects.
    ///
    /// `name` must be url-safe; it's matched against the form's
    /// `action` field at request time. Duplicate names overwrite.
    /// The handler gets only rows the "view" hook shows; one the "change"
    /// hook or a hook registered under `name` refuses refuses the action, a 403.
    #[must_use]
    pub fn action(
        mut self,
        name: impl Into<String>,
        label: impl Into<String>,
        handler: BulkActionFn,
    ) -> Self {
        let name = name.into();
        self.actions.retain(|a| !same_action_name(&a.name, &name));
        self.actions.push(BulkAction {
            name,
            label: label.into(),
            handler: BulkActionHandler::Pool(handler),
        });
        self
    }

    /// [`Self::action`], but the handler runs in the write's transaction
    /// with the selected rows locked and judged there, so they are still the
    /// rows the hooks admitted. Dispatched by [`Self::router`] and
    /// [`Self::tenant_router`] alike.
    #[must_use]
    pub fn action_tx(
        mut self,
        name: impl Into<String>,
        label: impl Into<String>,
        handler: BulkActionTxFn,
    ) -> Self {
        let name = name.into();
        self.actions.retain(|a| !same_action_name(&a.name, &name));
        self.actions.push(BulkAction {
            name,
            label: label.into(),
            handler: BulkActionHandler::Tx(handler),
        });
        self
    }

    /// Show a confirmation page before the built-in `delete_selected`
    /// action fires — the two-step delete flow
    /// (select rows → submit → "are you sure?" → confirm → delete)
    /// and closes the destructive-action footgun documented in the
    /// and closes the destructive-action footgun.
    ///
    /// When on, a POST with `action=delete_selected` and no
    /// `confirmed=true` form field renders the confirmation
    /// template (default `<table>_confirm_bulk_delete.html`) with:
    ///
    /// - `action`: `"delete_selected"`
    /// - `pks`: list of selected primary keys (string-coerced)
    /// - `objects`: each selected row (its `.fields()` plus the PK) so
    ///   the template can show *what* will be deleted, not just the id
    /// - `csrf_token`: re-stamped from cookies/headers so the
    ///   second POST reuses the same CSRF token chain
    ///
    /// The confirm button submits the same form with
    /// `confirmed=true` added; the handler short-circuits the
    /// confirmation render and runs the actual DELETE.
    ///
    /// Custom actions registered via [`Self::action`] /
    /// [`Self::tenant_action`] are NOT gated by this flag; only
    /// `delete_selected` is confirmed. Custom actions that need
    /// confirmation should
    /// implement their own confirm+submit handler shape.
    #[must_use]
    pub fn with_delete_confirmation(mut self, on: bool) -> Self {
        self.confirm_delete = on;
        self
    }

    /// Override the Tera template name used for the bulk-delete
    /// confirmation page. Default `<table>_confirm_bulk_delete.html`.
    /// Implies [`Self::with_delete_confirmation`] is on.
    #[must_use]
    pub fn with_delete_confirmation_template(mut self, name: impl Into<String>) -> Self {
        self.confirm_delete_template = Some(name.into());
        self.confirm_delete = true;
        self
    }

    /// Stamp `<column>_display` sibling fields into each row's JSON
    /// for every FK / O2O column on the schema, resolved against
    /// the target model's `#[rustango(display = "...")]` field.
    /// Lets templates render `{{ row.author_id_display }}`
    /// (`"Ada Lovelace"`) instead of just `{{ row.author_id }}`
    /// (`42`).
    ///
    /// Implementation: one extra `SELECT pk, display FROM <target>
    /// WHERE pk = ANY(...)` per FK column per page, after the main
    /// list SELECT. Cheap (1 indexed lookup per FK target, batched
    /// across the page's rows) but not free — opt in only when the
    /// templates actually need it.
    ///
    /// FK targets without a `display` field, or models not
    /// registered in the inventory (e.g. cross-binary references),
    /// are silently skipped — the row gets no `_display` sibling
    /// for that column and templates can fall back to the raw FK.
    /// NULL FK values are skipped too (no display lookup possible).
    #[must_use]
    pub fn with_fk_display(mut self, on: bool) -> Self {
        self.fk_display = on;
        self
    }

    /// Tenancy counterpart to [`Self::action`] — handler runs
    /// against the per-request `&mut PgConnection` from the
    /// [`crate::tenancy::extractors::Tenant`] extractor instead of a captured
    /// pool. Pair with [`Self::tenant_router`]. PG-only by signature.
    #[cfg(all(feature = "tenancy", feature = "postgres"))]
    #[must_use]
    pub fn tenant_action(
        mut self,
        name: impl Into<String>,
        label: impl Into<String>,
        handler: TenantBulkActionFn,
    ) -> Self {
        let name = name.into();
        self.actions.retain(|a| !same_action_name(&a.name, &name));
        self.actions.push(BulkAction {
            name,
            label: label.into(),
            handler: BulkActionHandler::Tenant(handler),
        });
        self
    }

    /// Tri-dialect tenancy bulk-action handler — sibling to
    /// [`Self::tenant_action`] but takes the per-request `&Pool` from
    /// [`crate::tenancy::extractors::Tenant::pool`] instead of `&mut PgConnection`.
    /// Works on Postgres, MySQL, and SQLite tenants uniformly.
    ///
    /// Use this everywhere going forward — `tenant_action` is kept
    /// for backwards compatibility on PG-only deployments.
    #[cfg(feature = "tenancy")]
    #[must_use]
    pub fn tenant_action_pool(
        mut self,
        name: impl Into<String>,
        label: impl Into<String>,
        handler: TenantBulkActionPoolFn,
    ) -> Self {
        let name = name.into();
        self.actions.retain(|a| !same_action_name(&a.name, &name));
        self.actions.push(BulkAction {
            name,
            label: label.into(),
            handler: BulkActionHandler::TenantPool(handler),
        });
        self
    }

    /// Mount as `GET <prefix>` rendering through `tera` from `pool`.
    /// Single-tenant pool capture — every request runs against the
    /// same pool. For tenancy projects use [`Self::tenant_router`].
    /// When [`Self::bulk_actions`] is on, also mounts `POST <prefix>`.
    #[must_use]
    pub fn router(self, prefix: &str, tera: Arc<Tera>, pool: Pool) -> Router<()> {
        self.refuse_credentials("ListView");
        let bulk = self.bulk_actions_enabled;
        let (schema, access) = (self.schema, self.access.clone());
        let state = Arc::new(ListViewState {
            vs: self,
            tera,
            pool: pool.clone(),
        });
        let route = if bulk {
            get(handle_list).post(handle_list_action)
        } else {
            get(handle_list)
        };
        let router = csrf_protected(Router::new().route(prefix, route).with_state(state));
        guarded(
            router,
            "ListView",
            schema,
            access,
            Writes::deletes(bulk),
            Some(pool),
        )
    }

    /// Tenant-aware variant — each request resolves its own
    /// connection via the [`crate::tenancy::extractors::Tenant`] extractor
    /// instead of capturing a single pool at mount time.
    /// Required for multi-tenant projects (subdomain / schema /
    /// per-tenant database). Mirrors `viewset::ViewSet::tenant_router`.
    /// When [`Self::bulk_actions`] is on, also mounts `POST <prefix>`.
    #[cfg(feature = "tenancy")]
    #[must_use]
    pub fn tenant_router(self, prefix: &str, tera: Arc<Tera>) -> Router<()> {
        self.refuse_credentials("ListView");
        let bulk = self.bulk_actions_enabled;
        let (schema, access) = (self.schema, self.access.clone());
        let state = Arc::new(TenantListViewState { vs: self, tera });
        let route = if bulk {
            get(handle_list_tenant).post(handle_list_action_tenant)
        } else {
            get(handle_list_tenant)
        };
        let router = csrf_protected(Router::new().route(prefix, route).with_state(state));
        guarded(
            router,
            "ListView",
            schema,
            access,
            Writes::deletes(bulk),
            None,
        )
    }
}

/// Action-name comparison helper. Names are stored as `String`s but
/// matched literally — no case-folding.
fn same_action_name(a: &str, b: &str) -> bool {
    a == b
}

/// Join the router-mount `prefix` with a `suffix`, trimming the
/// trailing `/` on `prefix` first so callers passing either `/posts`
/// or `/posts/` produce the same canonical path. Used by every CBV
/// `router` / `tenant_router` that mounts an off-root sub-path
/// (e.g. `<prefix>/{pk}`, `<prefix>/new`, `<prefix>/{pk}/edit`,
/// `<prefix>/{pk}/delete`).
///
/// `suffix` must include the leading `/` — `mount_path("/posts",
/// "/{pk}")` returns `"/posts/{pk}"`. The leading slash on
/// `suffix` is intentional; embedding it in the suffix keeps every
/// call site visibly self-contained (no hidden glue).
fn mount_path(prefix: &str, suffix: &str) -> String {
    format!("{}{}", prefix.trim_end_matches('/'), suffix)
}

/// The elided page range for a pager, as template-friendly values.
///
/// `{"number": n}` or `{"ellipsis": true}` per entry — Tera has no enum
/// matching, so the shape carries the discriminant as a key.
fn page_marks(total: i64, page_size: i64, page: i64) -> Vec<serde_json::Value> {
    let count = usize::try_from(total).unwrap_or(0);
    let per_page = usize::try_from(page_size).unwrap_or(1).max(1);
    let paginator = crate::api::pagination::Paginator::new(count, per_page);
    let number = usize::try_from(page).unwrap_or(1);
    paginator
        .get_elided_page_range(number, 3, 2)
        .into_iter()
        .map(|mark| match mark {
            crate::api::pagination::PageMark::Number(n) => serde_json::json!({"number": n}),
            crate::api::pagination::PageMark::Ellipsis => serde_json::json!({"ellipsis": true}),
        })
        .collect()
}

/// Extra template context, supplied per request through an axum
/// `Extension`.
///
/// A generic view builds its own `Context` from the model, which is
/// everything a standalone page needs and nothing an app with a shared
/// base template does: `{% extends "base.html" %}` fails the moment
/// that layout reads a variable the view never inserts. Middleware puts
/// one of these on the request — the signed-in user, branding, the
/// active nav section — and every view here merges it.
///
/// Per request rather than a builder argument because the useful
/// values are per request: who is signed in is not known when the
/// router is assembled. View-owned keys win on collision, so a stray
/// `object_list` cannot replace the rows.
#[derive(Clone, Default)]
pub struct ExtraContext(pub Context);

impl ExtraContext {
    /// Merge into `ctx` without letting it clobber what the view set.
    fn merge_into(parts: Option<&Self>, ctx: &mut Context) {
        let Some(extra) = parts else { return };
        let view = std::mem::take(ctx);
        *ctx = extra.0.clone();
        ctx.extend(view);
    }
}

#[derive(Clone)]
struct ListViewState {
    vs: ListView,
    tera: Arc<Tera>,
    pool: Pool,
}

async fn handle_list(
    State(state): State<Arc<ListViewState>>,
    parts: Parts,
    csrf: CsrfCookie,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let (page, page_size, offset) = match state.vs.page_window(&params) {
        Ok(w) => w,
        Err(refused) => return refused,
    };

    let (order_by, active_ordering) = match resolve_active_order(
        state.vs.schema,
        &state.vs.order_by,
        &state.vs.ordering_fields,
        &params,
    ) {
        Ok(v) => v,
        Err(msg) => return template_error(&msg),
    };
    let (select_q, count_q) = match list_queries(
        &state.vs,
        &state.pool,
        &parts,
        &params,
        order_by,
        (page_size, offset),
    )
    .await
    {
        Ok(q) => q,
        Err(refused) => return refused,
    };

    let window = (page_size, offset);
    let (mut object_list, total) =
        match read_page(&state.vs, &state.pool, (&select_q, &count_q), window).await {
            Ok(read) => read,
            Err(refused) => return refused,
        };
    if state.vs.fk_display {
        resolve_fk_displays_pool(state.vs.schema, &state.pool, &mut object_list, &parts).await;
    }

    let mut ctx = list_context(
        &state.vs,
        object_list,
        total,
        page,
        page_size,
        &active_ordering,
        &params,
    );

    // Stamp the CSRF token into the context AND set the
    // cookie on the response. ListView's bulk-action POST is gated
    // by the router's CSRF layer; without this the
    // form-rendered token is empty and every legitimate POST 403s.
    let set_cookie = stamp_csrf(&csrf, &mut ctx);
    let mut resp = render(&state.tera, &state.vs.template, ctx, &parts);
    apply_csrf_cookie(&mut resp, set_cookie);
    resp
}

/// The page and count queries of a list, for the static and tenant handlers:
/// its filters and search, the rows this request reaches, minus hidden rows.
async fn list_queries(
    vs: &ListView,
    pool: &Pool,
    parts: &Parts,
    params: &HashMap<String, String>,
    order_by: Vec<crate::core::OrderItem>,
    (page_size, offset): (i64, i64),
) -> Result<(SelectQuery, crate::core::CountQuery), Response> {
    // Search predicates are folded into where_clause by build_list_where.
    let mut where_clause = build_list_where(
        vs.schema,
        (&vs.filter_fields, &vs.filter_json_paths),
        &vs.search_fields,
        params,
    )
    .map_err(|e| bad_request(e.to_string()))?;
    for scope in row_scope(vs.schema, parts) {
        where_clause.push_and(scope);
    }
    let model = (vs.schema, vs.view_hook_scan_cap);
    hide_from_list(pool, parts, model, &mut where_clause).await?;
    let select_q = SelectQuery {
        where_clause: where_clause.clone(),
        order_by,
        limit: Some(page_size),
        offset: Some(offset),
        ..SelectQuery::new(vs.schema)
    };
    Ok((
        select_q,
        crate::core::CountQuery::new(vs.schema, where_clause),
    ))
}

/// The page's rows and the list's total, for the static and tenant handlers.
/// A last page shows the total itself; a list with a "view" hook counts.
async fn read_page(
    vs: &ListView,
    pool: &Pool,
    (select_q, count_q): (&SelectQuery, &crate::core::CountQuery),
    (page_size, offset): (i64, i64),
) -> Result<(Vec<Value>, i64), Response> {
    let fields = resolved_fields(vs.schema, vs.fields.as_deref());
    let rows = select_rows_as_json(select_q, &fields, pool)
        .await
        .map_err(|e| read_failed("query rows", &e))?;
    #[cfg(feature = "admin")]
    let hooked = crate::auth::object_permissions::Hooks::All.any(vs.schema.table, "view");
    #[cfg(not(feature = "admin"))]
    let hooked = false;
    let shown = crate::query::list_params::total_of_last_page(offset, page_size, rows.len());
    let total = match shown.filter(|_| !hooked) {
        Some(total) => total,
        None => count_rows_pool(count_q, pool)
            .await
            .map_err(|e| read_failed("count rows", &e))?,
    };
    Ok((rows, total))
}

/// The list page context; both the static and the tenant handler build it here.
fn list_context(
    vs: &ListView,
    object_list: Vec<Value>,
    total: i64,
    page: i64,
    page_size: i64,
    active_ordering: &str,
    params: &HashMap<String, String>,
) -> Context {
    let total_pages = ((total - 1).max(0) / page_size) + 1;
    let mut ctx = Context::new();
    // `1 … 7 8 9 … 42` rather than one link per page.
    ctx.insert("page_marks", &page_marks(total, page_size, page));
    let rows = json_to_tera(&Value::Array(object_list));
    // `context_object_name` adds a second binding, `{{ posts }}`.
    if !vs.context_object_name.is_empty() {
        ctx.insert_value(vs.context_object_name.clone(), rows.clone());
    }
    ctx.insert_value("object_list", rows);
    ctx.insert("page", &page);
    ctx.insert("page_size", &page_size);
    ctx.insert("total", &total);
    ctx.insert("total_pages", &total_pages);
    let has_next = page < total_pages;
    let has_prev = page > 1;
    ctx.insert("has_next", &has_next);
    ctx.insert("has_prev", &has_prev);
    ctx.insert("ordering", active_ordering);
    insert_filter_context(&mut ctx, &vs.filter_fields, params);
    insert_pagination_urls(&mut ctx, page, has_next, has_prev, params);
    insert_bulk_actions_context(&mut ctx, vs);
    ctx
}

/// `POST <prefix>` — bulk-action dispatcher. Mounted only when
/// [`ListView::bulk_actions`] is on (the `router` builder branches
/// before nesting the route). On success returns `303 See Other`
/// to the same prefix so the browser refresh after redirect doesn't
/// replay the action; failures render a plain-text 400.
async fn handle_list_action(
    State(state): State<Arc<ListViewState>>,
    req: axum::extract::Request,
) -> Response {
    let (parts, body) = req.into_parts();
    let form = match read_repeating_form(body).await {
        Ok(f) => f,
        Err(e) => return bad_request(e),
    };
    let (action, raws) = match parse_bulk_action_form(&form) {
        Ok(v) => v,
        Err(e) => return bad_request(e),
    };
    let Some(pk_field) = state.vs.schema.primary_key() else {
        return template_error(&format!(
            "model `{}` has no primary key — bulk actions require one",
            state.vs.schema.table
        ));
    };
    let pks = match coerce_selected_pks(&state.pool, state.vs.schema, pk_field, &raws).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    // Confirmation gate for the built-in delete_selected.
    // When `with_delete_confirmation(true)` is on AND the action
    // matches the built-in DELETE name AND the form lacks a
    // `confirmed=true` flag, render the confirmation template
    // instead of running the DELETE. Custom actions are NOT gated
    // by this flag.
    if state.vs.confirm_delete && action == BUILTIN_DELETE_SELECTED && !is_form_confirmed(&form) {
        let objects = match fetch_pks_as_objects_pool(
            state.vs.schema,
            pk_field,
            (&state.pool, &parts),
            &pks,
            state.vs.fields.as_deref(),
        )
        .await
        {
            Ok(o) => o,
            Err(resp) => return resp,
        };
        return render_bulk_delete_confirm(
            &state.tera,
            confirm_delete_template_name(&state.vs),
            &action,
            &raws,
            &objects,
            &parts,
        );
    }

    // Dispatch: user-registered actions first, then built-ins.
    // Back to the list as the browser addressed it, nest prefix included.
    let dispatch_path = crate::http::urls::original_uri(&parts.uri, &parts.extensions)
        .path()
        .to_owned();
    let result: Result<(), String> = if let Some(custom) = state
        .vs
        .actions
        .iter()
        .find(|a| same_action_name(&a.name, &action))
    {
        let at = (&state.pool, &parts);
        let rule = (CUSTOM_ACTION_PERM, Some(action.as_str()));
        let model = (state.vs.schema, pk_field);
        let ran = match &custom.handler {
            BulkActionHandler::Tx(f) => run_tx_action(f, model, at, &pks, rule).await,
            BulkActionHandler::Pool(f) => {
                match visible_pks_pool(model.0, pk_field, at, &pks, rule).await {
                    Ok(pks) => Ok(f(&state.pool, &pks).await),
                    Err(resp) => Err(resp),
                }
            }
            #[cfg(all(feature = "tenancy", feature = "postgres"))]
            BulkActionHandler::Tenant(_) => Ok(Err("this action was registered via \
                 tenant_action — mount the ListView via tenant_router(...) to dispatch it"
                .into())),
            #[cfg(feature = "tenancy")]
            BulkActionHandler::TenantPool(_) => Ok(Err("this action was registered via \
                 tenant_action_pool — mount the ListView via tenant_router(...) to dispatch it"
                .into())),
        };
        match ran {
            Ok(r) => r,
            Err(resp) => return resp,
        }
    } else if action == BUILTIN_DELETE_SELECTED {
        let at = (&state.pool, &parts);
        if let Err(resp) = run_delete_selected_pool(state.vs.schema, pk_field, at, &pks).await {
            return resp;
        }
        Ok(())
    } else {
        return bad_request(format!("unknown action `{action}`"));
    };

    match result {
        Ok(()) => axum::response::Redirect::to(&dispatch_path).into_response(),
        Err(msg) => bad_request(msg),
    }
}

/// Read the request body as `application/x-www-form-urlencoded`,
/// preserving repeated keys (every `_selected_action` value).
/// `axum::Form<HashMap<...>>` collapses repeats into a single value,
/// which would lose every selected row past the first.
async fn read_repeating_form(
    body: axum::body::Body,
) -> Result<HashMap<String, Vec<String>>, String> {
    use axum::body::to_bytes;
    let bytes = to_bytes(body, 4 * 1024 * 1024)
        .await
        .map_err(|e| e.to_string())?;
    let pairs: Vec<(String, String)> =
        serde_urlencoded::from_bytes(&bytes).map_err(|e| e.to_string())?;
    crate::query::list_params::reject_nul_in(pairs.iter().map(|(_, v)| v))
        .map_err(|e| e.to_string())?;
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    for (k, v) in pairs {
        out.entry(k).or_default().push(v);
    }
    Ok(out)
}

// ============================================================== DetailView

/// Render a single row of `M` looked up by primary key.
///
/// Mounts as `GET <prefix>/{pk}`. The `{pk}` segment is parsed as a
/// string (no type coercion at the URL layer); the SQL probe quotes
/// it as a `SqlValue::Text` so any PK type that compares against
/// the column's actual SQL type via Postgres' implicit casts works
/// (`i64`, `Uuid`, `String`, …).
#[derive(Clone)]
pub struct DetailView {
    schema: &'static ModelSchema,
    template: String,
    fields: Option<Vec<String>>,
    /// `context_object_name`. Renames the row
    /// under a custom Tera variable name. The legacy `"object"`
    /// key stays populated for back-compat; this just adds a
    /// second binding so templates can read `{{ post.title }}`
    /// instead of `{{ object.title }}`. Empty → no rename.
    context_object_name: String,
    /// Look the row up by a non-PK column instead of the PK. When
    /// non-empty, the URL captures the lookup value as `{lookup}`
    /// (instead of `{pk}`) and the SELECT predicate matches
    /// `WHERE <lookup_field> = <captured>` instead of `WHERE pk =
    /// <captured>`. Useful for `/posts/{slug}` style URLs.
    lookup_field: Option<String>,
    access: ViewAccess,
}

impl DetailView {
    /// Refuse to mount when a field list names a credential column.
    fn refuse_credentials(&self, who: &str) {
        let names = self.fields.iter().flatten().map(String::as_str);
        crate::core::table_policy::assert_no_credentials(self.schema, who, names);
    }

    /// # Panics
    /// On a table only the admin or its own flow serves (API keys, SSO, TOTP).
    #[must_use]
    pub fn for_model(schema: &'static ModelSchema) -> Self {
        crate::core::table_policy::assert_generic(schema, "DetailView::for_model");
        Self {
            schema,
            template: format!("{}_detail.html", schema.table),
            fields: None,
            context_object_name: String::new(),
            lookup_field: None,
            access: ViewAccess::default(),
        }
    }

    // Byte-identical setters emitted via `cbv_setters!`.
    cbv_setters!(template, fields, context_object_name);
    cbv_access!(["view"], ["view"]);

    /// Look up the row by a non-PK column. The captured URL segment
    /// matches against the named column instead of the model's
    /// primary key.
    ///
    /// Field name must exist on the schema (Rust field name OR
    /// SQL column name); unknown names produce a 500 at request
    /// time. The `unknown lookup field …` detail is logged, and
    /// reaches the response body only on the debug tier.
    ///
    /// ```ignore
    /// // /posts/{slug} → SELECT … WHERE slug = $1
    /// DetailView::for_model(Post::SCHEMA)
    ///     .lookup_field("slug")
    /// ```
    #[must_use]
    pub fn lookup_field(mut self, column: impl Into<String>) -> Self {
        self.lookup_field = Some(column.into());
        self
    }

    #[must_use]
    pub fn router(self, prefix: &str, tera: Arc<Tera>, pool: Pool) -> Router<()> {
        self.refuse_credentials("DetailView");
        let (schema, access) = (self.schema, self.access.clone());
        let state = Arc::new(DetailViewState {
            vs: self,
            tera,
            pool: pool.clone(),
        });
        let path = mount_path(prefix, "/{pk}");
        let router = Router::new()
            .route(&path, get(handle_detail))
            .with_state(state);
        guarded(router, "DetailView", schema, access, Writes::No, Some(pool))
    }

    /// Tenant-aware variant — see [`ListView::tenant_router`].
    #[cfg(feature = "tenancy")]
    #[must_use]
    pub fn tenant_router(self, prefix: &str, tera: Arc<Tera>) -> Router<()> {
        self.refuse_credentials("DetailView");
        let (schema, access) = (self.schema, self.access.clone());
        let state = Arc::new(TenantDetailViewState { vs: self, tera });
        let path = mount_path(prefix, "/{pk}");
        let router = Router::new()
            .route(&path, get(handle_detail_tenant))
            .with_state(state);
        guarded(router, "DetailView", schema, access, Writes::No, None)
    }
}

#[derive(Clone)]
struct DetailViewState {
    vs: DetailView,
    tera: Arc<Tera>,
    pool: Pool,
}

async fn handle_detail(
    State(state): State<Arc<DetailViewState>>,
    parts: Parts,
    Path(pk): Path<String>,
) -> Response {
    // `lookup_field` opt-in: probe by the named column
    // instead of the PK. Validate the name maps to a real field
    // up front so the predicate carries a real `&'static str`
    // column ident.
    let lookup = match resolve_lookup_field(state.vs.schema, state.vs.lookup_field.as_deref()) {
        Ok(f) => f,
        Err(e) => return template_error(&e),
    };
    let fields = resolved_fields(state.vs.schema, state.vs.fields.as_deref());
    let item = (state.vs.schema, lookup);
    let object = match item_object(&state.pool, &parts, item, &pk, &fields, None).await {
        Ok(o) => o,
        Err(resp) => return resp,
    };

    let mut ctx = Context::new();
    ctx.insert("object", &object);
    if !state.vs.context_object_name.is_empty() {
        ctx.insert(state.vs.context_object_name.clone(), &object);
    }

    render_with_csrf(&state.tera, &state.vs.template, ctx, &parts)
}

/// Resolve the DetailView lookup column. Returns the PK
/// field when `lookup_field` is `None`; otherwise the named
/// field. Errors when the schema has no PK and no lookup_field
/// set, or when the lookup_field name doesn't resolve.
fn resolve_lookup_field(
    schema: &'static ModelSchema,
    lookup_field: Option<&str>,
) -> Result<&'static FieldSchema, String> {
    if let Some(name) = lookup_field {
        // Match by Rust field name OR SQL column — same shape as
        // resolved_fields and the rest of the framework's
        // user-facing name resolution.
        if let Some(f) = schema
            .scalar_fields()
            .find(|f| f.name == name || f.column == name)
        {
            return Ok(f);
        }
        return Err(format!(
            "DetailView::lookup_field(\"{name}\") doesn't match any scalar field on `{}`",
            schema.table
        ));
    }
    schema.primary_key().ok_or_else(|| {
        format!(
            "model `{}` has no primary key — DetailView can't probe without an explicit lookup_field",
            schema.table
        )
    })
}

// ============================================================== DeleteView

/// Two-step delete: `GET <prefix>/{pk}/delete` renders a confirmation
/// page, `POST <prefix>/{pk}/delete` executes the delete and 303s to
/// `success_url`.
///
/// The router rejects a POST whose `_csrf` field (render
/// `{{ csrf_input | safe }}` in the form) does not match the cookie.
#[derive(Clone)]
pub struct DeleteView {
    schema: &'static ModelSchema,
    template: String,
    success_url: String,
    fields: Option<Vec<String>>,
    access: ViewAccess,
}

impl DeleteView {
    /// Refuse to mount when a field list names a credential column.
    fn refuse_credentials(&self, who: &str) {
        let names = self.fields.iter().flatten().map(String::as_str);
        crate::core::table_policy::assert_no_credentials(self.schema, who, names);
    }

    /// Start a `DeleteView` for the given schema. Defaults: template
    /// `<table>_confirm_delete.html`, redirect on success to `/`.
    ///
    /// # Panics
    /// On a table only the admin or its own flow serves (API keys, SSO, TOTP).
    /// Also on `rustango_orgs` and `rustango_org_hosts`, whose writes must claim the host.
    #[must_use]
    pub fn for_model(schema: &'static ModelSchema) -> Self {
        crate::core::table_policy::assert_generic(schema, "DeleteView::for_model");
        refuse_routing_table(schema, "DeleteView");
        Self {
            schema,
            template: format!("{}_confirm_delete.html", schema.table),
            success_url: "/".to_owned(),
            fields: None,
            access: ViewAccess::default(),
        }
    }

    // Byte-identical setters emitted via `cbv_setters!`.
    cbv_setters!(template, success_url, fields);
    cbv_access!(["delete"], ["delete"]);

    /// Mount as `GET`/`POST <prefix>/{pk}/delete`.
    #[must_use]
    pub fn router(self, prefix: &str, tera: Arc<Tera>, pool: Pool) -> Router<()> {
        self.refuse_credentials("DeleteView");
        let (schema, access) = (self.schema, self.access.clone());
        let success = SuccessTarget::new(&self.success_url, schema, "DeleteView", true);
        let state = Arc::new(DeleteViewState {
            vs: self,
            success,
            tera,
            pool: pool.clone(),
        });
        let path = mount_path(prefix, "/{pk}/delete");
        let router = csrf_protected(
            Router::new()
                .route(
                    &path,
                    axum::routing::get(handle_delete_confirm).post(handle_delete_submit),
                )
                .with_state(state),
        );
        guarded(
            router,
            "DeleteView",
            schema,
            access,
            Writes::Deletes,
            Some(pool),
        )
    }

    /// Tenant-aware variant — see [`ListView::tenant_router`].
    #[cfg(feature = "tenancy")]
    #[must_use]
    pub fn tenant_router(self, prefix: &str, tera: Arc<Tera>) -> Router<()> {
        self.refuse_credentials("DeleteView");
        let (schema, access) = (self.schema, self.access.clone());
        let success = SuccessTarget::new(&self.success_url, schema, "DeleteView", true);
        let state = Arc::new(TenantDeleteViewState {
            vs: self,
            success,
            tera,
        });
        let path = mount_path(prefix, "/{pk}/delete");
        let router = csrf_protected(
            Router::new()
                .route(
                    &path,
                    axum::routing::get(handle_delete_confirm_tenant)
                        .post(handle_delete_submit_tenant),
                )
                .with_state(state),
        );
        guarded(router, "DeleteView", schema, access, Writes::Deletes, None)
    }
}

#[derive(Clone)]
struct DeleteViewState {
    vs: DeleteView,
    success: SuccessTarget,
    tera: Arc<Tera>,
    pool: Pool,
}

async fn handle_delete_confirm(
    State(state): State<Arc<DeleteViewState>>,
    parts: Parts,
    Path(pk): Path<String>,
    csrf: CsrfCookie,
) -> Response {
    let Some(pk_field) = state.vs.schema.primary_key() else {
        return template_error(&format!(
            "model `{}` has no primary key — DeleteView can't probe by PK",
            state.vs.schema.table
        ));
    };
    let fields = resolved_fields(state.vs.schema, state.vs.fields.as_deref());
    let item = (state.vs.schema, pk_field);
    let delete = Some("delete");
    let object = match item_object(&state.pool, &parts, item, &pk, &fields, delete).await {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    let mut ctx = Context::new();
    ctx.insert("object", &object);
    let set_cookie = stamp_csrf(&csrf, &mut ctx);
    let mut resp = render(&state.tera, &state.vs.template, ctx, &parts);
    apply_csrf_cookie(&mut resp, set_cookie);
    resp
}

async fn handle_delete_submit(
    State(state): State<Arc<DeleteViewState>>,
    parts: Parts,
    Path(pk): Path<String>,
) -> Response {
    delete_submit((&state.vs, &state.success), &state.pool, &parts, &pk).await
}

/// The DeleteView POST shared by the static and tenant routers.
async fn delete_submit(
    (vs, success): (&DeleteView, &SuccessTarget),
    pool: &Pool,
    parts: &Parts,
    pk: &str,
) -> Response {
    let Some(pk_field) = vs.schema.primary_key() else {
        return template_error(&format!(
            "model `{}` has no primary key — DeleteView can't delete by PK",
            vs.schema.table
        ));
    };
    let (schema, key) = (vs.schema, pk_or_404!(pool, vs.schema, pk_field, pk));
    let by_pk = WhereExpr::Predicate(Filter::new(pk_field.column, Op::Eq, key.clone()));
    let row = SelectQuery::by_pk(schema, pk_field.column, key.clone()).visible(parts);
    let row_where = row.where_clause.clone();
    let mut tx = match lock_row(pool, parts, row, Some("delete")).await {
        Ok(tx) => tx,
        Err(resp) => return resp,
    };
    // A soft-delete model stamps its column instead, as the admin does.
    let stamp = schema.soft_delete_column.map(|col| {
        let now = Some(chrono::Utc::now());
        crate::orm::soft_delete::__mark_query(schema, col, pk_field.column, key, now).visible(parts)
    });
    if stamp.is_none() {
        if let Err(resp) = refuse_cascade(&mut tx, parts, schema, row_where.clone()).await {
            let _ = tx.rollback().await;
            return resp;
        }
    }
    let deleted =
        crate::orm::audit::remove_rows_tx(&mut tx, schema, (row_where, by_pk), stamp.as_ref());
    let deleted = match deleted.await {
        Ok(n) if n > 0 => tx.commit().await.map(|()| n),
        other => {
            let _ = tx.rollback().await;
            other
        }
    };
    match deleted {
        Ok(0) => not_found(),
        // `{pk}` still fills after a delete: a soft-delete model may
        // redirect to its tombstone page.
        Ok(_) => success.after_write(pk),
        Err(e) => delete_failed(&e),
    }
}

// ============================================================== CreateView

/// `GET <prefix>/new` renders an empty form, `POST <prefix>/new`
/// inserts the row and 303s to `success_url`.
///
/// Form rendering is data-driven: the GET handler stamps a `form`
/// object into the Tera context with typed field metadata
/// (`name`, `column`, `ty`, `required`, `max_length`, `value`) so
/// templates can iterate `{% for field in form.fields %}` and
/// produce whatever HTML they want. The framework doesn't pre-bake
/// field HTML — that's a layout decision projects own.
///
/// POST handling parses `application/x-www-form-urlencoded` bodies,
/// coerces each value to `SqlValue` from the field's declared type,
/// and builds an `InsertQuery` skipping `Auto<T>` PKs (so Postgres'
/// DEFAULT fires). Validation errors render the form back with
/// `errors: { field_name: "message" }` in the context.
///
/// The router rejects a POST whose `_csrf` field (render
/// `{{ csrf_input | safe }}` in the form) does not match the cookie.
#[derive(Clone)]
pub struct CreateView {
    schema: &'static ModelSchema,
    template: String,
    success_url: String,
    /// The write allow-list: the only fields the form renders and a POST sets.
    fields: Vec<String>,
    validator: Option<Validator>,
    access: ViewAccess,
}

impl CreateView {
    /// Refuse to mount when a field list names a credential column.
    fn refuse_credentials(&self, who: &str) {
        let names = self.fields.iter().map(String::as_str);
        crate::core::table_policy::assert_no_credentials(self.schema, who, names);
    }

    /// Start a `CreateView` that renders and writes only `fields` (names or
    /// columns); any other posted key is ignored. Defaults: template
    /// `<table>_form.html`, redirect to `/` on success.
    ///
    /// # Panics
    /// On a table only the admin or its own flow serves (API keys, SSO, TOTP).
    /// Also on `rustango_orgs` and `rustango_org_hosts`, whose writes must claim the host.
    #[must_use]
    pub fn for_model(schema: &'static ModelSchema, fields: &[&str]) -> Self {
        crate::core::table_policy::assert_generic(schema, "CreateView::for_model");
        refuse_routing_table(schema, "CreateView");
        Self {
            schema,
            template: format!("{}_form.html", schema.table),
            success_url: "/".to_owned(),
            fields: fields.iter().map(|s| (*s).to_owned()).collect(),
            validator: None,
            access: ViewAccess::default(),
        }
    }

    // Byte-identical setters emitted via `cbv_setters!`.
    cbv_setters!(template, success_url);
    cbv_access!(["add"], ["add"]);

    /// Install a closure-based validator that runs after schema-level
    /// type coercion + bounds checks but before the SQL INSERT.
    /// Returning `Err(FormErrors)` re-renders the form with the
    /// merged error map and a 422 status.
    ///
    /// ```ignore
    /// CreateView::for_model(Post::SCHEMA, &["title", "body"])
    ///     .validator(|data| {
    ///         let mut errs = FormErrors::default();
    ///         if data.get("title").map_or(true, |s| s.len() < 5) {
    ///             errs.add("title", "must be at least 5 characters");
    ///         }
    ///         if errs.is_empty() { Ok(()) } else { Err(errs) }
    ///     })
    ///     .router("/posts", tera, pool)
    /// ```
    #[must_use]
    pub fn validator<F>(mut self, f: F) -> Self
    where
        F: Fn(&HashMap<String, String>) -> Result<(), crate::forms::FormErrors>
            + Send
            + Sync
            + 'static,
    {
        self.validator = Some(Arc::new(f));
        self
    }

    /// Convenience: wire a `#[derive(Form)]` struct as the validator.
    /// The view runs `F::parse(data)` on every POST and re-renders
    /// the form with the collected errors when parse fails.
    /// `min_length` / `regex` / custom-validator-fn / cross-field
    /// validators all flow into the form's error map.
    ///
    /// ## What `.form::<F>()` does NOT do (yet)
    ///
    /// The parsed `F` value is **discarded** after validation —
    /// only its `parse` method's pass/fail outcome is consumed.
    /// The actual SQL INSERT still uses the framework's schema-
    /// driven type coercion path
    /// ([`crate::forms::collect_values`]), so `F`'s typed fields
    /// are not the source of truth for column values. Differences
    /// between `F` and the model schema (e.g. `F` has a
    /// `confirm_password` field with no model column, or `F`'s
    /// `i32 score` differs from the model's `i64 score`) are
    /// silently ignored on the SQL side. Making the form the single
    /// source of truth is a future enhancement;
    /// for now `.form::<F>()` is a *validation-only* hook.
    ///
    /// ## Example
    ///
    /// ```ignore
    /// #[derive(rustango::Form)]
    /// pub struct PostForm {
    ///     #[form(min_length = 5)]
    ///     title: String,
    ///     #[form(min_length = 1)]
    ///     body: String,
    /// }
    ///
    /// CreateView::for_model(Post::SCHEMA, &["title", "body"])
    ///     .form::<PostForm>()    // F's validators run; F's parsed value is dropped
    ///     .router("/posts", tera, pool)
    /// ```
    #[must_use]
    pub fn form<F: crate::forms::Form>(self) -> Self {
        self.validator(|data| F::parse(data).map(|_| ()))
    }

    /// Mount as `GET`/`POST <prefix>/new`.
    #[must_use]
    pub fn router(self, prefix: &str, tera: Arc<Tera>, pool: Pool) -> Router<()> {
        self.refuse_credentials("CreateView");
        let state = Arc::new(FormViewState {
            schema: self.schema,
            template: self.template.clone(),
            success: SuccessTarget::new(&self.success_url, self.schema, "CreateView", false),
            fields: self.fields.clone(),
            context_fields: Vec::new(),
            tera,
            pool: pool.clone(),
            validator: self.validator.clone(),
        });
        let path = mount_path(prefix, "/new");
        let router = csrf_protected(
            Router::new()
                .route(
                    &path,
                    axum::routing::get(handle_create_get).post(handle_create_post),
                )
                .with_state(state),
        );
        guarded(
            router,
            "CreateView",
            self.schema,
            self.access,
            Writes::Edits,
            Some(pool),
        )
    }

    /// Tenant-aware variant — see [`ListView::tenant_router`].
    #[cfg(feature = "tenancy")]
    #[must_use]
    pub fn tenant_router(self, prefix: &str, tera: Arc<Tera>) -> Router<()> {
        self.refuse_credentials("CreateView");
        let state = Arc::new(TenantFormViewState {
            schema: self.schema,
            template: self.template,
            success: SuccessTarget::new(&self.success_url, self.schema, "CreateView", false),
            fields: self.fields,
            context_fields: Vec::new(),
            tera,
            validator: self.validator,
        });
        let path = mount_path(prefix, "/new");
        let router = csrf_protected(
            Router::new()
                .route(
                    &path,
                    axum::routing::get(handle_create_get_tenant).post(handle_create_post_tenant),
                )
                .with_state(state),
        );
        guarded(
            router,
            "CreateView",
            self.schema,
            self.access,
            Writes::Edits,
            None,
        )
    }
}

// ============================================================== UpdateView

/// `GET <prefix>/{pk}/edit` renders a form prefilled from the row;
/// `POST <prefix>/{pk}/edit` updates the row and 303s to `success_url`.
///
/// Same field-rendering and form-parsing rules as [`CreateView`] —
/// templates should be interchangeable. The PK column is read-only
/// (skipped from the form fields) since the URL already pins it.
///
/// A listed field the POST leaves out keeps its stored value, except a
/// `bool`: browsers send nothing for an unticked checkbox, so it is `false`.
#[derive(Clone)]
pub struct UpdateView {
    schema: &'static ModelSchema,
    template: String,
    success_url: String,
    /// The write allow-list, as on [`CreateView`].
    fields: Vec<String>,
    /// Read-only columns `object` carries beyond `fields` and the pk.
    context_fields: Vec<String>,
    validator: Option<Validator>,
    access: ViewAccess,
}

impl UpdateView {
    /// Refuse to mount when a field list names a credential column.
    fn refuse_credentials(&self, who: &str) {
        let names = self
            .fields
            .iter()
            .chain(&self.context_fields)
            .map(String::as_str);
        crate::core::table_policy::assert_no_credentials(self.schema, who, names);
    }

    /// Start an `UpdateView` that renders and writes only `fields`; see
    /// [`CreateView::for_model`]. `object` holds `fields` and the primary key.
    ///
    /// # Panics
    /// On a table only the admin or its own flow serves (API keys, SSO, TOTP).
    /// Also on `rustango_orgs` and `rustango_org_hosts`, whose writes must claim the host.
    #[must_use]
    pub fn for_model(schema: &'static ModelSchema, fields: &[&str]) -> Self {
        crate::core::table_policy::assert_generic(schema, "UpdateView::for_model");
        refuse_routing_table(schema, "UpdateView");
        Self {
            schema,
            template: format!("{}_form.html", schema.table),
            success_url: "/".to_owned(),
            fields: fields.iter().map(|s| (*s).to_owned()).collect(),
            context_fields: Vec::new(),
            validator: None,
            access: ViewAccess::default(),
        }
    }

    // Byte-identical setters emitted via `cbv_setters!`.
    cbv_setters!(template, success_url);
    cbv_access!(["change"], ["change"]);

    /// Extra columns `object` carries for the template to show; never written.
    ///
    /// # Panics
    /// On a name that is neither a field nor a column of the model.
    #[must_use]
    pub fn context_fields(mut self, names: &[&str]) -> Self {
        let schema = self.schema;
        let unknown: Vec<&str> = names
            .iter()
            .copied()
            .filter(|n| schema.field(n).is_none() && schema.field_by_column(n).is_none())
            .collect();
        if !unknown.is_empty() {
            let known: Vec<&str> = schema.fields.iter().map(|f| f.name).collect();
            panic!(
                "UpdateView context_fields: `{}` has no field {unknown:?}. Fields on this model: {known:?}",
                schema.table
            );
        }
        self.context_fields = names.iter().map(|s| (*s).to_owned()).collect();
        self
    }

    /// Install a closure-based validator. Same shape and semantics
    /// as [`CreateView::validator`].
    #[must_use]
    pub fn validator<F>(mut self, f: F) -> Self
    where
        F: Fn(&HashMap<String, String>) -> Result<(), crate::forms::FormErrors>
            + Send
            + Sync
            + 'static,
    {
        self.validator = Some(Arc::new(f));
        self
    }

    /// Wire a `#[derive(Form)]` struct as the validator. Same shape
    /// and semantics as [`CreateView::form`].
    #[must_use]
    pub fn form<F: crate::forms::Form>(self) -> Self {
        self.validator(|data| F::parse(data).map(|_| ()))
    }

    /// Mount as `GET`/`POST <prefix>/{pk}/edit`.
    #[must_use]
    pub fn router(self, prefix: &str, tera: Arc<Tera>, pool: Pool) -> Router<()> {
        self.refuse_credentials("UpdateView");
        let state = Arc::new(FormViewState {
            schema: self.schema,
            template: self.template.clone(),
            success: SuccessTarget::new(&self.success_url, self.schema, "UpdateView", true),
            fields: self.fields.clone(),
            context_fields: self.context_fields.clone(),
            tera,
            pool: pool.clone(),
            validator: self.validator.clone(),
        });
        let path = mount_path(prefix, "/{pk}/edit");
        let router = csrf_protected(
            Router::new()
                .route(
                    &path,
                    axum::routing::get(handle_update_get).post(handle_update_post),
                )
                .with_state(state),
        );
        guarded(
            router,
            "UpdateView",
            self.schema,
            self.access,
            Writes::Edits,
            Some(pool),
        )
    }

    /// Tenant-aware variant — see [`ListView::tenant_router`].
    #[cfg(feature = "tenancy")]
    #[must_use]
    pub fn tenant_router(self, prefix: &str, tera: Arc<Tera>) -> Router<()> {
        self.refuse_credentials("UpdateView");
        let state = Arc::new(TenantFormViewState {
            schema: self.schema,
            template: self.template,
            success: SuccessTarget::new(&self.success_url, self.schema, "UpdateView", true),
            fields: self.fields,
            context_fields: self.context_fields,
            tera,
            validator: self.validator,
        });
        let path = mount_path(prefix, "/{pk}/edit");
        let router = csrf_protected(
            Router::new()
                .route(
                    &path,
                    axum::routing::get(handle_update_get_tenant).post(handle_update_post_tenant),
                )
                .with_state(state),
        );
        guarded(
            router,
            "UpdateView",
            self.schema,
            self.access,
            Writes::Edits,
            None,
        )
    }
}

// ============================================================== form-view shared

/// User-supplied validation hook installed on `CreateView` /
/// `UpdateView` via [`CreateView::validator`] / [`UpdateView::validator`]
/// (or the `Form`-trait convenience [`CreateView::form`] /
/// [`UpdateView::form`]). Runs *after* schema-level type coercion +
/// max_length / min / max bounds (which the framework owns) but
/// *before* the SQL INSERT/UPDATE. Returning `Err(FormErrors)`
/// re-renders the form with the merged error map and a 422 status.
pub type Validator =
    Arc<dyn Fn(&HashMap<String, String>) -> Result<(), crate::forms::FormErrors> + Send + Sync>;

#[derive(Clone)]
struct FormViewState {
    schema: &'static ModelSchema,
    template: String,
    success: SuccessTarget,
    fields: Vec<String>,
    /// [`UpdateView::context_fields`]; empty on a CreateView.
    context_fields: Vec<String>,
    tera: Arc<Tera>,
    pool: Pool,
    /// Optional user-supplied validator (`#[derive(Form)]`-derived
    /// `min_length` / `regex` / custom validator chain), so business
    /// validation is not re-implemented per project on top of the
    /// type-coercion path.
    validator: Option<Validator>,
}

impl FormViewState {
    fn page(&self) -> FormPage<'_> {
        FormPage {
            schema: self.schema,
            fields: &self.fields,
            context_fields: &self.context_fields,
            tera: &self.tera,
            template: &self.template,
        }
    }
}

/// Field metadata stamped into the Tera context for `{% for field
/// in form.fields %}` iteration. Mirrors the relevant subset of
/// [`crate::core::FieldSchema`] in a serde-friendly shape so
/// templates don't have to know the schema types.
#[derive(serde::Serialize)]
struct FormField {
    name: &'static str,
    column: &'static str,
    /// Lowercase string of the SQL type — `"string" | "i32" | "i64"
    /// | "f32" | "f64" | "bool" | "datetime" | "date" | "uuid" |
    /// "json"`. Templates branch on this to pick `<input type=…>`.
    ty: &'static str,
    required: bool,
    /// A checkbox can't say NULL: a nullable bool needs a three-way input.
    nullable: bool,
    max_length: Option<u32>,
    /// Current value as a string ("" on Create, current row value
    /// on Update, or the user's submitted value on a re-rendered
    /// form after validation failure).
    value: String,
}

/// Walk the schema and produce the form-fields slice. Skips:
/// - the primary key on update (UpdateView pins it from the URL); a
///   natural PK is input on create
/// - `Auto<T>` fields generally (server-assigned)
/// - `generated_as` columns (DB-computed)
/// - relations whose target is a foreign table (FK/M2M handling
///   needs picker UI; templates can render IDs as plain inputs in
///   the meantime — relation fields render with `ty = "i64"` etc.)
fn form_fields(
    schema: &'static ModelSchema,
    allowed: &[String],
    values: &HashMap<String, String>,
    kind: crate::core::WriteKind,
) -> Vec<FormField> {
    schema
        .fields
        .iter()
        .filter(|f| takes_input(schema, f, kind) && is_listed(allowed, f))
        .map(|f| {
            let value = values.get(f.name).or_else(|| values.get(f.column));
            let value = match f.ty {
                // `on` from a POST, `true` from a row: one spelling for the template.
                crate::core::FieldType::Bool => {
                    let raw = value.map_or("", String::as_str);
                    crate::forms::checkbox(raw).map_or_else(|| raw.to_owned(), |b| b.to_string())
                }
                _ => value.cloned().unwrap_or_default(),
            };
            FormField {
                name: f.name,
                column: f.column,
                ty: field_type_label(f.ty),
                required: input_required(f, kind),
                nullable: f.nullable,
                max_length: f.max_length,
                value,
            }
        })
        .collect()
}

/// Whether the input must be filled. An unticked checkbox is `false`, a
/// `blank` string may be empty, and on create an empty defaulted field
/// takes its column default, so none of those is `required`.
fn input_required(f: &FieldSchema, kind: crate::core::WriteKind) -> bool {
    use crate::core::FieldType as T;
    !f.nullable
        && f.ty != T::Bool
        && !(f.blank && f.ty == T::String)
        && !(kind == crate::core::WriteKind::Insert
            && crate::forms::absent_takes_default(f, crate::forms::Encoding::Form))
}

fn field_type_label(ty: crate::core::FieldType) -> &'static str {
    use crate::core::FieldType as T;
    match ty {
        T::String => "string",
        T::I16 => "i16",
        T::I32 => "i32",
        T::I64 => "i64",
        T::F32 => "f32",
        T::F64 => "f64",
        T::Bool => "bool",
        T::DateTime => "datetime",
        T::Date => "date",
        T::Time => "time",
        T::Uuid => "uuid",
        T::Json => "json",
        T::Decimal => "decimal",
        T::Binary => "binary",
        // PG array columns.
        T::Array(_) => "array",
        // PG range columns.
        T::Range(_) => "range",
        // PG hstore columns.
        T::HStore => "hstore",
        // Pgvector columns.
        T::Vector(_) => "vector",
        // PostGIS geometry columns.
        T::Geometry(_) => "geometry",
    }
}

/// Substitute the `{pk}` placeholder in a `success_url` with a
/// known PK string. Used by `UpdateView` / `DeleteView` where the
/// PK is already in scope from the URL path — no row read
/// required. The `CreateView` equivalent is [`saved_values`],
/// which reads the saved row.
///
/// No-op when the placeholder isn't present.
fn substitute_pk(template: &str, pk: &str) -> String {
    if !template.contains("{pk}") {
        return template.to_owned();
    }
    // Encoded as a path segment: a raw CR/LF panics `Redirect::to`.
    crate::http::url_codec::fill_pk_segment(template, pk)
}

/// Each placeholder's value on the saved row: the PK as written (not
/// `MySQL`'s `LAST_INSERT_ID()` for a client-set one), every other
/// field read back by PK, so each type decodes as its backend stores it.
async fn saved_values<'t>(
    pool: &Pool,
    fields: &[(&'t str, &'static crate::core::FieldSchema)],
    query: &crate::core::InsertQuery,
    row: &crate::sql::InsertReturningPool,
) -> Result<Vec<(&'t str, String)>, String> {
    let schema = query.model;
    let pk_field = schema
        .primary_key()
        .ok_or("success_url placeholders need a primary key")?;
    let pk = crate::sql::inserted_pk(query, row, pk_field).map_err(|e| e.to_string())?;
    let others: Vec<&'static crate::core::FieldSchema> = fields
        .iter()
        .map(|(_, f)| *f)
        .filter(|f| !f.primary_key)
        .collect();
    let saved = if others.is_empty() {
        serde_json::Value::Null
    } else {
        let q = SelectQuery::by_pk(schema, pk_field.column, pk.clone());
        select_one_row_as_json(&q, &others, pool)
            .await
            .map_err(|e| e.to_string())?
            .ok_or("the saved row cannot be read back")?
    };
    let mut out = Vec::with_capacity(fields.len());
    for (name, field) in fields {
        let v = if field.primary_key {
            pk.to_display_string()
        } else {
            match saved.get(field.name) {
                Some(serde_json::Value::String(s)) => s.clone(),
                Some(serde_json::Value::Null) | None => {
                    return Err(format!("`{{{name}}}` is empty on the saved row"));
                }
                Some(other) => other.to_string(),
            }
        };
        out.push((*name, v));
    }
    Ok(out)
}

/// Where a write view redirects after a POST, checked when its router is built.
#[derive(Clone, Debug)]
enum SuccessTarget {
    /// A same-site path; its placeholders are filled as they always were.
    Path(String),
    /// A `register_url!` name, with the field that fills each of its params.
    Route {
        name: String,
        params: Vec<(&'static str, &'static FieldSchema)>,
    },
}

impl SuccessTarget {
    /// `spec` read as [`resolve_url`](crate::http::shortcuts::resolve_url)
    /// does: a same-site path, else a route name.
    ///
    /// # Panics
    /// On a name no `register_url!` holds, or a param the view cannot fill:
    /// after an update or delete (`pk_only`) only the primary key is known.
    fn new(spec: &str, schema: &'static ModelSchema, view: &str, pk_only: bool) -> Self {
        if let Some(path) = crate::http::shortcuts::same_site_url(spec) {
            // `{id}` is the key there too, as on a name.
            let id_is_pk = placeholder_field(schema, "id").is_some_and(|f| f.primary_key);
            return Self::Path(if pk_only && id_is_pk {
                path.replace("{id}", "{pk}")
            } else {
                path
            });
        }
        let keys = crate::http::urls::route_params(spec)
            .unwrap_or_else(|e| panic!("{view} success_url `{spec}` is no same-site path: {e}"));
        let params: Vec<_> = keys
            .into_iter()
            .map(|key| {
                let field = placeholder_field(schema, key).filter(|f| !pk_only || f.primary_key);
                let field = field.unwrap_or_else(|| {
                    let known = if pk_only {
                        "`{pk}` or `{id}` (the primary key)"
                    } else {
                        "a field"
                    };
                    panic!(
                        "{view} success_url `{spec}`: `{{{key}}}` must be {known} of `{}`",
                        schema.table
                    )
                });
                (key, field)
            })
            .collect();
        let pks = schema.fields.iter().filter(|f| f.primary_key).count();
        assert!(
            params.is_empty() || pks == 1,
            "{view} success_url `{spec}` needs one primary key column on `{}` to fill its params",
            schema.table
        );
        Self::Route {
            name: spec.to_owned(),
            params,
        }
    }

    /// The fields to read back after an insert.
    fn fields<'a>(
        &'a self,
        schema: &'static ModelSchema,
    ) -> Result<Vec<(&'a str, &'static FieldSchema)>, String> {
        match self {
            Self::Path(t) => success_url_fields(t, schema),
            Self::Route { params, .. } => Ok(params.clone()),
        }
    }

    /// The URL with each param's value; a route reverses (and encodes) them.
    /// A value that turns it off-site (a `{*rest}` of `/evil.example`) is an error.
    fn fill(&self, values: &[(&str, String)]) -> Result<String, String> {
        let url = match self {
            Self::Path(t) => {
                let mut out = t.clone();
                for (name, v) in values {
                    let encoded = crate::http::url_codec::encode_segment(v);
                    out = out.replace(&format!("{{{name}}}"), &encoded);
                }
                out
            }
            Self::Route { name, .. } => {
                let params = values.iter().map(|(k, v)| (*k, v.clone())).collect();
                crate::http::urls::reverse(name, &params).map_err(|e| e.to_string())?
            }
        };
        same_site(url)
    }

    /// The redirect after an update or delete, where only the PK is known.
    fn after_write(&self, pk: &str) -> Response {
        let url = match self {
            Self::Path(t) => same_site(substitute_pk(t, pk)),
            Self::Route { params, .. } => {
                let values: Vec<_> = params.iter().map(|(k, _)| (*k, pk.to_owned())).collect();
                self.fill(&values)
            }
        };
        match url {
            Ok(url) => axum::response::Redirect::to(&url).into_response(),
            Err(e) => template_error(&format!("success_url: {e}")),
        }
    }
}

/// `url` when it stays on this site; the last check before a `Location`.
fn same_site(url: String) -> Result<String, String> {
    crate::http::shortcuts::same_site_url(&url)
        .ok_or_else(|| format!("`{url}` is not a same-site URL"))
}

/// The field a `success_url` `{name}` reads: `{pk}` is the primary key, and so
/// is `{id}` on a model with no `id` field.
fn placeholder_field(schema: &'static ModelSchema, name: &str) -> Option<&'static FieldSchema> {
    match name {
        "pk" => schema.primary_key(),
        "id" => schema.field("id").or_else(|| schema.primary_key()),
        _ => schema.field(name),
    }
}

/// Where a create goes when its `success_url` cannot be filled: the path
/// before the first placeholder, so the saved row is never re-submitted.
fn success_url_fallback(template: &str) -> String {
    let fixed = template.split('{').next().unwrap_or("");
    match fixed.rfind('/') {
        Some(i) => fixed[..=i].to_owned(),
        None => "/".to_owned(),
    }
}

/// Walk the template and collect every `{name}` placeholder. Plain
/// strings without braces yield an empty vec — the caller
/// short-circuits.
///
/// Recognizes `{name}` only when `name` is a valid field-shape
/// identifier (alphanumeric + `_`). Stray `{` characters in the
/// path (e.g. `/posts/{pk}/{}` — empty placeholder is treated as
/// not-a-placeholder) are left intact.
fn parse_success_url_placeholders(template: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('}') else {
            break;
        };
        let candidate = &after[..end];
        if !candidate.is_empty()
            && candidate
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            out.push(candidate);
        }
        rest = &after[end + 1..];
    }
    out
}

/// The field each `{name}` of a `CreateView` `success_url` reads, `{pk}`
/// resolved. Checked before the INSERT, so a bad template never follows a
/// committed write.
fn success_url_fields<'t>(
    template: &'t str,
    schema: &'static crate::core::ModelSchema,
) -> Result<Vec<(&'t str, &'static crate::core::FieldSchema)>, String> {
    let mut out = Vec::new();
    for name in parse_success_url_placeholders(template) {
        let field = placeholder_field(schema, name).ok_or_else(|| match name {
            "pk" => "success_url contains `{pk}` placeholder but the model has no primary key"
                .to_owned(),
            _ => format!(
                "success_url placeholder `{{{name}}}` does not match any field on `{}`",
                schema.table
            ),
        })?;
        out.push((name, field));
    }
    if !out.is_empty() && schema.primary_key().is_none() {
        return Err(format!(
            "success_url placeholders need a primary key on `{}` to read the saved row",
            schema.table
        ));
    }
    Ok(out)
}

/// A URL-path PK (or lookup) value bound as the field's type, or `None`
/// when it does not parse, so the caller 404s instead of a PG cast 500.
fn coerce_pk(field: &crate::core::FieldSchema, raw: &str) -> Option<SqlValue> {
    match crate::forms::parse_pk_string(field, raw) {
        // Only a type no key can have falls back; a refused key stays refused.
        Err(crate::forms::FormError::UnsupportedPk { .. }) => {
            crate::forms::parse_form_value(field, Some(raw)).ok()
        }
        parsed => parsed.ok(),
    }
}

/// [`coerce_pk`] bound as the row stores it (a SQLite UUID key may be TEXT).
async fn stored_pk(
    pool: &Pool,
    schema: &'static ModelSchema,
    field: &'static crate::core::FieldSchema,
    raw: &str,
) -> Result<Option<SqlValue>, crate::sql::ExecError> {
    let Some(key) = coerce_pk(field, raw) else {
        return Ok(None);
    };
    crate::sql::stored_key(pool, schema, field, key, raw).await
}

async fn handle_create_get(
    State(state): State<Arc<FormViewState>>,
    parts: Parts,
    csrf: CsrfCookie,
) -> Response {
    state.page().render(
        &FormMode::Create,
        &HashMap::new(),
        &HashMap::new(),
        &csrf,
        &parts,
    )
}

async fn handle_create_post(
    State(state): State<Arc<FormViewState>>,
    parts: Parts,
    crate::http::Form(form): crate::http::Form,
) -> Response {
    let form = canonical_form(state.schema, form);
    let (mut columns, mut values, mut errors) = parse_request_form(
        (state.schema, &state.fields),
        &form,
        crate::core::WriteKind::Insert,
        &parts,
    );
    merge_validator_errors(state.validator.as_ref(), &form, &mut errors);
    if !errors.is_empty() {
        return state.page().render(
            &FormMode::Create,
            &form,
            &errors,
            &CsrfCookie::of(&parts),
            &parts,
        );
    }
    // Schema-driven INSERT: nothing else supplies these.
    crate::forms::stamp_auto_timestamps(state.schema, &mut columns, &mut values);
    match create_insert(
        (&state.pool, &parts),
        state.schema,
        &state.success,
        columns,
        values,
    )
    .await
    {
        Ok(url) => axum::response::Redirect::to(&url).into_response(),
        Err(WriteFailed::Refused(errors)) => state.page().render(
            &FormMode::Create,
            &form,
            &errors,
            &CsrfCookie::of(&parts),
            &parts,
        ),
        Err(WriteFailed::Error(resp)) => resp,
    }
}

/// Why a CreateView INSERT or UpdateView UPDATE did not redirect.
enum WriteFailed {
    /// The database refused a value (a taken unique, a missing FK target,
    /// NOT NULL, CHECK): errors for the form.
    Refused(HashMap<String, String>),
    /// Anything else: an opaque 500.
    Error(Response),
}

/// Form errors for a refusal other than a taken unique.
fn refused_errors(r: crate::sql::Refusal, e: &crate::sql::ExecError) -> WriteFailed {
    tracing::warn!(target: "rustango::template_views", error = %e, "write refused");
    WriteFailed::Refused(HashMap::from([(
        "__all__".to_owned(),
        r.message().to_owned(),
    )]))
}

/// A DELETE the database refused: rows still pointing at it are a 409,
/// anything else a logged 500.
fn delete_failed(e: &crate::sql::ExecError) -> Response {
    if e.is_still_referenced() {
        return (StatusCode::CONFLICT, crate::sql::STILL_REFERENCED).into_response();
    }
    read_failed("delete row", &e)
}

/// The CreateView INSERT shared by the static and tenant routers; returns
/// the redirect target.
async fn create_insert(
    (pool, parts): (&Pool, &Parts),
    schema: &'static ModelSchema,
    success: &SuccessTarget,
    columns: Vec<&'static str>,
    values: Vec<SqlValue>,
) -> Result<String, WriteFailed> {
    let check = WrittenCheck::created(schema, parts).map_err(WriteFailed::Error)?;
    hidden_fk((pool, None, parts), schema, (&columns, &values), None).await?;
    // Placeholders are checked now; their values are read after the write.
    let fields = success
        .fields(schema)
        .map_err(|e| WriteFailed::Error(template_error(&e)))?;
    // An audited create needs the new PK for its audit row.
    let audited_pk = schema
        .primary_key()
        .filter(|_| crate::orm::audit::audits_creates(schema));
    let returning: Vec<&'static str> = schema
        .primary_key()
        .filter(|_| !fields.is_empty() || audited_pk.is_some() || check.is_some())
        .map(|pk| vec![pk.column])
        .unwrap_or_default();
    let insert_q = crate::core::InsertQuery {
        model: schema,
        columns,
        values,
        returning,
        on_conflict: None,
        generated: Vec::new(),
        table_lock_wait: None,
    };
    let result = if let Some(check) = &check {
        let Some(pk) = schema.primary_key() else {
            let msg = format!("model `{}` has no primary key to check", schema.table);
            return Err(WriteFailed::Error(template_error(&msg)));
        };
        match insert_checked((pool, parts), &insert_q, pk, check).await {
            Ok(Some(row)) => Ok(Some(row)),
            Ok(None) => return Err(WriteFailed::Error(refused())),
            Err(e) => Err(e),
        }
    } else if let Some(pk) = audited_pk {
        crate::orm::audit::insert_returning(pool, &insert_q, pk)
            .await
            .map(|(_, row)| Some(row))
    } else if insert_q.returning.is_empty() {
        crate::sql::insert_pool(&insert_q, pool)
            .await
            .map(|()| None)
    } else {
        crate::sql::insert_returning_pool(&insert_q, pool)
            .await
            .map(Some)
    };
    match result {
        Ok(row) => {
            let values = match row.filter(|_| !fields.is_empty()) {
                Some(row) => saved_values(pool, &fields, &insert_q, &row).await,
                None => Ok(Vec::new()),
            };
            match (values.and_then(|v| success.fill(&v)), success) {
                (Ok(url), _) => Ok(url),
                // The row is saved: a path does not 500 into a re-submit.
                (Err(e), SuccessTarget::Path(t)) => {
                    tracing::warn!(
                        target: "rustango::template_views",
                        table = schema.table,
                        error = %e,
                        "success_url not filled after the insert; redirecting to its fixed part"
                    );
                    Ok(success_url_fallback(t))
                }
                // A name has no fixed part to fall back to.
                (Err(e), SuccessTarget::Route { name, .. }) => {
                    let msg = format!("success_url `{name}` not filled after the insert: {e}");
                    Err(WriteFailed::Error(template_error(&msg)))
                }
            }
        }
        Err(e) if e.is_unique_violation() => Err(WriteFailed::Refused(
            duplicate_errors(
                pool,
                schema,
                insert_q.columns.iter().copied().zip(&insert_q.values),
                None,
            )
            .await,
        )),
        Err(e) => Err(match e.refusal() {
            Some(r) => refused_errors(r, &e),
            None => WriteFailed::Error(read_failed("insert row", &e)),
        }),
    }
}

/// One INSERT in its own transaction, committed only when `check` admits the
/// written row: `Ok(None)` when it does not.
async fn insert_checked(
    (pool, parts): (&Pool, &Parts),
    query: &crate::core::InsertQuery,
    pk_field: &'static FieldSchema,
    check: &WrittenCheck,
) -> Result<Option<crate::sql::InsertReturningPool>, crate::sql::ExecError> {
    let mut tx = crate::sql::write_tx(pool).await?;
    let written = match crate::orm::audit::insert_returning_tx(&mut tx, query, pk_field).await {
        Ok((pk, row)) => check
            .admits(&mut tx, parts, (query.model, pk_field, pk))
            .await
            .map(|admitted| admitted.then_some(row)),
        Err(e) => Err(e),
    };
    match written {
        Ok(Some(row)) => tx.commit().await.map(|()| Some(row)),
        other => {
            let _ = tx.rollback().await;
            other
        }
    }
}

/// A form error for the first written FK naming a target row this request
/// cannot see (its scopes or "view" hook), as a ViewSet refuses it. On
/// update, `stored` is the row's pk: a value it already holds is kept.
async fn hidden_fk(
    (pool, tx, parts): (&Pool, Option<&mut crate::sql::PoolTx<'_>>, &Parts),
    schema: &'static ModelSchema,
    (columns, values): (&[&'static str], &[SqlValue]),
    stored: Option<(&'static FieldSchema, &SqlValue)>,
) -> Result<(), WriteFailed> {
    use crate::fk_target::{first_hidden_in, FkTarget, FkWrite};
    // Scopes and live rows need no hooks; only the "view" hook is admin's.
    #[cfg(feature = "admin")]
    let gated = |model: &'static ModelSchema| {
        crate::auth::object_permissions::Hooks::All.any(model.table, "view")
    };
    #[cfg(not(feature = "admin"))]
    let gated = |_: &'static ModelSchema| false;
    let targets: Vec<FkTarget> = schema
        .scalar_fields()
        .filter(|f| columns.contains(&f.column))
        .filter_map(|f| FkTarget::of(f, |model| (row_scope(model, parts), gated(model))))
        .collect();
    if targets.is_empty() {
        return Ok(());
    }
    let pairs: Vec<(&'static str, SqlValue)> = columns
        .iter()
        .copied()
        .zip(values.iter().cloned())
        .collect();
    #[cfg(feature = "admin")]
    let admits = |t: &FkTarget, row: &Value| {
        crate::auth::object_permissions::Hooks::All.allows(
            t.rows.model.table,
            "view",
            parts,
            Some(row),
        )
    };
    #[cfg(not(feature = "admin"))]
    let admits = |_: &FkTarget, _: &Value| true;
    let owner = (schema, &row_scope(schema, parts)[..]);
    let writes = [FkWrite {
        values: &pairs,
        stored,
    }];
    match first_hidden_in(pool, tx, owner, &targets, &writes, admits).await {
        Ok(None) => Ok(()),
        Ok(Some((_, field))) => Err(WriteFailed::Refused(HashMap::from([(
            field.name.to_owned(),
            "no such object".to_owned(),
        )]))),
        Err(e) => Err(WriteFailed::Error(read_failed("check related rows", &e))),
    }
}

/// The UpdateView UPDATE shared by the static and tenant routers, judged and
/// written in one transaction; returns the rows changed, `0` when no visible
/// row has the PK.
async fn update_row(
    (pool, parts): (&Pool, &Parts),
    schema: &'static ModelSchema,
    columns: Vec<&'static str>,
    values: Vec<SqlValue>,
    (pk_field, key): (&'static FieldSchema, SqlValue),
) -> Result<u64, WriteFailed> {
    #[cfg(feature = "admin")]
    let rechecks = crate::auth::object_permissions::Hooks::All.update_rechecks(schema.table);
    #[cfg(not(feature = "admin"))]
    let rechecks = false;
    let update = crate::orm::audit::TxUpdate::for_model(schema, rechecks)
        .map_err(|e| WriteFailed::Error(read_failed("update row", &e)))?;
    let this_row = WhereExpr::Predicate(Filter::new(pk_field.column, Op::Eq, key.clone()));
    let mut stamped: Vec<(&'static str, SqlValue)> = columns
        .iter()
        .copied()
        .zip(values.iter().cloned())
        .collect();
    // An empty form stays an error, not a bare restamp.
    if !stamped.is_empty() {
        crate::forms::stamp_auto_now(schema, &mut stamped);
    }
    let set = stamped
        .into_iter()
        .map(|(column, value)| crate::core::Assignment::new(column, value))
        .collect();
    let update_q = crate::core::UpdateQuery::new(schema, set, this_row.clone()).visible(parts);
    let stored = Some((pk_field, &key));
    // Audited only on a pool, with nothing to re-check: one unlocked write.
    let Some(update) = update else {
        hidden_fk((pool, None, parts), schema, (&columns, &values), stored).await?;
        let written = crate::orm::audit::update(pool, &update_q).await.map(Some);
        return update_outcome(written, (pool, schema), (columns, &values), &this_row).await;
    };
    let row = SelectQuery::by_pk(schema, pk_field.column, key.clone()).visible(parts);
    let mut tx = lock_row(pool, parts, row, Some("change"))
        .await
        .map_err(WriteFailed::Error)?;
    let at = (pool, Some(&mut *tx), parts);
    if let Err(e) = hidden_fk(at, schema, (&columns, &values), stored).await {
        let _ = tx.rollback().await;
        return Err(e);
    }
    let check = WrittenCheck::of(schema, parts, None);
    let written = match update.run(&mut tx, &update_q, key.clone()).await {
        // A write may not move the row out of the scopes or the "view" hook.
        Ok(n) if n > 0 => match &check {
            Some(c) => c
                .admits(&mut tx, parts, (schema, pk_field, key))
                .await
                .map(|admitted| admitted.then_some(n)),
            None => Ok(Some(n)),
        },
        other => other.map(Some),
    };
    let written = match written {
        Ok(Some(n)) => tx.commit().await.map(|()| Some(n)),
        other => {
            let _ = tx.rollback().await;
            other
        }
    };
    update_outcome(written, (pool, schema), (columns, &values), &this_row).await
}

/// An UpdateView write's result as the view answers it: `Ok(None)` is a row
/// the re-check refused.
async fn update_outcome(
    written: Result<Option<u64>, crate::sql::ExecError>,
    (pool, schema): (&Pool, &'static ModelSchema),
    (columns, values): (Vec<&'static str>, &[SqlValue]),
    this_row: &WhereExpr,
) -> Result<u64, WriteFailed> {
    match written {
        Ok(Some(n)) => Ok(n),
        Ok(None) => Err(WriteFailed::Error(refused())),
        // A taken unique value is a form error, as on create.
        Err(e) if e.is_unique_violation() => Err(WriteFailed::Refused(
            duplicate_errors(
                pool,
                schema,
                columns.into_iter().zip(values),
                Some(this_row),
            )
            .await,
        )),
        Err(e) => Err(match e.refusal() {
            Some(r) => refused_errors(r, &e),
            None => WriteFailed::Error(read_failed("update row", &e)),
        }),
    }
}

/// Blames each written unique field whose value another row holds;
/// `this_row` is the row an UPDATE writes, which may keep its own value.
async fn duplicate_errors<'a>(
    pool: &Pool,
    schema: &'static ModelSchema,
    written: impl Iterator<Item = (&'static str, &'a SqlValue)>,
    this_row: Option<&WhereExpr>,
) -> HashMap<String, String> {
    let mut errors = HashMap::new();
    let unique = written
        .filter_map(|(col, v)| Some((schema.field_by_column(col)?, v)))
        // A NULL never collides in a unique index, and `= None` now matches NULLs.
        .filter(|(f, v)| (f.unique || f.primary_key) && !matches!(v, SqlValue::Null));
    for (field, value) in unique {
        let same = WhereExpr::Predicate(Filter::new(field.column, Op::Eq, value.clone()));
        let other = this_row.map(|w| WhereExpr::Not(Box::new(w.clone())));
        let taken = crate::core::CountQuery::new(
            schema,
            WhereExpr::And(std::iter::once(same).chain(other).collect()),
        );
        if count_rows_pool(&taken, pool).await.unwrap_or(0) > 0 {
            errors.insert(field.name.to_owned(), DUPLICATE_VALUE.to_owned());
        }
    }
    // A composite UNIQUE, or a row gone since: no single field to blame.
    if errors.is_empty() {
        tracing::warn!(
            target: "rustango::template_views",
            table = schema.table,
            "unique violation blames no submitted field; shown as a form-wide error"
        );
        errors.insert("__all__".to_owned(), DUPLICATE_VALUE.to_owned());
    }
    errors
}

const DUPLICATE_VALUE: &str = "a row with this value already exists";

async fn handle_update_get(
    State(state): State<Arc<FormViewState>>,
    parts: Parts,
    Path(pk): Path<String>,
    csrf: CsrfCookie,
) -> Response {
    let page = state.page();
    let object = match page.object(&state.pool, &pk, &parts).await {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    let values = input_values(state.schema, &object);
    let mode = FormMode::Update { pk: &pk, object };
    page.render(&mode, &values, &HashMap::new(), &csrf, &parts)
}

async fn handle_update_post(
    State(state): State<Arc<FormViewState>>,
    Path(pk): Path<String>,
    parts: Parts,
    crate::http::Form(form): crate::http::Form,
) -> Response {
    let to = (state.validator.as_ref(), &state.success);
    save_update((&state.pool, &parts), &state.page(), &pk, form, to).await
}

/// UpdateView's POST, shared by the static and tenant routers. It reads the
/// row first: a value sent back as the form showed it is not written, so its
/// microseconds, NULL or line breaks stay as stored.
async fn save_update(
    (pool, parts): (&Pool, &Parts),
    page: &FormPage<'_>,
    pk: &str,
    form: HashMap<String, String>,
    (validator, success): (Option<&Validator>, &SuccessTarget),
) -> Response {
    let schema = page.schema;
    let Some(pk_field) = schema.primary_key() else {
        return template_error(&format!(
            "model `{}` has no primary key — UpdateView can't update by PK",
            schema.table
        ));
    };
    let before = match page.object(pool, pk, parts).await {
        Ok(row) => row,
        Err(resp) => return resp,
    };
    let mut form = canonical_form(schema, form);
    crate::forms::input_value::settle_text(schema, &mut form, Some(&before));
    let kind = crate::core::WriteKind::Update;
    let (columns, values, mut errors) =
        parse_request_form((schema, page.fields), &form, kind, parts);
    merge_validator_errors(validator, &form, &mut errors);
    if !errors.is_empty() {
        return page.rerender_update(pool, pk, &form, &errors, parts).await;
    }
    let sent_any = !columns.is_empty();
    let mut set: Vec<(&'static str, SqlValue)> = columns.into_iter().zip(values).collect();
    crate::forms::input_value::keep_echoed_lossy(schema, &form, Some(&before), &mut set);
    // Every field came back as shown: nothing to write.
    if sent_any && set.is_empty() {
        return success.after_write(pk);
    }
    let (columns, values) = set.into_iter().unzip();
    let key = pk_or_404!(pool, schema, pk_field, pk);
    match update_row((pool, parts), schema, columns, values, (pk_field, key)).await {
        Ok(0) => not_found(),
        Ok(_) => success.after_write(pk),
        Err(WriteFailed::Refused(errors)) => {
            page.rerender_update(pool, pk, &form, &errors, parts).await
        }
        Err(WriteFailed::Error(resp)) => resp,
    }
}

/// Whether a form may set `f`; only DeleteView stamps the soft-delete column.
fn takes_input(schema: &ModelSchema, f: &FieldSchema, kind: crate::core::WriteKind) -> bool {
    f.accepts_input(kind) && schema.soft_delete_column != Some(f.column)
}

/// Whether the view's write allow-list names `f`, by field name or column.
fn is_listed(allowed: &[String], f: &FieldSchema) -> bool {
    allowed.iter().any(|n| n == f.name || n == f.column)
}

/// The submitted form with one key per field: a renamed column's key is
/// dropped unless a field has that name, so a validator sees what is written.
fn canonical_form(
    schema: &'static ModelSchema,
    mut form: HashMap<String, String>,
) -> HashMap<String, String> {
    form.retain(|k, _| {
        schema.field(k).is_some()
            || !schema
                .fields
                .iter()
                .any(|f| f.column != f.name && f.column == k)
    });
    form
}

/// The superuser-only fields of `table` this request may not write.
fn locked_fields(table: &str, kind: crate::core::WriteKind, parts: &Parts) -> Vec<&'static str> {
    #[cfg(feature = "admin")]
    {
        use crate::auth::object_permissions::{locked_for, AdminWrite};
        let action = match kind {
            crate::core::WriteKind::Insert => AdminWrite::Add,
            crate::core::WriteKind::Update => AdminWrite::Change,
        };
        locked_for(table, action, parts)
    }
    #[cfg(not(feature = "admin"))]
    {
        let _ = (table, kind, parts);
        Vec::new()
    }
}

/// The view's allow-list without the `locked` fields.
fn writable_fields(
    (schema, fields): (&'static ModelSchema, &[String]),
    locked: &[&'static str],
) -> Vec<String> {
    fields
        .iter()
        .filter(|n| {
            !schema
                .fields
                .iter()
                .any(|f| locked.contains(&f.name) && is_listed(std::slice::from_ref(n), f))
        })
        .cloned()
        .collect()
}

/// [`parse_form`] over [`writable_fields`]; on create a locked NOT NULL flag
/// stores `false`, as the admin's form does.
fn parse_request_form(
    (schema, fields): (&'static ModelSchema, &[String]),
    submitted: &HashMap<String, String>,
    kind: crate::core::WriteKind,
    parts: &Parts,
) -> (Vec<&'static str>, Vec<SqlValue>, HashMap<String, String>) {
    let locked = locked_fields(schema.table, kind, parts);
    let allowed = writable_fields((schema, fields), &locked);
    #[cfg_attr(not(feature = "admin"), allow(unused_mut))]
    let (mut columns, mut values, errors) = parse_form(schema, &allowed, submitted, kind);
    #[cfg(feature = "admin")]
    if kind == crate::core::WriteKind::Insert {
        let mut pairs: Vec<(&'static str, SqlValue)> = columns.into_iter().zip(values).collect();
        crate::auth::object_permissions::default_locked_flags(schema, &locked, &mut pairs);
        (columns, values) = pairs.into_iter().unzip();
    }
    (columns, values, errors)
}

/// Walk the form submission and produce `(columns, values, errors)`.
/// `errors` is non-empty only when at least one field failed to
/// coerce. Form-level validation (required-field checks) happens
/// here too — empty non-nullable fields surface as
/// `"this field is required"`.
fn parse_form(
    schema: &'static ModelSchema,
    allowed: &[String],
    submitted: &HashMap<String, String>,
    kind: crate::core::WriteKind,
) -> (Vec<&'static str>, Vec<SqlValue>, HashMap<String, String>) {
    let mut columns: Vec<&'static str> = Vec::new();
    let mut values: Vec<SqlValue> = Vec::new();
    let mut errors: HashMap<String, String> = HashMap::new();
    for f in schema.fields {
        if !takes_input(schema, f, kind) || !is_listed(allowed, f) {
            continue;
        }
        // By name only: [`canonical_form`] dropped a renamed column's key.
        let raw = submitted.get(f.name);
        // An unsent field keeps its value on update; an unsent Bool is an unticked box.
        if raw.is_none()
            && kind == crate::core::WriteKind::Update
            && !matches!(f.ty, crate::core::FieldType::Bool)
        {
            continue;
        }
        // An unsent defaulted field takes the column default on create, as in `ModelForm`.
        if raw.is_none()
            && kind == crate::core::WriteKind::Insert
            && crate::forms::absent_takes_default(f, crate::forms::Encoding::Form)
        {
            continue;
        }
        // An unticked box of a nullable bool is `false` too, not NULL.
        let unticked = raw.is_none()
            && kind == crate::core::WriteKind::Update
            && f.ty == crate::core::FieldType::Bool;
        let raw = if unticked {
            "false".to_owned()
        } else {
            raw.cloned().unwrap_or_default()
        };
        // Sent empty where empty is no value: a defaulted field's create takes the default.
        if raw.is_empty()
            && kind == crate::core::WriteKind::Insert
            && !f.nullable
            && !(f.blank && f.ty == crate::core::FieldType::String)
            && crate::forms::absent_takes_default(f, crate::forms::Encoding::Form)
        {
            continue;
        }
        if raw.is_empty() && input_required(f, kind) {
            errors.insert(f.name.to_owned(), "this field is required".to_owned());
            continue;
        }
        match crate::forms::parse_form_value(f, Some(&raw)).map_err(|e| e.to_string()) {
            Ok(v) => {
                // Bounds validation — `max_length` / `min` / `max`
                // declared on the schema. Surface as a per-field
                // form error so the user can fix it without an
                // insert/update round-trip.
                if let Err(e) = crate::core::validate_value(schema.name, f, &v) {
                    errors.insert(f.name.to_owned(), bounds_error_message(&e));
                    continue;
                }
                columns.push(f.column);
                values.push(v);
            }
            Err(e) => {
                errors.insert(f.name.to_owned(), e);
            }
        }
    }
    (columns, values, errors)
}

/// Render a [`crate::core::QueryError`] from `validate_value` as a
/// user-friendly form error string. The Display impl is fine for
/// logs but leaks `model.field` framing that's noise in the UI;
/// this strips that down to the bounds-side message.
fn bounds_error_message(e: &crate::core::QueryError) -> String {
    e.value_rejection()
        .map_or_else(|| e.to_string(), |(_, msg)| msg)
}

/// Re-render the form template after a validation failure with the
/// user's submitted values + per-field errors, so the user doesn't
/// lose what they typed.
/// Run an optional user-supplied validator and merge any
/// `FormErrors` it returns into the existing per-field error map.
/// Multi-error fields are joined with `"; "` so the single-string-
/// per-field shape rerender_form expects is preserved. Non-field
/// errors land under the `"__all__"` key, so templates can render
/// cross-field errors once at the top of the form.
fn merge_validator_errors(
    validator: Option<&Validator>,
    submitted: &HashMap<String, String>,
    errors: &mut HashMap<String, String>,
) {
    let Some(v) = validator else { return };
    let Err(form_errs) = v(submitted) else { return };
    for (field, msgs) in form_errs.fields() {
        if msgs.is_empty() {
            continue;
        }
        let joined = msgs.join("; ");
        // Don't clobber an existing schema-level error with the
        // user validator's; users typically fix one issue at a
        // time. Concatenate instead.
        errors
            .entry(field.clone())
            .and_modify(|prev| {
                prev.push_str("; ");
                prev.push_str(&joined);
            })
            .or_insert(joined);
    }
    if !form_errs.non_field().is_empty() {
        let joined = form_errs.non_field().join("; ");
        errors
            .entry("__all__".to_owned())
            .and_modify(|prev| {
                prev.push_str("; ");
                prev.push_str(&joined);
            })
            .or_insert(joined);
    }
}

fn write_kind(is_update: bool) -> crate::core::WriteKind {
    if is_update {
        crate::core::WriteKind::Update
    } else {
        crate::core::WriteKind::Insert
    }
}

/// What a form page is for. An update page always carries its row.
enum FormMode<'a> {
    Create,
    Update { pk: &'a str, object: Value },
}

/// The parts of a Create/UpdateView a form page needs, from either router.
struct FormPage<'a> {
    schema: &'static ModelSchema,
    fields: &'a [String],
    context_fields: &'a [String],
    tera: &'a Tera,
    template: &'a str,
}

impl FormPage<'_> {
    /// The row an update page shows, or the 404 / 403 / error response.
    async fn object(&self, pool: &Pool, pk: &str, parts: &Parts) -> Result<Value, Response> {
        let Some(pk_field) = self.schema.primary_key() else {
            return Err(template_error(&format!(
                "model `{}` has no primary key — UpdateView can't probe by PK",
                self.schema.table
            )));
        };
        let scalars = listed_scalars(self.schema, &[self.fields, self.context_fields]);
        let item = (self.schema, pk_field);
        item_object(pool, parts, item, pk, &scalars, Some("change")).await
    }

    /// An update form refused: the submitted values over the stored row.
    async fn rerender_update(
        &self,
        pool: &Pool,
        pk: &str,
        submitted: &HashMap<String, String>,
        errors: &HashMap<String, String>,
        parts: &Parts,
    ) -> Response {
        let object = match self.object(pool, pk, parts).await {
            Ok(o) => o,
            Err(resp) => return resp,
        };
        let mode = FormMode::Update { pk, object };
        self.render(&mode, submitted, errors, &CsrfCookie::of(parts), parts)
    }

    /// Render the form; with errors it is a `422` that keeps its own page.
    fn render(
        &self,
        mode: &FormMode<'_>,
        values: &HashMap<String, String>,
        errors: &HashMap<String, String>,
        csrf: &CsrfCookie,
        parts: &Parts,
    ) -> Response {
        let is_update = matches!(mode, FormMode::Update { .. });
        let kind = write_kind(is_update);
        let locked = locked_fields(self.schema.table, kind, parts);
        let allowed = writable_fields((self.schema, self.fields), &locked);
        let fields = form_fields(self.schema, &allowed, values, kind);
        let mut ctx = Context::new();
        ctx.insert(
            "form",
            &serde_json::json!({"fields": fields, "errors": errors}),
        );
        if let FormMode::Update { pk, object } = mode {
            ctx.insert("object", object);
            ctx.insert("pk", pk);
        }
        ctx.insert("is_create", &!is_update);
        ctx.insert("is_update", &is_update);
        let set_cookie = stamp_csrf(csrf, &mut ctx);
        let mut resp = render(self.tera, self.template, ctx, parts);
        if !errors.is_empty() {
            *resp.status_mut() = StatusCode::UNPROCESSABLE_ENTITY;
            crate::http::error_pages::keep_own_page(&mut resp);
        }
        apply_csrf_cookie(&mut resp, set_cookie);
        resp
    }
}

/// A stored row as form input values, each in the shape its input expects.
fn input_values(schema: &'static ModelSchema, row: &Value) -> HashMap<String, String> {
    schema
        .fields
        .iter()
        .map(|f| {
            let v = crate::forms::input_value::render_value_for_input_json(row, f);
            (f.name.to_owned(), v)
        })
        .collect()
}

// ============================================================== shared helpers

/// Resolve a `Vec<(name, desc)>` into the static-string `OrderClause`
/// shape the SQL writer expects. Returns the original column name in
/// the error string when it doesn't match any field.
///
/// **Stable-pagination guarantee**: the PK is appended as a final
/// tiebreak (or is the whole order when `spec` is empty), so rows tied
/// on the sort keys cannot repeat or vanish across pages.
fn resolve_order_by(
    schema: &'static ModelSchema,
    spec: &[(String, bool)],
) -> Result<Vec<crate::core::OrderItem>, String> {
    let mut out = Vec::with_capacity(spec.len());
    // No builder order: the model's `default_order`, as the admin list does.
    if spec.is_empty() {
        out.extend(schema.default_order.iter().filter_map(|(name, desc)| {
            schema
                .field_by_name_or_column(name)
                .map(|f| crate::core::OrderItem::column(f.column, *desc))
        }));
    }
    for (name, desc) in spec {
        let field = schema.field_by_name_or_column(name).ok_or_else(|| {
            format!(
                "order_by(`{}`) does not match any field on `{}`",
                name, schema.table
            )
        })?;
        out.push(crate::core::OrderItem::column(field.column, *desc));
    }
    Ok(schema.with_pk_tiebreak(out))
}

/// Resolve the active page size from the URL `?page_size=N` param,
/// clamped to `[1, max]`. Falls back to the builder default when
/// the param is absent or unparseable. Saturates rather than
/// erroring on overflow — the user's request still loads, just
/// with the cap applied.
fn resolve_page_size(default: i64, max: i64, params: &HashMap<String, String>) -> i64 {
    let Some(raw) = params.get("page_size") else {
        return default;
    };
    let Ok(n) = raw.parse::<i64>() else {
        return default;
    };
    n.clamp(1, max)
}

/// Resolve the active ordering, honoring `?ordering=col` /
/// `?ordering=-col` URL overrides when the bare column name is in
/// the `ordering_fields` allowlist. Returns the resolved
/// `OrderClause` slice plus the active spec string (for the Tera
/// `ordering` context var).
///
/// Resolution priority:
/// 1. `?ordering=...` URL param matching the allowlist (single
///    column; the `-` prefix flips to DESC). Multi-column requires
///    a hand-rolled handler.
/// 2. Builder-side `.order_by(...)` calls
/// 3. PK-ASC fallback (so pagination stays deterministic)
///
/// The active spec returned for the context var:
/// - For URL overrides: `"col"` or `"-col"` exactly as the user typed
/// - For builder default: empty string (templates render no
///   "active sort" indicator)
fn resolve_active_order(
    schema: &'static ModelSchema,
    builder_spec: &[(String, bool)],
    ordering_fields: &[String],
    params: &HashMap<String, String>,
) -> Result<(Vec<crate::core::OrderItem>, String), String> {
    // URL override path.
    if let Some(raw) = params.get("ordering").filter(|s| !s.is_empty()) {
        let (name, desc) = if let Some(rest) = raw.strip_prefix('-') {
            (rest, true)
        } else {
            (raw.as_str(), false)
        };
        if ordering_fields.iter().any(|f| f == name) {
            if let Some(field) = schema.field_by_name_or_column(name) {
                let order = vec![crate::core::OrderItem::column(field.column, desc)];
                return Ok((schema.with_pk_tiebreak(order), raw.clone()));
            }
        }
        // Not in allowlist or unknown field — fall through to the
        // builder default rather than erroring. Matches the same
        // "typos shouldn't 400" policy used for filter_fields.
    }

    // Builder default path.
    let resolved = resolve_order_by(schema, builder_spec)?;
    Ok((resolved, String::new()))
}

/// Why a ListView filter was refused, as a `400`.
#[derive(Debug)]
enum ListFilterError {
    Nul(crate::query::list_params::NulInValue),
    Json(String),
}

impl From<crate::query::list_params::NulInValue> for ListFilterError {
    fn from(e: crate::query::list_params::NulInValue) -> Self {
        Self::Nul(e)
    }
}

impl std::fmt::Display for ListFilterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Nul(e) => e.fmt(f),
            Self::Json(e) => f.write_str(e),
        }
    }
}

/// Build the `WHERE` clause for a [`ListView`] handler from URL
/// query parameters + the configured `filter_fields` /
/// `search_fields` allowlists.
///
/// Filter shape: `?<field>=<value>` — exact match (`Op::Eq`) only.
/// Unknown query params (anything not in `filter_fields`, plus the
/// reserved `page` / `page_size` / `search`) are silently ignored,
/// so a typo in the URL doesn't 400 the request.
///
/// Search shape: `?search=<query>` — `ILIKE '%<query>%'` against
/// each `search_field`, OR-combined. The search predicates land
/// directly in the WHERE clause (rather than the IR's separate
/// `SearchClause`) so `SelectQuery` and `CountQuery` see them
/// equally — pagination's `total_pages` reflects the searched
/// subset, not the unsearched total.
///
/// The `%` and `_` characters in the user's search input are
/// escaped via the framework's `core::escape_like` (paired with
/// `Op::ILikeEscaped`, which emits `ESCAPE '!'`) so they match
/// literally rather than acting as wildcards on any dialect.
/// This matches the viewset's behavior (defense against pattern
/// injection).
fn build_list_where(
    schema: &'static ModelSchema,
    (filter_fields, json_paths): (&[String], &[(String, crate::core::JsonAs)]),
    search_fields: &[String],
    params: &HashMap<String, String>,
) -> Result<WhereExpr, ListFilterError> {
    use crate::core::Filter;
    use crate::query::list_params::reject_nul;

    let mut predicates: Vec<WhereExpr> = Vec::new();

    // Exact-match filters from `?field=value` query params.
    for (key, val) in params {
        // Was a hand-rolled reserved-key skip list
        // (`"page" | "page_size" | "search"`) that had drifted
        // from viewset's (which also includes `"ordering"` and
        // `"cursor"`). Now sourced from the shared
        // `list_params::is_reserved_list_key` so any drift falls
        // out automatically.
        if crate::query::list_params::is_reserved_list_key(key) {
            continue;
        }
        let built = crate::query::list_params::json_path_filter(
            schema,
            json_paths,
            key,
            reject_nul(val)?,
            false,
        );
        if let Some(built) = built {
            predicates.extend(built.map_err(ListFilterError::Json)?);
            continue;
        }
        if !filter_fields.iter().any(|f| f == key) {
            continue;
        }
        let Some(field) = schema.field_by_name_or_column(key) else {
            continue;
        };
        let Some(value) = filter_value(field, reject_nul(val)?) else {
            continue;
        };
        predicates.push(WhereExpr::Predicate(Filter {
            column: field.column,
            op: Op::Eq,
            value,
        }));
    }

    // ILIKE search across `search_fields`, OR-combined.
    if let Some(q) = params.get("search").filter(|s| !s.is_empty()) {
        let q = reject_nul(q)?;
        // Escape LIKE metacharacters (`!`-based, portable) and pair
        // with `Op::ILikeEscaped` so `ESCAPE '!'` is emitted — the only
        // way the escaping is honored on SQLite.
        let pattern = format!("%{}%", crate::core::escape_like(q));
        let mut or_branches: Vec<WhereExpr> = Vec::new();
        for name in search_fields {
            if let Some(field) = schema.field_by_name_or_column(name) {
                or_branches.push(WhereExpr::Predicate(Filter {
                    column: field.column,
                    op: Op::ILikeEscaped,
                    value: SqlValue::String(pattern.clone()),
                }));
            }
        }
        match or_branches.len() {
            0 => {}
            1 => predicates.push(or_branches.remove(0)),
            _ => predicates.push(WhereExpr::Or(or_branches)),
        }
    }

    Ok(if predicates.is_empty() {
        WhereExpr::And(vec![])
    } else if predicates.len() == 1 {
        predicates.remove(0)
    } else {
        WhereExpr::And(predicates)
    })
}

/// A `?field=value` filter typed as its field. `None` ignores the
/// filter: an empty value, an unknown bool word, or anything unparsable.
fn filter_value(field: &crate::core::FieldSchema, raw: &str) -> Option<SqlValue> {
    if raw.is_empty() {
        return None;
    }
    crate::forms::parse_form_value(field, Some(raw)).ok()
}

/// The request's CSRF cookie as its CSRF layer configures it: an app's
/// `CsrfConfig` name and `Secure` flag.
struct CsrfCookie {
    headers: axum::http::HeaderMap,
    spec: crate::forms::csrf::CsrfCookieSpec,
}

impl CsrfCookie {
    fn of(parts: &axum::http::request::Parts) -> Self {
        Self {
            headers: parts.headers.clone(),
            spec: crate::forms::csrf::CsrfCookieSpec::active(&parts.extensions),
        }
    }
}

impl<S: Send + Sync> axum::extract::FromRequestParts<S> for CsrfCookie {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        Ok(Self::of(parts))
    }
}

/// Stamp `csrf_token` and `csrf_input` into the context.
fn stamp_csrf(csrf: &CsrfCookie, ctx: &mut Context) -> Option<String> {
    crate::forms::csrf::stamp_cookie_into_context(&csrf.headers, &csrf.spec, ctx)
}

/// [`render`] with `csrf_token` and `csrf_input`, for a GET-only page
/// that may still hold a form posting elsewhere.
fn render_with_csrf(tera: &Tera, name: &str, mut ctx: Context, parts: &Parts) -> Response {
    let set_cookie = stamp_csrf(&CsrfCookie::of(parts), &mut ctx);
    let mut resp = render(tera, name, ctx, parts);
    apply_csrf_cookie(&mut resp, set_cookie);
    resp
}

/// Every CBV router with a POST route goes through here, so each
/// write must carry the token [`stamp_csrf`] rendered.
fn csrf_protected(router: Router<()>) -> Router<()> {
    router.route_layer(crate::forms::csrf::layer())
}

/// Append a `Set-Cookie` header to a ready response when
/// [`stamp_csrf`] minted a fresh token. The page holds the user's token,
/// so it is always marked private to shared caches.
fn apply_csrf_cookie(resp: &mut Response, set_cookie: Option<String>) {
    crate::http::vary::mark_private(resp.headers_mut());
    crate::http::vary::add_vary(resp.headers_mut(), "Cookie");
    let Some(c) = set_cookie else { return };
    if let Ok(hv) = axum::http::HeaderValue::from_str(&c) {
        resp.headers_mut()
            .append(axum::http::header::SET_COOKIE, hv);
    }
}

/// Stamp pre-built `next_page_url` / `prev_page_url` strings into
/// the Tera context. Both preserve every other URL parameter
/// (filters, search, ordering, page_size) and just bump the
/// `page` value, so pagination links don't drop the user's
/// active filter state — a common bug in hand-rolled
/// pagination templates.
///
/// `next_page_url` is `Some` only when there's a next page;
/// `prev_page_url` is `Some` only when `page > 1`. Templates
/// render:
///
/// ```html
/// {% if prev_page_url %}<a href="{{ prev_page_url }}">prev</a>{% endif %}
/// {% if next_page_url %}<a href="{{ next_page_url }}">next</a>{% endif %}
/// ```
///
/// Both values are query-string fragments starting with `?`; the
/// path is left to the template (typically `request.path` or a
/// hardcoded `/posts`). This keeps the helper independent of
/// axum's path extraction — pure data shape.
fn insert_pagination_urls(
    ctx: &mut Context,
    page: i64,
    has_next: bool,
    has_prev: bool,
    params: &HashMap<String, String>,
) {
    let next_url = if has_next {
        Some(build_pagination_query(params, page + 1))
    } else {
        None
    };
    let prev_url = if has_prev {
        Some(build_pagination_query(params, page - 1))
    } else {
        None
    };
    ctx.insert("next_page_url", &next_url);
    ctx.insert("prev_page_url", &prev_url);
}

/// Build a `?key=value&...` query string with the original
/// params preserved + the `page` value replaced. URL-encodes
/// values so `?search=hello world` round-trips correctly.
fn build_pagination_query(params: &HashMap<String, String>, target_page: i64) -> String {
    // Sort keys for deterministic output — makes test assertions
    // easier and avoids surprising users who notice the order
    // changing between requests.
    let mut keys: Vec<&str> = params
        .keys()
        .map(String::as_str)
        .filter(|k| *k != "page")
        .collect();
    keys.sort_unstable();

    let mut out = String::from("?");
    for k in keys {
        let v = &params[k];
        if !out.ends_with('?') {
            out.push('&');
        }
        out.push_str(&urlencode(k));
        out.push('=');
        out.push_str(&urlencode(v));
    }
    if !out.ends_with('?') {
        out.push('&');
    }
    out.push_str("page=");
    out.push_str(&target_page.to_string());
    out
}

/// Local alias for the canonical [`crate::http::url_codec::url_encode`]
/// helper. Kept as a private wrapper so the call sites stay
/// readable + so we can swap encoders centrally without touching
/// every caller.
fn urlencode(s: &str) -> String {
    crate::http::url_codec::url_encode(s)
}

/// Stamp the active filter values + search query back into the
/// Tera context so templates can repopulate filter form inputs.
///
/// Stamps two top-level vars:
/// - `filters: Map<String, String>` — only fields in the
///   `filter_fields` allowlist that the user actually supplied
///   a value for. Empty map when no filter was active.
/// - `search: String` — the active `?search=` value, or `""`
///   when unset / empty.
///
/// Templates can then mark dropdowns / re-fill inputs:
///
/// ```html
/// <input name="search" value="{{ search }}">
/// <select name="status">
///   <option value="published"
///     {% if filters.status == "published" %}selected{% endif %}>
///     Published
///   </option>
/// </select>
/// ```
pub(super) fn insert_filter_context(
    ctx: &mut Context,
    filter_fields: &[String],
    params: &HashMap<String, String>,
) {
    let filters: HashMap<&str, &str> = params
        .iter()
        .filter(|(k, _)| filter_fields.iter().any(|f| f == *k))
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    ctx.insert("filters", &filters);

    let search = params.get("search").map(String::as_str).unwrap_or_default();
    ctx.insert("search", search);
}

/// Stamp `bulk_actions: [{name, label}]` into the Tera context when
/// [`ListView::bulk_actions`] is on. Templates iterate this to build
/// the action `<select>`. The list always leads with the built-in
/// `delete_selected`; user-registered actions follow in registration
/// order. When bulk actions are off, the array is empty so templates
/// can branch on `{% if bulk_actions %}` without a separate flag.
fn insert_bulk_actions_context(ctx: &mut Context, vs: &ListView) {
    #[derive(serde::Serialize)]
    struct Entry<'a> {
        name: &'a str,
        label: &'a str,
    }
    let mut entries: Vec<Entry> = Vec::new();
    if vs.bulk_actions_enabled {
        entries.push(Entry {
            name: BUILTIN_DELETE_SELECTED,
            label: "Delete selected",
        });
        for a in &vs.actions {
            entries.push(Entry {
                name: &a.name,
                label: &a.label,
            });
        }
    }
    ctx.insert("bulk_actions", &entries);
}

/// Built-in `delete_selected` action name. Reserved — user-registered
/// actions can't shadow it (registration silently overwrites the
/// name, but the built-in is appended *after* user actions in the
/// dropdown either way; matching the form `action` field at request
/// time still finds the user's handler since user actions are
/// dispatched first).
const BUILTIN_DELETE_SELECTED: &str = "delete_selected";

/// Parse the form fields for a bulk-action POST. Returns
/// `(action_name, selected_pks_as_strings)` or an error string for
/// the response body.
fn parse_bulk_action_form(
    form: &HashMap<String, Vec<String>>,
) -> Result<(String, Vec<String>), String> {
    let action = form
        .get("action")
        .and_then(|v| v.first())
        .map(String::clone)
        .ok_or_else(|| "missing `action` form field".to_owned())?;
    let pks = form
        .get("_selected_action")
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>();
    if pks.is_empty() {
        return Err("no rows selected (_selected_action missing)".into());
    }
    // The selection becomes one `IN (...)`; past the cap it hits bind limits.
    let max = crate::query::list_params::MAX_IN_VALUES;
    if pks.len() > max {
        return Err(format!("too many rows selected (at most {max})"));
    }
    Ok((action, pks))
}

/// Coerce the form's stringified PKs into the schema's PK type so
/// the action handler can `.bind(...)` them or pass them to a
/// generic `IN ($1)` clause. Errors when any PK fails to parse —
/// hostile clients shouldn't be able to inject mistyped PKs into
/// the SQL layer.
/// Keys are bound as the rows store them (a SQLite UUID key may be TEXT);
/// a key that names more than one row is dropped.
async fn coerce_selected_pks(
    pool: &Pool,
    schema: &'static ModelSchema,
    pk_field: &'static crate::core::FieldSchema,
    raws: &[String],
) -> Result<Vec<SqlValue>, Response> {
    let keys = raws
        .iter()
        .map(|s| {
            crate::forms::parse_pk_string(pk_field, s)
                .map(|k| (k, s.as_str()))
                .map_err(|e| e.to_string())
        })
        .collect::<Result<Vec<_>, _>>()
        .map_err(bad_request)?;
    crate::sql::stored_keys(pool, schema, pk_field, keys)
        .await
        .map(|keys| keys.into_iter().flatten().collect())
        .map_err(|e| read_failed("read keys", &e))
}

/// Resolve `_display` sibling fields for every FK column on the
/// schema. Mutates `object_list` in place: each row's JSON object
/// gets `<column>_display` set to the FK target's display value
/// when one resolves, or left absent when the target row is
/// missing / unregistered / has no display field. Errors during
/// the lookup are logged but don't fail the response — a missing
/// `_display` is recoverable (templates fall back to the raw FK)
/// while a 500 isn't.
async fn resolve_fk_displays_pool(
    schema: &'static ModelSchema,
    pool: &Pool,
    object_list: &mut [Value],
    parts: &Parts,
) {
    mask_secret_fk_displays(schema, object_list);
    let lookups = collect_fk_target_lookups(schema, object_list);
    for fk in lookups {
        let map = match fetch_fk_display_map_pool(&fk, pool, parts).await {
            Ok(m) => m,
            Err(e) => {
                tracing::debug!(
                    target: "rustango::template_views",
                    field = fk.local_field,
                    target_table = fk.target_table,
                    error = %e,
                    "fk display lookup failed; templates fall back to raw FK"
                );
                continue;
            }
        };
        stamp_display_into_rows(&fk, &map, object_list);
    }
}

// `resolve_fk_displays_conn` removed; tenant handlers now
// use `Tenant::pool()` + `resolve_fk_displays_pool` directly.

/// One FK column we need to resolve: which local field to read
/// from each row, which target table+column to look up, and the
/// distinct non-null source values that appeared in the page.
#[allow(unused)]
struct FkLookup {
    /// Local Rust field name on the source model — also the JSON
    /// key in each row (rows are serialized via `row_to_json`
    /// which keys by `field.name`).
    local_field: &'static str,
    target_table: &'static str,
    target_pk_column: &'static str,
    target_display_column: &'static str,
    target_display_field_name: &'static str,
    /// Distinct non-null source values, typed as the target column.
    distinct_values: Vec<SqlValue>,
}

/// Each FK of `schema` to a registered model: the field, the target and the
/// target's column it stores.
fn fk_targets(
    schema: &'static ModelSchema,
) -> impl Iterator<
    Item = (
        &'static crate::core::FieldSchema,
        &'static ModelSchema,
        &'static crate::core::FieldSchema,
    ),
> {
    use crate::core::Relation;
    schema.scalar_fields().filter_map(|field| {
        let (Relation::Fk { to, on } | Relation::O2O { to, on }) = field.relation?;
        let target = lookup_target_schema(to)?;
        Some((field, target, target.field_by_column(on)?))
    })
}

/// A target that only a secret could name gets a fixed `<column>_display`:
/// the page still renders, and never prints the key.
fn mask_secret_fk_displays(schema: &'static ModelSchema, object_list: &mut [Value]) {
    for (field, target, _) in fk_targets(schema) {
        if crate::core::label_field(target).is_some() {
            continue;
        }
        let display_key = format!("{}_display", field.name);
        for row in object_list.iter_mut().filter_map(Value::as_object_mut) {
            if row.get(field.name).is_some_and(|v| !v.is_null()) {
                row.insert(display_key.clone(), crate::core::SECRET_SET.into());
            }
        }
    }
}

fn collect_fk_target_lookups(schema: &'static ModelSchema, object_list: &[Value]) -> Vec<FkLookup> {
    let mut out = Vec::new();
    for (field, target, target_field) in fk_targets(schema) {
        // Never a secret in `<fk>_display`: `mask_secret_fk_displays` has
        // set it when no other field is left.
        let Some(display_field) = crate::core::label_field(target) else {
            continue;
        };
        // The target's PK column is what we filter on; `on` from
        // the Relation IR is the remote column the local FK
        // references (usually the PK).
        let mut distinct: Vec<SqlValue> = Vec::new();
        for row in object_list {
            let Some(key) = row.get(field.name).and_then(json_value_as_lookup_key) else {
                continue;
            };
            let Ok(val) = crate::forms::parse_form_value(target_field, Some(&key)) else {
                continue;
            };
            if !distinct.contains(&val) {
                distinct.push(val);
            }
        }
        if distinct.is_empty() {
            continue;
        }
        out.push(FkLookup {
            local_field: field.name,
            target_table: target.table,
            target_pk_column: target_field.column,
            target_display_column: display_field.column,
            target_display_field_name: display_field.name,
            distinct_values: distinct,
        });
    }
    out
}

/// Inventory walk to find the target model by table name. Mirrors
/// what `admin::helpers::lookup_model` does but without the admin's
/// scope filter (template_views isn't admin; it's a user-facing
/// view that the user already chose to mount, so they've already
/// decided the target is theirs to render).
fn lookup_target_schema(table: &str) -> Option<&'static ModelSchema> {
    crate::core::ModelEntry::for_table(table).map(|e| e.schema)
}

/// Run the FK display batch query against a static pool, return
/// `(source_value_string → display_value)` map.
async fn fetch_fk_display_map_pool(
    fk: &FkLookup,
    pool: &Pool,
    parts: &Parts,
) -> Result<HashMap<String, Value>, crate::sql::ExecError> {
    let q = build_fk_display_query(fk, parts);
    let target = match lookup_target_schema(fk.target_table) {
        Some(s) => s,
        None => return Ok(HashMap::new()),
    };
    let fields: Vec<&'static crate::core::FieldSchema> = target.scalar_fields().collect();
    #[cfg_attr(not(feature = "admin"), allow(unused_mut))]
    let mut rows = select_rows_as_json(&q, &fields, pool).await?;
    // A target row its "view" hook hides gets no `_display`.
    #[cfg(feature = "admin")]
    {
        let hooks = crate::auth::object_permissions::Hooks::All;
        rows.retain(|r| hooks.allows(target.table, "view", parts, Some(r)));
    }
    Ok(extract_fk_display_map(fk, &rows))
}

fn build_fk_display_query(fk: &FkLookup, parts: &Parts) -> SelectQuery {
    // Synthesize a one-off `&'static ModelSchema` to use as the
    // SelectQuery's model — actually no, we need a real schema
    // because select_rows compiles the query against it. Use the
    // target model's full schema (re-resolved below) and let the
    // SQL writer project against the IN clause.
    let target = lookup_target_schema(fk.target_table)
        .expect("target table existed when collecting lookups");
    // IN-list lookup via the `by_pk_in` constructor; a target
    // row its own scopes hide gets no `_display`.
    SelectQuery::by_pk_in(target, fk.target_pk_column, fk.distinct_values.clone()).visible(parts)
}

/// Operates on JSON rows from `select_rows_as_json`
/// instead of raw PgRow. The dialect-aware row → JSON conversion
/// already covered every column type in [`crate::sql::row_to_json`] /
/// `row_to_json_my` / `row_to_json_sqlite`, so the FK display
/// extraction is just JSON object lookup.
fn extract_fk_display_map(fk: &FkLookup, rows: &[Value]) -> HashMap<String, Value> {
    let mut map = HashMap::new();
    // The JSON object is keyed by FieldSchema.name (the Rust field
    // name); look up display by *name*, not column. The query that
    // populated `rows` projected `target_pk_column` and
    // `target_display_column` — we look them up by the equivalent
    // field-name keys from the model schema.
    let target = match lookup_target_schema(fk.target_table) {
        Some(s) => s,
        None => return map,
    };
    let pk_field_name = target
        .field_by_column(fk.target_pk_column)
        .map(|f| f.name)
        .unwrap_or(fk.target_pk_column);
    let display_field_name = target
        .field_by_column(fk.target_display_column)
        .map(|f| f.name)
        .unwrap_or(fk.target_display_column);
    for row in rows {
        let Some(obj) = row.as_object() else { continue };
        let Some(key) = obj.get(pk_field_name).and_then(json_value_as_lookup_key) else {
            continue;
        };
        let display_val = obj.get(display_field_name).cloned().unwrap_or(Value::Null);
        map.insert(key, display_val);
    }
    let _ = fk.target_display_field_name; // kept for future debug logging
    map
}

/// Stringify a JSON value the same way `read_pk_as_string` does
/// for SQL row values, so the lookup map's keys match the row's
/// FK column values.
fn json_value_as_lookup_key(v: &Value) -> Option<String> {
    match v {
        Value::Number(n) => Some(n.to_string()),
        Value::String(s) => Some(s.clone()),
        _ => None,
    }
}

fn stamp_display_into_rows(fk: &FkLookup, map: &HashMap<String, Value>, object_list: &mut [Value]) {
    let display_key = format!("{}_display", fk.local_field);
    for row in object_list.iter_mut() {
        let Some(obj) = row.as_object_mut() else {
            continue;
        };
        let Some(fk_val) = obj.get(fk.local_field) else {
            continue;
        };
        let Some(key) = json_value_as_lookup_key(fk_val) else {
            continue;
        };
        if let Some(display) = map.get(&key) {
            obj.insert(display_key.clone(), display.clone());
        }
    }
}

/// `confirmed=true` (case-insensitive) in the form payload short-
/// circuits the bulk-delete confirmation render. The form values
/// come in as `Vec<String>` because the same parser handles
/// repeating keys (`_selected_action`); `confirmed` is only ever
/// a single value, but the lookup matches the same shape.
fn is_form_confirmed(form: &HashMap<String, Vec<String>>) -> bool {
    form.get("confirmed")
        .and_then(|v| v.first())
        .map(|s| matches!(s.to_ascii_lowercase().as_str(), "true" | "1" | "yes" | "on"))
        .unwrap_or(false)
}

/// Resolve the confirmation template name — explicit override via
/// [`ListView::with_delete_confirmation_template`] takes precedence,
/// otherwise default to `<table>_confirm_bulk_delete.html`.
fn confirm_delete_template_name(vs: &ListView) -> String {
    vs.confirm_delete_template
        .clone()
        .unwrap_or_else(|| format!("{}_confirm_bulk_delete.html", vs.schema.table))
}

/// Render the confirmation page. Stamps in the action name, the
/// raw PK list (so the second submit echoes the same selection),
/// the row objects (for showing *what* will be deleted), plus
/// the CSRF token re-stamped from the request headers.
fn render_bulk_delete_confirm(
    tera: &Tera,
    template_name: String,
    action: &str,
    pks: &[String],
    objects: &[Value],
    parts: &Parts,
) -> Response {
    let mut ctx = Context::new();
    ctx.insert("action", action);
    ctx.insert("pks", &pks);
    ctx.insert("objects", &objects);
    let set_cookie = stamp_csrf(&CsrfCookie::of(parts), &mut ctx);
    let mut resp = render(tera, &template_name, ctx, parts);
    apply_csrf_cookie(&mut resp, set_cookie);
    resp
}

/// Fetch the rows for the selected PKs so the confirmation
/// template can render them: the ListView's `.fields()` plus the primary
/// key, or every non-credential scalar without a list. Errors here surface
/// as 500 rather than 400 because they indicate a backend problem,
/// not a bad request.
async fn fetch_pks_as_objects_pool(
    schema: &'static ModelSchema,
    pk_field: &'static crate::core::FieldSchema,
    (pool, parts): (&Pool, &Parts),
    pks: &[SqlValue],
    listed: Option<&[String]>,
) -> Result<Vec<Value>, Response> {
    let pks = visible_pks_pool(schema, pk_field, (pool, parts), pks, ("delete", None)).await?;
    // IN-list lookup via the `by_pk_in` constructor.
    let q = SelectQuery::by_pk_in(schema, pk_field.column, pks).visible(parts);
    let fields = match listed {
        Some(names) => listed_scalars(schema, &[names]),
        None => resolved_fields(schema, None),
    };
    select_rows_as_json(&q, &fields, pool)
        .await
        .map_err(|e| read_failed("fetch confirm rows", &e))
}

/// The hook a custom bulk action's rows are judged by, besides its own.
const CUSTOM_ACTION_PERM: &str = "change";

/// `pks` narrowed to the rows the view can see ([`Visible`], the "view"
/// hook), in submitted order — what a bulk action receives. A visible row
/// that `perm`'s hook or the action's own `named` refuses refuses the whole
/// action with a 403.
async fn visible_pks_pool(
    schema: &'static ModelSchema,
    pk_field: &'static crate::core::FieldSchema,
    (pool, parts): (&Pool, &Parts),
    pks: &[SqlValue],
    (perm, named): (&'static str, Option<&str>),
) -> Result<Vec<SqlValue>, Response> {
    let failed = |e: crate::sql::ExecError| read_failed("scope selected rows", &e);
    let parsed = |v: &Value| {
        let raw = v.as_str().map_or_else(|| v.to_string(), str::to_owned);
        crate::forms::parse_pk_string(pk_field, &raw).ok()
    };
    if pks.is_empty() {
        return Ok(Vec::new());
    }
    let q = SelectQuery::by_pk_in(schema, pk_field.column, pks.to_vec()).visible(parts);
    #[cfg(feature = "admin")]
    {
        use crate::auth::object_permissions::Hooks;
        if Hooks::All.judges_bulk(schema.table, (perm, named)) {
            let fields: Vec<_> = schema.scalar_fields().collect();
            let rows = select_rows_as_json(&q, &fields, pool)
                .await
                .map_err(failed)?;
            let judged = rows.into_iter().map(|row| {
                let v = Hooks::All.judge(schema.table, parts, &row, Some(perm));
                (row, v)
            });
            return admitted_pks((schema, pk_field), parts, pks, judged, named);
        }
    }
    #[cfg(not(feature = "admin"))]
    let _ = (perm, named);
    if row_scope(schema, parts).is_empty() {
        return Ok(pks.to_vec());
    }
    // The visible rows' own stored keys, as `pks` were bound.
    let visible = match crate::sql::select_stored_uuids(pool, &q, pk_field)
        .await
        .map_err(failed)?
    {
        Some(stored) => stored,
        None => select_rows_as_json(&q, &[pk_field], pool)
            .await
            .map_err(failed)?
            .iter()
            .filter_map(|r| r.get(pk_field.name))
            .filter_map(parsed)
            .collect(),
    };
    Ok(pks
        .iter()
        .filter(|p| visible.contains(p))
        .cloned()
        .collect())
}

/// `pks`, in submitted order, kept where their row is judged allowed. A
/// hidden row drops out; a refused one, by its verdict or the action's own
/// `named` hook, refuses the whole action, a 403.
#[cfg(feature = "admin")]
fn admitted_pks(
    (schema, pk_field): (&'static ModelSchema, &'static crate::core::FieldSchema),
    parts: &Parts,
    pks: &[SqlValue],
    judged: impl IntoIterator<Item = (Value, crate::auth::object_permissions::Verdict)>,
    named: Option<&str>,
) -> Result<Vec<SqlValue>, Response> {
    let admitted = crate::auth::object_permissions::Hooks::All
        .admit_rows(schema.table, parts, judged, named)
        .map_err(|_| refused())?;
    Ok(kept_pks(pk_field, pks, &admitted))
}

/// `pks`, in submitted order, whose row is among `rows`.
fn kept_pks(
    pk_field: &'static crate::core::FieldSchema,
    pks: &[SqlValue],
    rows: &[Value],
) -> Vec<SqlValue> {
    let parsed = |v: &Value| {
        let raw = v.as_str().map_or_else(|| v.to_string(), str::to_owned);
        crate::forms::parse_pk_string(pk_field, &raw).ok()
    };
    let kept: Vec<SqlValue> = rows
        .iter()
        .filter_map(|row| row.get(pk_field.name).and_then(parsed))
        .collect();
    // Parsed on both sides: a key stored as other text (case, BLOB) still matches.
    pks.iter()
        .filter(|p| {
            parsed(&Value::String(p.to_display_string())).is_some_and(|k| kept.contains(&k))
        })
        .cloned()
        .collect()
}

/// [`visible_pks_pool`], judged on the rows locked in `tx`: a write in
/// `tx` then changes the rows the hooks admitted.
async fn locked_pks(
    tx: &mut crate::sql::PoolTx<'_>,
    (schema, pk_field): (&'static ModelSchema, &'static crate::core::FieldSchema),
    parts: &Parts,
    pks: &[SqlValue],
    (perm, named): (&'static str, Option<&str>),
) -> Result<Vec<SqlValue>, Response> {
    let failed = |e: crate::sql::ExecError| read_failed("scope selected rows", &e);
    if pks.is_empty() {
        return Ok(Vec::new());
    }
    let q = SelectQuery::by_pk_in(schema, pk_field.column, pks.to_vec()).visible(parts);
    #[cfg(feature = "admin")]
    {
        let judged = crate::auth::object_permissions::Hooks::All
            .judge_locked_rows(tx, parts, q, Some(perm))
            .await
            .map_err(failed)?;
        admitted_pks((schema, pk_field), parts, pks, judged, named)
    }
    #[cfg(not(feature = "admin"))]
    {
        let _ = (perm, named);
        let mut q = q;
        q.lock_mode = Some(crate::core::LockMode {
            silent_on_sqlite: true,
            ..crate::core::LockMode::default()
        });
        let rows = crate::sql::select_rows_as_json_tx(tx, &q, &[pk_field])
            .await
            .map_err(failed)?;
        Ok(kept_pks(pk_field, pks, &rows))
    }
}

/// A [`BulkActionTxFn`] in one write transaction: the selected rows locked
/// and judged by `rule` there, then the handler. `Ok(Err)` is the handler's 400.
async fn run_tx_action(
    f: &BulkActionTxFn,
    model: (&'static ModelSchema, &'static crate::core::FieldSchema),
    (pool, parts): (&Pool, &Parts),
    pks: &[SqlValue],
    rule: (&'static str, Option<&str>),
) -> Result<Result<(), String>, Response> {
    let mut tx = crate::sql::write_tx(pool)
        .await
        .map_err(|e| read_failed("begin write", &e))?;
    let pks = match locked_pks(&mut tx, model, parts, pks, rule).await {
        Ok(pks) => pks,
        Err(resp) => {
            let _ = tx.rollback().await;
            return Err(resp);
        }
    };
    match f(&mut tx, &pks).await {
        Ok(()) => tx
            .commit()
            .await
            .map(Ok)
            .map_err(|e| read_failed("commit", &e)),
        Err(msg) => {
            let _ = tx.rollback().await;
            Ok(Err(msg))
        }
    }
}

/// The built-in `delete_selected`, in one transaction: lock the selected
/// rows in one read, judge each, then delete (or soft delete) the admitted
/// ones. A refused row deletes nothing. The selection is capped at
/// `MAX_IN_VALUES`, far under every bind limit.
async fn run_delete_selected_pool(
    schema: &'static ModelSchema,
    pk_field: &'static crate::core::FieldSchema,
    (pool, parts): (&Pool, &Parts),
    pks: &[SqlValue],
) -> Result<(), Response> {
    if pks.is_empty() {
        return Ok(());
    }
    let mut tx = crate::sql::write_tx(pool)
        .await
        .map_err(|e| read_failed("begin write", &e))?;
    let pks = match locked_delete_pks(&mut tx, schema, pk_field, parts, pks).await {
        Ok(pks) if !pks.is_empty() => pks,
        other => {
            let _ = tx.rollback().await;
            return other.map(drop);
        }
    };
    let by_pk = crate::core::DeleteQuery::by_pk_in(schema, pk_field.column, pks).where_clause;
    let rows = crate::core::DeleteQuery::new(schema, by_pk.clone()).visible(parts);
    let stamp = schema.soft_delete_column.map(|col| {
        let now = SqlValue::from(chrono::Utc::now());
        let set = vec![crate::core::Assignment::new(col, now)];
        crate::core::UpdateQuery::new(schema, set, rows.where_clause.clone())
    });
    if stamp.is_none() {
        if let Err(resp) = refuse_cascade(&mut tx, parts, schema, rows.where_clause.clone()).await {
            let _ = tx.rollback().await;
            return Err(resp);
        }
    }
    let removed = crate::orm::audit::remove_rows_tx(
        &mut tx,
        schema,
        (rows.where_clause, by_pk),
        stamp.as_ref(),
    );
    match removed.await {
        Ok(_) => tx.commit().await.map_err(|e| delete_failed(&e)),
        Err(e) => {
            let _ = tx.rollback().await;
            Err(delete_failed(&e))
        }
    }
}

/// A 403 naming the table when a hard delete of `rows` would cascade into
/// rows this request may not delete.
async fn refuse_cascade(
    tx: &mut crate::sql::PoolTx<'_>,
    parts: &Parts,
    schema: &'static ModelSchema,
    rows: WhereExpr,
) -> Result<(), Response> {
    #[cfg(feature = "admin")]
    {
        use crate::auth::object_permissions::{cascade, Hooks};
        let denied = cascade_denied(parts);
        match cascade::cascade_refusal(tx, (parts, Hooks::All), schema, rows, denied).await {
            Ok(None) => Ok(()),
            Ok(Some((table, how))) => Err((
                StatusCode::FORBIDDEN,
                cascade::refusal_message(table, how.perm()),
            )
                .into_response()),
            Err(e) => Err(read_failed("check cascaded rows", &e)),
        }
    }
    #[cfg(not(feature = "admin"))]
    {
        let _ = (tx, parts, schema, rows);
        Ok(())
    }
}

/// The selected keys `delete_selected` may delete, judged on the rows locked
/// in `tx` when a hook is registered; the DELETE's own scope narrows the rest.
async fn locked_delete_pks(
    tx: &mut crate::sql::PoolTx<'_>,
    schema: &'static ModelSchema,
    pk_field: &'static crate::core::FieldSchema,
    parts: &Parts,
    pks: &[SqlValue],
) -> Result<Vec<SqlValue>, Response> {
    #[cfg(feature = "admin")]
    {
        use crate::auth::object_permissions::Hooks;
        if Hooks::All.judges(schema.table, Some("delete")) {
            return locked_pks(tx, (schema, pk_field), parts, pks, ("delete", None)).await;
        }
    }
    #[cfg(not(feature = "admin"))]
    let _ = (tx, schema, pk_field, parts);
    Ok(pks.to_vec())
}

// `run_delete_selected_conn` removed; tenant handlers now
// use `run_delete_selected_pool` against `Tenant::pool()`.

/// Resolve the projection set — the caller's explicit `fields`
/// allowlist, or every scalar field but credentials.
fn resolved_fields(
    schema: &'static ModelSchema,
    explicit: Option<&[String]>,
) -> Vec<&'static crate::core::FieldSchema> {
    match explicit {
        Some(names) => schema
            .scalar_fields()
            .filter(|f| is_listed(names, f))
            .collect(),
        None => schema
            .scalar_fields()
            .filter(|f| !f.is_credential())
            .collect(),
    }
}

/// The primary key plus the scalar fields named in any of `lists` — a row a
/// view hands its template, with nothing outside the view's field lists.
fn listed_scalars(
    schema: &'static ModelSchema,
    lists: &[&[String]],
) -> Vec<&'static crate::core::FieldSchema> {
    schema
        .scalar_fields()
        .filter(|f| f.primary_key || lists.iter().any(|l| is_listed(l, f)))
        .collect()
}

/// Render a Tera template, returning a 200 + HTML body on success
/// or 500 + a plain-text error on failure. The error body is
/// deliberately small — operators get the full Tera error in the
/// tracing log; the response body is for the developer's eyeballs
/// during local dev.
///
/// Every view renders here, so `ExtraContext` and the registered
/// context processors are merged in one place; view keys win.
fn render(tera: &Tera, name: &str, mut ctx: Context, parts: &Parts) -> Response {
    ExtraContext::merge_into(parts.extensions.get::<ExtraContext>(), &mut ctx);
    crate::templates::context_processors::apply_to_context(&mut ctx, parts);
    match tera.render(name, &ctx) {
        Ok(html) => Html(html).into_response(),
        Err(e) => {
            tracing::warn!(target: "rustango::template_views", template = %name, error = %e, "template render failed");
            // DEBUG overlay: a styled page with
            // the full Tera diagnostic instead of the plain-text 500.
            //
            // Requires **both** the dev tier and the explicit
            // disclosure opt-in. The overlay renders `Display`,
            // `Debug` and the whole source chain, which is the same
            // class of content kept out of 5xx bodies, and `RUSTANGO_ENV` is
            // unset by default.
            //
            // `template_debug::enabled()` alone still governs whether
            // this is a *dev* build; `disclose_server_errors` governs
            // whether a response body may carry a cause. An overlay is
            // a response body, so it needs both.
            if crate::templates::debug::enabled() && crate::error::body::disclose_server_errors() {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    crate::http::error_pages::KeepBody,
                    Html(crate::templates::debug::error_page_html(&e, name)),
                )
                    .into_response();
            }
            // Not the debug tier: the full diagnostic went to the
            // `warn!` above, and the body says only that it failed.
            // No `{e}` here: Tera errors quote template source and the context
            // keys around the failure.
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "template render error".to_owned(),
            )
                .into_response()
        }
    }
}

/// A failed `what`: a `503` when the database is busy or away, else a logged `500`.
fn read_failed(what: &str, e: &crate::sql::ExecError) -> Response {
    crate::http::api_errors::ApiError::page_fault(&format!("rustango::template_views: {what}"), e)
}

/// A logged `500`; the body withholds `msg`, which may carry driver text.
fn template_error(msg: &str) -> Response {
    let body = crate::error::body::server_error_body("rustango::template_views", &msg);
    (StatusCode::INTERNAL_SERVER_ERROR, body).into_response()
}

// ============================================================== TemplateView

/// No-model CBV that renders a Tera template with a static context.
/// Use for about pages, terms-of-service, dashboards built from
/// context the caller assembles up front.
///
/// ```ignore
/// use rustango::templates::views::TemplateView;
/// use std::sync::Arc;
///
/// let app = TemplateView::new("about.html")
///     .context_value("contact_email", "hello@example.com")
///     .router("/about", Arc::new(tera));
/// ```
#[derive(Clone)]
pub struct TemplateView {
    template: String,
    context: HashMap<String, Value>,
}

impl TemplateView {
    /// Construct a `TemplateView` that renders `template`.
    #[must_use]
    pub fn new(template: impl Into<String>) -> Self {
        Self {
            template: template.into(),
            context: HashMap::new(),
        }
    }

    /// Inject a static value into the Tera context under `key`.
    /// Successive calls accumulate; the latest write wins per key.
    #[must_use]
    pub fn context_value(mut self, key: impl Into<String>, value: impl Into<Value>) -> Self {
        self.context.insert(key.into(), value.into());
        self
    }

    /// Merge a JSON object into the Tera context. Each top-level key
    /// becomes a context variable. Non-object inputs are stored under
    /// the conventional key `"context"`.
    #[must_use]
    pub fn context(mut self, ctx: Value) -> Self {
        match ctx {
            Value::Object(map) => {
                for (k, v) in map {
                    self.context.insert(k, v);
                }
            }
            other => {
                self.context.insert("context".into(), other);
            }
        }
        self
    }

    /// Mount the view on `prefix` (GET-only).
    #[must_use]
    pub fn router(self, prefix: &str, tera: Arc<Tera>) -> Router<()> {
        let state = Arc::new(TemplateViewState { vs: self, tera });
        Router::new()
            .route(prefix, get(handle_template_view))
            .with_state(state)
    }
}

#[derive(Clone)]
struct TemplateViewState {
    vs: TemplateView,
    tera: Arc<Tera>,
}

async fn handle_template_view(
    State(state): State<Arc<TemplateViewState>>,
    parts: Parts,
) -> Response {
    let mut ctx = Context::new();
    for (k, v) in &state.vs.context {
        ctx.insert(k.clone(), v);
    }
    render_with_csrf(&state.tera, &state.vs.template, ctx, &parts)
}

// ============================================================== RedirectView

/// No-model CBV that returns an HTTP redirect to a fixed URL.
/// Use for canonical URL migrations (old `/about-us` → new `/about`),
/// short links, or "click here to go there" flows.
///
/// ```ignore
/// use rustango::templates::views::RedirectView;
///
/// // 302 to /about — a temporary redirect by default.
/// let app = RedirectView::to("/about").router("/about-us");
///
/// // 301 (permanent) — survives indexing, search engines update.
/// let app = RedirectView::to("/about").permanent().router("/old-about");
/// ```
///
/// Status codes are 302 / 301 — not axum's modern defaults
/// (303 / 308) — for method-preservation semantics consistent
/// with the framework's [`crate::http::shortcuts::redirect`] helper.
#[derive(Clone)]
pub struct RedirectView {
    url: String,
    permanent: bool,
}

impl RedirectView {
    /// Construct a `RedirectView` pointing at `url`. Default status is
    /// `302 Found` (temporary). Call [`Self::permanent`] to switch to
    /// `301 Moved Permanently`.
    #[must_use]
    pub fn to(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            permanent: false,
        }
    }

    /// Switch this view to emit `301 Moved Permanently` instead of
    /// `302 Found`.
    #[must_use]
    pub fn permanent(mut self) -> Self {
        self.permanent = true;
        self
    }

    /// Mount the view on `prefix` (GET-only).
    #[must_use]
    pub fn router(self, prefix: &str) -> Router<()> {
        let state = Arc::new(self);
        Router::new()
            .route(prefix, get(handle_redirect_view))
            .with_state(state)
    }
}

async fn handle_redirect_view(State(state): State<Arc<RedirectView>>) -> Response {
    use axum::http::{header, HeaderValue};
    let status = if state.permanent {
        StatusCode::MOVED_PERMANENTLY
    } else {
        StatusCode::FOUND
    };
    let mut res = Response::builder()
        .status(status)
        .body(axum::body::Body::empty())
        .expect("status + empty body is always valid");
    if let Ok(v) = HeaderValue::from_str(&state.url) {
        res.headers_mut().insert(header::LOCATION, v);
    }
    res
}

// ============================================================== FormView

/// No-model CBV that renders a `#[derive(Form)]` form on GET, parses
/// + validates on POST, and redirects to `success_url` when valid.
/// The no-model counterpart to [`CreateView`].
///
/// Unlike [`CreateView`] / [`UpdateView`] (which know about a model
/// schema and do the INSERT/UPDATE for you), `FormView` only handles
/// the **form lifecycle**. The caller plugs in a callback that
/// receives the validated form data:
///
/// ```ignore
/// use rustango::templates::views::FormView;
/// use rustango::forms::Form;
///
/// #[derive(Form)]
/// struct ContactForm {
///     #[form(min_length = 1)]
///     name: String,
///     #[form(min_length = 1)]
///     message: String,
/// }
///
/// async fn send(form: ContactForm) -> Result<(), String> {
///     // Send email, file ticket, etc.
///     send_contact_email(&form).await
/// }
///
/// let app = FormView::<ContactForm>::for_form(send)
///     .template("contact.html")
///     .success_url("/contact/thanks")
///     .router("/contact", Arc::new(tera));
/// ```
///
/// Template context:
/// - `errors: HashMap<String, Vec<String>>` — empty on GET, populated
///   on POST validation failure.
/// - `values: HashMap<String, String>` — empty on GET, raw POST values
///   on validation failure so the form can repopulate.
///
/// The router rejects a POST whose `_csrf` field (render
/// `{{ csrf_input | safe }}` in the form) does not match the cookie.
pub struct FormView<F>
where
    F: crate::forms::Form,
{
    template: String,
    success_url: String,
    handler: Arc<
        dyn Fn(F) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send>>
            + Send
            + Sync,
    >,
}

impl<F> Clone for FormView<F>
where
    F: crate::forms::Form,
{
    fn clone(&self) -> Self {
        Self {
            template: self.template.clone(),
            success_url: self.success_url.clone(),
            handler: Arc::clone(&self.handler),
        }
    }
}

impl<F> FormView<F>
where
    F: crate::forms::Form + Send + 'static,
{
    /// Construct a `FormView` that hands every successfully-parsed
    /// form to `on_valid`. The handler returns `Ok(())` to trigger
    /// the redirect or `Err(msg)` to re-render the template with the
    /// error.
    #[must_use]
    pub fn for_form<H, Fut>(on_valid: H) -> Self
    where
        H: Fn(F) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<(), String>> + Send + 'static,
    {
        Self {
            template: "form.html".into(),
            success_url: "/".into(),
            handler: Arc::new(move |form| Box::pin(on_valid(form))),
        }
    }

    // `template` + `success_url` are byte-identical setters
    // across the CBV impls; emitted via `cbv_setters!`.
    cbv_setters!(template, success_url);

    /// Mount the view on `prefix`. GET renders the empty form; POST
    /// parses + validates + (on success) redirects.
    #[must_use]
    pub fn router(self, prefix: &str, tera: Arc<Tera>) -> Router<()> {
        let state = Arc::new(StandaloneFormViewState { vs: self, tera });
        csrf_protected(
            Router::new()
                .route(
                    prefix,
                    get(handle_form_view_get::<F>).post(handle_form_view_post::<F>),
                )
                .with_state(state),
        )
    }
}

struct StandaloneFormViewState<F>
where
    F: crate::forms::Form,
{
    vs: FormView<F>,
    tera: Arc<Tera>,
}

/// Render the form template with the CSRF token stamped in.
fn render_standalone_form<F>(
    state: &StandaloneFormViewState<F>,
    ctx: Context,
    parts: &Parts,
) -> Response
where
    F: crate::forms::Form,
{
    render_with_csrf(&state.tera, &state.vs.template, ctx, parts)
}

async fn handle_form_view_get<F>(
    State(state): State<Arc<StandaloneFormViewState<F>>>,
    parts: Parts,
) -> Response
where
    F: crate::forms::Form,
{
    let mut ctx = Context::new();
    ctx.insert("errors", &HashMap::<String, Vec<String>>::new());
    ctx.insert("values", &HashMap::<String, String>::new());
    render_standalone_form(&state, ctx, &parts)
}

async fn handle_form_view_post<F>(
    State(state): State<Arc<StandaloneFormViewState<F>>>,
    parts: Parts,
    crate::http::Form(payload): crate::http::Form,
) -> Response
where
    F: crate::forms::Form,
{
    match F::parse(&payload) {
        Ok(form) => match (state.vs.handler)(form).await {
            Ok(()) => {
                // 303 See Other for POST → GET redirect (RFC 7231).
                use axum::http::{header, HeaderValue};
                let mut res = Response::builder()
                    .status(StatusCode::SEE_OTHER)
                    .body(axum::body::Body::empty())
                    .expect("303 + empty body is always valid");
                if let Ok(v) = HeaderValue::from_str(&state.vs.success_url) {
                    res.headers_mut().insert(header::LOCATION, v);
                }
                res
            }
            Err(msg) => {
                // Handler-level failure — re-render with a top-level
                // "non-field" error so the template can show it.
                let mut errors: HashMap<String, Vec<String>> = HashMap::new();
                errors.insert("__all__".into(), vec![msg]);
                let mut ctx = Context::new();
                ctx.insert("errors", &errors);
                ctx.insert("values", &payload);
                render_standalone_form(&state, ctx, &parts)
            }
        },
        Err(form_errors) => {
            // Form-wide errors go under `__all__`, as on the handler-error path.
            let mut errors = form_errors.fields().clone();
            if !form_errors.non_field().is_empty() {
                errors.insert("__all__".into(), form_errors.non_field().to_vec());
            }
            let mut ctx = Context::new();
            ctx.insert("errors", &errors);
            ctx.insert("values", &payload);
            let mut resp = render_standalone_form(&state, ctx, &parts);
            *resp.status_mut() = StatusCode::UNPROCESSABLE_ENTITY;
            crate::http::error_pages::keep_own_page(&mut resp);
            resp
        }
    }
}

// ============================================================== tenant variants

/// Tenant-aware state structs + handlers (#A5 follow-up). Each
/// mirrors its single-tenant sibling but drops the captured pool —
/// the [`crate::tenancy::extractors::Tenant`] extractor resolves a per-
/// request connection that handlers query via `t.conn()` against
/// the `_on` SQL helpers.
///
/// Mirrors `viewset::tenant_router` so projects can mix
/// `template_views::ListView::tenant_router(...)` and
/// `viewset::ViewSet::for_model(...).tenant_router(...)` in the
/// same `Router` without thinking about pool plumbing.
#[cfg(feature = "tenancy")]
mod tenant {
    use super::*;
    // Any mounted backend: a SQLite tenant works in a build that also has Postgres.
    use crate::tenancy::extractors::TenantScope;

    // ---------- ListView ----------

    #[derive(Clone)]
    pub(super) struct TenantListViewState {
        pub(super) vs: ListView,
        pub(super) tera: Arc<Tera>,
    }

    pub(super) async fn handle_list_tenant(
        State(state): State<Arc<TenantListViewState>>,
        parts: Parts,
        csrf: CsrfCookie,
        Query(params): Query<HashMap<String, String>>,
        t: TenantScope,
    ) -> Response {
        let (page, page_size, offset) = match state.vs.page_window(&params) {
            Ok(w) => w,
            Err(refused) => return refused,
        };

        let (order_by, active_ordering) = match super::resolve_active_order(
            state.vs.schema,
            &state.vs.order_by,
            &state.vs.ordering_fields,
            &params,
        ) {
            Ok(v) => v,
            Err(msg) => return template_error(&msg),
        };
        // Use the tenant's tri-dialect Pool enum; runs the
        // same code on PG / MySQL / SQLite.
        let pool = t.pool().clone();
        let window = (page_size, offset);
        let (select_q, count_q) =
            match super::list_queries(&state.vs, &pool, &parts, &params, order_by, window).await {
                Ok(q) => q,
                Err(refused) => return refused,
            };
        let (mut object_list, total) =
            match super::read_page(&state.vs, &pool, (&select_q, &count_q), window).await {
                Ok(read) => read,
                Err(refused) => return refused,
            };
        if state.vs.fk_display {
            super::resolve_fk_displays_pool(state.vs.schema, &pool, &mut object_list, &parts).await;
        }

        let mut ctx = super::list_context(
            &state.vs,
            object_list,
            total,
            page,
            page_size,
            &active_ordering,
            &params,
        );

        // Same CSRF stamping as the static-pool variant
        // (handle_list above). Without it, ListView with bulk_actions
        // mounted under a CSRF-protected scope can't post anything.
        let set_cookie = super::stamp_csrf(&csrf, &mut ctx);
        let mut resp = render(&state.tera, &state.vs.template, ctx, &parts);
        super::apply_csrf_cookie(&mut resp, set_cookie);
        resp
    }

    /// `POST <prefix>` — bulk-action dispatcher for tenancy mode.
    /// Resolves the tenant connection per request, runs the named
    /// action against it, and 303s back to the same prefix.
    pub(super) async fn handle_list_action_tenant(
        State(state): State<Arc<TenantListViewState>>,
        t: TenantScope,
        req: axum::extract::Request,
    ) -> Response {
        let (parts, body) = req.into_parts();
        let form = match super::read_repeating_form(body).await {
            Ok(f) => f,
            Err(e) => return bad_request(e),
        };
        let (action, raws) = match super::parse_bulk_action_form(&form) {
            Ok(v) => v,
            Err(e) => return bad_request(e),
        };
        let Some(pk_field) = state.vs.schema.primary_key() else {
            return template_error(&format!(
                "model `{}` has no primary key — bulk actions require one",
                state.vs.schema.table
            ));
        };
        let pks = match super::coerce_selected_pks(t.pool(), state.vs.schema, pk_field, &raws).await
        {
            Ok(v) => v,
            Err(resp) => return resp,
        };

        // Confirmation gate for built-in delete_selected.
        // Tenant variant: fetch confirm-page rows via the
        // backend-erasing pool. Same JSON shape as the static path.
        if state.vs.confirm_delete
            && action == super::BUILTIN_DELETE_SELECTED
            && !super::is_form_confirmed(&form)
        {
            let pool = t.pool().clone();
            let objects = match super::fetch_pks_as_objects_pool(
                state.vs.schema,
                pk_field,
                (&pool, &parts),
                &pks,
                state.vs.fields.as_deref(),
            )
            .await
            {
                Ok(o) => o,
                Err(resp) => return resp,
            };
            return super::render_bulk_delete_confirm(
                &state.tera,
                super::confirm_delete_template_name(&state.vs),
                &action,
                &raws,
                &objects,
                &parts,
            );
        }

        let dispatch_path = crate::http::urls::original_uri(&parts.uri, &parts.extensions)
            .path()
            .to_owned();
        let pool = t.pool().clone();
        let result: Result<(), String> = if let Some(custom) = state
            .vs
            .actions
            .iter()
            .find(|a| super::same_action_name(&a.name, &action))
        {
            let at = (&pool, &parts);
            let rule = (super::CUSTOM_ACTION_PERM, Some(action.as_str()));
            let model = (state.vs.schema, pk_field);
            let visible = || super::visible_pks_pool(model.0, pk_field, at, &pks, rule);
            let ran = match &custom.handler {
                super::BulkActionHandler::Tx(f) => {
                    super::run_tx_action(f, model, at, &pks, rule).await
                }
                #[cfg(feature = "postgres")]
                super::BulkActionHandler::Tenant(f) => match visible().await {
                    // The Tenant handler takes &mut PgConnection (PG
                    // bulk action API); only firable when the tenant
                    // pool is actually PG.
                    Ok(pks) => Ok(if let Some(pg) = pool.as_postgres() {
                        match pg.acquire().await {
                            Ok(mut conn) => f(&mut *conn, &pks).await,
                            Err(e) => Err(crate::error::body::client_error_body(
                                "template_views::bulk_action",
                                &e,
                                false,
                            )),
                        }
                    } else {
                        Err("this action was registered via .tenant_action(&mut PgConnection,...) — \
                             mount on a PG tenant pool; sqlite/mysql tenants don't expose a \
                             PgConnection. Use .tenant_action_pool(&Pool, ...) for tri-dialect handlers."
                            .into())
                    }),
                    Err(resp) => Err(resp),
                },
                // Tri-dialect tenant handler. Works on PG /
                // MySQL / SQLite tenants uniformly.
                super::BulkActionHandler::TenantPool(f) => match visible().await {
                    Ok(pks) => Ok(f(&pool, &pks).await),
                    Err(resp) => Err(resp),
                },
                super::BulkActionHandler::Pool(_) => Ok(Err("this action was registered via \
                     .action(...) — mount the ListView via router(...) (single-pool) to dispatch it"
                    .into())),
            };
            match ran {
                Ok(r) => r,
                Err(resp) => return resp,
            }
        } else if action == super::BUILTIN_DELETE_SELECTED {
            let at = (&pool, &parts);
            if let Err(resp) =
                super::run_delete_selected_pool(state.vs.schema, pk_field, at, &pks).await
            {
                return resp;
            }
            Ok(())
        } else {
            return bad_request(format!("unknown action `{action}`"));
        };

        match result {
            Ok(()) => axum::response::Redirect::to(&dispatch_path).into_response(),
            Err(msg) => bad_request(msg),
        }
    }

    // ---------- DetailView ----------

    #[derive(Clone)]
    pub(super) struct TenantDetailViewState {
        pub(super) vs: DetailView,
        pub(super) tera: Arc<Tera>,
    }

    pub(super) async fn handle_detail_tenant(
        State(state): State<Arc<TenantDetailViewState>>,
        parts: Parts,
        Path(pk): Path<String>,
        t: TenantScope,
    ) -> Response {
        // `lookup_field` opt-in: probe by the named column
        // instead of the PK. Tenant variant mirrors the
        // non-tenant `handle_detail`.
        let lookup =
            match super::resolve_lookup_field(state.vs.schema, state.vs.lookup_field.as_deref()) {
                Ok(f) => f,
                Err(e) => return template_error(&e),
            };
        let fields = resolved_fields(state.vs.schema, state.vs.fields.as_deref());
        let item = (state.vs.schema, lookup);
        let object = match super::item_object(t.pool(), &parts, item, &pk, &fields, None).await {
            Ok(o) => o,
            Err(resp) => return resp,
        };

        let mut ctx = Context::new();
        ctx.insert("object", &object);
        if !state.vs.context_object_name.is_empty() {
            ctx.insert(state.vs.context_object_name.clone(), &object);
        }
        super::render_with_csrf(&state.tera, &state.vs.template, ctx, &parts)
    }

    // ---------- DeleteView ----------

    #[derive(Clone)]
    pub(super) struct TenantDeleteViewState {
        pub(super) vs: DeleteView,
        pub(super) success: super::SuccessTarget,
        pub(super) tera: Arc<Tera>,
    }

    pub(super) async fn handle_delete_confirm_tenant(
        State(state): State<Arc<TenantDeleteViewState>>,
        parts: Parts,
        Path(pk): Path<String>,
        csrf: CsrfCookie,
        t: TenantScope,
    ) -> Response {
        let Some(pk_field) = state.vs.schema.primary_key() else {
            return template_error(&format!(
                "model `{}` has no primary key — DeleteView can't probe by PK",
                state.vs.schema.table
            ));
        };
        let fields = resolved_fields(state.vs.schema, state.vs.fields.as_deref());
        let item = (state.vs.schema, pk_field);
        let delete = Some("delete");
        let object = match super::item_object(t.pool(), &parts, item, &pk, &fields, delete).await {
            Ok(o) => o,
            Err(resp) => return resp,
        };
        let mut ctx = Context::new();
        ctx.insert("object", &object);
        let set_cookie = super::stamp_csrf(&csrf, &mut ctx);
        let mut resp = render(&state.tera, &state.vs.template, ctx, &parts);
        super::apply_csrf_cookie(&mut resp, set_cookie);
        resp
    }

    pub(super) async fn handle_delete_submit_tenant(
        State(state): State<Arc<TenantDeleteViewState>>,
        parts: Parts,
        Path(pk): Path<String>,
        t: TenantScope,
    ) -> Response {
        super::delete_submit((&state.vs, &state.success), t.pool(), &parts, &pk).await
    }

    // ---------- CreateView / UpdateView ----------

    #[derive(Clone)]
    pub(super) struct TenantFormViewState {
        pub(super) schema: &'static ModelSchema,
        pub(super) template: String,
        pub(super) success: super::SuccessTarget,
        pub(super) fields: Vec<String>,
        pub(super) context_fields: Vec<String>,
        pub(super) tera: Arc<Tera>,
        /// Optional `#[derive(Form)]` validator (parity
        /// with the static `FormViewState` path).
        pub(super) validator: Option<super::Validator>,
    }

    impl TenantFormViewState {
        fn page(&self) -> super::FormPage<'_> {
            super::FormPage {
                schema: self.schema,
                fields: &self.fields,
                context_fields: &self.context_fields,
                tera: &self.tera,
                template: &self.template,
            }
        }
    }

    pub(super) async fn handle_create_get_tenant(
        State(state): State<Arc<TenantFormViewState>>,
        parts: Parts,
        csrf: CsrfCookie,
    ) -> Response {
        let (create, none) = (super::FormMode::Create, HashMap::new());
        state.page().render(&create, &none, &none, &csrf, &parts)
    }

    pub(super) async fn handle_create_post_tenant(
        State(state): State<Arc<TenantFormViewState>>,
        parts: Parts,
        t: TenantScope,
        crate::http::Form(form): crate::http::Form,
    ) -> Response {
        let form = super::canonical_form(state.schema, form);
        let (mut columns, mut values, mut errors) = super::parse_request_form(
            (state.schema, &state.fields),
            &form,
            crate::core::WriteKind::Insert,
            &parts,
        );
        super::merge_validator_errors(state.validator.as_ref(), &form, &mut errors);
        if !errors.is_empty() {
            let csrf = CsrfCookie::of(&parts);
            return state
                .page()
                .render(&super::FormMode::Create, &form, &errors, &csrf, &parts);
        }
        // Schema-driven INSERT: nothing else supplies these.
        crate::forms::stamp_auto_timestamps(state.schema, &mut columns, &mut values);
        let insert = super::create_insert(
            (t.pool(), &parts),
            state.schema,
            &state.success,
            columns,
            values,
        );
        match insert.await {
            Ok(url) => axum::response::Redirect::to(&url).into_response(),
            Err(super::WriteFailed::Refused(errors)) => {
                let csrf = CsrfCookie::of(&parts);
                state
                    .page()
                    .render(&super::FormMode::Create, &form, &errors, &csrf, &parts)
            }
            Err(super::WriteFailed::Error(resp)) => resp,
        }
    }

    pub(super) async fn handle_update_get_tenant(
        State(state): State<Arc<TenantFormViewState>>,
        parts: Parts,
        Path(pk): Path<String>,
        csrf: CsrfCookie,
        t: TenantScope,
    ) -> Response {
        let page = state.page();
        let object = match page.object(t.pool(), &pk, &parts).await {
            Ok(o) => o,
            Err(resp) => return resp,
        };
        let values = super::input_values(state.schema, &object);
        let mode = super::FormMode::Update { pk: &pk, object };
        page.render(&mode, &values, &HashMap::new(), &csrf, &parts)
    }

    pub(super) async fn handle_update_post_tenant(
        State(state): State<Arc<TenantFormViewState>>,
        Path(pk): Path<String>,
        parts: Parts,
        t: TenantScope,
        crate::http::Form(form): crate::http::Form,
    ) -> Response {
        let to = (state.validator.as_ref(), &state.success);
        super::save_update((t.pool(), &parts), &state.page(), &pk, form, to).await
    }
}

#[cfg(feature = "tenancy")]
use tenant::{
    handle_create_get_tenant, handle_create_post_tenant, handle_delete_confirm_tenant,
    handle_delete_submit_tenant, handle_detail_tenant, handle_list_action_tenant,
    handle_list_tenant, handle_update_get_tenant, handle_update_post_tenant, TenantDeleteViewState,
    TenantDetailViewState, TenantFormViewState, TenantListViewState,
};

// ============================================================== tests

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::FieldType;

    /// A hidden object answers byte for byte like a missing one, in the format.
    #[cfg(feature = "admin")]
    #[tokio::test]
    async fn hidden_and_missing_are_the_same_404() {
        use crate::auth::object_permissions::Verdict;
        let body = |r: Response| async move {
            assert_eq!(r.status(), StatusCode::NOT_FOUND);
            let tag = r
                .extensions()
                .get::<crate::http::error_format::FrameworkError>()
                .expect("tagged")
                .0
                .code()
                .to_owned();
            assert_eq!(tag, "not_found");
            axum::body::to_bytes(r.into_body(), 1 << 16).await.unwrap()
        };
        let missing = body(verdict(None).unwrap_err()).await;
        let hidden = body(verdict(Some(Verdict::Hidden)).unwrap_err()).await;
        let bad_key = body(not_found()).await;
        assert_eq!(missing, hidden);
        assert_eq!(missing, bad_key);
    }

    /// No template view serves a table only the admin or its own flow writes.
    #[cfg(feature = "admin")]
    #[test]
    fn every_view_refuses_admin_only_and_never_served_tables() {
        use crate::core::{table_policy::table_access, TableAccess};
        let refused: Vec<&'static ModelSchema> = inventory::iter::<crate::core::ModelEntry>
            .into_iter()
            .map(|e| e.schema)
            .filter(|s| table_access(s.table) != Some(TableAccess::Open))
            .collect();
        #[cfg(feature = "tenancy")]
        assert!(
            refused.iter().any(|s| s.table == "rustango_api_keys"),
            "vacuous"
        );
        let panics = |f: &dyn Fn()| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
                .err()
                .and_then(|e| e.downcast_ref::<String>().cloned())
                .unwrap_or_default()
        };
        for s in refused {
            let views: [(&str, &dyn Fn()); 5] = [
                ("ListView", &|| {
                    drop(ListView::for_model(s).allow_anonymous())
                }),
                ("DetailView", &|| {
                    drop(DetailView::for_model(s).allow_anonymous())
                }),
                ("DeleteView", &|| {
                    drop(DeleteView::for_model(s).allow_anonymous())
                }),
                ("CreateView", &|| {
                    drop(CreateView::for_model(s, &["id"]).allow_anonymous())
                }),
                ("UpdateView", &|| {
                    drop(UpdateView::for_model(s, &["id"]).allow_anonymous())
                }),
            ];
            for (view, build) in views {
                let msg = panics(build);
                assert!(
                    msg.contains("admin only") && msg.contains(s.table),
                    "{view} served {}",
                    s.table
                );
            }
        }
    }

    fn schema_two_fields() -> &'static ModelSchema {
        // Build a tiny schema by leaking — fine in unit tests.
        Box::leak(Box::new(ModelSchema {
            name: "Post",
            table: "posts",
            table_schema: None,
            shape: None,
            fields: Box::leak(Box::new([
                crate::core::FieldSchema {
                    name: "id",
                    column: "id",
                    ty: FieldType::I64,
                    nullable: false,
                    primary_key: true,
                    relation: None,
                    max_length: None,
                    min: None,
                    max: None,
                    default: None,
                    auto: true,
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
                },
                crate::core::FieldSchema {
                    name: "title",
                    column: "title",
                    ty: FieldType::String,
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
                },
            ])),
            display: None,
            app_label: None,
            admin: None,
            soft_delete_column: None,
            permissions: false,
            audit_track: None,
            m2m: &[],
            indexes: &[],
            check_constraints: &[],
            exclusion_constraints: &[],
            default_permissions: &[],
            composite_relations: &[],
            generic_relations: &[],
            scope: crate::core::ModelScope::Tenant,
            default_order: &[],
            is_view: false,
            verbose_name: None,
            verbose_name_plural: None,
            managed: true,
            db_table_comment: None,
            default_related_name: None,
            base_manager_name: None,
            required_db_vendor: None,
            required_db_features: &[],
            order_with_respect_to: None,
            proxy: false,
            get_latest_by: None,
            extra_permissions: &[],
            global_scopes: &[],
            access: None,
            temporary: false,
        }))
    }

    /// Schema with declared bounds — `max_length = 5` on the
    /// title, `min = 0 / max = 100` on a score field. Used by the
    /// bounds-validation tests.
    fn schema_with_bounds() -> &'static ModelSchema {
        Box::leak(Box::new(ModelSchema {
            name: "Post",
            table: "posts",
            table_schema: None,
            shape: None,
            fields: Box::leak(Box::new([
                crate::core::FieldSchema {
                    name: "id",
                    column: "id",
                    ty: FieldType::I64,
                    nullable: false,
                    primary_key: true,
                    relation: None,
                    max_length: None,
                    min: None,
                    max: None,
                    default: None,
                    auto: true,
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
                },
                crate::core::FieldSchema {
                    name: "title",
                    column: "title",
                    ty: FieldType::String,
                    nullable: false,
                    primary_key: false,
                    relation: None,
                    max_length: Some(5),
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
                },
                crate::core::FieldSchema {
                    name: "score",
                    column: "score",
                    ty: FieldType::I32,
                    nullable: false,
                    primary_key: false,
                    relation: None,
                    max_length: None,
                    min: Some(0),
                    max: Some(100),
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
                },
            ])),
            display: None,
            app_label: None,
            admin: None,
            soft_delete_column: None,
            permissions: false,
            audit_track: None,
            m2m: &[],
            indexes: &[],
            check_constraints: &[],
            exclusion_constraints: &[],
            default_permissions: &[],
            composite_relations: &[],
            generic_relations: &[],
            scope: crate::core::ModelScope::Tenant,
            default_order: &[],
            is_view: false,
            verbose_name: None,
            verbose_name_plural: None,
            managed: true,
            db_table_comment: None,
            default_related_name: None,
            base_manager_name: None,
            required_db_vendor: None,
            required_db_features: &[],
            order_with_respect_to: None,
            proxy: false,
            get_latest_by: None,
            extra_permissions: &[],
            global_scopes: &[],
            access: None,
            temporary: false,
        }))
    }

    /// Default template name is derived from the table name.
    #[test]
    fn list_view_default_template_matches_table() {
        let lv = ListView::for_model(schema_two_fields()).allow_anonymous();
        assert_eq!(lv.template, "posts_list.html");
        assert_eq!(lv.page_size, 20);
    }

    #[test]
    fn detail_view_default_template_matches_table() {
        let dv = DetailView::for_model(schema_two_fields()).allow_anonymous();
        assert_eq!(dv.template, "posts_detail.html");
    }

    /// Builders chain — every setter returns `Self`.
    #[test]
    fn list_view_builder_chains() {
        let lv = ListView::for_model(schema_two_fields())
            .allow_anonymous()
            .template("custom.html")
            .page_size(50)
            .order_by("title", false)
            .order_by("id", true)
            .fields(&["id", "title"]);
        assert_eq!(lv.template, "custom.html");
        assert_eq!(lv.page_size, 50);
        assert_eq!(lv.order_by.len(), 2);
        assert_eq!(lv.fields.as_deref().map(<[String]>::len), Some(2));
    }

    /// `page_size(0)` clamps to 1 — empty pages are nonsensical.
    #[test]
    fn list_view_page_size_clamps_to_one() {
        let lv = ListView::for_model(schema_two_fields())
            .allow_anonymous()
            .page_size(0);
        assert_eq!(lv.page_size, 1);
    }

    /// `resolve_order_by` accepts a field's Rust name OR its SQL
    /// column name. The viewset uses field names; admin uses
    /// column names; both should work without surprise.
    #[test]
    fn resolve_order_by_accepts_field_or_column_name() {
        let s = schema_two_fields();
        let r = resolve_order_by(s, &[("title".into(), false)]).unwrap();
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].column_name(), Some("title"));
        assert!(!r[0].is_desc());
        assert_eq!(r[1].column_name(), Some("id"), "PK tiebreak");
    }

    /// Unknown field name surfaces a clear error string instead of
    /// silently dropping the order clause.
    #[test]
    fn resolve_order_by_rejects_unknown_field() {
        let s = schema_two_fields();
        let err = resolve_order_by(s, &[("nope".into(), false)]).unwrap_err();
        assert!(err.contains("`nope`"), "got: {err}");
        assert!(err.contains("posts"), "got: {err}");
    }

    /// Empty `order_by` falls back to PK-ASC so paginated views
    /// return rows in deterministic order (no page overlap between
    /// requests).
    #[test]
    fn resolve_order_by_empty_falls_back_to_pk() {
        let s = schema_two_fields();
        let out = resolve_order_by(s, &[]).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].column_name(), Some("id"));
        assert!(!out[0].is_desc(), "PK fallback is ASC");
    }

    /// No builder order: the model's `default_order` applies, then the PK.
    #[test]
    fn resolve_order_by_empty_uses_model_default_order() {
        let mut s = schema_two_fields().clone();
        s.default_order = &[("title", true)];
        let s: &'static ModelSchema = Box::leak(Box::new(s));
        let out = resolve_order_by(s, &[]).unwrap();
        let cols: Vec<_> = out.iter().map(|o| (o.column_name(), o.is_desc())).collect();
        assert_eq!(cols, [(Some("title"), true), (Some("id"), false)]);
        // An explicit builder order still wins.
        let out = resolve_order_by(s, &[("id".into(), true)]).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].column_name(), Some("id"));
    }

    /// `ListView` builder accepts filter_fields + search_fields.
    #[test]
    fn list_view_filter_and_search_chain() {
        let lv = ListView::for_model(schema_two_fields())
            .allow_anonymous()
            .filter_fields(&["title"])
            .search_fields(&["title"]);
        assert_eq!(lv.filter_fields, vec!["title".to_owned()]);
        assert_eq!(lv.search_fields, vec!["title".to_owned()]);
    }

    /// No filter params, no search → empty `WhereExpr::And(vec![])`.
    #[test]
    fn build_list_where_empty_params_returns_empty_and() {
        let s = schema_two_fields();
        let where_clause =
            build_list_where(s, (&["title".into()], &[]), &[], &HashMap::new()).unwrap();
        match where_clause {
            WhereExpr::And(v) => assert!(v.is_empty()),
            other => panic!("expected empty And, got {other:?}"),
        }
    }

    /// Filter param matching the allowlist produces a single
    /// `Predicate(Eq)` predicate.
    #[test]
    fn build_list_where_filter_field_in_allowlist() {
        let s = schema_two_fields();
        let mut params = HashMap::new();
        params.insert("title".to_owned(), "Hello".to_owned());
        let where_clause = build_list_where(s, (&["title".into()], &[]), &[], &params).unwrap();
        match where_clause {
            WhereExpr::Predicate(f) => {
                assert_eq!(f.column, "title");
                assert_eq!(f.op, Op::Eq);
            }
            other => panic!("expected single Predicate, got {other:?}"),
        }
    }

    /// Filter params NOT in the allowlist are silently dropped, so a
    /// typo in a query string does not 400.
    #[test]
    fn build_list_where_unknown_field_ignored() {
        let s = schema_two_fields();
        let mut params = HashMap::new();
        params.insert("category".to_owned(), "tech".to_owned()); // not in allowlist
        let where_clause = build_list_where(s, (&["title".into()], &[]), &[], &params).unwrap();
        match where_clause {
            WhereExpr::And(v) => assert!(v.is_empty()),
            other => panic!("expected empty And, got {other:?}"),
        }
    }

    /// Reserved keys (`page`, `page_size`, `search`) are skipped
    /// even if a `filter_fields` allowlist names them.
    #[test]
    fn build_list_where_reserved_keys_skipped() {
        let s = schema_two_fields();
        let mut params = HashMap::new();
        params.insert("page".to_owned(), "2".to_owned());
        params.insert("page_size".to_owned(), "50".to_owned());
        let where_clause =
            build_list_where(s, (&["page".into(), "page_size".into()], &[]), &[], &params).unwrap();
        match where_clause {
            WhereExpr::And(v) => assert!(v.is_empty()),
            other => panic!("expected empty And, got {other:?}"),
        }
    }

    /// A schema whose `title` field is JSON, for `filter_json_paths`.
    fn schema_with_json() -> &'static ModelSchema {
        let base = schema_with_bounds();
        let mut fields = base.fields.to_vec();
        fields[1].ty = FieldType::Json;
        Box::leak(Box::new(ModelSchema {
            fields: Box::leak(fields.into_boxed_slice()),
            ..*base
        }))
    }

    /// Only a declared JSON path filters, parsed to its type; a bad value is an error.
    #[test]
    fn build_list_where_json_paths_match_the_full_path() {
        use crate::core::JsonAs;
        let s = schema_with_json();
        let paths = [("title__n".to_owned(), JsonAs::Number)];
        let run = |k: &str, v: &str| {
            let params = HashMap::from([(k.to_owned(), v.to_owned())]);
            build_list_where(s, (&["title".into()], &paths), &[], &params)
        };
        match run("title__n", "5").unwrap() {
            WhereExpr::And(v) => assert!(matches!(v.as_slice(), [WhereExpr::ExprCompare { .. }])),
            WhereExpr::ExprCompare { .. } => {}
            other => panic!("expected a key-path predicate, got {other:?}"),
        }
        assert!(run("title__n", "five").is_err());
        // An undeclared deeper key and a lookup (exact only here) do not filter.
        for k in ["title__m", "title__n__x", "title__n__gt"] {
            match run(k, "5").unwrap() {
                WhereExpr::And(v) => assert!(v.is_empty(), "{k}"),
                other => panic!("{k}: {other:?}"),
            }
        }
    }

    /// `?search=foo` on a single search_field produces a single
    /// `Predicate(ILike)` (no OR wrapper for one branch).
    #[test]
    fn build_list_where_search_single_field() {
        let s = schema_two_fields();
        let mut params = HashMap::new();
        params.insert("search".to_owned(), "Hello".to_owned());
        let where_clause = build_list_where(s, (&[], &[]), &["title".into()], &params).unwrap();
        match where_clause {
            WhereExpr::Predicate(f) => {
                assert_eq!(f.column, "title");
                assert_eq!(f.op, Op::ILikeEscaped);
                if let SqlValue::String(p) = f.value {
                    assert!(p.contains("Hello"), "got: {p}");
                    assert!(p.starts_with('%') && p.ends_with('%'), "got: {p}");
                } else {
                    panic!("expected SqlValue::String");
                }
            }
            other => panic!("expected single Predicate, got {other:?}"),
        }
    }

    /// Search with multiple fields produces an OR-combined branch.
    /// Filter + search together AND-combine at the top level.
    #[test]
    fn build_list_where_filter_plus_search_and_combined() {
        let s = schema_with_bounds(); // has id, title, score
        let mut params = HashMap::new();
        params.insert("title".to_owned(), "Hello".to_owned()); // filter
        params.insert("search".to_owned(), "world".to_owned()); // search
        let where_clause = build_list_where(
            s,
            (&["title".into()], &[]),
            &["title".into(), "score".into()],
            &params,
        )
        .unwrap();
        match where_clause {
            WhereExpr::And(branches) => {
                assert_eq!(branches.len(), 2, "expected filter AND search");
            }
            other => panic!("expected And, got {other:?}"),
        }
    }

    /// `%` and `_` in user input get escaped so they match
    /// literally rather than acting as `LIKE` wildcards.
    #[test]
    fn escape_like_neutralizes_wildcards() {
        use crate::core::escape_like;
        assert_eq!(escape_like("100%"), "100!%");
        assert_eq!(escape_like("foo_bar"), "foo!_bar");
        assert_eq!(escape_like("a!b"), "a!!b");
        assert_eq!(escape_like("plain"), "plain");
    }

    /// Empty `?search=` is treated as "no search" — different from
    /// "search for empty string". Otherwise navigating from a
    /// search-active page back to the unfiltered list (via a link
    /// with `?search=`) would still apply ILIKE '%%' and miss any
    /// rows where the field is NULL.
    #[test]
    fn build_list_where_empty_search_param_skipped() {
        let s = schema_two_fields();
        let mut params = HashMap::new();
        params.insert("search".to_owned(), String::new());
        let where_clause = build_list_where(s, (&[], &[]), &["title".into()], &params).unwrap();
        match where_clause {
            WhereExpr::And(v) => assert!(v.is_empty()),
            other => panic!("expected empty And, got {other:?}"),
        }
    }

    /// `insert_filter_context` stamps `filters` (allowlisted-only)
    /// and `search` into the Tera context so templates can
    /// repopulate filter form inputs.
    #[test]
    fn insert_filter_context_stamps_active_values() {
        let mut ctx = Context::new();
        let mut params = HashMap::new();
        params.insert("status".to_owned(), "published".to_owned());
        params.insert("category".to_owned(), "tech".to_owned()); // not in allowlist
        params.insert("search".to_owned(), "rustango".to_owned());
        params.insert("page".to_owned(), "2".to_owned()); // never a filter
        insert_filter_context(&mut ctx, &["status".into()], &params);

        // Tera's Context doesn't expose direct read; serialize round-trip
        // via the rendered template. `category` was outside the
        // allowlist so it shouldn't appear in the filters map.
        let mut tera = Tera::default();
        tera.add_raw_template(
            "t",
            "{{ filters.status }}|{{ search }}|{{ filters | length }}",
        )
        .unwrap();
        let rendered = tera.render("t", &ctx).unwrap();
        assert_eq!(rendered, "published|rustango|1");
    }

    /// `stamp_csrf` reads the existing CSRF cookie when present
    /// and stamps the same value into the Tera context (so the
    /// rendered hidden input matches what the browser will send
    /// back on POST). Returns `None` for the Set-Cookie since the
    /// cookie was already there.
    #[test]
    fn stamp_csrf_reuses_existing_cookie() {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::COOKIE,
            axum::http::HeaderValue::from_static(
                "session=abc; rustango_csrf=existing-token-existing-token-existing-toke",
            ),
        );
        let csrf = CsrfCookie {
            headers,
            spec: crate::forms::csrf::CsrfCookieSpec::active(&axum::http::Extensions::new()),
        };
        let mut ctx = Context::new();
        let set_cookie = stamp_csrf(&csrf, &mut ctx);
        assert!(
            set_cookie.is_none(),
            "no Set-Cookie when cookie was present"
        );
        let mut tera = Tera::default();
        tera.add_raw_template("t", "{{ csrf_token }}").unwrap();
        let rendered = tera.render("t", &ctx).unwrap();
        assert_eq!(rendered, "existing-token-existing-token-existing-toke");
    }

    /// `stamp_csrf` mints a fresh token when the cookie is absent
    /// and returns the Set-Cookie header for the caller to attach.
    #[test]
    fn stamp_csrf_mints_fresh_when_absent() {
        let csrf = CsrfCookie {
            headers: axum::http::HeaderMap::new(),
            spec: crate::forms::csrf::CsrfCookieSpec::active(&axum::http::Extensions::new()),
        };
        let mut ctx = Context::new();
        let set_cookie = stamp_csrf(&csrf, &mut ctx);
        let cookie = set_cookie.expect("Set-Cookie returned when cookie absent");
        assert!(cookie.starts_with("rustango_csrf="), "got: {cookie}");
        // The token in the context matches what's in the Set-Cookie.
        let token_in_cookie = cookie
            .split_once('=')
            .and_then(|(_, rest)| rest.split(';').next())
            .unwrap();
        let mut tera = Tera::default();
        tera.add_raw_template("t", "{{ csrf_token }}").unwrap();
        let rendered = tera.render("t", &ctx).unwrap();
        assert_eq!(rendered, token_in_cookie);
        // Token shape: 32 random bytes → base64url no-pad → 43 chars.
        assert_eq!(rendered.len(), 43);
    }

    /// `apply_csrf_cookie` appends a Set-Cookie header when given
    /// `Some(value)`, no-op for `None`.
    #[test]
    fn apply_csrf_cookie_appends_when_some() {
        let mut resp = (StatusCode::OK, "ok").into_response();
        apply_csrf_cookie(&mut resp, Some("rustango_csrf=tok; Path=/".into()));
        let cookies: Vec<_> = resp
            .headers()
            .get_all(axum::http::header::SET_COOKIE)
            .iter()
            .collect();
        assert_eq!(cookies.len(), 1);
        assert!(cookies[0].to_str().unwrap().contains("rustango_csrf=tok"));

        // None branch — no header added.
        let mut resp = (StatusCode::OK, "ok").into_response();
        apply_csrf_cookie(&mut resp, None);
        assert!(resp.headers().get(axum::http::header::SET_COOKIE).is_none());
    }

    /// No filters/search → `filters` empty, `search` empty string.
    #[test]
    fn insert_filter_context_empty_params_yields_empty_values() {
        let mut ctx = Context::new();
        insert_filter_context(&mut ctx, &["status".into()], &HashMap::new());
        let mut tera = Tera::default();
        tera.add_raw_template("t", "[{{ search }}][{{ filters | length }}]")
            .unwrap();
        let rendered = tera.render("t", &ctx).unwrap();
        assert_eq!(rendered, "[][0]");
    }

    /// Models without a PK fall through to empty `ORDER BY` —
    /// pagination on PK-less models is unusual, and there's no
    /// canonical column to pick.
    #[test]
    fn pk_tiebreak_empty_when_no_pk() {
        // Build a schema with no primary key.
        let no_pk: &'static ModelSchema = Box::leak(Box::new(ModelSchema {
            name: "Audit",
            table: "audits",
            table_schema: None,
            shape: None,
            fields: Box::leak(Box::new([crate::core::FieldSchema {
                name: "msg",
                column: "msg",
                ty: FieldType::String,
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
            }])),
            display: None,
            app_label: None,
            admin: None,
            soft_delete_column: None,
            permissions: false,
            audit_track: None,
            m2m: &[],
            indexes: &[],
            check_constraints: &[],
            exclusion_constraints: &[],
            default_permissions: &[],
            composite_relations: &[],
            generic_relations: &[],
            scope: crate::core::ModelScope::Tenant,
            default_order: &[],
            is_view: false,
            verbose_name: None,
            verbose_name_plural: None,
            managed: true,
            db_table_comment: None,
            default_related_name: None,
            base_manager_name: None,
            required_db_vendor: None,
            required_db_features: &[],
            order_with_respect_to: None,
            proxy: false,
            get_latest_by: None,
            extra_permissions: &[],
            global_scopes: &[],
            access: None,
            temporary: false,
        }));
        assert!(resolve_order_by(no_pk, &[]).unwrap().is_empty());
    }

    /// `resolved_fields(None)` returns every scalar field.
    #[test]
    fn resolved_fields_default_is_every_scalar() {
        let s = schema_two_fields();
        let fields = resolved_fields(s, None);
        // Schema has 2 fields, both scalar.
        assert_eq!(fields.len(), 2);
    }

    /// Explicit fields list filters down.
    #[test]
    fn resolved_fields_explicit_filters() {
        let s = schema_two_fields();
        let names = ["title".to_owned()];
        let fields = resolved_fields(s, Some(&names));
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].name, "title");
    }

    /// `DeleteView::for_model` produces the default
    /// confirm-delete template name + a `/` success_url default
    /// (caller almost always overrides to the list URL).
    #[test]
    fn delete_view_default_template_and_success_url() {
        let dv = DeleteView::for_model(schema_two_fields()).allow_anonymous();
        assert_eq!(dv.template, "posts_confirm_delete.html");
        assert_eq!(dv.success_url, "/");
    }

    /// `DeleteView` builder chains override the defaults.
    #[test]
    fn delete_view_builder_chains() {
        let dv = DeleteView::for_model(schema_two_fields())
            .allow_anonymous()
            .template("custom_delete.html")
            .success_url("/posts")
            .fields(&["id", "title"]);
        assert_eq!(dv.template, "custom_delete.html");
        assert_eq!(dv.success_url, "/posts");
        assert_eq!(dv.fields.as_deref().map(<[String]>::len), Some(2));
    }

    /// Every field name: an allow-list that lets the whole model through.
    fn every(s: &ModelSchema) -> Vec<String> {
        s.fields.iter().map(|f| f.name.to_owned()).collect()
    }

    /// CreateView default template + success_url.
    #[test]
    fn create_view_defaults() {
        let cv = CreateView::for_model(schema_two_fields(), &["title"]).allow_anonymous();
        assert_eq!(cv.template, "posts_form.html");
        assert_eq!(cv.success_url, "/");
        assert_eq!(cv.fields, ["title"]);
    }

    /// UpdateView shares the same default template name (forms are
    /// interchangeable; templates branch on `is_create`/`is_update`).
    #[test]
    fn update_view_default_template_matches_create() {
        let uv = UpdateView::for_model(schema_two_fields(), &["title"]).allow_anonymous();
        assert_eq!(uv.template, "posts_form.html");
    }

    /// Only listed fields are written; an unsent one is kept on update
    /// and required on create.
    #[test]
    fn parse_form_writes_only_the_allow_list() {
        use crate::core::WriteKind;
        let s = schema_two_fields();
        let listed = ["title".to_owned()];
        let none: HashMap<String, String> = HashMap::new();
        let (cols, _, errors) = parse_form(s, &listed, &none, WriteKind::Update);
        assert!(cols.is_empty() && errors.is_empty(), "{cols:?} {errors:?}");
        let (_, _, errors) = parse_form(s, &listed, &none, WriteKind::Insert);
        assert!(errors.contains_key("title"), "{errors:?}");
        let (cols, _, _) = parse_form(s, &[], &none, WriteKind::Insert);
        assert!(cols.is_empty());
    }

    /// `form_fields` skips the primary key (Auto<i64> id).
    #[test]
    fn form_fields_skips_pk_and_auto() {
        let s = schema_two_fields();
        let values = HashMap::new();
        let ff = form_fields(s, &every(s), &values, crate::core::WriteKind::Insert);
        assert_eq!(ff.len(), 1);
        assert_eq!(ff[0].name, "title");
    }

    #[derive(crate::Model, Debug)]
    #[rustango(table = "tv_tag")]
    #[allow(dead_code)]
    pub struct Tag {
        #[rustango(primary_key, max_length = 32)]
        pub slug: String,
        #[rustango(max_length = 64)]
        pub name: String,
    }

    /// CreateView renders and parses a natural PK; UpdateView does not.
    #[test]
    fn create_view_keeps_a_natural_pk() {
        use crate::core::WriteKind;
        let s = <Tag as crate::core::Model>::SCHEMA;
        let names = |kind| -> Vec<&str> {
            form_fields(s, &every(s), &HashMap::new(), kind)
                .iter()
                .map(|f| f.name)
                .collect()
        };
        assert_eq!(names(WriteKind::Insert), ["slug", "name"]);
        assert_eq!(names(WriteKind::Update), ["name"]);
        let submitted: HashMap<String, String> = [("slug", "go"), ("name", "Go")]
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect();
        let (cols, _, errors) = parse_form(s, &every(s), &submitted, WriteKind::Insert);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(cols, ["slug", "name"]);
    }

    /// `form_fields` populates `value` from the supplied row.
    #[test]
    fn form_fields_populates_value_from_row() {
        let s = schema_two_fields();
        let mut values = HashMap::new();
        values.insert("title".to_owned(), "Hello".to_owned());
        let ff = form_fields(s, &every(s), &values, crate::core::WriteKind::Insert);
        assert_eq!(ff[0].value, "Hello");
    }

    #[derive(crate::Model, Debug)]
    #[rustango(table = "tv_flags")]
    #[allow(dead_code)]
    pub struct Flagged {
        #[rustango(primary_key)]
        pub id: crate::sql::Auto<i64>,
        pub live: bool,
        #[rustango(blank, max_length = 64)]
        pub note: String,
        #[rustango(max_length = 64)]
        pub title: String,
        pub at: Option<chrono::DateTime<chrono::Utc>>,
        pub meta: serde_json::Value,
        #[rustango(default = "3")]
        pub rank: i32,
    }

    fn submitted(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    /// An unticked box is `false` and a `blank` string may be empty, so
    /// neither input is `required`; a box reads `true`/`false`.
    #[test]
    fn checkboxes_and_blank_strings_are_not_required() {
        use crate::core::WriteKind;
        let s = <Flagged as crate::core::Model>::SCHEMA;
        let ff = form_fields(
            s,
            &every(s),
            &submitted(&[("live", "on")]),
            WriteKind::Insert,
        );
        let field = |n: &str| ff.iter().find(|f| f.name == n).unwrap();
        assert!(!field("live").required);
        assert_eq!(field("live").value, "true");
        assert!(!field("note").required);
        assert!(field("title").required);
        let form = submitted(&[("note", ""), ("title", "t"), ("meta", "{}")]);
        let (cols, _, errors) = parse_form(s, &every(s), &form, WriteKind::Insert);
        assert!(errors.is_empty(), "{errors:?}");
        assert!(cols.contains(&"note"), "{cols:?}");
    }

    /// On create a defaulted field is not `required`, and sent empty it
    /// takes the column default; on update it stays required.
    #[test]
    fn a_defaulted_field_is_optional_on_create() {
        use crate::core::WriteKind;
        let s = <Flagged as crate::core::Model>::SCHEMA;
        let required = |kind| {
            form_fields(s, &every(s), &HashMap::new(), kind)
                .into_iter()
                .find(|f| f.name == "rank")
                .unwrap()
                .required
        };
        assert!(!required(WriteKind::Insert));
        assert!(required(WriteKind::Update));
        let form = submitted(&[("title", "t"), ("meta", "{}"), ("rank", "")]);
        let (cols, _, errors) = parse_form(s, &every(s), &form, WriteKind::Insert);
        assert!(errors.is_empty(), "{errors:?}");
        assert!(!cols.contains(&"rank"), "{cols:?}");
        let (_, _, errors) = parse_form(s, &every(s), &form, WriteKind::Update);
        assert!(errors.contains_key("rank"), "{errors:?}");
    }

    /// Stored values fit their inputs: no offset on a datetime, a JSON
    /// string keeps its quotes.
    #[test]
    fn update_values_fit_their_inputs() {
        let s = <Flagged as crate::core::Model>::SCHEMA;
        let row = serde_json::json!({
            "at": "2026-10-28T12:00:00+00:00",
            "meta": "abc",
            "live": 1,
        });
        let values = input_values(s, &row);
        assert_eq!(values["at"], "2026-10-28T12:00:00");
        assert_eq!(values["meta"], "\"abc\"");
        assert_eq!(values["live"], "true");
    }

    /// Pull the backticked names out of the "each entry in `form.fields`
    /// carries …" sentence, whatever language the page is written in.
    fn documented_field_keys(text: &str) -> std::collections::BTreeSet<String> {
        // The template example names `form.fields` too, but inside a
        // fence and without backticks. The sentence wanted is the one
        // where a backticked mention is followed by the field list.
        let start = text
            .match_indices("`form.fields`")
            .find(|(i, _)| {
                let window: String = text[*i..].chars().take(200).collect();
                window.contains("`max_length`")
            })
            .map(|(i, _)| i)
            .expect("no `form.fields` field-list sentence on this page");
        // The list ends at the full stop directly after a closing backtick.
        let end = start + text[start..].find("`.").expect("unterminated sentence") + 1;

        text[start..end]
            .split('`')
            .skip(1)
            .step_by(2)
            .filter(|t| !t.contains('.')) // drops `form.fields` itself
            .map(str::to_owned)
            .collect()
    }

    /// The contract `docs/html-views.md` states is the *serialized* key
    /// set — a template author writes `{{ field.ty }}`, not a Rust field
    /// access. The two tests above read the struct directly, so renaming
    /// a field or adding one leaves them green while the page describes
    /// a shape that no longer ships.
    ///
    /// All four translations carry the same list, so all four are checked.
    #[test]
    fn documented_form_field_keys_match_what_is_stamped() {
        let value = serde_json::to_value(FormField {
            name: "title",
            column: "title",
            ty: "string",
            required: true,
            nullable: false,
            max_length: Some(200),
            value: String::new(),
        })
        .expect("serialize FormField");
        let serde_json::Value::Object(map) = value else {
            panic!("FormField no longer serializes as an object: {value:?}")
        };
        let stamped: std::collections::BTreeSet<String> = map.keys().cloned().collect();

        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        for page in [
            "docs/html-views.md",
            "docs/de/html-views.md",
            "docs/es/html-views.md",
            "docs/fr/html-views.md",
        ] {
            let text = std::fs::read_to_string(root.join(page)).expect("read page");
            assert_eq!(
                documented_field_keys(&text),
                stamped,
                "{page} describes a different set of `form.fields` keys than the \
                 views stamp — a template written from that page would read \
                 undefined values"
            );
        }
    }

    /// `substitute_pk` is the simpler sibling of
    /// `saved_values` — used by Update/DeleteView where
    /// the PK is already in scope from the URL.
    #[test]
    fn substitute_pk_replaces_placeholder() {
        assert_eq!(substitute_pk("/posts/{pk}", "42"), "/posts/42");
        assert_eq!(
            substitute_pk("/posts/{pk}/edit", "abc-123"),
            "/posts/abc-123/edit"
        );
    }

    #[test]
    fn substitute_pk_percent_encodes_the_segment() {
        // A raw CR/LF would panic `Redirect::to`.
        assert_eq!(substitute_pk("/p/{pk}", "a\r\nb/c"), "/p/a%0D%0Ab%2Fc");
        let _ = axum::response::Redirect::to(&substitute_pk("/p/{pk}", "a\nb"));
    }

    #[test]
    fn substitute_pk_noop_when_no_placeholder() {
        assert_eq!(substitute_pk("/posts", "42"), "/posts");
        assert_eq!(substitute_pk("", "42"), "");
    }

    #[test]
    fn substitute_pk_handles_multiple_occurrences() {
        // Edge case: multiple {pk}s in a single template all
        // substitute. Not common but predictable.
        assert_eq!(substitute_pk("/{pk}/related/{pk}", "7"), "/7/related/7");
    }

    /// `parse_success_url_placeholders` recognizes `{name}`
    /// placeholders with valid identifier shapes and ignores the
    /// rest (stray braces, empty `{}`, special chars).
    #[test]
    fn parse_success_url_placeholders_extracts_valid_names() {
        assert_eq!(parse_success_url_placeholders("/posts/{pk}"), vec!["pk"]);
        assert_eq!(
            parse_success_url_placeholders("/posts/{pk}/{slug}"),
            vec!["pk", "slug"]
        );
        // Empty placeholder + stray brace → both ignored.
        assert_eq!(parse_success_url_placeholders("/{}/{ok}"), vec!["ok"]);
        // Special chars in placeholder → not a valid identifier,
        // skipped (the literal `{a-b}` stays in the URL).
        assert_eq!(parse_success_url_placeholders("/{a-b}/{ok}"), vec!["ok"]);
        // No placeholders at all.
        assert!(parse_success_url_placeholders("/posts").is_empty());
        assert!(parse_success_url_placeholders("").is_empty());
    }

    /// `success_url_fields` resolves `{pk}` to the PK field and other
    /// names to theirs; no placeholder is an empty list.
    #[test]
    fn success_url_fields_resolves_pk_and_names() {
        let s = schema_two_fields();
        let cols = |t| {
            success_url_fields(t, s)
                .unwrap()
                .iter()
                .map(|(_, f)| f.column)
                .collect::<Vec<_>>()
        };
        assert_eq!(cols("/posts/{pk}"), vec!["id"]);
        assert_eq!(cols("/posts/{pk}/{title}"), vec!["id", "title"]);
        assert!(cols("/posts").is_empty());
    }

    /// Unknown placeholder name surfaces a clear error before the
    /// INSERT runs.
    #[test]
    fn success_url_fields_rejects_unknown_placeholder() {
        let s = schema_two_fields();
        let err = success_url_fields("/posts/{nope}", s).unwrap_err();
        assert!(err.contains("`{nope}`"), "got: {err}");
        assert!(err.contains("posts"), "got: {err}");
    }

    crate::register_url!("__test_tv_post", "/p/{id}");
    crate::register_url!("__test_tv_post_title", "/p/{pk}/{title}");

    /// A path stays a path; anything else must be a registered name.
    #[test]
    fn success_target_reads_a_path_or_a_name() {
        let s = schema_two_fields();
        let path = SuccessTarget::new("/posts/{pk}", s, "CreateView", false);
        assert!(matches!(path, SuccessTarget::Path(ref p) if p == "/posts/{pk}"));
        let route = SuccessTarget::new("__test_tv_post_title", s, "CreateView", false);
        let fields = route.fields(s).unwrap();
        let cols: Vec<_> = fields.iter().map(|(k, f)| (*k, f.column)).collect();
        assert_eq!(cols, vec![("pk", "id"), ("title", "title")]);
        let values = [("pk", "7".to_owned()), ("title", "a b/c".to_owned())];
        assert_eq!(route.fill(&values).unwrap(), "/p/7/a%20b%2Fc");
    }

    #[test]
    #[should_panic(expected = "no URL registered for name `__test_tv_nope`")]
    fn success_target_refuses_an_unknown_name() {
        SuccessTarget::new("__test_tv_nope", schema_two_fields(), "CreateView", false);
    }

    #[test]
    #[should_panic(expected = "is no same-site path: no URL registered")]
    fn success_target_refuses_an_off_site_url() {
        assert!(crate::http::shortcuts::same_site_url("//evil.example/x").is_none());
        SuccessTarget::new("//evil.example/x", schema_two_fields(), "CreateView", false);
    }

    /// A control character after `./` would panic `Redirect::to` on every POST.
    #[test]
    #[should_panic(expected = "is no same-site path")]
    fn success_target_refuses_a_control_character() {
        assert!(crate::http::shortcuts::same_site_url("./\tx").is_none());
        SuccessTarget::new("./\tx", schema_two_fields(), "UpdateView", true);
    }

    crate::register_url!("__test_tv_rest", "/{*title}");

    /// A catch-all value that starts with `/` would leave the site.
    #[test]
    fn a_filled_url_that_leaves_the_site_is_an_error() {
        let s = schema_two_fields();
        let t = SuccessTarget::new("__test_tv_rest", s, "CreateView", false);
        let err = t
            .fill(&[("title", "/evil.example/x".to_owned())])
            .unwrap_err();
        assert!(err.contains("not a same-site URL"), "{err}");
        assert_eq!(t.fill(&[("title", "a/b".to_owned())]).unwrap(), "/a/b");
    }

    /// An all-dot value is sent encoded.
    #[test]
    fn a_dot_value_is_encoded() {
        let s = schema_two_fields();
        let path = SuccessTarget::new("/p/{title}", s, "CreateView", false);
        assert_eq!(
            path.fill(&[("title", "..".to_owned())]).unwrap(),
            "/p/%2E%2E"
        );
        let route = SuccessTarget::new("__test_tv_post_title", s, "CreateView", false);
        let values = [("pk", "1".to_owned()), ("title", ".".to_owned())];
        assert_eq!(route.fill(&values).unwrap(), "/p/1/%2E");
        let resp = SuccessTarget::new("/p/{pk}", s, "UpdateView", true).after_write("..");
        assert_eq!(resp.headers()["location"], "/p/%2E%2E");
    }

    /// `{id}` in an update path is the key, as on a name.
    #[test]
    fn update_path_fills_id_with_the_pk() {
        let t = SuccessTarget::new("/p/{id}/edit", schema_two_fields(), "UpdateView", true);
        assert_eq!(t.after_write("7").headers()["location"], "/p/7/edit");
    }

    /// A name's params need exactly one key column.
    #[test]
    #[should_panic(expected = "needs one primary key column")]
    fn success_target_refuses_a_composite_key() {
        let s = schema_two_fields();
        let mut fields = s.fields.to_vec();
        fields[1].primary_key = true;
        let fields: &'static [FieldSchema] = Box::leak(fields.into_boxed_slice());
        let two: &'static ModelSchema = Box::leak(Box::new(ModelSchema { fields, ..*s }));
        SuccessTarget::new("__test_tv_post", two, "UpdateView", true);
    }

    /// The stored path is the checked one, trimmed.
    #[test]
    fn success_target_stores_the_checked_path() {
        let t = SuccessTarget::new(" /posts ", schema_two_fields(), "CreateView", false);
        assert!(matches!(t, SuccessTarget::Path(ref p) if p == "/posts"));
    }

    /// After an update only the URL's PK is known.
    #[test]
    #[should_panic(expected = "`{title}` must be `{pk}` or `{id}`")]
    fn update_success_target_takes_only_the_pk() {
        SuccessTarget::new(
            "__test_tv_post_title",
            schema_two_fields(),
            "UpdateView",
            true,
        );
    }

    #[test]
    fn update_success_target_fills_the_pk_by_name() {
        let t = SuccessTarget::new("__test_tv_post", schema_two_fields(), "UpdateView", true);
        let resp = t.after_write("4 2");
        assert_eq!(resp.headers()["location"], "/p/4%202");
    }

    /// An unfilled `success_url` falls back to its fixed part, never a 500.
    #[test]
    fn success_url_fallback_keeps_the_fixed_path() {
        assert_eq!(success_url_fallback("/posts/{slug}"), "/posts/");
        assert_eq!(success_url_fallback("/posts/{id}/edit"), "/posts/");
        assert_eq!(success_url_fallback("/{pk}"), "/");
        assert_eq!(success_url_fallback("{pk}"), "/");
    }

    /// `coerce_pk` for an integer PK parses to `SqlValue::I64`.
    #[test]
    fn coerce_pk_integer_field() {
        let s = schema_two_fields();
        let pk = s.primary_key().unwrap();
        match coerce_pk(pk, "42").unwrap() {
            SqlValue::I64(n) => assert_eq!(n, 42),
            other => panic!("expected I64, got {other:?}"),
        }
    }

    /// A PK that does not parse is `None` (a 404), not a text bind
    /// PostgreSQL rejects with a 500.
    #[test]
    fn coerce_pk_integer_field_rejects_garbage() {
        let s = schema_two_fields();
        let pk = s.primary_key().unwrap();
        assert!(coerce_pk(pk, "not-a-number").is_none());
    }

    /// `coerce_pk` for a UUID PK parses to `SqlValue::Uuid`.
    #[test]
    fn coerce_pk_uuid_field() {
        // Build a one-off schema with a UUID PK to exercise the
        // branch — schema_two_fields uses I64 for `id`.
        let uuid_schema: &'static ModelSchema = Box::leak(Box::new(ModelSchema {
            name: "Doc",
            table: "docs",
            table_schema: None,
            shape: None,
            fields: Box::leak(Box::new([crate::core::FieldSchema {
                name: "id",
                column: "id",
                ty: FieldType::Uuid,
                nullable: false,
                primary_key: true,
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
            }])),
            display: None,
            app_label: None,
            admin: None,
            soft_delete_column: None,
            permissions: false,
            audit_track: None,
            m2m: &[],
            indexes: &[],
            check_constraints: &[],
            exclusion_constraints: &[],
            default_permissions: &[],
            composite_relations: &[],
            generic_relations: &[],
            scope: crate::core::ModelScope::Tenant,
            default_order: &[],
            is_view: false,
            verbose_name: None,
            verbose_name_plural: None,
            managed: true,
            db_table_comment: None,
            default_related_name: None,
            base_manager_name: None,
            required_db_vendor: None,
            required_db_features: &[],
            order_with_respect_to: None,
            proxy: false,
            get_latest_by: None,
            extra_permissions: &[],
            global_scopes: &[],
            access: None,
            temporary: false,
        }));
        let pk = uuid_schema.primary_key().unwrap();
        let raw = "550e8400-e29b-41d4-a716-446655440000";
        match coerce_pk(pk, raw).unwrap() {
            SqlValue::Uuid(_) => {} // success — variant matches
            other => panic!("expected Uuid, got {other:?}"),
        }
        // A garbage UUID is a 404, not a text bind.
        assert!(coerce_pk(pk, "not-a-uuid").is_none());
    }

    /// A model whose PK is a client-set `String`.
    fn slug_schema() -> &'static ModelSchema {
        Box::leak(Box::new(ModelSchema {
            name: "Slug",
            table: "slugs",
            table_schema: None,
            shape: None,
            fields: Box::leak(Box::new([crate::core::FieldSchema {
                name: "slug",
                column: "slug",
                ty: FieldType::String,
                nullable: false,
                primary_key: true,
                relation: None,
                max_length: Some(64),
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
            }])),
            display: None,
            app_label: None,
            admin: None,
            soft_delete_column: None,
            permissions: false,
            audit_track: None,
            m2m: &[],
            indexes: &[],
            check_constraints: &[],
            exclusion_constraints: &[],
            default_permissions: &[],
            composite_relations: &[],
            generic_relations: &[],
            scope: crate::core::ModelScope::Tenant,
            default_order: &[],
            is_view: false,
            verbose_name: None,
            verbose_name_plural: None,
            managed: true,
            db_table_comment: None,
            default_related_name: None,
            base_manager_name: None,
            required_db_vendor: None,
            required_db_features: &[],
            order_with_respect_to: None,
            proxy: false,
            get_latest_by: None,
            extra_permissions: &[],
            global_scopes: &[],
            access: None,
            temporary: false,
        }))
    }

    /// A list filter reads the same yes/no words as a form and the API.
    #[test]
    fn a_bool_filter_knows_yes_and_no() {
        use crate::core::{FieldSchema, FieldType, SqlValue};
        let field = FieldSchema::new("live", "live", FieldType::Bool);
        for (raw, want) in [
            ("yes", Some(true)),
            ("On", Some(true)),
            ("no", Some(false)),
            ("0", Some(false)),
            ("", None),
            ("maybe", None),
        ] {
            let got = filter_value(&field, raw);
            assert_eq!(got, want.map(SqlValue::Bool), "{raw:?}");
        }
    }

    /// A lookup field `parse_pk_string` refuses (a date) goes through `parse_form_value`.
    #[test]
    fn coerce_pk_falls_back_to_the_form_parser() {
        let day = crate::core::FieldSchema {
            name: "day",
            column: "day",
            ty: FieldType::Date,
            primary_key: false,
            ..*schema_two_fields().primary_key().unwrap()
        };
        let want = chrono::NaiveDate::from_ymd_opt(2026, 10, 1).unwrap();
        assert_eq!(coerce_pk(&day, "2026-10-01"), Some(SqlValue::Date(want)));
        assert!(coerce_pk(&day, "not-a-date").is_none());
    }

    /// `coerce_pk` for a String PK passes through verbatim.
    #[test]
    fn coerce_pk_string_field() {
        let str_schema = slug_schema();
        let pk = str_schema.primary_key().unwrap();
        match coerce_pk(pk, "hello-world").unwrap() {
            SqlValue::String(s) => assert_eq!(s, "hello-world"),
            other => panic!("expected String, got {other:?}"),
        }
        assert!(coerce_pk(pk, "a\0b").is_none(), "a NUL key reached a query");
    }

    /// `parse_form` collects required-missing errors for non-nullable
    /// fields without raw values.
    #[test]
    fn parse_form_flags_required_missing() {
        let s = schema_two_fields();
        let submitted = HashMap::new();
        let (cols, vals, errors) =
            parse_form(s, &every(s), &submitted, crate::core::WriteKind::Insert);
        assert!(cols.is_empty());
        assert!(vals.is_empty());
        assert_eq!(errors.len(), 1);
        assert!(errors.contains_key("title"));
    }

    /// `parse_form` accepts a valid submission and produces the
    /// columns/values pair the InsertQuery / UpdateQuery want.
    #[test]
    fn parse_form_accepts_valid_submission() {
        let s = schema_two_fields();
        let mut submitted = HashMap::new();
        submitted.insert("title".to_owned(), "Hello".to_owned());
        let (cols, vals, errors) =
            parse_form(s, &every(s), &submitted, crate::core::WriteKind::Insert);
        assert!(errors.is_empty());
        assert_eq!(cols, vec!["title"]);
        assert_eq!(vals.len(), 1);
        assert!(matches!(&vals[0], SqlValue::String(ref s) if s == "Hello"));
    }

    /// `field_type_label` covers every FieldType variant — keeps
    /// the match exhaustive when new types land.
    #[test]
    fn field_type_label_covers_known_variants() {
        use crate::core::FieldType as T;
        assert_eq!(field_type_label(T::String), "string");
        assert_eq!(field_type_label(T::I16), "i16");
        assert_eq!(field_type_label(T::I32), "i32");
        assert_eq!(field_type_label(T::I64), "i64");
        assert_eq!(field_type_label(T::F32), "f32");
        assert_eq!(field_type_label(T::F64), "f64");
        assert_eq!(field_type_label(T::Bool), "bool");
        assert_eq!(field_type_label(T::DateTime), "datetime");
        assert_eq!(field_type_label(T::Date), "date");
        assert_eq!(field_type_label(T::Uuid), "uuid");
        assert_eq!(field_type_label(T::Json), "json");
    }

    /// `parse_form` enforces `max_length` declared on the schema —
    /// the user gets a form-side error rather than a 500-on-insert
    /// when the SQL layer rejects the over-long value.
    #[test]
    fn parse_form_enforces_max_length() {
        let s = schema_with_bounds();
        let mut submitted = HashMap::new();
        submitted.insert("title".to_owned(), "way too long".to_owned()); // 12 > 5
        submitted.insert("score".to_owned(), "50".to_owned());
        let (cols, vals, errors) =
            parse_form(s, &every(s), &submitted, crate::core::WriteKind::Insert);
        assert!(cols.is_empty() || !cols.contains(&"title"));
        assert!(
            vals.is_empty() || vals.len() == 1,
            "title rejected, score still in"
        );
        let title_err = errors.get("title").expect("title error present");
        assert!(
            title_err.contains("5") && title_err.contains("12"),
            "expected length detail, got: {title_err}"
        );
        // The other field validates fine.
        assert!(!errors.contains_key("score"));
    }

    /// `parse_form` enforces `min`/`max` declared on integer fields.
    #[test]
    fn parse_form_enforces_int_range() {
        let s = schema_with_bounds();
        let mut submitted = HashMap::new();
        submitted.insert("title".to_owned(), "ok".to_owned());
        submitted.insert("score".to_owned(), "150".to_owned()); // > 100
        let (_, _, errors) = parse_form(s, &every(s), &submitted, crate::core::WriteKind::Insert);
        let score_err = errors.get("score").expect("score error present");
        assert!(
            score_err.contains("100") && score_err.contains("150"),
            "expected range detail, got: {score_err}"
        );
    }

    /// `bounds_error_message` produces user-friendly text without
    /// the framework's `model.field` framing — the field name is
    /// already the error key, so the message just needs the rule.
    #[test]
    fn bounds_error_message_strips_framing() {
        use crate::core::QueryError;
        let max = QueryError::MaxLengthExceeded {
            model: "Post",
            field: "title".into(),
            max: 5,
            actual: 12,
        };
        let msg = bounds_error_message(&max);
        assert!(msg.contains("5") && msg.contains("12"), "got: {msg}");
        assert!(!msg.contains("Post"), "should drop model framing: {msg}");
        assert!(!msg.contains("title"), "should drop field framing: {msg}");

        let range = QueryError::OutOfRange {
            model: "Post",
            field: "score".into(),
            value: 150,
            min: Some(0),
            max: Some(100),
        };
        let msg = bounds_error_message(&range);
        assert!(
            msg.contains("0") && msg.contains("100") && msg.contains("150"),
            "got: {msg}"
        );
    }

    /// One-sided bounds (only `min` set, or only `max`) get a
    /// readable "must be ≥ N" / "must be ≤ N" message.
    #[test]
    fn bounds_error_message_one_sided_range() {
        use crate::core::QueryError;
        let only_min = QueryError::OutOfRange {
            model: "X",
            field: "n".into(),
            value: -5,
            min: Some(0),
            max: None,
        };
        assert!(bounds_error_message(&only_min).contains("≥ 0"));

        let only_max = QueryError::OutOfRange {
            model: "X",
            field: "n".into(),
            value: 200,
            min: None,
            max: Some(100),
        };
        assert!(bounds_error_message(&only_max).contains("≤ 100"));
    }

    /// `urlencode` encodes everything outside the unreserved set —
    /// spaces become `%20`, `&` becomes `%26`, etc. Round-trips.
    #[test]
    fn urlencode_encodes_reserved_chars() {
        assert_eq!(urlencode("hello world"), "hello%20world");
        assert_eq!(urlencode("a&b=c"), "a%26b%3Dc");
        assert_eq!(urlencode("plain"), "plain");
        assert_eq!(urlencode("foo-bar.baz_~"), "foo-bar.baz_~");
    }

    /// `build_pagination_query` preserves every original param
    /// except `page`, sorts keys for deterministic output, and
    /// URL-encodes values.
    #[test]
    fn build_pagination_query_preserves_other_params() {
        let mut params = HashMap::new();
        params.insert("author_id".to_owned(), "42".to_owned());
        params.insert("search".to_owned(), "hello world".to_owned());
        params.insert("page".to_owned(), "1".to_owned()); // dropped + replaced
        let q = build_pagination_query(&params, 3);
        // Sorted keys: author_id, search, then page appended.
        assert_eq!(q, "?author_id=42&search=hello%20world&page=3");
    }

    /// Empty params still yields a `?page=N` query string.
    #[test]
    fn build_pagination_query_no_other_params() {
        let params = HashMap::new();
        assert_eq!(build_pagination_query(&params, 5), "?page=5");
    }

    /// `insert_pagination_urls` stamps `Some(url)` for each
    /// direction that's reachable, `None` otherwise.
    #[test]
    fn insert_pagination_urls_stamps_correct_directions() {
        let mut ctx = Context::new();
        let mut params = HashMap::new();
        params.insert("status".to_owned(), "draft".to_owned());

        // Middle of paginated range: both directions present.
        insert_pagination_urls(
            &mut ctx, 3, /*has_next=*/ true, /*has_prev=*/ true, &params,
        );
        let mut tera = Tera::default();
        tera.add_raw_template("t", "{{ next_page_url }}|{{ prev_page_url }}")
            .unwrap();
        let rendered = tera.render("t", &ctx).unwrap();
        assert_eq!(rendered, "?status=draft&page=4|?status=draft&page=2");
    }

    /// First page: prev is None, rendered as empty by Tera's
    /// default-of-Option<String> semantics.
    #[test]
    fn insert_pagination_urls_first_page_no_prev() {
        let mut ctx = Context::new();
        let params = HashMap::new();
        insert_pagination_urls(
            &mut ctx, 1, /*has_next=*/ true, /*has_prev=*/ false, &params,
        );
        let mut tera = Tera::default();
        tera.add_raw_template(
            "t",
            "{% if prev_page_url %}HAS_PREV{% else %}NO_PREV{% endif %}",
        )
        .unwrap();
        assert_eq!(tera.render("t", &ctx).unwrap(), "NO_PREV");
    }

    /// `resolve_page_size` falls back to the default when the param
    /// is absent or unparseable.
    #[test]
    fn resolve_page_size_unset_returns_default() {
        let params = HashMap::new();
        assert_eq!(resolve_page_size(20, 100, &params), 20);

        let mut params = HashMap::new();
        params.insert("page_size".into(), "garbage".into());
        assert_eq!(resolve_page_size(20, 100, &params), 20);
    }

    /// `resolve_page_size` clamps to `[1, max]`.
    #[test]
    fn resolve_page_size_clamps_to_range() {
        let mut params = HashMap::new();
        // Below the floor.
        params.insert("page_size".into(), "0".into());
        assert_eq!(resolve_page_size(20, 100, &params), 1);
        params.insert("page_size".into(), "-5".into());
        assert_eq!(resolve_page_size(20, 100, &params), 1);

        // Above the cap — protects against ?page_size=999999 DoS.
        params.insert("page_size".into(), "999999".into());
        assert_eq!(resolve_page_size(20, 100, &params), 100);

        // Within range.
        params.insert("page_size".into(), "50".into());
        assert_eq!(resolve_page_size(20, 100, &params), 50);
    }

    /// `?ordering=col` honored when the field is in the allowlist.
    #[test]
    fn resolve_active_order_url_override_asc() {
        let s = schema_two_fields();
        let mut params = HashMap::new();
        params.insert("ordering".into(), "title".into());
        let (clauses, active) = resolve_active_order(s, &[], &["title".into()], &params).unwrap();
        assert_eq!(clauses.len(), 2);
        assert_eq!(clauses[0].column_name(), Some("title"));
        assert!(!clauses[0].is_desc());
        assert_eq!(clauses[1].column_name(), Some("id"), "PK tiebreak");
        assert_eq!(active, "title");
    }

    /// `?ordering=-col` flips to DESC.
    #[test]
    fn resolve_active_order_url_override_desc_prefix() {
        let s = schema_two_fields();
        let mut params = HashMap::new();
        params.insert("ordering".into(), "-title".into());
        let (clauses, active) = resolve_active_order(s, &[], &["title".into()], &params).unwrap();
        assert_eq!(clauses[0].column_name(), Some("title"));
        assert!(clauses[0].is_desc());
        assert_eq!(active, "-title");
    }

    /// Override outside the allowlist falls back to the builder
    /// default — matches the "typos shouldn't 400" policy used for
    /// `filter_fields`.
    #[test]
    fn resolve_active_order_url_override_outside_allowlist_falls_back() {
        let s = schema_two_fields();
        let mut params = HashMap::new();
        params.insert("ordering".into(), "id".into()); // not in allowlist
        let (_, active) = resolve_active_order(s, &[], &["title".into()], &params).unwrap();
        // Builder default has no order_by, so the order is PK-ASC; `active` is empty (templates render no
        // "active sort" indicator since the user-requested sort
        // wasn't applied).
        assert_eq!(active, "");
    }

    /// No `?ordering=` URL param → builder default (with PK-ASC
    /// fallback when no `.order_by(...)` was set), `active` empty.
    #[test]
    fn resolve_active_order_no_url_uses_builder_default() {
        let s = schema_two_fields();
        let params = HashMap::new();
        let (clauses, active) = resolve_active_order(s, &[], &["title".into()], &params).unwrap();
        // PK-ASC fallback.
        assert_eq!(clauses.len(), 1);
        assert_eq!(clauses[0].column_name(), Some("id"));
        assert!(!clauses[0].is_desc());
        assert_eq!(active, "");
    }

    /// Empty `?ordering=` (`?ordering=`) is treated as no override.
    #[test]
    fn resolve_active_order_empty_value_treated_as_no_override() {
        let s = schema_two_fields();
        let mut params = HashMap::new();
        params.insert("ordering".into(), String::new());
        let (_, active) = resolve_active_order(s, &[], &["title".into()], &params).unwrap();
        assert_eq!(active, "");
    }

    // ---- Validator hook ----

    /// `merge_validator_errors` — validator returns no errors → map
    /// is unchanged.
    #[test]
    fn merge_validator_no_errors_leaves_map_untouched() {
        let v: Validator = Arc::new(|_data| Ok(()));
        let mut errors: HashMap<String, String> = HashMap::new();
        merge_validator_errors(Some(&v), &HashMap::new(), &mut errors);
        assert!(errors.is_empty());
    }

    /// Field errors from the validator land under the right keys
    /// with multi-error joining via "; ".
    #[test]
    fn merge_validator_field_errors_land_under_field_key() {
        let v: Validator = Arc::new(|_data| {
            let mut e = crate::forms::FormErrors::default();
            e.add("title", "must be at least 5 characters");
            e.add("title", "must not contain whitespace");
            e.add("body", "required");
            Err(e)
        });
        let mut errors: HashMap<String, String> = HashMap::new();
        merge_validator_errors(Some(&v), &HashMap::new(), &mut errors);
        let title = errors.get("title").expect("title error");
        assert!(title.contains("at least 5"), "got: {title}");
        assert!(title.contains("whitespace"), "got: {title}");
        assert_eq!(errors.get("body"), Some(&"required".to_owned()));
    }

    /// Non-field errors land under the special `__all__` key —
    /// the agreed key for cross-field errors.
    #[test]
    fn merge_validator_non_field_errors_land_under_all_key() {
        let v: Validator = Arc::new(|_data| {
            let mut e = crate::forms::FormErrors::default();
            e.add_non_field("password and confirm_password must match");
            Err(e)
        });
        let mut errors: HashMap<String, String> = HashMap::new();
        merge_validator_errors(Some(&v), &HashMap::new(), &mut errors);
        let all = errors.get("__all__").expect("non-field error");
        assert!(all.contains("must match"), "got: {all}");
    }

    /// Pre-existing schema-level errors are preserved + appended to,
    /// not clobbered by the validator's output.
    #[test]
    fn merge_validator_appends_to_existing_field_error() {
        let v: Validator = Arc::new(|_data| {
            let mut e = crate::forms::FormErrors::default();
            e.add("title", "regex mismatch");
            Err(e)
        });
        let mut errors: HashMap<String, String> = HashMap::new();
        errors.insert("title".into(), "max_length 5 exceeded".into());
        merge_validator_errors(Some(&v), &HashMap::new(), &mut errors);
        let title = errors.get("title").unwrap();
        assert!(title.contains("max_length"), "preserved: {title}");
        assert!(title.contains("regex mismatch"), "appended: {title}");
    }

    /// CreateView/UpdateView builders accept a closure-based
    /// validator + a typed Form via `.form::<T>()`. Smoke test that
    /// both shapes compile + the field gets stamped on state.
    #[test]
    fn validator_and_form_builders_set_validator_field() {
        // Closure form
        let cv = CreateView::for_model(schema_two_fields(), &["title"])
            .allow_anonymous()
            .validator(|_data| Ok(()));
        assert!(
            cv.validator.is_some(),
            ".validator(closure) must set the field"
        );

        let uv = UpdateView::for_model(schema_two_fields(), &["title"])
            .allow_anonymous()
            .validator(|_data| Ok(()));
        assert!(uv.validator.is_some());

        // Typed Form trait
        struct Tiny;
        impl crate::forms::Form for Tiny {
            fn parse(_: &HashMap<String, String>) -> Result<Self, crate::forms::FormErrors> {
                Ok(Tiny)
            }
        }
        let cv2 = CreateView::for_model(schema_two_fields(), &["title"])
            .allow_anonymous()
            .form::<Tiny>();
        assert!(
            cv2.validator.is_some(),
            ".form::<T>() must set the validator"
        );
    }

    // ---- Bulk actions on ListView ----

    /// `bulk_actions(true)` flips the flag, the default is off so
    /// existing projects pay no overhead.
    #[test]
    fn bulk_actions_default_off_flag_flips_with_builder() {
        let s = schema_two_fields();
        let lv = ListView::for_model(s).allow_anonymous();
        assert!(!lv.bulk_actions_enabled, "default off");
        let lv2 = lv.bulk_actions(true);
        assert!(lv2.bulk_actions_enabled, "true after .bulk_actions(true)");
    }

    /// `.action(name, label, handler)` accumulates user actions in
    /// registration order; same name twice replaces (last write wins).
    #[test]
    fn action_builder_dedupes_by_name() {
        let s = schema_two_fields();
        let h: BulkActionFn = Arc::new(|_pool, _pks| Box::pin(async { Ok(()) }));
        let lv = ListView::for_model(s)
            .allow_anonymous()
            .action("publish", "Publish", h.clone())
            .action("archive", "Archive", h.clone())
            .action("publish", "Publish (renamed)", h);
        assert_eq!(lv.actions.len(), 2);
        let publish = lv.actions.iter().find(|a| a.name == "publish").unwrap();
        assert_eq!(
            publish.label, "Publish (renamed)",
            "second .action with same name should replace"
        );
    }

    /// `parse_bulk_action_form` requires both `action` and at least
    /// one `_selected_action` value. Empty selection is an error so
    /// templates show the user a "select rows first" message rather
    /// than silently running the action against zero rows.
    #[test]
    fn parse_bulk_action_form_requires_action_and_selection() {
        // Missing action.
        let mut f: HashMap<String, Vec<String>> = HashMap::new();
        f.insert("_selected_action".into(), vec!["1".into()]);
        assert!(parse_bulk_action_form(&f).is_err());

        // Missing selection.
        let mut f: HashMap<String, Vec<String>> = HashMap::new();
        f.insert("action".into(), vec!["delete_selected".into()]);
        assert!(parse_bulk_action_form(&f).is_err());

        // Both present + non-empty PKs.
        let mut f: HashMap<String, Vec<String>> = HashMap::new();
        f.insert("action".into(), vec!["delete_selected".into()]);
        f.insert(
            "_selected_action".into(),
            vec!["1".into(), "2".into(), "3".into()],
        );
        let (action, pks) = parse_bulk_action_form(&f).unwrap();
        assert_eq!(action, "delete_selected");
        assert_eq!(pks, vec!["1", "2", "3"]);

        // A selection past the IN-list cap is refused before any SQL.
        let max = crate::query::list_params::MAX_IN_VALUES;
        f.insert(
            "_selected_action".into(),
            (0..=max).map(|n| n.to_string()).collect(),
        );
        assert!(parse_bulk_action_form(&f).is_err());
        f.insert(
            "_selected_action".into(),
            (0..max).map(|n| n.to_string()).collect(),
        );
        assert!(parse_bulk_action_form(&f).is_ok());
    }

    /// A failed bulk delete answers without the driver's text.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn bulk_delete_failure_hides_the_driver_error() {
        let pool = crate::sql::Pool::connect("sqlite::memory:").await.unwrap();
        // No `posts` table, so the DELETE fails in the driver.
        let app = ListView::for_model(schema_two_fields())
            .allow_anonymous()
            .bulk_actions(true)
            .router("/l", Arc::new(Tera::default()), pool);
        let res = app
            .oneshot(csrf_form_post(
                "/l",
                "action=delete_selected&_selected_action=1",
            ))
            .await
            .unwrap();
        assert!(res.status().is_server_error(), "{}", res.status());
        let body = axum::body::to_bytes(res.into_body(), 4096).await.unwrap();
        let body = String::from_utf8_lossy(&body);
        assert!(!body.contains("posts"), "{body}");
    }

    /// A custom action's visibility pre-check failure hides the driver error too.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn custom_action_scope_failure_hides_the_driver_error() {
        let pool = crate::sql::Pool::connect("sqlite::memory:").await.unwrap();
        let mut schema = schema_two_fields().clone();
        // A soft-delete column makes the action scope its selection first.
        schema.soft_delete_column = Some("title");
        let h: BulkActionFn = Arc::new(|_p, _v| Box::pin(async { Ok(()) }));
        let app = ListView::for_model(Box::leak(Box::new(schema)))
            .allow_anonymous()
            .bulk_actions(true)
            .action("publish", "Publish", h)
            .router("/l", Arc::new(Tera::default()), pool);
        let res = app
            .oneshot(csrf_form_post("/l", "action=publish&_selected_action=1"))
            .await
            .unwrap();
        assert!(res.status().is_server_error(), "{}", res.status());
        let body = axum::body::to_bytes(res.into_body(), 4096).await.unwrap();
        let body = String::from_utf8_lossy(&body);
        assert!(!body.contains("posts"), "{body}");
    }

    /// `bulk_actions` Tera context entry leads with `delete_selected`,
    /// then user-registered actions in order.
    #[test]
    fn bulk_actions_context_includes_built_in_then_user_actions() {
        let s = schema_two_fields();
        let h: BulkActionFn = Arc::new(|_p, _v| Box::pin(async { Ok(()) }));
        let lv = ListView::for_model(s)
            .allow_anonymous()
            .bulk_actions(true)
            .action("publish", "Publish", h);
        let mut ctx = Context::new();
        insert_bulk_actions_context(&mut ctx, &lv);
        let v = serde_json::to_value(ctx.get("bulk_actions")).unwrap();
        let arr = v.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["name"], serde_json::json!("delete_selected"));
        assert_eq!(arr[0]["label"], serde_json::json!("Delete selected"));
        assert_eq!(arr[1]["name"], serde_json::json!("publish"));
    }

    /// `with_delete_confirmation(true)` flips both fields; the
    /// `..._template(name)` variant implies the flag is on.
    #[test]
    fn with_delete_confirmation_flag_and_template_override() {
        let s = schema_two_fields();
        let lv = ListView::for_model(s).allow_anonymous();
        assert!(!lv.confirm_delete, "default off");
        assert!(lv.confirm_delete_template.is_none());

        let lv2 = ListView::for_model(s)
            .allow_anonymous()
            .with_delete_confirmation(true);
        assert!(lv2.confirm_delete);
        assert!(
            lv2.confirm_delete_template.is_none(),
            "no override → resolves at request time"
        );

        let lv3 = ListView::for_model(s)
            .allow_anonymous()
            .with_delete_confirmation_template("custom.html");
        assert!(
            lv3.confirm_delete,
            "with_delete_confirmation_template implies the flag"
        );
        assert_eq!(lv3.confirm_delete_template.as_deref(), Some("custom.html"));
    }

    /// `confirm_delete_template_name` resolves the explicit override
    /// when set, otherwise falls back to `<table>_confirm_bulk_delete.html`.
    #[test]
    fn confirm_delete_template_name_resolves_default_or_override() {
        let s = schema_two_fields();
        let lv = ListView::for_model(s).allow_anonymous();
        // Default — schema_two_fields() puts the table at "posts".
        assert_eq!(
            confirm_delete_template_name(&lv),
            "posts_confirm_bulk_delete.html"
        );
        let lv2 = ListView::for_model(s)
            .allow_anonymous()
            .with_delete_confirmation_template("blog/confirm.html");
        assert_eq!(confirm_delete_template_name(&lv2), "blog/confirm.html");
    }

    // ---- FK display sibling resolution ----

    /// `with_fk_display(true)` flips the flag, default off.
    #[test]
    fn with_fk_display_flag_default_off_then_on() {
        let s = schema_two_fields();
        let lv = ListView::for_model(s).allow_anonymous();
        assert!(!lv.fk_display, "default off");
        let lv2 = ListView::for_model(s)
            .allow_anonymous()
            .with_fk_display(true);
        assert!(lv2.fk_display);
    }

    /// `json_value_as_lookup_key` stringifies JSON numbers + strings
    /// so the lookup map's keys match the FK column's values
    /// regardless of integer vs UUID PK.
    #[test]
    fn json_value_as_lookup_key_handles_numbers_and_strings() {
        assert_eq!(
            json_value_as_lookup_key(&serde_json::json!(42)),
            Some("42".to_string())
        );
        assert_eq!(
            json_value_as_lookup_key(&serde_json::json!("550e8400-e29b-41d4-a716-446655440000")),
            Some("550e8400-e29b-41d4-a716-446655440000".to_string())
        );
        assert_eq!(
            json_value_as_lookup_key(&serde_json::json!(null)),
            None,
            "NULL FK has no lookup key"
        );
        assert_eq!(json_value_as_lookup_key(&serde_json::json!(true)), None);
    }

    /// `stamp_display_into_rows` walks a `Vec<Value>`, looks up
    /// each row's FK column value in the map, and writes
    /// `<column>_display` when a match exists. Missing keys
    /// (NULL FK, target row missing) leave the row untouched.
    #[test]
    fn stamp_display_into_rows_writes_sibling_only_when_resolved() {
        // Build a minimal FkLookup; field types don't matter for
        // the stamping logic — only `local_field` is used.
        let fk = FkLookup {
            local_field: "author_id",
            target_table: "tv_fk_author",
            target_pk_column: "id",
            target_display_column: "name",
            target_display_field_name: "name",
            distinct_values: vec![],
        };
        let mut rows = vec![
            serde_json::json!({"id": 1, "title": "first", "author_id": 7}),
            serde_json::json!({"id": 2, "title": "second", "author_id": 99}),
            serde_json::json!({"id": 3, "title": "third", "author_id": null}),
        ];
        let mut map: HashMap<String, serde_json::Value> = HashMap::new();
        map.insert("7".into(), serde_json::json!("Alice"));
        // No entry for 99 — target row missing.

        stamp_display_into_rows(&fk, &map, &mut rows);

        assert_eq!(
            rows[0]["author_id_display"],
            serde_json::json!("Alice"),
            "resolved FK gets display sibling"
        );
        assert!(
            rows[1]
                .as_object()
                .unwrap()
                .get("author_id_display")
                .is_none(),
            "missing target row → no sibling stamped: {:?}",
            rows[1]
        );
        assert!(
            rows[2]
                .as_object()
                .unwrap()
                .get("author_id_display")
                .is_none(),
            "NULL FK → no sibling stamped: {:?}",
            rows[2]
        );
    }

    /// `is_form_confirmed` accepts every reasonable truthy form
    /// value (true/1/yes/on, case-insensitive) so users don't have
    /// to remember the exact magic string. Anything else is a no.
    #[test]
    fn is_form_confirmed_accepts_truthy_strings() {
        let mk = |val: &str| {
            let mut f: HashMap<String, Vec<String>> = HashMap::new();
            f.insert("confirmed".into(), vec![val.into()]);
            f
        };
        for truthy in ["true", "TRUE", "True", "1", "yes", "YES", "on", "On"] {
            assert!(
                is_form_confirmed(&mk(truthy)),
                "expected {truthy:?} to read as confirmed"
            );
        }
        for falsy in ["", "false", "0", "no", "off", "maybe", "anything-else"] {
            assert!(
                !is_form_confirmed(&mk(falsy)),
                "expected {falsy:?} to read as NOT confirmed"
            );
        }
        // Missing key → not confirmed.
        let empty: HashMap<String, Vec<String>> = HashMap::new();
        assert!(!is_form_confirmed(&empty));
    }

    /// When bulk_actions is off, the context entry is empty (rather
    /// than missing) so templates can `{% if bulk_actions %}`
    /// cleanly without a separate flag.
    #[test]
    fn bulk_actions_context_empty_when_disabled() {
        let s = schema_two_fields();
        let lv = ListView::for_model(s).allow_anonymous(); // default off
        let mut ctx = Context::new();
        insert_bulk_actions_context(&mut ctx, &lv);
        let v = serde_json::to_value(ctx.get("bulk_actions")).unwrap();
        let arr = v.as_array().unwrap();
        assert!(arr.is_empty());
    }

    /// Smoke: every CBV's `tenant_router` builds without panicking
    /// on axum routing constraints. End-to-end live coverage lives
    /// in the cookbook integration tests; these guard the trait
    /// bound + state-cloning shape.
    #[cfg(feature = "tenancy")]
    #[test]
    fn tenant_routers_build_for_basic_model() {
        let s = schema_two_fields();
        let tera = Arc::new(Tera::default());
        let _ = ListView::for_model(s)
            .allow_anonymous()
            .page_size(10)
            .tenant_router("/posts", tera.clone());
        let _ = DetailView::for_model(s)
            .allow_anonymous()
            .tenant_router("/posts", tera.clone());
        let _ = DeleteView::for_model(s)
            .allow_anonymous()
            .success_url("/posts")
            .tenant_router("/posts", tera.clone());
        let _ = CreateView::for_model(s, &["title"])
            .allow_anonymous()
            .success_url("/posts")
            .tenant_router("/posts", tera.clone());
        let _ = UpdateView::for_model(s, &["title"])
            .allow_anonymous()
            .success_url("/posts")
            .tenant_router("/posts", tera);
    }

    // ---- TemplateView / RedirectView / FormView ----

    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt as _;

    #[tokio::test]
    async fn template_view_renders_template_with_static_context() {
        let mut tera = Tera::default();
        tera.add_raw_template("about.html", "About — contact {{ email }}.")
            .unwrap();
        let app = TemplateView::new("about.html")
            .context_value("email", "hello@example.com")
            .router("/about", Arc::new(tera));

        let res = app
            .oneshot(
                Request::builder()
                    .uri("/about")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), 1024).await.unwrap();
        assert_eq!(
            std::str::from_utf8(&body).unwrap(),
            "About — contact hello@example.com."
        );
    }

    #[tokio::test]
    async fn template_view_context_method_merges_json_object() {
        let mut tera = Tera::default();
        tera.add_raw_template("t.html", "{{ a }} / {{ b }}")
            .unwrap();
        let app = TemplateView::new("t.html")
            .context(serde_json::json!({"a": "first", "b": "second"}))
            .router("/", Arc::new(tera));

        let res = app
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let body = axum::body::to_bytes(res.into_body(), 1024).await.unwrap();
        assert_eq!(std::str::from_utf8(&body).unwrap(), "first / second");
    }

    #[tokio::test]
    async fn redirect_view_returns_302_with_location() {
        let app = RedirectView::to("/new-home").router("/old-home");
        let res = app
            .oneshot(
                Request::builder()
                    .uri("/old-home")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FOUND);
        assert_eq!(
            res.headers()
                .get(axum::http::header::LOCATION)
                .and_then(|v| v.to_str().ok()),
            Some("/new-home")
        );
    }

    #[tokio::test]
    async fn redirect_view_permanent_returns_301() {
        let app = RedirectView::to("/canonical").permanent().router("/old");
        let res = app
            .oneshot(Request::builder().uri("/old").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::MOVED_PERMANENTLY);
        assert_eq!(
            res.headers()
                .get(axum::http::header::LOCATION)
                .and_then(|v| v.to_str().ok()),
            Some("/canonical")
        );
    }

    #[tokio::test]
    async fn redirect_view_drops_crlf_injected_location_header() {
        // CRLF in the target URL is a response-splitting vector.
        // `HeaderValue::from_str` rejects it; our handler drops the
        // header silently so no `Set-Cookie: pwned=1` slips through.
        // Status stays at the configured value so the failure is
        // visible (browser sees no redirect).
        let app = RedirectView::to("/safe\r\nSet-Cookie: pwned=1").router("/x");
        let res = app
            .oneshot(Request::builder().uri("/x").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FOUND);
        assert!(
            res.headers().get(axum::http::header::LOCATION).is_none(),
            "CRLF-injected URL must NOT produce a Location header"
        );
    }

    #[tokio::test]
    async fn form_view_get_renders_empty_form_context() {
        use crate::forms::{Form, FormErrors};

        struct DummyForm;
        impl Form for DummyForm {
            fn parse(_: &HashMap<String, String>) -> Result<Self, FormErrors> {
                Ok(DummyForm)
            }
        }

        let mut tera = Tera::default();
        // `errors | length` resolves to 0 (the HashMap is present + empty);
        // proves the variable was stamped on the context.
        tera.add_raw_template("f.html", "errors:{{ errors | length }}")
            .unwrap();

        let app = FormView::<DummyForm>::for_form(|_| async { Ok(()) })
            .template("f.html")
            .router("/", Arc::new(tera));

        let res = app
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), 1024).await.unwrap();
        assert_eq!(std::str::from_utf8(&body).unwrap(), "errors:0");
    }

    /// A page carrying the user's CSRF token is never shared by a cache.
    #[tokio::test]
    async fn csrf_stamped_page_is_private_and_varies_on_cookie() {
        let mut tera = Tera::default();
        tera.add_raw_template("f.html", "{{ csrf_input | safe }}")
            .unwrap();
        let app = FormView::<AnyForm>::for_form(|_| async { Ok(()) })
            .template("f.html")
            .router("/", Arc::new(tera));
        let res = app
            .oneshot(
                Request::builder()
                    .uri("/")
                    .header(
                        "cookie",
                        "rustango_csrf=existing-token-existing-token-existing-toke",
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let header = |name| {
            res.headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_ascii_lowercase()
        };
        assert!(
            header(axum::http::header::CACHE_CONTROL).contains("private"),
            "{:?}",
            res.headers()
        );
        assert!(
            header(axum::http::header::VARY).contains("cookie"),
            "{:?}",
            res.headers()
        );
    }

    #[tokio::test]
    async fn form_view_post_invalid_re_renders_with_errors() {
        use crate::forms::{Form, FormErrors};

        struct StrictForm;
        impl Form for StrictForm {
            fn parse(_: &HashMap<String, String>) -> Result<Self, FormErrors> {
                let mut e = FormErrors::default();
                e.add("name", "required");
                Err(e)
            }
        }

        let mut tera = Tera::default();
        tera.add_raw_template(
            "f.html",
            "{% for field, msgs in errors %}{{ field }}:{{ msgs | length }}{% endfor %}",
        )
        .unwrap();

        let app = FormView::<StrictForm>::for_form(|_| async { Ok(()) })
            .template("f.html")
            .router("/", Arc::new(tera));

        let res = app.oneshot(csrf_form_post("/", "name=")).await.unwrap();
        assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let body = axum::body::to_bytes(res.into_body(), 1024).await.unwrap();
        assert_eq!(std::str::from_utf8(&body).unwrap(), "name:1");
    }

    /// A template that renders `{{ csrf_input | safe }}` gets the token on
    /// GET, and posting it back with the GET's cookie passes the CSRF layer.
    #[tokio::test]
    async fn form_view_round_trips_the_rendered_csrf_token() {
        use crate::forms::{Form, FormErrors};

        struct OkForm;
        impl Form for OkForm {
            fn parse(_: &HashMap<String, String>) -> Result<Self, FormErrors> {
                Ok(OkForm)
            }
        }

        let mut tera = Tera::default();
        tera.add_raw_template("f.html", "<form>{{ csrf_input | safe }}</form>")
            .unwrap();
        let app = FormView::<OkForm>::for_form(|_| async { Ok(()) })
            .template("f.html")
            .success_url("/done")
            .router("/", Arc::new(tera));

        let res = app
            .clone()
            .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let cookies: Vec<String> = res
            .headers()
            .get_all(axum::http::header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .filter_map(|c| c.split(';').next())
            .map(str::to_owned)
            .collect();
        assert_eq!(cookies.len(), 1, "one CSRF cookie: {cookies:?}");
        let body = axum::body::to_bytes(res.into_body(), 4096).await.unwrap();
        let body = std::str::from_utf8(&body).unwrap();
        let token = body
            .split(r#"name="_csrf" value=""#)
            .nth(1)
            .and_then(|s| s.split('"').next())
            .unwrap_or_else(|| panic!("no rendered token: {body}"));

        let post = Request::builder()
            .method("POST")
            .uri("/")
            .header("content-type", "application/x-www-form-urlencoded")
            .header("cookie", &cookies[0])
            .body(Body::from(format!("_csrf={token}")))
            .unwrap();
        let res = app.oneshot(post).await.unwrap();
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
    }

    /// The error-pages layer keeps a create form re-shown with its errors.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn the_error_pages_layer_keeps_a_form_rerender() {
        use crate::http::error_pages::{ErrorPagesLayer, ErrorPagesRouterExt as _};
        let mut tera = Tera::default();
        tera.add_raw_template("f.html", "<p>my form</p>").unwrap();
        let pool = crate::sql::Pool::connect("sqlite::memory:").await.unwrap();
        let app = CreateView::for_model(schema_two_fields(), &["title"])
            .allow_anonymous()
            .template("f.html")
            .router("/c", Arc::new(tera), pool)
            .error_pages(ErrorPagesLayer::new());
        let mut req = csrf_form_post("/c/new", "");
        req.headers_mut()
            .insert(axum::http::header::ACCEPT, "text/html".parse().unwrap());
        let res = app.oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = std::str::from_utf8(&body).unwrap();
        assert_eq!(body, "<p>my form</p>");
    }

    /// The POST re-render carries the token too, so a fix-and-resubmit works.
    #[tokio::test]
    async fn form_view_rerender_keeps_the_csrf_token() {
        let mut tera = Tera::default();
        tera.add_raw_template("f.html", "{{ csrf_input | safe }}")
            .unwrap();
        let app = FormView::<AnyForm>::for_form(|_| async { Err("nope".to_owned()) })
            .template("f.html")
            .router("/", Arc::new(tera));
        let res = app.oneshot(csrf_form_post("/", "")).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), 4096).await.unwrap();
        assert!(
            std::str::from_utf8(&body).unwrap().contains(TEST_CSRF),
            "re-render must carry the cookie's token"
        );
    }

    struct AnyForm;
    impl crate::forms::Form for AnyForm {
        fn parse(_: &HashMap<String, String>) -> Result<Self, crate::forms::FormErrors> {
            Ok(AnyForm)
        }
    }

    const TEST_CSRF: &str = "existing-token-existing-token-existing-toke";

    /// A form POST carrying a matching CSRF cookie and `_csrf` field.
    fn csrf_form_post(uri: &str, body: &str) -> Request<Body> {
        let body = if body.is_empty() {
            format!("_csrf={TEST_CSRF}")
        } else {
            format!("_csrf={TEST_CSRF}&{body}")
        };
        Request::builder()
            .method("POST")
            .uri(uri)
            .header("content-type", "application/x-www-form-urlencoded")
            .header("cookie", format!("rustango_csrf={TEST_CSRF}"))
            .body(Body::from(body))
            .unwrap()
    }

    /// An app's CSRF layer config reaches the CBVs: the form carries the
    /// token of its cookie, and the POST passes its check.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn cbv_uses_the_apps_csrf_cookie_name() {
        let mut tera = Tera::default();
        tera.add_raw_template("f.html", "{{ csrf_token }}").unwrap();
        let pool = crate::sql::Pool::connect("sqlite::memory:").await.unwrap();
        let cfg = crate::forms::csrf::CsrfConfig {
            cookie_name: "app_csrf".into(),
            ..Default::default()
        };
        let app = CreateView::for_model(schema_two_fields(), &["title"])
            .allow_anonymous()
            .template("f.html")
            .router("/c", Arc::new(tera), pool)
            .layer(crate::forms::csrf::with_config(cfg));
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/c/new")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let cookies: Vec<String> = res
            .headers()
            .get_all(axum::http::header::SET_COOKIE)
            .iter()
            .map(|v| v.to_str().unwrap().to_owned())
            .collect();
        let body = axum::body::to_bytes(res.into_body(), 1024).await.unwrap();
        let token = std::str::from_utf8(&body).unwrap().to_owned();
        assert_eq!(cookies.len(), 1, "{cookies:?}");
        assert!(
            cookies[0].starts_with(&format!("app_csrf={token};")),
            "{cookies:?}"
        );

        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/c/new")
                    .header("content-type", "application/x-www-form-urlencoded")
                    .header("cookie", format!("app_csrf={token}"))
                    .body(Body::from(format!("_csrf={token}")))
                    .unwrap(),
            )
            .await
            .unwrap();
        // Past the CSRF check; the empty form fails validation.
        assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);

        let forged = Request::builder()
            .method("POST")
            .uri("/c/new")
            .header("content-type", "application/x-www-form-urlencoded")
            .header("cookie", format!("app_csrf={token}"))
            .body(Body::from("_csrf=forged"))
            .unwrap();
        let res = app.oneshot(forged).await.unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
    }

    /// The CBV's cookie takes `Secure` from the layer's `CsrfConfig::secure`,
    /// whatever the session policy says.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn cbv_cookie_follows_the_layers_secure_flag() {
        let mut tera = Tera::default();
        tera.add_raw_template("f.html", "{{ csrf_token }}").unwrap();
        let pool = crate::sql::Pool::connect("sqlite::memory:").await.unwrap();
        let tera = Arc::new(tera);
        for (cfg, secure) in [
            (crate::forms::csrf::CsrfConfig::default(), true),
            (
                crate::forms::csrf::CsrfConfig::default().allow_insecure_for_dev(),
                false,
            ),
        ] {
            let app = CreateView::for_model(schema_two_fields(), &["title"])
                .allow_anonymous()
                .template("f.html")
                .router("/c", tera.clone(), pool.clone())
                .layer(crate::forms::csrf::with_config(cfg));
            let req = Request::builder()
                .uri("/c/new")
                .body(Body::empty())
                .unwrap();
            let res = app.oneshot(req).await.unwrap();
            let cookies: Vec<&str> = res
                .headers()
                .get_all(axum::http::header::SET_COOKIE)
                .iter()
                .map(|v| v.to_str().unwrap())
                .collect();
            assert_eq!(cookies.len(), 1, "{cookies:?}");
            assert_eq!(cookies[0].contains("; Secure"), secure, "{cookies:?}");
        }
    }

    /// With only the CBV's own default layer, `Secure` follows the session
    /// policy, so plain-HTTP dev keeps its cookie.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn cbv_cookie_without_an_app_layer_follows_the_session_policy() {
        // nextest gives each test its own process, so the `OnceLock` is ours.
        let ours = crate::auth::signed_cookie::set_secure_cookies(false);
        if !ours && crate::auth::signed_cookie::secure_cookies() {
            return;
        }
        let mut tera = Tera::default();
        tera.add_raw_template("f.html", "{{ csrf_token }}").unwrap();
        let pool = crate::sql::Pool::connect("sqlite::memory:").await.unwrap();
        let app = CreateView::for_model(schema_two_fields(), &["title"])
            .allow_anonymous()
            .template("f.html")
            .router("/c", Arc::new(tera), pool);
        let req = Request::builder()
            .uri("/c/new")
            .body(Body::empty())
            .unwrap();
        let res = app.oneshot(req).await.unwrap();
        let cookies: Vec<&str> = res
            .headers()
            .get_all(axum::http::header::SET_COOKIE)
            .iter()
            .map(|v| v.to_str().unwrap())
            .collect();
        assert_eq!(cookies.len(), 1, "{cookies:?}");
        assert!(!cookies[0].contains("; Secure"), "{cookies:?}");
    }

    /// An outer layer's `exempt_prefix` does not switch off a CBV's own
    /// guard.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn an_outer_exempt_prefix_keeps_the_cbv_guard() {
        let mut tera = Tera::default();
        tera.add_raw_template("f.html", "").unwrap();
        let pool = crate::sql::Pool::connect("sqlite::memory:").await.unwrap();
        let cfg = crate::forms::csrf::CsrfConfig::default().exempt_prefix("/c");
        let app = CreateView::for_model(schema_two_fields(), &["title"])
            .allow_anonymous()
            .template("f.html")
            .router("/c", Arc::new(tera), pool)
            .layer(crate::forms::csrf::with_config(cfg));
        let post = Request::builder()
            .method("POST")
            .uri("/c/new")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from("title=x"))
            .unwrap();
        let res = app.oneshot(post).await.unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
    }

    /// Every CBV router with a POST route rejects a write without the token.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn cbv_post_without_csrf_token_is_forbidden() {
        use crate::forms::{Form, FormErrors};

        struct OkForm;
        impl Form for OkForm {
            fn parse(_: &HashMap<String, String>) -> Result<Self, FormErrors> {
                Ok(OkForm)
            }
        }

        let mut tera = Tera::default();
        tera.add_raw_template("f.html", "").unwrap();
        let schema = schema_two_fields();
        let pool = crate::sql::Pool::connect("sqlite::memory:").await.unwrap();
        let tera = Arc::new(tera);
        let routers: Vec<(&str, Router<()>)> = vec![
            (
                "/form",
                FormView::<OkForm>::for_form(|_| async { Ok(()) })
                    .template("f.html")
                    .router("/form", tera.clone()),
            ),
            (
                "/c/new",
                CreateView::for_model(schema, &["title"])
                    .allow_anonymous()
                    .router("/c", tera.clone(), pool.clone()),
            ),
            (
                "/u/1/edit",
                UpdateView::for_model(schema, &["title"])
                    .allow_anonymous()
                    .router("/u", tera.clone(), pool.clone()),
            ),
            (
                "/d/1/delete",
                DeleteView::for_model(schema).allow_anonymous().router(
                    "/d",
                    tera.clone(),
                    pool.clone(),
                ),
            ),
            (
                "/l",
                ListView::for_model(schema)
                    .allow_anonymous()
                    .bulk_actions(true)
                    .router("/l", tera.clone(), pool.clone()),
            ),
        ];
        for (uri, app) in routers {
            let res = app
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(uri)
                        .header("content-type", "application/x-www-form-urlencoded")
                        .body(Body::from("action=delete_selected&_selected_action=1"))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::FORBIDDEN, "{uri}");
        }
    }

    /// Every `tenant_router` with a POST route rejects a write without the
    /// token, before tenant resolution.
    #[cfg(feature = "tenancy")]
    #[tokio::test]
    async fn cbv_tenant_post_without_csrf_token_is_forbidden() {
        let schema = schema_two_fields();
        let tera = Arc::new(Tera::default());
        let routers = || -> Vec<(&str, Router<()>)> {
            vec![
                (
                    "/c/new",
                    CreateView::for_model(schema, &["title"])
                        .allow_anonymous()
                        .tenant_router("/c", tera.clone()),
                ),
                (
                    "/u/1/edit",
                    UpdateView::for_model(schema, &["title"])
                        .allow_anonymous()
                        .tenant_router("/u", tera.clone()),
                ),
                (
                    "/d/1/delete",
                    DeleteView::for_model(schema)
                        .allow_anonymous()
                        .tenant_router("/d", tera.clone()),
                ),
                (
                    "/l",
                    ListView::for_model(schema)
                        .allow_anonymous()
                        .bulk_actions(true)
                        .tenant_router("/l", tera.clone()),
                ),
            ]
        };
        let body = "action=delete_selected&_selected_action=1";
        for (uri, app) in routers() {
            let res = app
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(uri)
                        .header("content-type", "application/x-www-form-urlencoded")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::FORBIDDEN, "{uri}");
        }
        // With the token the request gets past CSRF (and fails on the missing tenant).
        for (uri, app) in routers() {
            let res = app.oneshot(csrf_form_post(uri, body)).await.unwrap();
            assert_ne!(res.status(), StatusCode::FORBIDDEN, "{uri}");
        }
    }

    #[tokio::test]
    async fn form_view_post_valid_redirects_to_success_url() {
        use crate::forms::{Form, FormErrors};

        struct OkForm;
        impl Form for OkForm {
            fn parse(_: &HashMap<String, String>) -> Result<Self, FormErrors> {
                Ok(OkForm)
            }
        }

        let mut tera = Tera::default();
        tera.add_raw_template("f.html", "").unwrap();

        let app = FormView::<OkForm>::for_form(|_| async { Ok(()) })
            .template("f.html")
            .success_url("/thanks")
            .router("/", Arc::new(tera));

        let res = app.oneshot(csrf_form_post("/", "")).await.unwrap();
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            res.headers()
                .get(axum::http::header::LOCATION)
                .and_then(|v| v.to_str().ok()),
            Some("/thanks")
        );
    }

    #[tokio::test]
    async fn form_view_post_valid_drops_crlf_injected_success_url() {
        use crate::forms::{Form, FormErrors};

        struct OkForm;
        impl Form for OkForm {
            fn parse(_: &HashMap<String, String>) -> Result<Self, FormErrors> {
                Ok(OkForm)
            }
        }

        let mut tera = Tera::default();
        tera.add_raw_template("f.html", "").unwrap();

        // success_url with CRLF — same response-splitting defense as
        // RedirectView. `HeaderValue::from_str` rejects the value,
        // the Location header is dropped, status stays 303.
        let app = FormView::<OkForm>::for_form(|_| async { Ok(()) })
            .template("f.html")
            .success_url("/thanks\r\nSet-Cookie: pwned=1")
            .router("/", Arc::new(tera));

        let res = app.oneshot(csrf_form_post("/", "")).await.unwrap();
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        assert!(
            res.headers().get(axum::http::header::LOCATION).is_none(),
            "CRLF-injected success_url must NOT produce a Location header"
        );
    }
}
