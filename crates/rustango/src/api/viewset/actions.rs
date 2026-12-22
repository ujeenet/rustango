//! Routes beside the five: an action on one row, or on the list. The
//! framework runs every check before app code sees a row.

use std::collections::HashMap;
use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::request::Parts;
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::MethodRouter;
use serde::de::DeserializeOwned;

use super::write_hooks::{Failed, HookCaller, HookError};
use super::{enter, gate_item, item_key, json_error, json_server_error, perm_refusal};
use super::{pk_field_or_500, read_capped, scope_filters, ItemPk, ItemRead, PermOutcome};
use super::{ThrottleRule, ViewSet, ViewSetState};
use crate::auth::access::{Gate, Need};
use crate::auth::object_permissions::{Hooks, Verdict};
use crate::core::{Model, ModelSchema, SelectQuery, SqlValue, UserId, WhereExpr};
use crate::fk_target::narrow;
use crate::http::api_errors::ApiError;
use crate::query::QuerySet;
use crate::sql::{DecodeModel, Pool, PoolTx};

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Names the five routes and their throttle keys already use.
const BUILT_IN: &[&str] = &[
    "list",
    "retrieve",
    "create",
    "update",
    "partial_update",
    "destroy",
    "query",
    "bulk_destroy",
];

/// One extra route of a ViewSet: its name, method, codenames and throttle.
/// Mount it with [`ViewSet::detail_action`] or [`ViewSet::list_action`].
///
/// ```no_run
/// # use rustango::api::viewset::RouteAction;
/// use axum::http::Method;
/// let publish = RouteAction::new("publish", Method::POST).perms(["post.change"]);
/// ```
#[derive(Clone, Debug)]
#[must_use]
pub struct RouteAction {
    pub(super) name: String,
    pub(super) method: Method,
    perms: Vec<String>,
    perms_any: Vec<String>,
    throttle: Option<ThrottleRule>,
    public: bool,
    object_action: Option<&'static str>,
    #[cfg(feature = "openapi")]
    pub(super) request: Option<fn() -> crate::api::openapi::Schema>,
    #[cfg(feature = "openapi")]
    pub(super) response: Option<fn() -> crate::api::openapi::Schema>,
}

impl RouteAction {
    /// The action at `<prefix>/<name>` (list) or `<prefix>/{pk}/<name>` (one row).
    pub fn new(name: impl Into<String>, method: Method) -> Self {
        Self {
            name: name.into(),
            method,
            perms: Vec::new(),
            perms_any: Vec::new(),
            throttle: None,
            public: false,
            object_action: None,
            #[cfg(feature = "openapi")]
            request: None,
            #[cfg(feature = "openapi")]
            response: None,
        }
    }

    /// Codenames the caller needs, every one of them.
    pub fn perms<I, S>(mut self, codenames: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.perms = codenames.into_iter().map(Into::into).collect();
        self
    }

    /// Codenames of which the caller needs one.
    pub fn perms_any<I, S>(mut self, codenames: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.perms_any = codenames.into_iter().map(Into::into).collect();
        self
    }

    /// Its own throttle. Without one it uses the ViewSet's `actions` rule.
    pub fn throttle(mut self, rule: ThrottleRule) -> Self {
        self.throttle = Some(rule);
        self
    }

    /// A `GET` action that does not also need the list or retrieve codenames.
    /// Any other method does not mount with it.
    pub fn public(mut self) -> Self {
        self.public = true;
        self
    }

    /// The object-permission hook that judges the row, instead of `change`.
    /// A name with no registered hook does not mount, unless it is one of the
    /// optional `view`, `add`, `change` and `delete`.
    pub fn object_action(mut self, hook: &'static str) -> Self {
        self.object_action = Some(hook);
        self
    }

    /// The body it reads, for the OpenAPI document.
    #[cfg(feature = "openapi")]
    pub fn request<T: crate::api::openapi::OpenApiSchema>(mut self) -> Self {
        self.request = Some(T::openapi_schema);
        self
    }

    /// The body it answers, for the OpenAPI document.
    #[cfg(feature = "openapi")]
    pub fn response<T: crate::api::openapi::OpenApiSchema>(mut self) -> Self {
        self.response = Some(T::openapi_schema);
        self
    }
}

