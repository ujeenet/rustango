//! View-side helpers shared across handlers — model lookup, FK join
//! composition, FK display-value mapping, list-cell rendering, form
//! rendering, and pager URL composition.

use std::collections::HashMap;

use crate::core::{inventory, FieldSchema, Join, ModelEntry, ModelSchema, Relation};
pub(crate) use crate::core::{is_secret_field, label_field, SECRET_SET};
#[allow(unused_imports)]
use crate::sql::sqlx;

use super::fk_choices::FkChoices;
use super::render;
#[allow(unused_imports)]
use super::templates::render_template;
use super::urls::AppState;

/// `target_table → source_value_string → display_value_html`, from
/// joined rows so list/detail rendering needs no extra per-FK queries.
/// Keyed by table first, so a cell looks up without building a key.
#[derive(Debug, Default)]
pub(crate) struct FkMap(HashMap<&'static str, HashMap<String, FkName>>);

/// An FK cell's target: its display HTML and, when known, its pk, which the
/// link goes to (the stored value is another column for `on = "code"`).
#[derive(Debug)]
pub(crate) struct FkName {
    pub(crate) display: String,
    pub(crate) pk: Option<String>,
}

impl FkMap {
    pub(crate) fn insert(&mut self, to: &'static str, raw: String, name: FkName) {
        self.0.entry(to).or_default().insert(raw, name);
    }

    pub(crate) fn get(&self, to: &str, raw: &str) -> Option<&FkName> {
        self.0.get(to)?.get(raw)
    }
}

/// One entry per table, in inventory order: the table's owner by
/// [`ModelEntry::owner_rank`], so a [`crate::tenancy::TenantUserModel`]
/// shadows the framework `User`, as the migration does.
pub(crate) fn inventory_entries_dedup_by_table() -> Vec<&'static ModelEntry> {
    let mut by_table: indexmap::IndexMap<&'static str, &'static ModelEntry> =
        indexmap::IndexMap::new();
    for entry in inventory::iter::<ModelEntry> {
        let table = entry.schema.table;
        if let Some(owner) = served_entry(table) {
            by_table.entry(table).or_insert(owner);
        }
    }
    by_table.into_values().collect()
}

/// Build the standard chrome context (sidebar + active-link state)
/// that every admin page renders. Pass the active table (or `None` on
/// the index page) so the matching sidebar link gets `class="active"`.
///
/// Brand fields are layered: `brand_name` falls back to `admin_title`
/// (set by [`crate::admin::Builder::title`]) which falls back to
/// `"Rustango Admin"`. Same chain for `brand_tagline` → `admin_subtitle`.
/// Logos / theme mode / per-tenant CSS overrides come straight off
/// the config — they're set per-request by the tenancy admin from
/// the resolved [`crate::core::tenant::Org`].
pub(crate) fn chrome_context(state: &AppState, active_table: Option<&str>) -> serde_json::Value {
    // #253 slice B — pick up the request-scoped AdminSession via
    // the task-local installed by `require_session`. Falling back
    // to `None` when called outside an admin request keeps
    // non-admin chrome callers (tests, hand-rendered pages) working.
    let session = super::session::current();
    chrome_context_with_session(state, active_table, session.as_ref())
}

#[cfg(feature = "jobs-postgres")]
fn can_view_jobs(state: &AppState) -> bool {
    state.jobs_may(crate::jobs::admin_ops::JobsPerm::View)
}

#[cfg(not(feature = "jobs-postgres"))]
fn can_view_jobs(_: &AppState) -> bool {
    false
}

/// The hidden CSRF field for this request's token; empty outside a request.
pub(crate) fn csrf_input_for(csrf_token: &str) -> String {
    if csrf_token.is_empty() {
        String::new()
    } else {
        crate::forms::csrf::csrf_input_html(csrf_token)
    }
}

/// The hidden CSRF field for the current request.
pub(crate) fn current_csrf_input() -> String {
    csrf_input_for(&super::session::current_csrf_token().unwrap_or_default())
}

/// The admin index URL. A nested router's `/` answers `<prefix>`, not
/// `<prefix>/`, so the link carries no trailing slash; `/` at the root.
pub(crate) fn admin_home(prefix: &str) -> &str {
    match prefix.trim_end_matches('/') {
        "" => "/",
        home => home,
    }
}

