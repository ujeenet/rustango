//! Admin-side audit handlers and helpers:
//!
//! * `audit_log_view`: `GET /__audit`, the cross-row activity feed.
//! * `audit_cleanup_submit`: `POST /__audit/cleanup` retention.
//! * `admin_audit_entry`: snapshot-shaped entry for create.
//! * `admin_audit_diff_entry`: diff-shaped entry for update.
//!
//! An `audit(...)` model's create or edit writes its entry in the
//! data write's transaction.

use std::collections::HashMap;

use axum::extract::Query;
use axum::response::{Html, IntoResponse, Redirect, Response};
use serde_json::Value;

use super::errors::AdminError;
use super::helpers::{chrome_context, ListQuery};
use super::render;
use super::templates::render_with_chrome;
use super::urls::AppState;
use super::views::{fetch_capped_facet, FacetRow};
use crate::orm::audit::AuditPerm;
use crate::sql::row_total::{CountCap, RowTotal};

/// Page size for the `/__audit` activity feed. Matches the per-table
/// admin list views (50 by default).
const AUDIT_PAGE_SIZE: i64 = 50;

/// Audit entries a row's detail page shows; the feed has the rest.
pub(crate) const DETAIL_ROWS: i64 = 20;

/// Cap on facet values rendered per column on `/__audit`. Same knob as
/// `FACET_TRUNCATE` in the per-table list views. Opt out for one column
/// with `?facet_show_all=<col>`.
const AUDIT_FACET_TRUNCATE: usize = 15;

/// Most facet values `?facet_show_all=<col>` reads: `source` names every
/// user who ever wrote, so it is unbounded.
const AUDIT_FACET_SHOW_ALL_CAP: usize = 200;

/// Read access to the audit feed. Only [`AppState::audit_reader`] builds
/// one, so every admin read of the log goes through the permission gate.
pub(crate) struct AuditReader<'a> {
    pool: &'a crate::sql::Pool,
    /// Tables whose rows the user may see. `None` = every table.
    tables: Option<Vec<String>>,
}

impl AuditReader<'_> {
    pub(crate) async fn list(
        &self,
        filter: &crate::orm::audit::AuditFilter,
        page_size: i64,
        offset: i64,
    ) -> Result<Vec<crate::orm::audit::AuditEntry>, crate::sql::ExecError> {
        crate::orm::audit::list_in(self.pool, filter, self.tables.as_deref(), page_size, offset)
            .await
    }

    /// Bounded by `cap`, so a big log is never scanned in full.
    pub(crate) async fn count(
        &self,
        filter: &crate::orm::audit::AuditFilter,
        cap: CountCap,
    ) -> Result<RowTotal, crate::sql::ExecError> {
        let limit = Some(cap.probe_limit());
        let n =
            crate::orm::audit::count_in(self.pool, filter, self.tables.as_deref(), limit).await?;
        Ok(cap.total(n))
    }

    /// The newest `limit` entries of one row's history. The caller already
    /// checked `{table}.view` and the row's scope and `view` hook.
    pub(crate) async fn recent_for_entity(
        &self,
        table: &str,
        pk: &str,
        limit: i64,
    ) -> Result<Vec<crate::orm::audit::AuditEntry>, crate::sql::ExecError> {
        let filter = crate::orm::audit::AuditFilter {
            entity_table: Some(table.to_owned()),
            entity_pk: Some(pk.to_owned()),
            ..Default::default()
        };
        crate::orm::audit::list_in(self.pool, &filter, None, limit, 0).await
    }

    /// `column`'s most used values, at most `limit + 1` of them plus
    /// `active` when it sits past the cut, and how many distinct values
    /// the column takes. Never reads every distinct value.
    pub(crate) async fn facet(
        &self,
        column: &str,
        limit: usize,
        active: Option<&str>,
    ) -> Result<(Vec<FacetRow>, usize), AdminError> {
        use crate::core::{Filter, Model as _, Op, SelectQuery, SqlValue, WhereExpr};
        let schema = crate::orm::audit::AuditLog::SCHEMA;
        let (Some(field), Some(table_field)) = (schema.field(column), schema.field("entity_table"))
        else {
            return Ok((Vec::new(), 0));
        };
        if self.tables.as_ref().is_some_and(Vec::is_empty) {
            return Ok((Vec::new(), 0));
        }
        let scope = |extra: Option<Filter>| {
            let tables = self.tables.as_ref().map(|t| {
                let list = t.iter().cloned().map(SqlValue::String).collect();
                Filter::new(table_field.column, Op::In, SqlValue::List(list))
            });
            SelectQuery {
                where_clause: WhereExpr::and_predicates(tables.into_iter().chain(extra).collect()),
                ..SelectQuery::new(schema)
            }
        };
        let own = active.map(|v| {
            scope(Some(Filter::new(
                field.column,
                Op::Eq,
                SqlValue::String(v.to_owned()),
            )))
        });
        fetch_capped_facet(self.pool, scope(None), (field, false), limit, own, |r| {
            active == Some(r.raw.as_str())
        })
        .await
    }
}