/// Where an action works.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Detail,
    List,
}

type Run = Arc<dyn Fn(Call) -> BoxFuture<'static, Response> + Send + Sync>;

/// A mounted action: the route and the app's handler, without its model type.
#[derive(Clone)]
pub(super) struct Mounted {
    pub(super) route: RouteAction,
    pub(super) kind: Kind,
    model: &'static ModelSchema,
    run: Run,
}

/// What a handler is called with.
struct Call {
    req: ActionRequest,
    target: Target,
}

enum Target {
    /// The checked row: the query that reads it again, and its key.
    Row {
        q: SelectQuery,
        key: SqlValue,
        hooks: Hooks,
        hook: Option<&'static str>,
    },
    /// The rows a list action may reach.
    Rows(WhereExpr),
}

/// The request an action handler sees.
struct ActionRequest {
    parts: Parts,
    body: Bytes,
    pool: Pool,
    caller: HookCaller,
    params: HashMap<String, String>,
}

impl ActionRequest {
    fn json<T: DeserializeOwned>(&self) -> Result<T, HookError> {
        serde_json::from_slice(&self.body)
            .map_err(|e| ApiError::bad_request(format!("malformed body: {e}")).into())
    }
}

/// The request of a [`ViewSet::detail_action`], with its row already found
/// and checked: in the scopes, filter backends and object-permission hooks.
pub struct DetailCtx<M> {
    row: M,
    key: SqlValue,
    q: SelectQuery,
    hooks: Hooks,
    hook: Option<&'static str>,
    req: ActionRequest,
}

/// The request of a [`ViewSet::list_action`]: [`Self::queryset`] reaches only
/// the rows the caller may list.
pub struct ListCtx<M> {
    scope: WhereExpr,
    req: ActionRequest,
    model: PhantomData<fn() -> M>,
}

macro_rules! request_accessors {
    () => {
        /// The request without its body.
        #[must_use]
        pub fn parts(&self) -> &Parts {
            &self.req.parts
        }

        /// The body read as JSON; a body that does not parse is a `400`.
        ///
        /// # Errors
        /// [`HookError::Api`] with the `400`.
        pub fn json<T: DeserializeOwned>(&self) -> Result<T, HookError> {
            self.req.json()
        }

        /// The query string, one value per key.
        #[must_use]
        pub fn query_params(&self) -> &HashMap<String, String> {
            &self.req.params
        }

        /// The signed-in user of this API's tenant; `None` for an anonymous one.
        #[must_use]
        pub fn user_id(&self) -> Option<UserId> {
            self.req.caller.user_id
        }

        /// Whether that user is a superuser.
        #[must_use]
        pub fn is_superuser(&self) -> bool {
            self.req.caller.superuser
        }

        /// The request's database, the tenant's one under `tenant_router`. A
        /// query on it sees every row: no scope, filter backend or hook applies.
        #[must_use]
        pub fn unscoped_pool(&self) -> &Pool {
            &self.req.pool
        }
    };
}