/// As [`chrome_context`] but takes an explicit `Option<&AdminSession>`.
/// Used by tests and any path that has the session in hand directly
/// (without going through the task-local). #253 slice B.
pub(crate) fn chrome_context_with_session(
    state: &AppState,
    active_table: Option<&str>,
    session: Option<&super::session::AdminSession>,
) -> serde_json::Value {
    let admin_title = state.config.title.as_deref().unwrap_or("Rustango Admin");
    let brand_name = state.config.brand_name.as_deref().unwrap_or(admin_title);
    let brand_tagline = state
        .config
        .brand_tagline
        .as_deref()
        .or(state.config.subtitle.as_deref());
    // #1395 — every admin template's POST form renders `csrf_input`, and
    // this is the one place all of them get their variables from. The
    // token comes from the request-scoped task-local installed by
    // `csrf_context`; outside a request there is none, and the empty
    // string is the honest value. That case is a hand-rendered page or a
    // test, neither of which submits anything — and enforcement never
    // depends on the template, because `CsrfLayer` rejects an unsafe
    // request whatever was rendered.
    let csrf_token = super::session::current_csrf_token().unwrap_or_default();
    let csrf_input = csrf_input_for(&csrf_token);

    let sidebar = sidebar_context(state, active_table);
    let framework_open = sidebar.iter().any(|g| {
        g["framework"] == true
            && g["models"]
                .as_array()
                .is_some_and(|ms| ms.iter().any(|m| m["active"] == true))
    });
    // A runtime table is reached from the page that lists them all.
    #[cfg(feature = "_dynmodels")]
    let lister = state
        .runtime
        .lister()
        .filter(|m| state.is_visible(m.table))
        .map(|m| serde_json::json!({ "table": m.table, "label": m.display_label_plural() }));
    #[cfg(not(feature = "_dynmodels"))]
    let lister = serde_json::Value::Null;
    let mut ctx = serde_json::json!({
        "csrf_token": csrf_token,
        "csrf_input": csrf_input,
        "sidebar_groups": sidebar,
        // The framework tables stay folded unless the page is one of them.
        "sidebar_framework_open": framework_open,
        "active_table": active_table.unwrap_or(""),
        "lister": lister,
        "admin_title": admin_title,
        "admin_subtitle": state.config.subtitle.as_deref(),
        "brand_name": brand_name,
        "brand_tagline": brand_tagline,
        "brand_logo_url": state.config.brand_logo_url.as_deref(),
        "brand_favicon_url": state.config.brand_favicon_url.as_deref(),
        "theme_mode": state.config.theme_mode.as_deref().unwrap_or("auto"),
        "tenant_brand_css": state.config.tenant_brand_css.as_deref(),
        // The toast a write's redirect asked for.
        "notice": super::notice::current().map(super::notice::Notice::view),
        // v0.27.8 (#78) — impersonation banner. Templates render
        // an unmissable warning when this is non-null so the
        // operator can't accidentally mutate tenant data while
        // forgetting they're impersonating.
        "impersonated_by_operator_id": state.config.impersonated_by,
        // v0.27.9 (#59) — URL prefix the admin Router is mounted
        // under. Templates use `{{ admin_prefix }}{{ audit_url }}` etc.
        // so hrefs resolve correctly regardless of mount path.
        "admin_prefix": &state.config.admin_prefix,
        "admin_home": admin_home(&state.config.admin_prefix),
        // v0.30.19 — URL prefix for embedded static assets
        // (logo + favicon). Templates use {{ static_url }}/icon.png
        // for favicons.
        "static_url": &state.config.static_url,
        // Audit-log path suffix. Threaded from
        // `RouteConfig::audit_url`; default `/__audit` for
        // standalone admins. Templates compose the full
        // audit URL as `{{ admin_prefix }}{{ audit_url }}`.
        "audit_url": &state.config.audit_url,
        // Hides the Activity links from users the feed would refuse.
        "can_view_audit": state.audit_reader().is_some(),
        // The Jobs page link, for a holder of `rustango_jobs.view`.
        "can_view_jobs": can_view_jobs(state),
        // v0.28.2 (#77) — sidebar "Change password" link target.
        // Threaded from the tenant admin's RouteConfig.
        "change_password_url": state.config.change_password_url.clone().or_else(|| {
            state.config.session_secret.as_ref()
                .map(|_| format!("{}/account/password", state.config.admin_prefix))
        }),
        // Set only for a user who may decide sign-ups.
        "pending_signups_url": state.config.pending_signups_url.as_deref(),
        // Sidebar Logout POST target. Defaults to `{admin_prefix}/logout`
        // (the bare admin's own route); the tenant admin overrides it to
        // its RouteConfig logout_url (handled at the tenancy layer), so
        // the button doesn't POST to a non-existent `{prefix}/logout`.
        "logout_url": state.config.logout_url.clone().unwrap_or_else(
            || format!("{}/logout", state.config.admin_prefix)
        ),
        // #253 — Logout button visibility. The bare admin's
        // session middleware redirects unauthenticated requests to
        // `/login`, so by the time chrome renders we know any
        // visitor is logged in. Templates show the button when
        // `session_user` is non-null. Tenancy admins thread their
        // own session info through a parallel path; this signal is
        // only set when the bare admin's `with_session_auth` is on.
        // #253 slice B — per-user chrome info. When a request-bound
        // `AdminSession` is available the sidebar renders "Signed in
        // as <username>" + the (superuser) badge. When session auth
        // is configured but no session was threaded (e.g. older
        // callers using the bare `chrome_context`), fall back to
        // just `authenticated: true` so the Logout button still
        // renders.
        "session_user": match (session, state.config.session_secret.is_some()) {
            (Some(s), _) => serde_json::json!({
                "authenticated": true,
                "username": s.username,
                // The sidebar avatar's letter.
                "initial": s.username.chars().next().map(|c| c.to_uppercase().to_string()),
                "is_superuser": s.is_superuser,
                "impersonated_by": s.impersonated_by,
            }),
            (None, true) => serde_json::json!({ "authenticated": true }),
            (None, false) => serde_json::Value::Null,
        },
    });
    crate::styles::insert_vars(
        &mut ctx,
        crate::styles::linked_vars(&state.config.static_url),
    );
    ctx
}

/// Build the sidebar context — every visible model the admin exposes,
/// grouped by app label. Pass `active_table` so the matching link
/// gets `class="active"`.
///
/// Sidebar shape mirrors the operator console's left rail
/// (`tenancy/templates/op_layout.html`) so tenant operators see a
/// consistent navigation surface across both consoles.
pub(crate) fn sidebar_context(
    state: &AppState,
    active_table: Option<&str>,
) -> Vec<serde_json::Value> {
    let mut folded = false;
    #[cfg_attr(not(feature = "_dynmodels"), allow(unused_mut))]
    let mut groups: Vec<serde_json::Value> = app_groups(state)
        .into_iter()
        .map(|g| {
            // Framework groups sort last; the first one opens the fold.
            let fold_start = g.framework && !folded;
            folded |= g.framework;
            let models: Vec<serde_json::Value> = g
                .models
                .into_iter()
                .map(|e| {
                    serde_json::json!({
                        "name": e.schema.name,
                        // As the home page names it.
                        "label": e.schema.display_label_plural(),
                        "table": e.schema.table,
                        "active": active_table == Some(e.schema.table),
                    })
                })
                .collect();
            serde_json::json!({
                "app": g.label,
                "framework": g.framework,
                "fold_start": fold_start,
                "models": models,
            })
        })
        .collect();
    #[cfg(feature = "_dynmodels")]
    state.runtime.list_in(&mut groups, state, active_table);
    groups
}

/// One app's visible models, for the sidebar and the home page.
pub(crate) struct AppGroup {
    pub(crate) label: String,
    /// Models the framework ships (auth, audit, media…), shown folded.
    pub(crate) framework: bool,
    pub(crate) models: Vec<&'static ModelEntry>,
}

/// Visible models by app label, sorted by name: the project's apps first
/// ("Project" last among them), then the framework's.
pub(crate) fn app_groups(state: &AppState) -> Vec<AppGroup> {
    let mut entries: Vec<&'static ModelEntry> = inventory_entries_dedup_by_table()
        .into_iter()
        .filter(|e| state.has_page(e.schema.table, ""))
        .collect();
    entries.sort_by_key(|e| e.schema.name);

    let mut by_app: indexmap::IndexMap<(bool, String), Vec<&'static ModelEntry>> =
        indexmap::IndexMap::new();
    for e in entries {
        let label = e
            .resolved_app_label()
            .map_or("Project", super::app_heading::heading_of)
            .to_owned();
        let framework = e.module_path.starts_with("rustango::");
        by_app.entry((framework, label)).or_default().push(e);
    }
    let mut groups: Vec<AppGroup> = by_app
        .into_iter()
        .map(|((framework, label), models)| AppGroup {
            label,
            framework,
            models,
        })
        .collect();
    groups.sort_by(|a, b| {
        a.framework
            .cmp(&b.framework)
            .then_with(|| match (a.label.as_str(), b.label.as_str()) {
                ("Project", "Project") => std::cmp::Ordering::Equal,
                ("Project", _) => std::cmp::Ordering::Greater,
                (_, "Project") => std::cmp::Ordering::Less,
                _ => a.label.cmp(&b.label),
            })
    });
    groups
}