impl AuditReader<'_> {
    /// `column`'s values without counts, for a log past the count cap:
    /// operations from the enum, tables from the reader's scope, with the
    /// `runtime` ones no model registers. `None`
    /// for `source`, which only a scan could list.
    pub(crate) fn listed_values(
        &self,
        state: &AppState,
        column: &str,
        active: Option<&str>,
        runtime: &[String],
    ) -> Option<Vec<FacetRow>> {
        use crate::orm::audit::AuditOp;
        let mut values: Vec<String> = match column {
            "operation" => [
                AuditOp::Create,
                AuditOp::Update,
                AuditOp::Delete,
                AuditOp::SoftDelete,
                AuditOp::Restore,
                AuditOp::Action,
            ]
            .iter()
            .map(|op| op.as_str().to_owned())
            .collect(),
            "entity_table" => match &self.tables {
                Some(t) => t.clone(),
                // The list is cut after a few: people's own tables come first.
                None => runtime
                    .iter()
                    .map(String::as_str)
                    .chain(
                        super::helpers::inventory_entries_dedup_by_table()
                            .into_iter()
                            .map(|e| e.schema.table),
                    )
                    .filter(|t| state.is_visible(t))
                    .map(str::to_owned)
                    .collect(),
            },
            _ => return None,
        };
        if let Some(a) = active.filter(|a| !values.iter().any(|v| v == a)) {
            values.push(a.to_owned());
        }
        Some(values.into_iter().map(FacetRow::listed).collect())
    }
}

impl AppState {
    /// `None` unless the user is a superuser or holds [`AuditPerm::View`];
    /// then rows are limited to tables they hold `{table}.view` on.
    ///
    /// A table with a queryset or `view` hook is superuser-only in the feed:
    /// a deleted row's snapshot has no row left to re-scope per entry.
    pub(crate) fn audit_reader(&self) -> Option<AuditReader<'_>> {
        let tables = match self.grant.codenames() {
            None => None,
            Some(perms) if AuditPerm::View.held_by(|c| self.grant.has(c)) => Some(
                perms
                    .iter()
                    .filter_map(|c| c.strip_suffix(".view"))
                    .filter(|t| self.is_visible(t) && !row_limited(t))
                    .map(str::to_owned)
                    .collect(),
            ),
            Some(_) => return None,
        };
        Some(AuditReader {
            pool: &self.pool,
            tables,
        })
    }

    /// `true` for a superuser or a holder of [`AuditPerm::Delete`]; never
    /// for admin staff. Cleanup is not table-scoped: it trims every table's rows.
    pub(crate) fn can_clean_audit(&self) -> bool {
        !self.grant.is_staff() && AuditPerm::Delete.held_by(|c| self.grant.has(c))
    }
}

/// `true` when a hook narrows which of `table`'s rows a request may see.
fn row_limited(table: &str) -> bool {
    !super::queryset_hooks::for_table(table).is_empty()
        || crate::auth::object_permissions::has_hook(table, "view")
}

/// The feed's mounted path: `audit_url` is relative to the admin prefix.
fn audit_path(state: &AppState) -> String {
    format!("{}{}", state.config.admin_prefix, state.config.audit_url)
}

fn audit_forbidden(action: &'static str) -> AdminError {
    AdminError::Forbidden {
        table: "rustango_audit_log".to_owned(),
        action,
    }
}