impl<M: Model + DecodeModel + Send + Sync + 'static> DetailCtx<M> {
    request_accessors!();

    /// The row, as read before the handler ran.
    #[must_use]
    pub fn row(&self) -> &M {
        &self.row
    }

    /// The row, owned.
    #[must_use]
    pub fn into_row(self) -> M {
        self.row
    }

    /// The row's primary key.
    #[must_use]
    pub fn key(&self) -> &SqlValue {
        &self.key
    }

    /// Run `work` in a transaction with the row locked and checked again,
    /// as the route checked it. `Ok` commits, `Err` rolls back. After a
    /// commit, [`Self::row`] is the row as `work` left it.
    ///
    /// ```no_run
    /// # use rustango::api::viewset::{DetailCtx, HookError};
    /// # #[derive(rustango::Model)] #[rustango(table = "post")]
    /// # pub struct Post { #[rustango(primary_key)] pub id: rustango::sql::Auto<i64>, pub published: bool }
    /// async fn publish(mut ctx: DetailCtx<Post>) -> Result<(), HookError> {
    ///     ctx.in_tx(|row, tx| Box::pin(async move {
    ///         row.published = true;
    ///         row.save_on(&mut *tx).await?;
    ///         Ok(())
    ///     }))
    ///     .await
    /// }
    /// # fn main() {}
    /// ```
    ///
    /// # Errors
    /// A `404` when the row is gone or hidden now, a `403` when its hook
    /// refuses it now, and whatever `work` returns.
    pub async fn in_tx<T, F>(&mut self, work: F) -> Result<T, HookError>
    where
        T: Send,
        F: for<'t> FnOnce(
            &'t mut M,
            &'t mut PoolTx<'static>,
        ) -> BoxFuture<'t, Result<T, HookError>>,
    {
        let mut tx = crate::sql::write_tx(&self.req.pool).await?;
        let judged = self
            .hooks
            .judge_locked(&mut tx, &self.req.parts, self.q.clone(), self.hook)
            .await;
        let row = match judged {
            Ok(Some(Verdict::Allowed)) => {
                crate::sql::select_rows_tx_with_related::<M>(&self.q, &mut tx).await
            }
            Ok(Some(Verdict::Refused)) => {
                let _ = tx.rollback().await;
                return Err(ApiError::forbidden("forbidden").into());
            }
            Ok(_) => Ok(Vec::new()),
            Err(e) => Err(e),
        };
        let mut row = match row.map(|rows| rows.into_iter().next()) {
            Ok(Some(row)) => row,
            Ok(None) => {
                let _ = tx.rollback().await;
                return Err(ApiError::not_found("not found").into());
            }
            Err(e) => {
                let _ = tx.rollback().await;
                return Err(e.into());
            }
        };
        match work(&mut row, &mut tx).await {
            Ok(v) => {
                tx.commit().await?;
                self.row = row;
                Ok(v)
            }
            Err(e) => {
                let _ = tx.rollback().await;
                Err(e)
            }
        }
    }
}

impl<M: Model + Send + Sync + 'static> ListCtx<M> {
    request_accessors!();

    /// The rows this caller may list: the scopes, the filter backends and,
    /// with a "view" hook, the rows it admits.
    #[must_use]
    pub fn queryset(&self) -> QuerySet<M> {
        QuerySet::new().where_raw(self.scope.clone())
    }
}

/// A handler's answer, or its error as a write hook's would be.
fn answer<R: IntoResponse>(done: Result<R, HookError>) -> Response {
    match done {
        Ok(r) => r.into_response(),
        Err(e) => Failed::from(e).into_response(),
    }
}