/// Resolve `table` to a `ModelSchema`, or the 404 / 403 [`AppState::hidden`] picks.
/// Folds the `lookup_model(...).ok_or(AdminError::TableNotFound { table })`
/// pattern repeated across every CRUD handler (issue #562). Takes
/// `table` by reference so the caller can keep ownership for further
/// use; the error variant clones internally on the not-found path.
///
/// Use this from any admin handler that needs the model + the standard
/// 404 fallthrough. Handlers that also need the PK use
/// [`resolve_model_and_pk`] instead.
pub(crate) fn resolve_model(
    state: &AppState,
    table: &str,
) -> Result<&'static ModelSchema, crate::admin::errors::AdminError> {
    lookup_model(state, table).ok_or_else(|| {
        if crate::core::table_policy::admin_generic(table) {
            state.hidden(table)
        } else {
            // Closed to everyone: no codename would open it.
            crate::admin::errors::AdminError::TableNotFound {
                table: table.to_owned(),
            }
        }
    })
}

/// Resolve `table` to a `ModelSchema` and parse `pk_raw` against the
/// model's primary-key field. Folds the second prologue pattern that
/// recurs across every detail/edit/delete handler:
///
/// ```ignore
/// let model = lookup_model(&state, &table).ok_or(AdminError::TableNotFound { ... })?;
/// let pk_field = model.primary_key().ok_or_else(|| AdminError::Internal(...))?;
/// let pk_value = forms::parse_pk_string(pk_field, &pk_raw).map_err(AdminError::Form)?;
/// ```
///
/// Issue #562. Returns the model, the PK `FieldSchema`, and the parsed
/// `SqlValue` ready to bind in a `WHERE pk = ?` clause.
pub(crate) async fn resolve_model_and_pk(
    state: &AppState,
    table: &str,
    pk_raw: &str,
) -> Result<
    (
        &'static ModelSchema,
        &'static crate::core::FieldSchema,
        crate::core::SqlValue,
    ),
    crate::admin::errors::AdminError,
> {
    let model = resolve_model(state, table)?;
    let pk_field = primary_key_or_internal(model)?;
    let pk_value = parse_pk(state, model, pk_field, pk_raw).await?;
    Ok((model, pk_field, pk_value))
}

/// Parse a URL key and bind it as the row stores it (a SQLite UUID key
/// may be TEXT, not the BLOB a parsed `Uuid` binds as).
pub(crate) async fn parse_pk(
    state: &AppState,
    model: &'static ModelSchema,
    pk_field: &'static crate::core::FieldSchema,
    pk_raw: &str,
) -> Result<crate::core::SqlValue, crate::admin::errors::AdminError> {
    let key = crate::forms::parse_pk_string(pk_field, pk_raw)
        .map_err(crate::admin::errors::AdminError::Form)?;
    crate::sql::stored_key(&state.pool, model, pk_field, key, pk_raw)
        .await?
        .ok_or_else(|| crate::admin::errors::AdminError::RowNotFound {
            table: model.table.to_owned(),
            pk: pk_raw.to_owned(),
        })
}

/// [`parse_pk`] for many keys of `field`; a key that does not parse, or
/// names more than one row, is dropped.
pub(crate) async fn parse_keys<'r>(
    state: &AppState,
    model: &'static ModelSchema,
    field: &'static crate::core::FieldSchema,
    raws: impl IntoIterator<Item = &'r str>,
) -> Result<Vec<(&'r str, crate::core::SqlValue)>, crate::sql::ExecError> {
    let parsed: Vec<_> = raws
        .into_iter()
        .filter_map(|raw| Some((crate::forms::parse_pk_string(field, raw).ok()?, raw)))
        .collect();
    let raws: Vec<&'r str> = parsed.iter().map(|(_, raw)| *raw).collect();
    let keys = crate::sql::stored_keys(&state.pool, model, field, parsed).await?;
    Ok(raws
        .into_iter()
        .zip(keys)
        .filter_map(|(raw, k)| Some((raw, k?)))
        .collect())
}

/// Return the model's `#[rustango(admin(...))]` block, falling back to
/// [`crate::core::AdminConfig::DEFAULT`] when none is declared. Folds
/// the third prologue pattern that recurs across every list / detail /
/// create / update / delete handler:
///
/// ```ignore
/// let admin_cfg = model
///     .admin
///     .copied()
///     .unwrap_or(crate::core::AdminConfig::DEFAULT);
/// ```
///
/// Issue #562 (admin CRUD-handler prologue dedup).
#[must_use]
pub(crate) fn admin_config_or_default(model: &'static ModelSchema) -> crate::core::AdminConfig {
    model
        .admin
        .copied()
        .unwrap_or(crate::core::AdminConfig::DEFAULT)
}

/// Columns `?q=` searches, for the list and autocomplete alike:
/// `search_fields` when set, else the searchable fields. Never a secret (#2228).
/// "Secret" is [`is_secret_field`].
#[must_use]
pub(crate) fn search_columns(
    model: &'static ModelSchema,
    admin_cfg: &crate::core::AdminConfig,
) -> Vec<&'static str> {
    let fields: Vec<&'static FieldSchema> = if admin_cfg.search_fields.is_empty() {
        model.searchable_fields().collect()
    } else {
        admin_cfg
            .search_fields
            .iter()
            .filter_map(|name| model.field(name))
            .collect()
    };
    fields
        .into_iter()
        .filter(|f| !is_secret_field(admin_cfg, f))
        .map(|f| f.column)
        .collect()
}