/// `GET /__audit`: cross-row activity feed of `rustango_audit_log`,
/// newest first and paginated. Filters on `?entity_table=`,
/// `?entity_pk=`, `?operation=` and `?source=`. The right rail shows
/// distinct values, counts and toggle URLs, like `list_filter` does.
pub(crate) async fn audit_log_view(
    Query(params): Query<HashMap<String, String>>,
    state: AppState,
) -> Result<Html<String>, AdminError> {
    let reader = state
        .audit_reader()
        .ok_or_else(|| audit_forbidden("view"))?;
    let mut page = crate::query::list_params::parse_page(&params);
    let mut offset = crate::query::list_params::check_offset(
        crate::query::list_params::page_offset(page, AUDIT_PAGE_SIZE),
        super::views::ADMIN_MAX_OFFSET,
    )
    .map_err(|e| AdminError::BadRequest(e.to_string()))?;

    // Collect the active filters into an `AuditFilter` for the listing
    // helpers in `crate::orm::audit`. `entity_pk` is filterable (it drives
    // the "View full history" link on a row's detail page) but it is
    // not in the facet rail: per-PK cardinality is unbounded, so it
    // only shows up as an active-filter pill.
    let filter = crate::orm::audit::AuditFilter {
        entity_table: params
            .get("entity_table")
            .filter(|s| !s.is_empty())
            .cloned(),
        entity_pk: params.get("entity_pk").filter(|s| !s.is_empty()).cloned(),
        operation: params.get("operation").filter(|s| !s.is_empty()).cloned(),
        source: params.get("source").filter(|s| !s.is_empty()).cloned(),
    };
    // Stable ordering for the active-filter pill render + pager
    // extras builder below.
    let mut active_field_filters: Vec<(&'static str, String)> = Vec::new();
    for (col, val) in [
        ("entity_table", &filter.entity_table),
        ("entity_pk", &filter.entity_pk),
        ("operation", &filter.operation),
        ("source", &filter.source),
    ] {
        if let Some(v) = val.as_deref().filter(|s| !s.is_empty()) {
            active_field_filters.push((col, v.to_owned()));
        }
    }

    // Every feed link derives from this, prefix included.
    let mut feed_query = ListQuery::new(audit_path(&state));
    for (k, v) in &active_field_filters {
        feed_query.push(*k, v.clone());
    }

    // Count, page of rows and facet group-bys all go through the
    // helpers in `crate::orm::audit`, which render SQL per dialect, so this
    // view works on any supported backend.
    // Bounded: a page view reads at most `count_cap + 1` log rows to count.
    let count_cap = state.count_cap();
    let row_total = reader
        .count(&filter, count_cap)
        .await
        .unwrap_or(RowTotal::Exact(0));
    let total = row_total.shown();
    let capped = row_total.exact().is_none();
    // Rows went since the link was made: the last page, not an empty one.
    if !capped {
        page = page.min((total.max(1) - 1) / AUDIT_PAGE_SIZE + 1);
        offset = crate::query::list_params::page_offset(page, AUDIT_PAGE_SIZE);
    }
    // Past the cap there is no last page: one extra row tells "next".
    let fetch = if capped {
        AUDIT_PAGE_SIZE + 1
    } else {
        AUDIT_PAGE_SIZE
    };
    let mut entries = reader
        .list(&filter, fetch, offset)
        .await
        .unwrap_or_default();
    let has_next = capped && entries.len() as i64 > AUDIT_PAGE_SIZE;
    entries.truncate(usize::try_from(AUDIT_PAGE_SIZE).unwrap_or(usize::MAX));
    // Facets read the whole log, so they count only when it is under the cap.
    let facets_counted = if active_field_filters.is_empty() {
        !capped
    } else {
        let all = crate::orm::audit::AuditFilter::default();
        reader
            .count(&all, count_cap)
            .await
            .is_ok_and(|t| t.exact().is_some())
    };

    #[cfg(feature = "_dynmodels")]
    let runtime = if facets_counted {
        Vec::new()
    } else {
        super::runtime::names(&state)
    };
    #[cfg(not(feature = "_dynmodels"))]
    let runtime = Vec::new();

    // Distinct values and counts per facet. Always read from the
    // unfiltered table, so an operator can still reach any value.
    // Ordered by count, then alphabetically, for a stable render.
    let mut facets_ctx: Vec<Value> = Vec::new();
    let show_all_facet = params.get("facet_show_all").map(String::as_str);
    for col in ["entity_table", "operation", "source"] {
        let active_value = active_field_filters
            .iter()
            .find(|(k, _)| *k == col)
            .map(|(_, v)| v.as_str());
        let show_all = show_all_facet == Some(col);
        let cap = if show_all {
            AUDIT_FACET_SHOW_ALL_CAP
        } else {
            AUDIT_FACET_TRUNCATE
        };
        let (facet_rows, total_values) = if facets_counted {
            reader
                .facet(col, cap, active_value)
                .await
                .unwrap_or_default()
        } else {
            match reader.listed_values(&state, col, active_value, &runtime) {
                Some(rows) => {
                    let n = rows.len();
                    (rows, n)
                }
                // `source` names every writer: not listable without a scan.
                None => continue,
            }
        };
        let mut values: Vec<Value> = facet_rows
            .iter()
            .map(|FacetRow { raw, count, .. }| {
                let is_active = active_value.map(|v| v == raw).unwrap_or(false);
                let mut toggle = feed_query.without(&[col]);
                if !is_active {
                    toggle = toggle.with(col, raw.clone());
                }
                let url = toggle.url();
                serde_json::json!({
                    "raw": raw.clone(),
                    "display": render::escape(raw),
                    "count": count,
                    "active": is_active,
                    "toggle_url": url,
                })
            })
            .collect();
        if values.len() > cap {
            // The active value first, then the most used, `cap` in all.
            let (active, rest): (Vec<Value>, Vec<Value>) = values
                .into_iter()
                .partition(|v| v.get("active").and_then(Value::as_bool).unwrap_or(false));
            let room = cap.saturating_sub(active.len());
            values = active;
            values.extend(rest.into_iter().take(room));
        }
        let more_count = total_values.saturating_sub(values.len());
        let show_all_url = (more_count > 0 && !show_all)
            .then(|| feed_query.clone().with("facet_show_all", col).url());
        let title = match col {
            "entity_table" => "Model",
            "operation" => "Operation",
            "source" => "Source",
            other => other,
        };
        facets_ctx.push(serde_json::json!({
            "field": col,
            "title": title,
            "counted": facets_counted,
            "values": values,
            "more_count": more_count,
            "show_all_url": show_all_url,
        }));
    }

    let last_page = if capped {
        page
    } else if total == 0 {
        1
    } else {
        ((total - 1) / AUDIT_PAGE_SIZE) + 1
    };

    let entries_ctx: Vec<Value> = entries
        .iter()
        .map(|e| {
            // Use the configured prefix, not a hardcoded `/__admin`,
            // so "view this record" links work on any prefix.
            let admin_prefix = state.config.admin_prefix.as_str();
            let mut ctx = entry_ctx(e);
            ctx["detail_url"] = detail_url(admin_prefix, &e.entity_table, &e.entity_pk).into();
            ctx
        })
        .collect();

    // Pager URL preserves the active facets.
    let pager_extras = feed_query.suffix();

    let active_filters_ctx: Vec<Value> = active_field_filters
        .iter()
        .map(|(k, v)| serde_json::json!({ "key": k, "value": v }))
        .collect();

    let ctx = serde_json::json!({
        "total": total,
        "plural": if total == 1 { "" } else { "s" },
        "total_label": row_total.label(("audit entry", "audit entries")),
        "count_capped": capped,
        "has_next": has_next,
        "entries": entries_ctx,
        "facets": facets_ctx,
        "active_filters": active_filters_ctx,
        "page": page,
        "last_page": last_page,
        "pager_extras": pager_extras,
        "can_clean_audit": state.can_clean_audit(),
    });
    Ok(Html(render_with_chrome(
        "audit_log.html",
        ctx,
        chrome_context(&state, Some("__audit")),
    )))
}

/// `POST /__audit/cleanup`: apply a retention policy to the audit log.
/// The form's `mode` is `"older_than"` (the default) or `"keep_last"`,
/// with the matching numeric input. The cleanup emits its own audit
/// entry, so the trail records that it ran.
pub(crate) async fn audit_cleanup_submit(
    state: AppState,
    crate::http::Form(form): crate::http::Form<HashMap<String, String>>,
) -> Result<Response, AdminError> {
    if !state.can_clean_audit() {
        return Err(audit_forbidden("delete"));
    }
    let mode = form.get("mode").map(String::as_str).unwrap_or("older_than");
    let (_removed, changes) = match mode {
        "keep_last" => {
            let keep: i64 = form
                .get("keep")
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(50)
                .max(0);
            let removed = crate::orm::audit::cleanup_keep_last_n(&state.pool, keep)
                .await
                .unwrap_or_else(|e| {
                    tracing::warn!(target: "rustango::admin::audit",
                        error = %e, "cleanup_keep_last_n failed");
                    0
                });
            (
                removed,
                serde_json::json!({
                    ACTION_KEY: "audit_cleanup",
                    "mode": "keep_last",
                    "keep": keep,
                    "removed": removed,
                }),
            )
        }
        _ => {
            let days: i64 = form
                .get("days")
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(90)
                .max(0);
            let removed = crate::orm::audit::cleanup_older_than(&state.pool, days)
                .await
                .unwrap_or_else(|e| {
                    tracing::warn!(target: "rustango::admin::audit",
                        error = %e, "cleanup_older_than failed");
                    0
                });
            (
                removed,
                serde_json::json!({
                    ACTION_KEY: "audit_cleanup",
                    "mode": "older_than",
                    "cutoff_days": days,
                    "removed": removed,
                }),
            )
        }
    };
    let entry = crate::orm::audit::PendingEntry::new(
        "rustango_audit_log",
        "*".into(),
        crate::orm::audit::AuditOp::Delete,
        crate::orm::audit::current_source(),
        changes,
    );
    if let Err(e) = crate::orm::audit::emit_security(&state.pool, &entry).await {
        tracing::warn!(target: "rustango::admin::audit",
            error = %e, "audit_cleanup self-audit emit failed");
    }
    Ok(Redirect::to(&audit_path(&state)).into_response())
}

/// Diff-shaped audit entry for an admin UPDATE: `{ "field": { "before": v,
/// "after": v } }` from the row locked before the write, secrets masked.
/// `None` when nothing changed.
pub(crate) fn admin_audit_diff_entry(
    model: &'static crate::core::ModelSchema,
    pk_str: &str,
    row: &serde_json::Value,
    form: &HashMap<String, String>,
) -> Option<crate::orm::audit::PendingEntry> {
    let row = &mask_secrets(model, &super::helpers::admin_config_or_default(model), row);
    // Both sides use typed JSON (numbers as numbers, bools as bools),
    // so an app-code write and an admin form POST produce the same
    // diff. `before` reads the SELECTed row; `after` coerces the form
    // values, and falls back to the row for keys the form omits.
    // Row reads go through `render::read_value_as_json_from_json`,
    // which is dialect-agnostic and normalizes per `FieldType`.
    let before_pairs: Vec<(&str, Value)> = model
        .scalar_fields()
        .filter(|f| {
            model
                .audit_track
                .map_or(true, |names| names.is_empty() || names.contains(&f.name))
        })
        .map(|f| (f.name, render::read_value_as_json_from_json(row, f)))
        .collect();
    let after_pairs: Vec<(&str, Value)> = model
        .scalar_fields()
        .filter(|f| {
            model
                .audit_track
                .map_or(true, |names| names.is_empty() || names.contains(&f.name))
        })
        .map(|f| {
            let v = match form.get(f.name) {
                Some(s) => render::coerce_form_to_json(f, s),
                None => render::read_value_as_json_from_json(row, f),
            };
            (f.name, v)
        })
        .collect();
    crate::orm::audit::PendingEntry::update_diff(
        model.table,
        pk_str.to_owned(),
        &before_pairs,
        &after_pairs,
    )
}

/// What the audit log records for a write: the form without secrets, a
/// marker for each secret written, and timestamps the server stamped.
pub(super) fn audit_form(
    model: &'static crate::core::ModelSchema,
    admin_cfg: &crate::core::AdminConfig,
    form: &HashMap<String, String>,
    written: &[(&'static str, crate::core::SqlValue)],
) -> HashMap<String, String> {
    // Only written fields: a POSTed readonly or hidden value is skipped,
    // so the diff must fall back to the row for it.
    let is_written = |name: &str| {
        model
            .field(name)
            .is_some_and(|f| written.iter().any(|(c, _)| *c == f.column))
    };
    let mut out: HashMap<String, String> = form
        .iter()
        .filter(|(k, _)| {
            !model
                .field(k)
                .is_some_and(|f| super::helpers::is_secret_field(admin_cfg, f))
                && is_written(k)
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    for (column, value) in written {
        let Some(f) = model.scalar_fields().find(|f| f.column == *column) else {
            continue;
        };
        if super::helpers::is_secret_field(admin_cfg, f) {
            out.insert(
                f.name.to_owned(),
                crate::orm::audit::SECRET_CHANGED.to_owned(),
            );
        } else if let crate::core::SqlValue::DateTime(at) = value {
            out.insert(f.name.to_owned(), at.to_rfc3339());
        } else if !out.contains_key(f.name) {
            // Written but not sent, such as an unticked box: the value written.
            let shown = match value {
                crate::core::SqlValue::Null => String::new(),
                v => v.to_display_string(),
            };
            out.insert(f.name.to_owned(), shown);
        }
    }
    out
}

/// `row` with each set secret replaced by a marker, for the audit log.
fn mask_secrets(
    model: &'static crate::core::ModelSchema,
    admin_cfg: &crate::core::AdminConfig,
    row: &Value,
) -> Value {
    let mut row = row.clone();
    for f in model.scalar_fields() {
        if super::helpers::is_secret_field(admin_cfg, f) {
            if let Some(v) = row.get_mut(f.name) {
                *v = crate::orm::audit::mask_secret(v);
            }
        }
    }
    row
}

/// Write `entry` after its data write committed; a failure only warns.
pub(crate) async fn emit_best_effort(state: &AppState, entry: &crate::orm::audit::PendingEntry) {
    if let Err(e) = crate::orm::audit::emit_one(&state.pool, entry).await {
        tracing::warn!(
            target: "rustango::admin::audit",
            error = %e,
            entity_table = %entry.entity_table,
            entity_pk = %entry.entity_pk,
            "admin audit emit failed (data write already committed)",
        );
    }
}

/// [`emit_best_effort`] for a bulk action's entries.
pub(crate) async fn emit_many_best_effort(
    state: &AppState,
    entries: &[crate::orm::audit::PendingEntry],
    action: &str,
) {
    let Some(first) = entries.first() else {
        return;
    };
    if let Err(e) = crate::orm::audit::emit_many(&state.pool, entries).await {
        tracing::warn!(
            target: "rustango::admin::audit",
            error = %e,
            entity_table = %first.entity_table,
            action = %action,
            count = entries.len(),
            "admin bulk-action audit emit failed",
        );
    }
}

/// Snapshot audit entry from a form submission.
pub(crate) fn admin_audit_entry(
    model: &'static crate::core::ModelSchema,
    pk_str: &str,
    op: crate::orm::audit::AuditOp,
    form: &HashMap<String, String>,
) -> crate::orm::audit::PendingEntry {
    // Snapshot every field the form carries and skip the rest, such as
    // unchecked checkboxes. Values coerce to typed JSON so a create
    // snapshot has the same shape as a diff.
    let pairs: Vec<(&str, Value)> = model
        .scalar_fields()
        .filter(|f| {
            model
                .audit_track
                .map_or(true, |names| names.is_empty() || names.contains(&f.name))
        })
        .filter_map(|f| {
            form.get(f.name)
                .map(|v| (f.name, render::coerce_form_to_json(f, v)))
        })
        .collect();
    crate::orm::audit::PendingEntry::new(
        model.table,
        pk_str.to_owned(),
        op,
        crate::orm::audit::current_source(),
        crate::orm::audit::snapshot_changes(&pairs),
    )
}

/// Snapshot of a whole stored row, secrets masked, as a delete or a bulk
/// action records it. `action` tags a custom action's name.
pub(crate) fn admin_row_snapshot_entry(
    model: &'static crate::core::ModelSchema,
    pk_str: String,
    op: crate::orm::audit::AuditOp,
    row: &Value,
    action: Option<&str>,
) -> crate::orm::audit::PendingEntry {
    let cfg = super::helpers::admin_config_or_default(model);
    let row = mask_secrets(model, &cfg, row);
    let mut pairs: Vec<(&str, Value)> = model
        .scalar_fields()
        .map(|f| (f.name, render::read_value_as_json_from_json(&row, f)))
        .collect();
    if let Some(name) = action {
        pairs.push((ACTION_KEY, Value::String(name.to_owned())));
    }
    crate::orm::audit::PendingEntry::new(
        model.table,
        pk_str,
        op,
        crate::orm::audit::current_source(),
        crate::orm::audit::snapshot_changes(&pairs),
    )
}

/// Where an entry's row lives: a job on the Jobs page, else its table's.
fn detail_url(admin_prefix: &str, table: &str, pk: &str) -> String {
    #[cfg(feature = "jobs-postgres")]
    if table == crate::jobs::admin_ops::LIVE {
        return super::jobs_page::job_path(admin_prefix, pk);
    }
    format!(
        "{admin_prefix}/{}/{}",
        url_encode_q(table),
        url_encode_q(pk)
    )
}

/// The key that names a custom action. The page shows it as a badge, not
/// as a changed field.
const ACTION_KEY: &str = "__action";

/// Most fields an entry lists; the full JSON has the rest.
const MAX_LINES: usize = 20;

/// Most characters of one value on a line.
const VALUE_SHOWN: usize = 80;

/// One audit entry for a template; `_audit_changes.html` draws `lines`,
/// `more_lines` and `changes`, the whole JSON.
pub(crate) fn entry_ctx(e: &crate::orm::audit::AuditEntry) -> Value {
    let action = e.changes.get(ACTION_KEY).and_then(Value::as_str);
    let (lines, more_lines) = change_lines(&e.changes);
    serde_json::json!({
        "id": e.id,
        "entity_table": e.entity_table,
        "entity_pk": e.entity_pk,
        "operation": e.operation,
        "action_name": action,
        "source": e.source,
        "occurred_at": e.occurred_at.format("%Y-%m-%d %H:%M:%S UTC").to_string(),
        "changes": serde_json::to_string_pretty(&e.changes).unwrap_or_default(),
        "lines": lines,
        "more_lines": more_lines,
    })
}

/// One field of an entry: `before` only when the log holds the old value.
#[derive(Debug, PartialEq, serde::Serialize)]
struct ChangeLine {
    /// Empty when `changes` is no object, so nothing names the value.
    field: String,
    before: Option<ShownValue>,
    after: ShownValue,
}

/// A value as one short line of text.
#[derive(Debug, PartialEq, serde::Serialize)]
struct ShownValue {
    text: String,
    /// `text` describes a null or an empty string; it is not the value.
    note: bool,
}

/// An entry's fields, one line each, and how many past [`MAX_LINES`].
/// Any JSON gives lines: an app may log its own shapes.
fn change_lines(changes: &Value) -> (Vec<ChangeLine>, usize) {
    let Value::Object(fields) = changes else {
        let line = (!changes.is_null()).then(|| change_line("", changes));
        return (line.into_iter().collect(), 0);
    };
    let fields: Vec<_> = fields
        .iter()
        .filter(|(name, value)| !(*name == ACTION_KEY && value.is_string()))
        .collect();
    let lines = fields.iter().take(MAX_LINES);
    (
        lines
            .map(|(name, value)| change_line(name, value))
            .collect(),
        fields.len().saturating_sub(MAX_LINES),
    )
}

fn change_line(field: &str, value: &Value) -> ChangeLine {
    let (before, after) = match crate::orm::audit::before_after(value) {
        Some((old, new)) => {
            let (old, new) = shown_pair(old, new);
            (Some(old), new)
        }
        None => (None, cut(shown(value), 0)),
    };
    ChangeLine {
        field: cut_text(field, 0),
        before,
        after,
    }
}

/// `value` as text: a string without quotes, a null or empty one in words.
fn shown(value: &Value) -> ShownValue {
    let (text, note) = match value {
        Value::Null => ("none".to_owned(), true),
        Value::String(s) if s.is_empty() => ("empty".to_owned(), true),
        Value::String(s) if !s.trim().is_empty() => (s.replace(char::is_control, " "), false),
        v => (v.to_string(), false),
    };
    ShownValue { text, note }
}

/// Both sides of a change, cut so that the first difference is in view.
fn shown_pair(old: &Value, new: &Value) -> (ShownValue, ShownValue) {
    let (mut a, mut b) = (shown(old), shown(new));
    // Alike as text, such as `1` and `"1"`: only JSON tells them apart.
    if a.text.trim() == b.text.trim() {
        let json = |v: &Value| ShownValue {
            text: v.to_string(),
            note: false,
        };
        (a, b) = (json(old), json(new));
    }
    let same = a.text.chars().zip(b.text.chars());
    let same = same.take_while(|(x, y)| x == y).count();
    // Past the middle of the line, start a little before the difference.
    let from = if same > VALUE_SHOWN / 2 { same - 20 } else { 0 };
    (cut(a, from), cut(b, from))
}

fn cut(value: ShownValue, from: usize) -> ShownValue {
    ShownValue {
        text: cut_text(&value.text, from),
        ..value
    }
}

/// [`VALUE_SHOWN`] characters of `text` from `from`, `…` where some are
/// left out. A text that fits is whole.
fn cut_text(text: &str, from: usize) -> String {
    let total = text.chars().count();
    if total <= VALUE_SHOWN {
        return text.to_owned();
    }
    let part: String = text.chars().skip(from).take(VALUE_SHOWN).collect();
    let head = if from > 0 { "…" } else { "" };
    let tail = if from + VALUE_SHOWN < total {
        "…"
    } else {
        ""
    };
    format!("{head}{part}{tail}")
}

// The canonical encoder under the local name. An earlier local version
// left `/`, `@` and non-ASCII bytes unencoded.
use crate::http::url_codec::url_encode as url_encode_q;

#[cfg(test)]
mod tests {
    use super::*;

    /// A POSTed field the update skipped is not an audit "after".
    #[test]
    fn the_audit_form_holds_only_written_fields() {
        use crate::core::Model as _;
        let model = crate::admin::user::AdminUser::SCHEMA;
        let form: HashMap<String, String> = [
            ("username", "alice"),
            ("sessions_revoked_at", "2020-01-01T00:00"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
        let written = vec![("username", crate::core::SqlValue::String("alice".into()))];
        let out = audit_form(model, &crate::core::AdminConfig::DEFAULT, &form, &written);
        assert_eq!(out.get("username").map(String::as_str), Some("alice"));
        assert!(!out.contains_key("sessions_revoked_at"), "{out:?}");
    }

    /// A typed password is never audited, even without the widget.
    #[test]
    fn the_audit_form_masks_a_password_without_the_widget() {
        use crate::core::Model as _;
        let model = crate::admin::user::AdminUser::SCHEMA;
        let form: HashMap<String, String> = [("password_hash", "typed-plaintext")]
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect();
        let written = vec![(
            "password_hash",
            crate::core::SqlValue::String("$argon2id$h".into()),
        )];
        let out = audit_form(model, &crate::core::AdminConfig::DEFAULT, &form, &written);
        assert_eq!(
            out.get("password_hash").map(String::as_str),
            Some(crate::orm::audit::SECRET_CHANGED)
        );
    }

    /// The lines as a reader sees them; a note stands in `<>`.
    fn read(changes: Value) -> Vec<String> {
        let say = |v: &ShownValue| match v.note {
            true => format!("<{}>", v.text),
            false => v.text.clone(),
        };
        let (lines, more) = change_lines(&changes);
        let more = (more > 0).then(|| format!("and {more} more"));
        lines
            .iter()
            .map(|l| {
                let old = l.before.as_ref().map(|b| format!("{} → ", say(b)));
                format!("{}: {}{}", l.field, old.unwrap_or_default(), say(&l.after))
            })
            .chain(more)
            .collect()
    }

    #[test]
    fn an_entry_reads_as_one_line_per_field() {
        use serde_json::json;
        assert_eq!(
            read(json!({"price": {"before": 10, "after": 12}})),
            ["price: 10 → 12"]
        );
        // A create or a delete holds one value.
        assert_eq!(read(json!({"title": "Tea"})), ["title: Tea"]);
        assert_eq!(
            read(json!({"note": {"before": null, "after": ""}})),
            ["note: <none> → <empty>"]
        );
        // A mask is printed as stored.
        assert_eq!(
            read(json!({"key": {"before": "[set]", "after": "[changed]"}})),
            ["key: [set] → [changed]"]
        );
        // The marker is the badge, not a field.
        assert_eq!(read(json!({"__action": "ship", "n": 1})), ["n: 1"]);
    }

    /// An app may log any JSON; none of it fails or fills the page.
    #[test]
    fn odd_shapes_still_read() {
        use serde_json::json;
        for empty in [json!(null), json!({}), json!({"__action": "ship"})] {
            assert!(read(empty).is_empty());
        }
        assert_eq!(read(json!([1, "a"])), [r#": [1,"a"]"#]);
        assert_eq!(read(json!("text")), [": text"]);
        assert_eq!(read(json!({"__action": 5})), ["__action: 5"]);
        assert_eq!(
            read(json!({"meta": {"a": [null]}})),
            [r#"meta: {"a":[null]}"#]
        );
        // No diff: another key, or half of one.
        assert_eq!(read(json!({"m": {"after": 1}})), [r#"m: {"after":1}"#]);
        assert_eq!(read(json!({"t": "a\nb"})), ["t: a b"]);
        let wide: serde_json::Map<String, Value> =
            (0..25).map(|i| (format!("f{i:02}"), json!(i))).collect();
        let lines = read(Value::Object(wide));
        assert_eq!(lines.len(), MAX_LINES + 1);
        assert_eq!(lines[MAX_LINES], "and 5 more");
    }

    /// Two sides never read the same, and a long one shows what differs.
    #[test]
    fn a_change_shows_its_difference() {
        use serde_json::json;
        let diff = |a: Value, b: Value| read(json!({"f": {"before": a, "after": b}})).remove(0);
        assert_eq!(diff(json!(1), json!("1")), r#"f: 1 → "1""#);
        assert_eq!(diff(json!("a"), json!("a ")), r#"f: "a" → "a ""#);
        assert_eq!(diff(json!(null), json!("none")), r#"f: null → "none""#);
        let long = "é".repeat(200);
        assert_eq!(
            read(json!({"f": long})),
            [format!("f: {}…", "é".repeat(80))]
        );
        let line = diff(json!(format!("{long}old")), json!(format!("{long}new")));
        let same = "é".repeat(20);
        assert_eq!(line, format!("f: …{same}old → …{same}new"));
    }

    /// Names and values are escaped, also in the folded JSON.
    #[test]
    fn the_changes_are_escaped() {
        let x = "<img src=x onerror=a()>";
        let entry = crate::orm::audit::AuditEntry {
            id: 1,
            entity_table: "t".into(),
            entity_pk: "1".into(),
            operation: "update".into(),
            source: "system".into(),
            changes: serde_json::json!({x: {"before": x, "after": [x]}}),
            occurred_at: chrono::Utc::now(),
        };
        let ctx = serde_json::json!({ "e": entry_ctx(&entry) });
        let html = crate::admin::templates::render_template("_audit_changes.html", ctx);
        assert!(!html.contains("<img"), "{html}");
        assert_eq!(html.matches("&lt;img").count(), 6, "{html}");
    }
}