impl ViewSet {
    /// Add a route on one row, `<prefix>/{pk}/<name>`. The handler gets the
    /// row only after it passed the scopes, the filter backends and the
    /// object-permission hooks: "view", and for a method other than `GET`
    /// also "change", or the hook [`RouteAction::object_action`] names.
    ///
    /// ```no_run
    /// # use rustango::api::viewset::{DetailCtx, HookError, RouteAction, ViewSet};
    /// # use rustango::core::Model as _;
    /// # use axum::http::Method;
    /// # #[derive(rustango::Model)] #[rustango(table = "post")]
    /// # pub struct Post { #[rustango(primary_key)] pub id: rustango::sql::Auto<i64>, #[rustango(max_length = 80)] pub title: String }
    /// # fn main() {
    /// ViewSet::for_model(Post::SCHEMA, &["id", "title"])
    ///     .allow_anonymous()
    ///     .detail_action(
    ///         RouteAction::new("shout", Method::GET),
    ///         |ctx: DetailCtx<Post>| async move {
    ///             Ok::<_, HookError>(ctx.row().title.to_uppercase())
    ///         },
    ///     );
    /// # }
    /// ```
    ///
    /// # Panics
    /// At mount, when `M` is not this ViewSet's model, the name is taken or
    /// not a plain word, a write action has no codenames without
    /// [`Self::allow_anonymous`], or [`RouteAction::public`] or
    /// [`RouteAction::object_action`] does not fit.
    pub fn detail_action<M, F, Fut, R>(self, action: RouteAction, handler: F) -> Self
    where
        M: Model + DecodeModel + Send + Sync + 'static,
        F: Fn(DetailCtx<M>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<R, HookError>> + Send + 'static,
        R: IntoResponse,
    {
        let handler = Arc::new(handler);
        let run: Run = Arc::new(move |call: Call| {
            let handler = Arc::clone(&handler);
            Box::pin(async move {
                let Target::Row {
                    q,
                    key,
                    hooks,
                    hook,
                } = call.target
                else {
                    return json_server_error("viewset::action", &"a detail action without a row");
                };
                let rows = crate::sql::select_rows_scoped_related::<M>(&q, &call.req.pool).await;
                let row = match rows.map(|rows| rows.into_iter().next()) {
                    Ok(Some(row)) => row,
                    Ok(None) => return json_error(StatusCode::NOT_FOUND, "not found"),
                    Err(e) => return json_server_error("viewset::action", &e),
                };
                let ctx = DetailCtx {
                    row,
                    key,
                    q,
                    hooks,
                    hook,
                    req: call.req,
                };
                answer(handler(ctx).await)
            })
        });
        self.add_action(action, Kind::Detail, M::SCHEMA, run)
    }

    /// Add a route on the list, `<prefix>/<name>`. The handler's
    /// [`ListCtx::queryset`] reaches only the rows the caller may list; with a
    /// "view" hook, only those it admits, up to [`Self::view_hook_scan_cap`].
    ///
    /// # Panics
    /// As [`Self::detail_action`], and on a [`Self::singleton`].
    pub fn list_action<M, F, Fut, R>(self, action: RouteAction, handler: F) -> Self
    where
        M: Model + Send + Sync + 'static,
        F: Fn(ListCtx<M>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<R, HookError>> + Send + 'static,
        R: IntoResponse,
    {
        let handler = Arc::new(handler);
        let run: Run = Arc::new(move |call: Call| {
            let handler = Arc::clone(&handler);
            Box::pin(async move {
                let Target::Rows(scope) = call.target else {
                    return json_server_error("viewset::action", &"a list action with a row");
                };
                let ctx = ListCtx {
                    scope,
                    req: call.req,
                    model: PhantomData,
                };
                answer(handler(ctx).await)
            })
        });
        self.add_action(action, Kind::List, M::SCHEMA, run)
    }

    fn add_action(
        mut self,
        route: RouteAction,
        kind: Kind,
        model: &'static ModelSchema,
        run: Run,
    ) -> Self {
        self.actions.push(Mounted {
            route,
            kind,
            model,
            run,
        });
        self
    }

    /// Every action fits this ViewSet: its model, a free name, a method.
    pub(super) fn assert_actions_fit(&self) {
        let table = self.schema.table;
        for (i, a) in self.actions.iter().enumerate() {
            let name = &a.route.name;
            let at = format!("ViewSet `{table}`: action \"{name}\"");
            assert!(
                a.model.table == table && a.model.name == self.schema.name,
                "{at}: its handler takes `{}`; take this ViewSet's model",
                a.model.table
            );
            assert!(
                !name.is_empty()
                    && name.bytes().all(|b| b.is_ascii_lowercase()
                        || b.is_ascii_digit()
                        || b == b'_'
                        || b == b'-'),
                "{at}: a name is lowercase letters, digits, `_` and `-`"
            );
            assert!(
                !BUILT_IN.contains(&name.as_str()),
                "{at}: the name is a built-in route's; pick another"
            );
            assert!(
                [
                    Method::GET,
                    Method::POST,
                    Method::PUT,
                    Method::PATCH,
                    Method::DELETE
                ]
                .contains(&a.route.method),
                "{at}: use GET, POST, PUT, PATCH or DELETE"
            );
            assert!(
                a.route.method == Method::GET || !a.route.public,
                "{at}: public() is for a GET action; a write names its codenames with perms(..)"
            );
            if let Some(hook) = a.route.object_action {
                assert!(
                    a.kind == Kind::Detail,
                    "{at}: a list action has no row for object_action(\"{hook}\") to judge"
                );
                // The built-in hooks are optional; any other name is a typo.
                assert!(
                    ["view", "add", "change", "delete"].contains(&hook)
                        || crate::auth::object_permissions::has_hook(table, hook),
                    "{at}: no object-permission hook \"{hook}\" is registered for `{table}`; \
                     fix the name or add register_object_permission!"
                );
            }
            assert!(
                !(a.kind == Kind::List && self.item.is_singleton()),
                "{at}: a singleton has no list; use detail_action"
            );
            for b in &self.actions[..i] {
                assert!(
                    b.route.name != *name || (b.kind == a.kind && b.route.method != a.route.method),
                    "{at}: mounted twice; one name serves one place, once per method"
                );
            }
        }
    }

    /// Each action's rule for [`crate::auth::access::require_decided`].
    pub(super) fn action_route_gates(&self) -> Vec<(String, Gate)> {
        self.actions
            .iter()
            .map(|a| {
                let (need, _) = a.needs(self);
                let gate = if !need.is_empty() {
                    Gate::Codenames {
                        all: need.all.to_vec(),
                        any: need.any.to_vec(),
                    }
                } else if a.route.method == Method::GET || self.allow_anonymous {
                    Gate::Anonymous
                } else {
                    Gate::Undecided
                };
                (format!("action {}", a.route.name), gate)
            })
            .collect()
    }

    /// Whether any action has a throttle.
    #[cfg(all(feature = "admin", feature = "cache"))]
    pub(super) fn throttles(&self) -> bool {
        let t = &self.throttle;
        [t.list, t.retrieve, t.create, t.update, t.destroy, t.actions]
            .iter()
            .any(Option::is_some)
            || self.actions.iter().any(|a| a.route.throttle.is_some())
    }

    /// The throttle of an action label: a built-in name, or [`Mounted::label`].
    pub(super) fn throttle_rule(&self, label: &str) -> Option<ThrottleRule> {
        if !label.starts_with("action:") {
            return self.throttle.for_action(label);
        }
        let own = self.actions.iter().find(|a| a.label() == label);
        own.and_then(|a| a.route.throttle).or(self.throttle.actions)
    }

    /// The action routes: `(path, methods)`, one entry per path.
    pub(super) fn action_routes(
        &self,
        collection: &str,
        item: &str,
    ) -> Vec<(String, MethodRouter<Arc<ViewSetState>>)> {
        let mut routes: Vec<(String, MethodRouter<Arc<ViewSetState>>)> = Vec::new();
        for (i, a) in self.actions.iter().enumerate() {
            let path = a.path(self, collection, item);
            let filter = axum::routing::MethodFilter::try_from(a.route.method.clone())
                .expect("checked at mount");
            let handler =
                move |State(state): State<Arc<ViewSetState>>,
                      ItemPk(pk): ItemPk,
                      req: axum::extract::Request| handle(state, i, pk, req);
            match routes.iter_mut().find(|(p, _)| *p == path) {
                Some((_, mr)) => *mr = std::mem::take(mr).on(filter, handler),
                None => routes.push((path, axum::routing::on(filter, handler))),
            }
        }
        routes
    }
}

impl Mounted {
    pub(super) fn path(&self, vs: &ViewSet, collection: &str, item: &str) -> String {
        match self.kind {
            Kind::Detail if !vs.item.is_singleton() => format!("{item}/{}", self.route.name),
            _ => format!("{collection}/{}", self.route.name),
        }
    }

    /// The codenames `enter` checks, then the list or retrieve ones a `GET`
    /// action with codenames of its own needs as well.
    pub(super) fn needs<'a>(&'a self, vs: &'a ViewSet) -> (Need<'a>, Option<Need<'a>>) {
        let own = Need {
            all: &self.route.perms,
            any: &self.route.perms_any,
        };
        if self.route.method != Method::GET || self.route.public {
            return (own, None);
        }
        let base = match self.kind {
            Kind::Detail => vs.perms.retrieve_need(),
            Kind::List => vs.perms.list_need(),
        };
        if own.is_empty() {
            (base, None)
        } else {
            (own, Some(base))
        }
    }

    /// The hook that judges the row besides "view".
    fn hook(&self) -> Option<&'static str> {
        match self.route.object_action {
            Some(hook) => Some(hook),
            None if self.route.method == Method::GET => None,
            None => Some("change"),
        }
    }