/// `true` when the list may filter on `field` from the URL: a
/// `list_filter`, displayed or FK column, or an inline's parent pin.
/// Never a secret, so a URL cannot probe its value (#2031).
/// Every FK column is allowed on purpose: inline and facet links filter on it.
#[must_use]
pub(crate) fn url_filterable(
    model: &'static ModelSchema,
    admin_cfg: &crate::core::AdminConfig,
    field: &FieldSchema,
) -> bool {
    if is_secret_field(admin_cfg, field) {
        return false;
    }
    let named = |names: &[&str]| names.contains(&field.name);
    named(admin_cfg.list_filter)
        || named(admin_cfg.list_display)
        || admin_cfg.list_display.is_empty()
        || field.relation.is_some()
        || super::inlines::is_parent_pin(model.table, field.column)
}

/// A secret column's list/detail cell: whether it is set, never the value.
pub(crate) fn render_secret_cell(row: &serde_json::Value, field: &FieldSchema) -> String {
    render_secret_value(row.get(field.name))
}

/// [`render_secret_cell`] for an already-read value.
pub(crate) fn render_secret_value(value: Option<&serde_json::Value>) -> String {
    let set = value
        .and_then(serde_json::Value::as_str)
        .is_some_and(|v| !v.is_empty());
    if set {
        format!("<em>{SECRET_SET}</em>")
    } else {
        "<em>not set</em>".to_owned()
    }
}

/// Whether `field` is an FK that stores a secret of its target, such as a
/// session's token: the stored value is then no text to show.
pub(crate) fn stores_secret_key(field: &FieldSchema) -> bool {
    field
        .fk_target()
        .is_some_and(|(target, key)| is_secret_field(&admin_config_or_default(target), key))
}

/// Resolve the model's primary-key `FieldSchema`, mapping the
/// `Option::None` no-PK case to [`AdminError::Internal`]. Folds the
/// fourth prologue pattern that recurs across every detail / create /
/// update / delete handler that doesn't go through
/// [`resolve_model_and_pk`] (because they don't have a `pk_raw` to
/// parse — e.g. list endpoints that just need to know the PK column
/// name for ordering).
///
/// ```ignore
/// let pk_field = model.primary_key().ok_or_else(|| {
///     AdminError::Internal(format!("model `{}` has no primary key", model.name))
/// })?;
/// ```
///
/// Issue #562 (admin CRUD-handler prologue dedup).
pub(crate) fn primary_key_or_internal(
    model: &'static ModelSchema,
) -> Result<&'static crate::core::FieldSchema, crate::admin::errors::AdminError> {
    model.primary_key().ok_or_else(|| {
        crate::admin::errors::AdminError::Internal(format!(
            "model `{}` has no primary key",
            model.name
        ))
    })
}

/// Resolve `table` to a `ModelSchema`, but only if the admin is configured
/// to expose it. A model that exists but is filtered out via `show_only`
/// returns `None` here, which surfaces to users as a 404 — same response
/// as a genuinely missing table. So does one with pages of its own: every
/// generic page, picker, inline and link asks here.
pub(crate) fn lookup_model(state: &AppState, table: &str) -> Option<&'static ModelSchema> {
    if !state.is_visible(table) || !crate::core::table_policy::admin_generic(table) {
        return None;
    }
    let schema = served_entry(table).map(|e| e.schema);
    #[cfg(feature = "_dynmodels")]
    let schema = schema.or_else(|| state.runtime.model(table));
    schema
}

/// The entry the admin renders for `table`: its owner.
pub(crate) fn served_entry(table: &str) -> Option<&'static ModelEntry> {
    ModelEntry::for_table(table)
}

/// An FK / O2O column whose cell shows the target's display name.
pub(crate) struct FkDisplay {
    pub(crate) field: &'static FieldSchema,
    /// The relation's `to`, the key [`FkMap`] uses.
    pub(crate) to: &'static str,
    pub(crate) target: &'static ModelSchema,
    pub(crate) on: &'static str,
    pub(crate) display_field: &'static FieldSchema,
}

impl FkDisplay {
    /// The target's pk field when the FK stores another column; `None` when
    /// the stored value is the pk itself.
    pub(crate) fn other_pk(&self) -> Option<&'static FieldSchema> {
        self.target.primary_key().filter(|pk| pk.column != self.on)
    }
}

/// The FK columns of `model` that show a name: the target is visible,
/// has a display field, and `list_select_related` lets it join.
pub(crate) fn fk_display_targets(state: &AppState, model: &'static ModelSchema) -> Vec<FkDisplay> {
    let admin_cfg = admin_config_or_default(model);
    let whitelist: Option<&'static [&'static str]> = match admin_cfg.list_select_related {
        crate::core::ListSelectRelated::None => return Vec::new(),
        crate::core::ListSelectRelated::Only(names) => Some(names),
        _ => None,
    };
    model
        .scalar_fields()
        .filter(|f| whitelist.map_or(true, |allowed| allowed.contains(&f.name)))
        .filter_map(|field| {
            let (to, on) = match field.relation? {
                Relation::Fk { to, on } | Relation::O2O { to, on } => (to, on),
            };
            let target = lookup_model(state, to)?;
            Some(FkDisplay {
                field,
                to,
                target,
                on,
                display_field: label_field(target)?,
            })
        })
        .collect()
}

/// Build one [`Join`] per [`fk_display_targets`] entry. The join's
/// `project` carries only the target's display column.
///
/// `list_select_related` lets operators opt out of specific FK
/// joins (`ListSelectRelated::None` for "no joins";
/// `ListSelectRelated::Only(&[...])` for a whitelist).
///
/// A target row outside its own queryset hooks joins nothing, so its
/// display name stays hidden (#2080). A target with a "view" hook is not
/// joined: its names go through the hook instead (#2267).
pub(crate) fn build_fk_joins(
    state: &AppState,
    model: &'static ModelSchema,
    parts: &axum::http::request::Parts,
) -> Vec<Join> {
    fk_display_targets(state, model)
        .into_iter()
        .filter(|t| !crate::auth::object_permissions::has_hook(t.target.table, "view"))
        .map(|t| {
            // `field.name` is a valid SQL identifier and unique within
            // the model (it's a Rust struct field), so it makes a
            // clean alias.
            let alias = t.field.name;
            Join {
                target: t.target,
                alias,
                kind: crate::core::JoinKind::Left,
                // Bare scope columns in the ON resolve to the joined alias.
                on: super::queryset_hooks::RowScope::of(t.target, parts).constrain(
                    crate::core::WhereExpr::ExprCompare {
                        lhs: crate::core::Expr::AliasedColumn {
                            alias: model.table,
                            column: t.field.column,
                        },
                        op: crate::core::Op::Eq,
                        rhs: crate::core::Expr::AliasedColumn {
                            alias,
                            column: t.on,
                        },
                    },
                ),
                project: vec![t.display_field.column],
            }
        })
        .collect()
}