    /// Names the action's throttle rule and count, one per method.
    pub(super) fn label(&self) -> String {
        format!("action:{}:{}", self.route.method, self.route.name)
    }
}

async fn handle(
    state: Arc<ViewSetState>,
    i: usize,
    pk_raw: Option<String>,
    req: axum::extract::Request,
) -> Response {
    let a = &state.vs.actions[i];
    let (need, base) = a.needs(&state.vs);
    let (parts, body, mut acq) = match enter(&state, req, need, &a.label()).await {
        Ok(x) => x,
        Err(resp) => return resp,
    };
    if let Some(base) = base {
        match state.check_perm(base, &parts, &mut acq).await {
            PermOutcome::Allow => {}
            refused => return perm_refusal(refused, &parts),
        }
    }
    let body = match read_capped(&parts, body).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    let params = axum::extract::Query::<HashMap<String, String>>::try_from_uri(&parts.uri)
        .map(|q| q.0)
        .unwrap_or_default();
    let target = match a.kind {
        Kind::Detail => row_target(&state, a, (&parts, &mut acq), pk_raw.as_deref()).await,
        Kind::List => rows_target(&state, (&parts, &params), &acq).await,
    };
    let target = match target {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let caller = ViewSetState::caller(&parts, &acq).ok().flatten();
    let req = ActionRequest {
        parts,
        body,
        pool: acq.pool,
        caller: caller.map_or_else(HookCaller::default, |c| HookCaller {
            user_id: Some(c.id),
            superuser: c.is_superuser,
        }),
        params,
    };
    (a.run)(Call { req, target }).await
}

/// The row the URL names, inside the scopes and admitted by the hooks.
async fn row_target(
    state: &ViewSetState,
    a: &Mounted,
    (parts, acq): (&Parts, &mut super::AcquiredConn),
    raw: Option<&str>,
) -> Result<Target, Response> {
    let pk_field = pk_field_or_500(state)?;
    let key = item_key::item_pk(state, acq, parts, raw).await?;
    let scope = scope_filters(state, parts, &HashMap::new());
    let hook = a.hook();
    let read = (&scope[..], ItemRead::IfHooked);
    gate_item(state, acq, parts, (pk_field, &key), read, hook).await?;
    let mut q = SelectQuery::by_pk(state.vs.schema, pk_field.column, key.clone());
    q.where_clause = narrow(q.where_clause, scope);
    Ok(Target::Row {
        q,
        key,
        hooks: state.vs.hooks,
        hook,
    })
}

/// The rows a list may show, the "view" hook's verdict included.
async fn rows_target(
    state: &ViewSetState,
    (parts, params): (&Parts, &HashMap<String, String>),
    acq: &super::AcquiredConn,
) -> Result<Target, Response> {
    let schema = state.vs.schema;
    let mut scope = narrow(
        WhereExpr::And(Vec::new()),
        scope_filters(state, parts, params),
    );
    if !state.vs.hooks.any(schema.table, "view") {
        return Ok(Target::Rows(scope));
    }
    use crate::auth::object_permissions::ViewHookRows;
    let budget = crate::query::list_params::in_values_budget(acq.pool.dialect().max_bind_params());
    let read = crate::auth::object_permissions::view_hook_rows(
        &acq.pool,
        (parts, state.vs.hooks),
        schema,
        (scope.clone(), None),
        (state.vs.view_hook_scan_cap, budget),
    );
    match read.await {
        Ok(ViewHookRows::All) => {}
        Ok(ViewHookRows::Only(f)) => scope.push_and(WhereExpr::Predicate(f)),
        Ok(ViewHookRows::TooMany) => {
            return Err(json_error(
                StatusCode::BAD_REQUEST,
                "this action reaches more rows than its \"view\" hook can scan; register a \
                 queryset scope",
            ))
        }
        Err(e) => return Err(json_server_error("viewset::action::view_hook", &e)),
    }
    Ok(Target::Rows(scope))
}