/// A list page's URL: its base path plus the filter state as query
/// pairs. Every link on the page derives from one value, so a pager,
/// facet or date link cannot keep a different subset (#1916).
#[derive(Clone, Debug)]
pub(crate) struct ListQuery {
    base: String,
    params: Vec<(String, String)>,
}

impl ListQuery {
    /// `base` is the full path, admin prefix included.
    pub(crate) fn new(base: String) -> Self {
        Self {
            base,
            params: Vec::new(),
        }
    }

    pub(crate) fn push(&mut self, key: impl Into<String>, value: impl Into<String>) {
        self.params.push((key.into(), value.into()));
    }

    /// A copy without `keys`.
    #[must_use]
    pub(crate) fn without(&self, keys: &[&str]) -> Self {
        Self {
            base: self.base.clone(),
            params: self
                .params
                .iter()
                .filter(|(k, _)| !keys.contains(&k.as_str()))
                .cloned()
                .collect(),
        }
    }

    /// This query with `key=value` added.
    #[must_use]
    pub(crate) fn with(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.push(key, value);
        self
    }

    /// This query at `page`, the first one unsaid.
    #[must_use]
    pub(crate) fn with_page(&self, page: i64) -> Self {
        let mut out = self.clone();
        if page > 1 {
            out.push("page", page.to_string());
        }
        out
    }

    pub(crate) fn pairs(&self) -> &[(String, String)] {
        &self.params
    }

    pub(crate) fn url(&self) -> String {
        if self.params.is_empty() {
            return self.base.clone();
        }
        format!("{}?{}", self.base, &self.suffix()[1..])
    }

    /// `&k=v…` for templates that write `?page=N` themselves.
    pub(crate) fn suffix(&self) -> String {
        let mut out = String::new();
        for (k, v) in &self.params {
            out.push('&');
            out.push_str(&url_encode(k));
            out.push('=');
            out.push_str(&url_encode(v));
        }
        out
    }
}

// #806 — was a byte-identical copy of `crate::http::url_codec::url_encode`;
// route through the canonical codec.
use crate::http::url_codec::url_encode;

/// `pk` as the `{pk}` segment of a row's URL. A key spelled like one of the
/// admin's own pages (`/{table}/new`) gets its first letter escaped too: the
/// router then reads it as a key.
pub(crate) fn pk_segment(pk: &str) -> String {
    let own_page = pk == super::urls::CREATE_SEGMENT || pk.starts_with("__");
    match pk.chars().next().filter(|_| own_page) {
        Some(first) => format!("%{:02X}{}", u32::from(first), url_encode(&pk[1..])),
        None => url_encode(pk),
    }
}

/// Walk a row set produced with `joins` set, and for each row build the
/// `(target_table, source_value_string) → display_html` map entry. Tri-
/// dialect: takes a `Vec<serde_json::Value>` (one row per Value), uses
/// the dialect-agnostic `*_json` reader companions. Rows where the
/// joined display value is `NULL` (LEFT JOIN miss) are skipped so the
/// cell renderer falls back to the raw value.
pub(crate) fn fk_map_from_joined_rows_json(
    state: &AppState,
    model: &'static ModelSchema,
    rows: &[serde_json::Value],
) -> FkMap {
    let mut map = FkMap::default();
    for t in fk_display_targets(state, model) {
        let other_pk = t.other_pk();
        for row in rows {
            let Some(source) = render::read_value_as_string_json(row, t.field) else {
                continue;
            };
            let Some(display) =
                render::read_joined_value_as_html_json(row, t.field.name, t.display_field)
            else {
                continue;
            };
            // An FK on another column learns the pk from a lookup instead.
            let pk = other_pk.is_none().then(|| source.clone());
            map.insert(t.to, source, FkName { display, pk });
        }
    }
    map
}

/// v0.37 — JSON-bridge counterpart of [`render_cell`]. Same FK-link
/// resolution logic, but reads the row through `serde_json::Value`
/// so it compiles + runs against any backend.
pub(crate) fn render_cell_json(
    row: &serde_json::Value,
    field: &FieldSchema,
    fk_map: &FkMap,
    admin_prefix: &str,
) -> String {
    if let Some(rel) = field.relation {
        let to = match rel {
            Relation::Fk { to, .. } | Relation::O2O { to, .. } => to,
        };
        let Some(raw_value) = render::read_value_as_string_json(row, field) else {
            return render::NULL_HTML.to_owned();
        };
        return match fk_map.get(to, &raw_value) {
            Some(FkName {
                display,
                pk: Some(pk),
            }) => format!(
                r#"<a href="{prefix}/{to_esc}/{pk}">{display}</a>"#,
                prefix = render::escape(admin_prefix),
                to_esc = render::escape(to),
                pk = pk_segment(pk),
            ),
            Some(FkName { display, pk: None }) => display.clone(),
            None if stores_secret_key(field) => {
                render_secret_value(Some(&serde_json::Value::String(raw_value)))
            }
            None => render::escape(&raw_value),
        };
    }
    render::render_value_json(row, field)
}

/// A new form preselects the model default; only a nullable bool can
/// show "false" apart from blank (NULL).
fn new_form_bool_value(f: &FieldSchema) -> &'static str {
    match f.default.map(|d| d.trim_matches('\'').to_ascii_lowercase()) {
        Some(d) if d == "true" || d == "1" => "true",
        Some(d) if f.nullable && (d == "false" || d == "0") => "false",
        _ => "",
    }
}

/// Columns (of the form grid's six) a field's input spans: short values
/// share a row, long text takes the full width.
fn form_span(f: &FieldSchema) -> u8 {
    use crate::core::FieldType as T;
    if f.choices.is_some() || f.relation.is_some() {
        return 3;
    }
    match f.ty {
        T::String => match f.max_length {
            Some(n) if n <= 24 => 2,
            Some(n) if n <= 80 => 4,
            _ => 6,
        },
        T::Uuid => 3,
        T::I16 | T::I32 | T::I64 | T::F32 | T::F64 | T::Decimal | T::Bool => 2,
        T::Date | T::Time => 2,
        // A date and a time are cut off in a third of the row.
        T::DateTime => 3,
        _ => 6,
    }
}

/// The write a form makes: `pk_locked` is the edit form.
pub(crate) fn form_write(pk_locked: bool) -> crate::auth::object_permissions::AdminWrite {
    use crate::auth::object_permissions::AdminWrite;
    if pk_locked {
        AdminWrite::Change
    } else {
        AdminWrite::Add
    }
}

/// A `range` or `color` input has no empty state, so an untouched empty one
/// posts a value nobody chose.
pub(crate) fn always_posts(cfg: &crate::core::AdminConfig, field: &FieldSchema) -> bool {
    cfg.formfield_overrides
        .iter()
        .any(|(name, widget)| *name == field.name && matches!(*widget, "range" | "color"))
}

/// Whether `form` ticks the "No value" box of such a nullable `field`.
/// `prefix` is what its key starts with, an inline row's.
pub(crate) fn says_no_value(
    cfg: &crate::core::AdminConfig,
    field: &FieldSchema,
    form: &HashMap<String, String>,
    prefix: &str,
) -> bool {
    field.nullable
        && always_posts(cfg, field)
        && form.contains_key(&format!("{prefix}{}", render::empty_key(field)))
}

/// Whether `form` ticks the "Keep" box of such a `field`: its input could not
/// show the stored value, which stays. "No value" wins over it.
pub(crate) fn keeps_stored(
    cfg: &crate::core::AdminConfig,
    field: &FieldSchema,
    form: &HashMap<String, String>,
    prefix: &str,
) -> bool {
    always_posts(cfg, field)
        && form.contains_key(&format!("{prefix}{}", render::keep_key(field)))
        && !says_no_value(cfg, field, form, prefix)
}

/// The widget `formfield_overrides` names for `field`.
pub(crate) fn widget_override(
    cfg: &crate::core::AdminConfig,
    field: &FieldSchema,
) -> Option<&'static str> {
    cfg.formfield_overrides
        .iter()
        .find(|(name, _)| *name == field.name)
        .map(|(_, widget)| *widget)
}

/// Whether the form shows `f` without taking it: the server never reads it.
pub(crate) fn input_locked(
    f: &FieldSchema,
    locked: &crate::auth::object_permissions::LockedFields,
    pk_locked: bool,
) -> bool {
    f.auto || locked.contains(f.name) || (pk_locked && f.primary_key)
}

/// Render a create or edit form via `form.html`. `prefill` is keyed by
/// field name; `pk_locked` is edit mode; `inline_panels` are the editable
/// inlines (empty on create); `gfk_picker_cts` feed the ContentType picker
/// and `fk_choices` the foreign key selects.
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_form_with_inlines_and_picker(
    state: &AppState,
    model: &'static ModelSchema,
    prefill: Option<&HashMap<String, String>>,
    pk_locked: bool,
    refusal: Option<&super::form_refusal::FormRefusal>,
    inline_panels: Vec<super::inlines::InlineFormPanel>,
    gfk_picker_cts: &[crate::orm::contenttypes::ContentType],
    fk_choices: &FkChoices,
) -> String {
    // v0.31.1 (#5): respect `state.config.admin_prefix` instead of
    // hardcoding `/__admin`. Apps on the v0.29+ friendly default
    // (`/admin`) were getting form-action URLs that 404'd.
    let admin_prefix = state.config.admin_prefix.as_str();
    let (action, edit_pk) = if pk_locked {
        let pk_field = model.primary_key().expect("pk_locked requires a PK");
        let pk_value = prefill
            .and_then(|m| m.get(pk_field.name).cloned())
            .unwrap_or_default();
        (
            format!("{admin_prefix}/{}/{}", model.table, pk_segment(&pk_value)),
            Some(pk_value),
        )
    } else {
        (format!("{admin_prefix}/{}", model.table), None)
    };
    let title = if pk_locked {
        format!("Edit {}", model.display_label())
    } else {
        format!("New {}", model.display_label())
    };

    let admin_cfg = model
        .admin
        .copied()
        .unwrap_or(crate::core::AdminConfig::DEFAULT);
    let locked = state.locked_fields(model, form_write(pk_locked));

    // #244 — collect every `generic_fk(...)` `ct_column` so the row
    // closure can swap a raw integer input for a ContentType `<select>`
    // when that column is being rendered. Empty when the model has no
    // `generic_fk` declarations OR the caller didn't pre-load the CT
    // list — both cases fall through to `render_input`'s default.
    let gfk_ct_columns: std::collections::HashSet<&'static str> = if gfk_picker_cts.is_empty() {
        std::collections::HashSet::new()
    } else {
        model
            .generic_relations
            .iter()
            .map(|gr| gr.ct_column)
            .collect()
    };

    // A staff grant names a codename from a list, never free text.
    #[cfg(feature = "admin-staff")]
    let codename_picker = (crate::auth::grants::is_grant_table(model.table)
        == Some(crate::auth::grants::HolderKind::AdminUser))
    .then(|| state.codename_catalog());
    #[cfg(not(feature = "admin-staff"))]
    let codename_picker: Option<std::collections::BTreeSet<String>> = None;

    let row_for_field = |f: &'static FieldSchema| -> serde_json::Value {
        let is_secret = is_secret_field(&admin_cfg, f);
        let new_default = (prefill.is_none() && !pk_locked)
            .then(|| crate::forms::default_form_value(f))
            .flatten();
        let value = match prefill.and_then(|m| m.get(f.name)) {
            _ if is_secret => "",
            Some(v) => v.as_str(),
            None if prefill.is_none() && f.ty == crate::core::FieldType::Bool => {
                new_form_bool_value(f)
            }
            None => new_default.as_deref().unwrap_or(""),
        };
        // A blank create value takes the column default, so it may be left empty.
        let takes_default = !pk_locked && crate::forms::blank_takes_default(f, Some(""));
        let shown = crate::core::FieldSchema {
            blank: f.blank || takes_default,
            ..*f
        };
        let is_readonly_field = locked.contains(f.name);
        let hidden_note = locked
            .hidden_links
            .contains(&f.name)
            .then(|| super::runtime_links::note(f, pk_locked));
        // The plain-text twin of `extra`, without "required": the form marks
        // the optional fields instead.
        let note = if f.primary_key {
            "Primary key"
        } else if is_readonly_field {
            "Read-only"
        } else if is_secret && pk_locked {
            "Leave empty to keep"
        } else if f.auto {
            "Auto"
        } else if gfk_ct_columns.contains(f.column) {
            "Generic FK"
        } else {
            ""
        };
        let extra = if f.primary_key {
            " <small>(pk)</small>"
        } else if is_readonly_field {
            " <small>read-only</small>"
        } else if is_secret && pk_locked {
            " <small>leave empty to keep</small>"
        } else if f.auto {
            " <small>auto</small>"
        } else if gfk_ct_columns.contains(f.column) {
            " <small>generic FK</small>"
        } else if !f.nullable && !takes_default {
            " <small>required</small>"
        } else {
            ""
        };
        let lock_input = input_locked(f, &locked, pk_locked);
        // `formfield_overrides`: look up a per-field widget override
        // from the AdminConfig before dispatching to the FieldType
        // default. Unknown names fall back automatically —
        // `render_input_with_widget` logs the warning.
        let widget_override = widget_override(&admin_cfg, f);
        // #244 — swap raw integer input for a ContentType `<select>`
        // on fields named as a `generic_fk` ct_column.
        let mut input_html = if gfk_ct_columns.contains(f.column) {
            render::render_gfk_select(&shown, value, lock_input, gfk_picker_cts)
        } else if is_secret {
            // Required only on create: an empty edit keeps the stored value.
            render::render_secret_input(&shown, lock_input, !pk_locked)
        } else if let Some(known) = codename_picker.as_ref().filter(|_| f.column == "codename") {
            render::render_codename_picker(&shown, value, lock_input, known)
        } else {
            let fk = (!lock_input)
                .then(|| fk_choices.widget(admin_prefix, model, f, 1))
                .flatten();
            render::render_fk_input(&shown, value, lock_input, widget_override, f.name, fk)
        };
        if pk_locked && !lock_input {
            input_html.push_str(&render::keep_box(f, value, widget_override));
            // After a refused save, the mark of what was shown first.
            let again = refusal.and(prefill).map(|form| (form, ""));
            input_html.push_str(&super::shown::hidden_input(model, f, value, "", again));
        }
        // `raw_id_fields`: when the field is an FK / O2O and is named
        // in `admin.raw_id_fields`, append a magnifying-glass lookup
        // link that points at the target model's admin list view. It
        // lets the operator find the right PK to type without
        // scrolling through every option.
        if admin_cfg.raw_id_fields.iter().any(|n| *n == f.name) {
            if let Some(rel) = f.relation {
                let target_table = match rel {
                    crate::core::Relation::Fk { to, .. }
                    | crate::core::Relation::O2O { to, .. } => to,
                };
                let lookup_url = format!("{}/{}", admin_prefix, render::escape(target_table));
                use std::fmt::Write as _;
                let _ = write!(
                    input_html,
                    r#" <a class="raw-id-lookup" href="{lookup_url}" target="_blank" rel="noopener" title="Look up {label}">🔍</a>"#,
                    label = render::escape(f.display_label()),
                );
            }
        }
        if let Some(refusal) = refusal {
            let typed_secret =
                is_secret && prefill.is_some_and(|m| m.get(f.name).is_some_and(|v| !v.is_empty()));
            input_html = refusal.mark(input_html, f.name, f.name, typed_secret);
        }
        serde_json::json!({
            "name": f.name,
            "label": render::caption(f),
            "extra": extra,
            "note": note,
            // A plain checkbox has no empty state, so it is never "optional".
            "optional": note.is_empty()
                && (f.nullable || shown.blank)
                && !(f.ty == crate::core::FieldType::Bool && !f.nullable),
            "readonly": lock_input,
            "bool": f.ty == crate::core::FieldType::Bool && !f.nullable,
            "span": form_span(f),
            "input": input_html,
            // `help_text` — short caption rendered under the input.
            // `None` means no caption; the template treats it as
            // falsy and renders nothing.
            "help_text": hidden_note.or(f.help_text),
        })
    };

    let fieldsets_ctx: Vec<serde_json::Value> = FormLayout::of(model, &admin_cfg, pk_locked)
        .groups
        .into_iter()
        .map(|(title, fields)| {
            let rows: Vec<serde_json::Value> = fields.into_iter().map(row_for_field).collect();
            serde_json::json!({ "title": title, "rows": rows })
        })
        .collect();

    let inline_form_panels_ctx: Vec<serde_json::Value> = inline_panels
        .into_iter()
        .map(|p| serde_json::to_value(p).unwrap_or(serde_json::Value::Null))
        .collect();

    // `prepopulated_fields`: build the
    // `{ target_input_name: [source_input_name, …] }` map the
    // form.html JS reads to wire change events. We translate Rust
    // field names → HTML input `name=` (which == Rust field name in
    // rustango admin today — no `form_id-` prefix is applied to the
    // top-level form). Entries pointing at unknown fields are
    // silently dropped so a stale model attr can't break the form.
    let prepopulated_ctx: Vec<serde_json::Value> = admin_cfg
        .prepopulated_fields
        .iter()
        .filter_map(|p| {
            let target = model.field(p.target)?;
            // Skip target if it isn't editable on this form (auto, PK
            // locked on edit, or `editable = false`).
            if !target.editable || target.auto {
                return None;
            }
            let sources: Vec<&str> = p
                .sources
                .iter()
                .filter_map(|src| model.field(src).map(|f| f.name))
                .collect();
            if sources.is_empty() {
                return None;
            }
            Some(serde_json::json!({
                "target": target.name,
                "sources": sources,
            }))
        })
        .collect();

    let ctx = serde_json::json!({
        "model": {
            "name": model.name,
            "table": model.table,
            "label": model.display_label(),
            "label_plural": model.display_label_plural(),
        },
        "title": title,
        "action": action,
        "edit_pk_path": edit_pk.as_deref().map(pk_segment),
        "edit_pk": edit_pk,
        "error": refusal.map(|r| r.message.as_str()),
        "can_delete": pk_locked && state.can_delete(model.table),
        "can_add": state.can_add(model.table) && state.has_page(model.table, super::urls::CREATE_SEGMENT),
        "audit_tracked": model.audit_track.is_some(),
        "fieldsets": fieldsets_ctx,
        "inline_form_panels": inline_form_panels_ctx,
        "prepopulated_fields": prepopulated_ctx,
        // Only emit the slug script when not editing: stop
        // populating once the value is set, because a stored slug
        // usually wants to stay stable. The form has
        // a `prepopulated_active` flag the template can branch on.
        "prepopulated_active": !pk_locked && !prepopulated_ctx.is_empty(),
    });
    super::templates::render_with_chrome("form.html", ctx, chrome_context(state, Some(model.table)))
}

/// The fields the admin form renders, grouped by fieldset. The renderer
/// and both submit handlers read it, so a POST can only write what the
/// form shows.
pub(crate) struct FormLayout {
    /// `(fieldset title, fields)`; one untitled group without `fieldsets`.
    pub(crate) groups: Vec<(&'static str, Vec<&'static FieldSchema>)>,
}

impl FormLayout {
    /// `pk_locked` is the edit form, which shows auto fields read-only.
    pub(crate) fn of(
        model: &'static ModelSchema,
        admin_cfg: &crate::core::AdminConfig,
        pk_locked: bool,
    ) -> Self {
        // `editable = false` fields never render; auto fields only on edit.
        let visible = |f: &&'static FieldSchema| f.editable && (pk_locked || !f.auto);
        let groups = if admin_cfg.fieldsets.is_empty() {
            vec![("", model.scalar_fields().filter(visible).collect())]
        } else {
            admin_cfg
                .fieldsets
                .iter()
                .map(|set| {
                    let fields = set
                        .fields
                        .iter()
                        .filter_map(|name| model.field(name))
                        .filter(visible)
                        .collect();
                    (set.title, fields)
                })
                .collect()
        };
        Self { groups }
    }

    /// Scalar fields the form does not render; submit handlers skip them.
    /// Auto fields stay with the writers, which assign them server-side.
    pub(crate) fn unrendered(&self, model: &'static ModelSchema) -> Vec<&'static str> {
        model
            .scalar_fields()
            .filter(|f| {
                !f.auto
                    && !self
                        .groups
                        .iter()
                        .any(|(_, g)| g.iter().any(|r| r.name == f.name))
            })
            .map(|f| f.name)
            .collect()
    }
}

/// Required columns (NOT NULL, no default, not server-filled) the create
/// form leaves out, so every INSERT through it fails.
pub(crate) fn omitted_required_columns(model: &'static ModelSchema) -> Vec<&'static str> {
    // A derived-field hook may fill any column of its table.
    if super::derived_fields::has_hook(model.table) {
        return Vec::new();
    }
    let cfg = admin_config_or_default(model);
    let layout = FormLayout::of(model, &cfg, false);
    let omitted = layout.unrendered(model);
    model
        .scalar_fields()
        .filter(|f| {
            omitted.contains(&f.name)
                && !f.nullable
                && f.default.is_none()
                && f.generated_as.is_none()
                && f.editable
                && !cfg.readonly_fields.contains(&f.name)
        })
        .map(|f| f.name)
        .collect()
}

/// Refuse to build an admin whose create form for a served model can never
/// insert a row. `creates` names the tables this admin can add to.
///
/// # Panics
/// Naming the model and its omitted columns, as axum does for a bad route.
pub(crate) fn refuse_omitted_required_columns(creates: &dyn Fn(&str) -> bool) {
    let bad: Vec<String> = inventory_entries_dedup_by_table()
        .into_iter()
        .map(|e| e.schema)
        .filter(|m| creates(m.table))
        .filter_map(|m| {
            let cols = omitted_required_columns(m);
            (!cols.is_empty()).then(|| format!("{} ({})", m.name, cols.join(", ")))
        })
        .collect();
    assert!(
        bad.is_empty(),
        "admin fieldsets leave out required columns (NOT NULL, no default): {}; \
         add them to the fieldsets, give them a default, or make them nullable",
        bad.join("; ")
    );
}

#[cfg(test)]
mod tests {
    /// Home is the prefix itself, and `/` for an admin mounted at the root.
    #[test]
    fn admin_home_has_no_trailing_slash() {
        assert_eq!(super::admin_home(""), "/");
        assert_eq!(super::admin_home("/"), "/");
        assert_eq!(super::admin_home("/admin"), "/admin");
        assert_eq!(super::admin_home("/admin/"), "/admin");
    }

    use super::*;
    use crate::core::FieldType;

    /// Credential columns are secret without a `password` widget.
    #[test]
    fn credential_columns_are_secret_without_a_widget() {
        let cfg = crate::core::AdminConfig::DEFAULT;
        let named = |n| FieldSchema::new(n, n, FieldType::String);
        for n in [
            "password_hash",
            "database_url",
            "api_key",
            "reset_token",
            "client_secret",
            "passwd",
            "encryption_key",
        ] {
            assert!(is_secret_field(&cfg, &named(n)), "{n}");
        }
        assert!(!is_secret_field(&cfg, &named("username")));
        let mut flagged = named("recovery_codes");
        flagged.secret = Some(true);
        assert!(is_secret_field(&cfg, &flagged));
        let mut sealed = named("note");
        sealed.cast = Some(crate::core::FieldCast::Sealed);
        sealed.secret = Some(false);
        assert!(is_secret_field(&cfg, &sealed));
        let mut opted_out = named("share_token");
        opted_out.secret = Some(false);
        assert!(!is_secret_field(&cfg, &opted_out));
    }

    /// List and detail FK cells link under the mounted prefix (#1916).
    #[test]
    fn fk_cell_links_under_the_admin_prefix() {
        let mut f = FieldSchema::new("author", "author_id", FieldType::I64);
        f.relation = Some(Relation::Fk {
            to: "author",
            on: "id",
        });
        let row = serde_json::json!({ "author": 7 });
        let mut fk_map = FkMap::default();
        fk_map.insert(
            "author",
            "7".into(),
            FkName {
                display: "Ann".into(),
                pk: Some("7".into()),
            },
        );
        assert_eq!(
            render_cell_json(&row, &f, &fk_map, "/adm"),
            r#"<a href="/adm/author/7">Ann</a>"#
        );
    }

    #[test]
    fn new_form_bool_preselects_the_default() {
        let mut f = FieldSchema::new("flag", "flag", FieldType::Bool);
        f.nullable = true;
        f.default = Some("false");
        assert_eq!(new_form_bool_value(&f), "false");
        f.default = Some("0");
        assert_eq!(new_form_bool_value(&f), "false");
        f.default = None;
        assert_eq!(new_form_bool_value(&f), "");
        f.default = Some("TRUE");
        assert_eq!(new_form_bool_value(&f), "true");
        f.nullable = false;
        f.default = Some("false");
        assert_eq!(new_form_bool_value(&f), "");
    }

    #[test]
    fn list_query_drops_and_adds_keys() {
        let mut q = ListQuery::new("/adm/t".into());
        q.push("q", "a b");
        q.push("year", "2024");
        assert_eq!(q.url(), "/adm/t?q=a%20b&year=2024");
        assert_eq!(q.without(&["q", "year"]).url(), "/adm/t");
        assert_eq!(q.without(&["year"]).with("k", "v").suffix(), "&q=a%20b&k=v");
    }
}
