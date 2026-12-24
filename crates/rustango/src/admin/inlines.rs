//! Admin inlines: edit a model's children inside the parent's page,
//! in either a tabular or a stacked layout.
//!
//! The detail page shows child rows read-only, one panel per inline,
//! each row linking to its own admin page. The edit page renders the
//! same children as a FormSet, and the parent's update POST applies
//! the submitted inserts, updates and deletes.
//!
//! ## Registering an inline
//!
//! ```ignore
//! use rustango::register_admin_inline;
//! use rustango::admin::inlines::InlineKind;
//!
//! #[derive(rustango::Model)]
//! #[rustango(table = "blog_post")]
//! pub struct Post { /* ... */ }
//!
//! #[derive(rustango::Model)]
//! #[rustango(table = "blog_comment")]
//! pub struct Comment {
//!     #[rustango(fk = "blog_post", on = "id")]
//!     pub post_id: i64,
//!     pub body: String,
//! }
//!
//! register_admin_inline!(
//!     parent = "blog_post",       // ModelSchema::table of the parent
//!     child  = "blog_comment",    // ModelSchema::table of the child
//!     fk     = "post_id",         // child column that points back
//!     kind   = InlineKind::Tabular,
//!     label  = "Comments",
//!     fields = &["body", "created_at"],
//!     extra  = 0,
//!     max_num = None,
//!     readonly_fields = &[],
//! );
//! ```
//!
//! The parent's detail page (`/__admin/blog_post/<pk>`) then renders
//! a "Comments" panel below the parent fields with every
//! `blog_comment` row whose `post_id` matches.
//!
//! A parent can have several inlines. Each registration becomes its
//! own panel, in registration order.

use crate::auth::object_permissions::cascade::Cascaded;
use crate::core::{
    FieldSchema, Filter, ModelEntry, ModelSchema, NullsOrder, Op, OrderItem, SelectQuery, SqlValue,
    WhereExpr, WriteKind,
};
use crate::sql::{select_rows_as_json, ExecError, Pool};
use std::collections::{HashMap, HashSet};

use super::account_guard::{AccountRemoval, AccountsLeft};
use super::errors::AdminError;
use super::fk_choices::{FkChoices, FkWidget};
use super::form_refusal::{FormRefusal, RowAt};
use super::helpers::{
    admin_config_or_default, always_posts, is_secret_field, keeps_stored, lookup_model,
    says_no_value, widget_override,
};
use super::queryset_hooks::RowScope;
use super::urls::AppState;
use axum::http::request::Parts;

// ============================================================ InlineKind

/// Render variant — the two inline layouts.
///
/// * [`InlineKind::Tabular`]: one `<table>` row per child. Compact,
///   good for short rows.
/// * [`InlineKind::Stacked`]: one `<fieldset>` per child, each field
///   on its own line. Good for long or multi-line rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum InlineKind {
    /// Table-row layout: one row per child.
    Tabular,
    /// Block layout: one labelled block per child.
    Stacked,
}

// ============================================================ InlineAdmin

/// One inline-admin registration, collected by inventory.
#[non_exhaustive]
pub struct InlineAdmin {
    /// Parent model's SQL table. Must equal [`ModelSchema::table`].
    pub parent_table: &'static str,
    /// Child model's SQL table name.
    pub child_table: &'static str,
    /// Child column pointing back at the parent's PK. It must exist
    /// on the child schema with an FK relation to the parent table.
    pub fk_column: &'static str,
    /// Tabular or stacked render variant.
    pub kind: InlineKind,
    /// Panel header. Falls back to the child model's `name`.
    pub label: &'static str,
    /// Child fields to render, in order. An empty slice means every
    /// scalar field except the FK column.
    pub fields: &'static [&'static str],
    /// Blank rows the edit form adds below the existing ones for
    /// creating new children. The read-only panel ignores it.
    pub extra: usize,
    /// Cap on total rows, existing plus new. `None` means no cap.
    /// It renders as `MAX_NUM_FORMS`; a POST that adds rows past it is refused.
    pub max_num: Option<usize>,
    /// Field names to render as plain text in edit mode, a subset of
    /// `fields`. The POST never writes them.
    pub readonly_fields: &'static [&'static str],
}

impl InlineAdmin {
    /// One registration, for `inventory::submit!`.
    #[must_use]
    pub const fn new(
        parent_table: &'static str,
        child_table: &'static str,
        fk_column: &'static str,
    ) -> Self {
        Self {
            parent_table,
            child_table,
            fk_column,
            kind: InlineKind::Tabular,
            label: "",
            fields: &[],
            extra: 0,
            max_num: None,
            readonly_fields: &[],
        }
    }

    /// Tabular (the default) or stacked.
    #[must_use]
    pub const fn kind(mut self, kind: InlineKind) -> Self {
        self.kind = kind;
        self
    }

    /// Set the panel header.
    #[must_use]
    pub const fn label(mut self, label: &'static str) -> Self {
        self.label = label;
        self
    }

    /// Render only these child fields, in order.
    #[must_use]
    pub const fn fields(mut self, fields: &'static [&'static str]) -> Self {
        self.fields = fields;
        self
    }

    /// Offer this many blank rows.
    #[must_use]
    pub const fn extra(mut self, extra: usize) -> Self {
        self.extra = extra;
        self
    }

    /// Cap the total rows.
    #[must_use]
    pub const fn max_num(mut self, max_num: Option<usize>) -> Self {
        self.max_num = max_num;
        self
    }

    /// Show these fields as plain text.
    #[must_use]
    pub const fn readonly_fields(mut self, readonly_fields: &'static [&'static str]) -> Self {
        self.readonly_fields = readonly_fields;
        self
    }
}

inventory::collect!(InlineAdmin);

/// `true` when `column` ties `child_table` rows to an inline's parent,
/// the filter an inline's "edit the others" link sets.
pub(crate) fn is_parent_pin(child_table: &str, column: &str) -> bool {
    inventory::iter::<InlineAdmin>
        .into_iter()
        .any(|i| i.child_table == child_table && i.fk_column == column)
        || inventory::iter::<InlineAdminGeneric>.into_iter().any(|i| {
            i.child_table == child_table && (i.ct_column == column || i.pk_column == column)
        })
}

/// Every inline registered against `parent_table`, in declaration
/// order. Cheap — the inventory iterator is `O(N)` over all
/// registrations but `N` is bounded by the number of admin inlines
/// declared in the whole binary.
#[must_use]
pub fn for_parent_table(parent_table: &str) -> Vec<&'static InlineAdmin> {
    inventory::iter::<InlineAdmin>
        .into_iter()
        .filter(|i| i.parent_table == parent_table)
        .collect()
}

// ============================================================ Registration macro

/// Register an admin inline. The `parent` / `child` arguments must
/// match the `ModelSchema::table` of two `#[derive(Model)]` types
/// already in the registry.
///
/// All optional keys can be omitted. The defaults are
/// `kind = InlineKind::Tabular`, `label = ""` (falls back to child
/// model name), `fields = &[]` (every scalar except the FK column),
/// `extra = 0`, `max_num = None`, `readonly_fields = &[]`.
///
/// ```ignore
/// rustango::register_admin_inline!(
///     parent = "blog_post",
///     child  = "blog_comment",
///     fk     = "post_id",
/// );
/// ```
#[macro_export]
macro_rules! register_admin_inline {
    (
        parent = $parent:expr,
        child = $child:expr,
        fk = $fk:expr
        $(, kind = $kind:expr)?
        $(, label = $label:expr)?
        $(, fields = $fields:expr)?
        $(, extra = $extra:expr)?
        $(, max_num = $max_num:expr)?
        $(, readonly_fields = $ro:expr)?
        $(,)?
    ) => {
        $crate::inventory::submit! {
            $crate::admin::inlines::InlineAdmin::new($parent, $child, $fk)
            $(.kind($kind))?
            $(.label($label))?
            $(.fields({
                const _FIELDS: &[&str] = $fields;
                _FIELDS
            }))?
            $(.extra($extra))?
            $(.max_num($max_num))?
            $(.readonly_fields({
                const _RO: &[&str] = $ro;
                _RO
            }))?
        }
    };
}

// ============================================================ InlineAdminGeneric (issue #242)

/// One **generic** inline-admin registration. Mirrors [`InlineAdmin`]
/// but keys the relation on a `(ct_column, pk_column)` pair instead
/// of a single FK column, for a generic foreign key.
///
/// The child table carries the GFK; the inline appears on the
/// **parent**'s admin detail page and lists every child row whose
/// `(content_type_id, object_pk)` matches this parent. Slice 1
/// (read-only display) is the foundation that #243 will build the
/// editable / FormSet POST handler on top of.
#[non_exhaustive]
pub struct InlineAdminGeneric {
    /// Parent model's SQL table — must match [`ModelSchema::table`].
    pub parent_table: &'static str,
    /// Child model's SQL table — the table carrying the GFK columns.
    pub child_table: &'static str,
    /// Child column holding the FK to `rustango_content_types.id`.
    pub ct_column: &'static str,
    /// Child column holding the target row's primary key.
    pub pk_column: &'static str,
    /// Tabular or stacked render variant.
    pub kind: InlineKind,
    /// Panel header. Falls back to the child model's `name`.
    pub label: &'static str,
    /// Child fields to render. Empty = every scalar except the GFK
    /// columns (mirrors `InlineAdmin`'s default).
    pub fields: &'static [&'static str],
    /// Blank rows offered for adding new children — honored by the
    /// editor in #243.
    pub extra: usize,
    /// Upper bound on total rows. Wired through to the management
    /// form; enforced by #243's POST handler.
    pub max_num: Option<usize>,
    /// Field names the edit form shows as plain text and the POST never writes.
    pub readonly_fields: &'static [&'static str],
}

impl InlineAdminGeneric {
    /// One registration, for `inventory::submit!`.
    #[must_use]
    pub const fn new(
        parent_table: &'static str,
        child_table: &'static str,
        ct_column: &'static str,
        pk_column: &'static str,
    ) -> Self {
        Self {
            parent_table,
            child_table,
            ct_column,
            pk_column,
            kind: InlineKind::Tabular,
            label: "",
            fields: &[],
            extra: 0,
            max_num: None,
            readonly_fields: &[],
        }
    }

    /// Tabular (the default) or stacked.
    #[must_use]
    pub const fn kind(mut self, kind: InlineKind) -> Self {
        self.kind = kind;
        self
    }

    /// Set the panel header.
    #[must_use]
    pub const fn label(mut self, label: &'static str) -> Self {
        self.label = label;
        self
    }

    /// Render only these child fields, in order.
    #[must_use]
    pub const fn fields(mut self, fields: &'static [&'static str]) -> Self {
        self.fields = fields;
        self
    }

    /// Offer this many blank rows.
    #[must_use]
    pub const fn extra(mut self, extra: usize) -> Self {
        self.extra = extra;
        self
    }

    /// Cap the total rows.
    #[must_use]
    pub const fn max_num(mut self, max_num: Option<usize>) -> Self {
        self.max_num = max_num;
        self
    }

    /// Show these fields as plain text.
    #[must_use]
    pub const fn readonly_fields(mut self, readonly_fields: &'static [&'static str]) -> Self {
        self.readonly_fields = readonly_fields;
        self
    }
}

inventory::collect!(InlineAdminGeneric);

/// Every generic inline registered against `parent_table`, in
/// declaration order.
#[must_use]
pub fn generic_for_parent_table(parent_table: &str) -> Vec<&'static InlineAdminGeneric> {
    inventory::iter::<InlineAdminGeneric>
        .into_iter()
        .filter(|i| i.parent_table == parent_table)
        .collect()
}

/// Register a generic admin inline. Same shape as
/// [`register_admin_inline!`] but takes `ct` + `pk` instead of `fk`.
///
/// ```ignore
/// rustango::register_admin_inline_generic!(
///     parent = "blog_post",     // ModelSchema::table of the parent
///     child  = "blog_tag",      // ModelSchema::table of the child
///     ct     = "content_type_id", // child's CT column
///     pk     = "object_pk",     // child's PK column
///     kind   = InlineKind::Tabular,
///     label  = "Tags",
///     fields = &["name"],
/// );
/// ```
#[macro_export]
macro_rules! register_admin_inline_generic {
    (
        parent = $parent:expr,
        child = $child:expr,
        ct = $ct:expr,
        pk = $pk:expr
        $(, kind = $kind:expr)?
        $(, label = $label:expr)?
        $(, fields = $fields:expr)?
        $(, extra = $extra:expr)?
        $(, max_num = $max_num:expr)?
        $(, readonly_fields = $ro:expr)?
        $(,)?
    ) => {
        $crate::inventory::submit! {
            $crate::admin::inlines::InlineAdminGeneric::new($parent, $child, $ct, $pk)
            $(.kind($kind))?
            $(.label($label))?
            $(.fields({
                const _FIELDS: &[&str] = $fields;
                _FIELDS
            }))?
            $(.extra($extra))?
            $(.max_num($max_num))?
            $(.readonly_fields({
                const _RO: &[&str] = $ro;
                _RO
            }))?
        }
    };
}

// ============================================================ Render helpers

/// One inline panel ready for the Tera detail template. Built per
/// parent-row render via [`render_for_parent`].
#[derive(Debug, Clone, serde::Serialize)]
pub struct InlinePanel {
    /// Panel header text.
    pub label: String,
    /// Child model's table — used to build per-row edit links.
    pub child_table: String,
    /// `"tabular"` or `"stacked"` — selects the template branch.
    pub kind: String,
    /// Column headers, in render order.
    pub field_labels: Vec<String>,
    /// One entry per child row. Each row is a list of pre-rendered
    /// `{label, value}` cells matching `field_labels` order, plus a
    /// `pk` string for the row link.
    pub rows: Vec<serde_json::Value>,
    /// `true` when zero children exist; templates show a "no rows"
    /// placeholder.
    pub empty: bool,
}

/// Resolve every inline registered against `parent_model`, fetch the
/// matching child rows, and return one [`InlinePanel`] per inline.
/// Returns an empty `Vec` when the parent has no registered inlines.
///
/// # Errors
/// [`ExecError`] if a child SELECT fails — caller decides whether to
/// surface or swallow (the admin detail view swallows so one broken
/// inline doesn't take down the whole page).
pub async fn render_for_parent(
    pool: &Pool,
    parent_model: &'static ModelSchema,
    parent_pk: SqlValue,
) -> Result<Vec<InlinePanel>, ExecError> {
    let panels = render_for_parent_in(pool, parent_model, parent_pk, None, None).await?;
    Ok(panels.into_iter().map(|(p, _)| p).collect())
}

/// Child rows an admin detail page lists per inline.
pub(crate) const DETAIL_ROWS: usize = 100;

/// [`render_for_parent`] limited to child rows the request's queryset hooks
/// allow and, with `cap`, to that many rows plus the child-list query for the rest.
pub(crate) async fn render_for_parent_in(
    pool: &Pool,
    parent_model: &'static ModelSchema,
    parent_pk: SqlValue,
    parts: Option<&Parts>,
    cap: Option<usize>,
) -> Result<Vec<(InlinePanel, Option<String>)>, ExecError> {
    let registrations = for_parent_table(parent_model.table);
    if registrations.is_empty() {
        return Ok(Vec::new());
    }

    let mut panels = Vec::with_capacity(registrations.len());
    for inline in registrations {
        let Some(child_model) = find_model_by_table(inline.child_table) else {
            continue;
        };
        // Validate the FK column exists on the child model.
        if child_model.field_by_column(inline.fk_column).is_none() {
            continue;
        }

        let display_fields = resolve_render_fields(child_model, inline);
        let pk_field = child_model.primary_key();
        let order_pk: Vec<OrderItem> = pk_field
            .map(|pk| OrderItem::Column {
                column: pk.column,
                desc: false,
                nulls: NullsOrder::Default,
            })
            .into_iter()
            .collect();

        // One row past `cap` tells whether any are left out.
        let (mut rows, fetched) = visible_child_rows(
            pool,
            SelectQuery {
                order_by: order_pk,
                limit: cap.map(|c| c as i64 + 1),
                ..SelectQuery::by_pk(child_model, inline.fk_column, parent_pk.clone())
            },
            parts,
        )
        .await?;
        let fk_name = child_model
            .field_by_column(inline.fk_column)
            .map_or(inline.fk_column, |f| f.name);
        let more = cap.and_then(|c| {
            cut_rows(
                &mut rows,
                fetched,
                c,
                &[(fk_name, parent_pk.to_display_string())],
            )
        });

        let field_labels = display_fields
            .iter()
            .map(|f| crate::admin::render::caption(f))
            .collect();
        let child_cfg = admin_config_or_default(child_model);
        let rendered_rows: Vec<serde_json::Value> = rows
            .iter()
            .map(|row| {
                let cells: Vec<serde_json::Value> = display_fields
                    .iter()
                    .map(|f| {
                        let raw = row.get(f.name).cloned().unwrap_or(serde_json::Value::Null);
                        serde_json::json!({
                            "label": crate::admin::render::caption(f),
                            "value": render_cell(&child_cfg, f, &raw),
                        })
                    })
                    .collect();
                let pk_text = row_pk_text(row, pk_field);
                serde_json::json!({
                    "pk": pk_text,
                    // The View link's path segment; a raw `/` or `?` would break it (#2079).
                    "pk_path": crate::admin::helpers::pk_segment(&pk_text),
                    "cells": cells,
                })
            })
            .collect();

        let label = if inline.label.is_empty() {
            child_model.name.to_owned()
        } else {
            inline.label.to_owned()
        };
        let empty = rendered_rows.is_empty();

        let panel = InlinePanel {
            label,
            child_table: child_model.table.to_owned(),
            kind: match inline.kind {
                InlineKind::Tabular => "tabular".to_owned(),
                InlineKind::Stacked => "stacked".to_owned(),
            },
            field_labels,
            rows: rendered_rows,
            empty,
        };
        panels.push((panel, more));
    }
    Ok(panels)
}

/// As [`render_for_parent`] but for generic inlines registered via
/// [`register_admin_inline_generic!`]. Each panel lists every child row
/// whose `(content_type_id, object_pk)` matches the parent.
///
/// Resolves the parent's `ContentType` via the inventory registry +
/// `ContentType::get_by_natural_key` (cached after the first call). The
/// resulting WHERE pins both `ct_column` and `pk_column` on the child.
///
/// # Errors
/// As [`render_for_parent`]. ContentType not seeded yields one
/// `MissingPrimaryKey` error; the caller (detail view) swallows it
/// just as it does for regular inlines.
pub async fn render_generic_for_parent(
    pool: &Pool,
    parent_model: &'static ModelSchema,
    parent_pk: SqlValue,
) -> Result<Vec<InlinePanel>, ExecError> {
    let panels = render_generic_for_parent_in(pool, parent_model, parent_pk, None, None).await?;
    Ok(panels.into_iter().map(|(p, _)| p).collect())
}

/// [`render_generic_for_parent`] limited as [`render_for_parent_in`] is.
pub(crate) async fn render_generic_for_parent_in(
    pool: &Pool,
    parent_model: &'static ModelSchema,
    parent_pk: SqlValue,
    parts: Option<&Parts>,
    cap: Option<usize>,
) -> Result<Vec<(InlinePanel, Option<String>)>, ExecError> {
    let registrations = generic_for_parent_table(parent_model.table);
    if registrations.is_empty() {
        return Ok(Vec::new());
    }
    // Resolve the parent's ContentType id from the schema. Mirrors
    // `ContentType::for_model<T>` but parameterized on
    // `&'static ModelSchema` since the admin view only has the
    // dyn schema at runtime.
    let Some(ct_id) = resolve_ct_id_for_schema(pool, parent_model).await? else {
        // CT not seeded — return empty panels rather than error so the
        // detail view degrades gracefully (matches the regular-inline
        // posture).
        return Ok(Vec::new());
    };
    let parent_pk_i64 = match &parent_pk {
        SqlValue::I64(v) => *v,
        SqlValue::I32(v) => i64::from(*v),
        SqlValue::I16(v) => i64::from(*v),
        // Generic inlines only support integer parent PKs today —
        // matches the `GenericForeignKey { object_pk: i64 }` shape.
        _ => return Ok(Vec::new()),
    };

    let mut panels = Vec::with_capacity(registrations.len());
    for inline in registrations {
        let Some(child_model) = find_model_by_table(inline.child_table) else {
            continue;
        };
        if child_model.field_by_column(inline.ct_column).is_none()
            || child_model.field_by_column(inline.pk_column).is_none()
        {
            continue;
        }

        let display_fields = resolve_render_fields_generic(child_model, inline);
        let pk_field = child_model.primary_key();
        let order_pk: Vec<OrderItem> = pk_field
            .map(|pk| OrderItem::Column {
                column: pk.column,
                desc: false,
                nulls: NullsOrder::Default,
            })
            .into_iter()
            .collect();

        // #562 — composite AND (ct + pk); struct-update over ::new.
        let (mut rows, fetched) = visible_child_rows(
            pool,
            SelectQuery {
                where_clause: WhereExpr::And(vec![
                    WhereExpr::Predicate(Filter {
                        column: inline.ct_column,
                        op: Op::Eq,
                        value: SqlValue::I64(ct_id),
                    }),
                    WhereExpr::Predicate(Filter {
                        column: inline.pk_column,
                        op: Op::Eq,
                        value: SqlValue::I64(parent_pk_i64),
                    }),
                ]),
                order_by: order_pk,
                limit: cap.map(|c| c as i64 + 1),
                ..SelectQuery::new(child_model)
            },
            parts,
        )
        .await?;
        let name_of = |column: &'static str| {
            child_model
                .field_by_column(column)
                .map_or(column, |f| f.name)
        };
        let more = cap.and_then(|c| {
            cut_rows(
                &mut rows,
                fetched,
                c,
                &[
                    (name_of(inline.ct_column), ct_id.to_string()),
                    (name_of(inline.pk_column), parent_pk_i64.to_string()),
                ],
            )
        });

        let field_labels = display_fields
            .iter()
            .map(|f| crate::admin::render::caption(f))
            .collect();
        let child_cfg = admin_config_or_default(child_model);
        let rendered_rows: Vec<serde_json::Value> = rows
            .iter()
            .map(|row| {
                let cells: Vec<serde_json::Value> = display_fields
                    .iter()
                    .map(|f| {
                        let raw = row.get(f.name).cloned().unwrap_or(serde_json::Value::Null);
                        serde_json::json!({
                            "label": crate::admin::render::caption(f),
                            "value": render_cell(&child_cfg, f, &raw),
                        })
                    })
                    .collect();
                let pk_text = row_pk_text(row, pk_field);
                serde_json::json!({
                    "pk": pk_text,
                    // The View link's path segment; a raw `/` or `?` would break it (#2079).
                    "pk_path": crate::admin::helpers::pk_segment(&pk_text),
                    "cells": cells,
                })
            })
            .collect();

        let label = if inline.label.is_empty() {
            child_model.name.to_owned()
        } else {
            inline.label.to_owned()
        };
        let empty = rendered_rows.is_empty();

        let panel = InlinePanel {
            label,
            child_table: child_model.table.to_owned(),
            kind: match inline.kind {
                InlineKind::Tabular => "tabular".to_owned(),
                InlineKind::Stacked => "stacked".to_owned(),
            },
            field_labels,
            rows: rendered_rows,
            empty,
        };
        panels.push((panel, more));
    }
    Ok(panels)
}

/// As [`resolve_render_fields`] but for generic inlines — excludes
/// both `ct_column` and `pk_column` from the default display field
/// list since they're implicit on a generic-inline panel.
fn resolve_render_fields_generic(
    child_model: &'static ModelSchema,
    inline: &InlineAdminGeneric,
) -> Vec<&'static FieldSchema> {
    if inline.fields.is_empty() {
        return child_model
            .scalar_fields()
            .filter(|f| f.column != inline.ct_column && f.column != inline.pk_column)
            .collect();
    }
    inline
        .fields
        .iter()
        .filter_map(|name| child_model.field(name))
        .collect()
}

/// Look up the ContentType id for `parent_model`. Mirrors
/// `ContentType::for_model<T>`'s logic but parameterized on
/// `&'static ModelSchema` so it works from admin code that only sees
/// the schema at runtime.
async fn resolve_ct_id_for_schema(
    pool: &Pool,
    schema: &'static ModelSchema,
) -> Result<Option<i64>, ExecError> {
    let entry = ModelEntry::for_table(schema.table);
    let Some(entry) = entry else {
        return Ok(None);
    };
    let app = entry.resolved_app_label().unwrap_or("project");
    let name = schema.name.to_ascii_lowercase();
    // Cached per database, like every other content-type lookup.
    let ct = crate::orm::contenttypes::ContentType::get_by_natural_key(pool, app, &name).await?;
    Ok(ct.and_then(|c| c.id.get().copied()))
}

/// Walk the model registry for a schema whose `table` matches.
fn find_model_by_table(table: &str) -> Option<&'static ModelSchema> {
    ModelEntry::for_table(table).map(|e| e.schema)
}

/// Resolve the field list for an inline. Empty `fields` slice falls
/// back to every scalar field except the FK column: the FK is
/// implicit, so there is no need to repeat it on every row.
fn resolve_render_fields(
    child_model: &'static ModelSchema,
    inline: &InlineAdmin,
) -> Vec<&'static FieldSchema> {
    if inline.fields.is_empty() {
        return child_model
            .scalar_fields()
            .filter(|f| f.column != inline.fk_column)
            .collect();
    }
    inline
        .fields
        .iter()
        .filter_map(|name| child_model.field(name))
        .collect()
}

/// Convert a JSON value into a short display string. Mirrors what the
/// list-view cell renderer does for unknown-type cells — strings
/// pass through, primitives stringify, complex values get debug-printed
/// so the operator at least sees something instead of a blank cell.
/// One read-only cell: a secret shows only whether it is set (#1861).
fn render_cell(cfg: &crate::core::AdminConfig, f: &FieldSchema, raw: &serde_json::Value) -> String {
    if is_secret_field(cfg, f) || (!raw.is_null() && super::helpers::stores_secret_key(f)) {
        super::helpers::render_secret_value(Some(raw))
    } else {
        render_cell_text(raw)
    }
}

fn render_cell_text(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Null => String::new(),
        serde_json::Value::Bool(b) => b.to_string(),
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::String(s) => html_escape(s),
        other => html_escape(&other.to_string()),
    }
}

/// Stringify a JSON PK for use in a URL. Numbers and strings only —
/// any other shape returns empty (the row's edit link will simply not
/// render, which is the right failure mode).
fn stringify_pk(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::String(s) => s.clone(),
        _ => String::new(),
    }
}

// ============================================================ Editable rendering

/// One editable inline panel for the `form.html` template. Mirrors
/// [`InlinePanel`] but each cell carries pre-rendered `<input>`
/// HTML instead of a static value, plus the FormSet management-form
/// fields and the `<prefix>-N-<field>` naming.
#[derive(Debug, Clone, serde::Serialize)]
pub struct InlineFormPanel {
    /// Panel header text.
    pub label: String,
    /// Child model's SQL table — used by the POST processor to look
    /// up the schema. Also surfaces in the rendered DOM so JS could
    /// scope row-add buttons to this panel.
    pub child_table: String,
    /// `"tabular"` or `"stacked"`.
    pub kind: String,
    /// FormSet prefix used for every input on every row. Stable across
    /// GET + POST (defaults to `child_table`).
    pub prefix: String,
    /// Total form rows (existing + extra blanks). Drives the
    /// `<prefix>-TOTAL_FORMS` management input.
    pub total_forms: usize,
    /// Existing-rows count. Drives `<prefix>-INITIAL_FORMS`.
    pub initial_forms: usize,
    /// `<prefix>-MAX_NUM_FORMS` value; `None` renders as empty
    /// (the "no cap" sentinel).
    pub max_num: Option<usize>,
    /// Column headers, in render order. Padded with a final
    /// `"Delete"` column when at least one existing row is present
    /// (so the delete-checkbox column lines up with the others).
    pub field_labels: Vec<String>,
    /// One entry per form row. Each row carries pre-rendered
    /// `{ label, input_html }` cells, plus `pk`, `hidden_pk` and
    /// `delete_input_html` (all empty for new rows). A posted row not in
    /// the shown list has empty `cells` and an `error` message instead.
    pub rows: Vec<serde_json::Value>,
    /// Child-list query string for the rows past the formset cap;
    /// `None` when every row is shown (#1977).
    pub more_rows_filter: Option<String>,
}

/// Existing rows one panel renders: the formset cap less its blank
/// rows, so the TOTAL_FORMS it renders passes the POST check (#1977).
fn row_window(extra: usize) -> (usize, usize) {
    let extra = extra.min(crate::forms::formset::MAX_FORMS);
    (crate::forms::formset::MAX_FORMS - extra, extra)
}

/// Blank rows to offer under `held` stored ones: at most `extra`, and no
/// more than `max_num` leaves, or the save would refuse them.
fn blank_rows(extra: usize, max_num: Option<usize>, held: usize) -> usize {
    max_num.map_or(extra, |max| extra.min(max.saturating_sub(held)))
}

/// Keep the first `cap` rows; the filter links the child list when the
/// fetch, before the view hook, held more.
fn cut_rows(
    rows: &mut Vec<serde_json::Value>,
    fetched: usize,
    cap: usize,
    filter: &[(&str, String)],
) -> Option<String> {
    rows.truncate(cap);
    if fetched <= cap {
        return None;
    }
    serde_urlencoded::to_string(filter).ok()
}

/// As [`render_for_parent`] but produces an editable [`InlineFormPanel`]
/// — N existing-row inputs prefilled, then `extra` blank rows below.
/// Each existing row carries a hidden `<prefix>-N-<pk>` input + a
/// `<prefix>-N-DELETE` checkbox so the POST handler can identify which
/// rows to UPDATE vs DELETE.
///
/// # Errors
/// As [`render_for_parent`].
pub async fn render_form_for_parent(
    pool: &Pool,
    parent_model: &'static ModelSchema,
    parent_pk: SqlValue,
) -> Result<Vec<InlineFormPanel>, ExecError> {
    render_form_for_parent_in(pool, parent_model, parent_pk, None, None).await
}

/// [`render_form_for_parent`] limited to child rows the request's queryset
/// hooks allow, with the fields it may not write locked.
pub(crate) async fn render_form_for_parent_in(
    pool: &Pool,
    parent_model: &'static ModelSchema,
    parent_pk: SqlValue,
    req: Option<(&AppState, &Parts, &FkChoices)>,
    submitted: Option<Submitted<'_>>,
) -> Result<Vec<InlineFormPanel>, ExecError> {
    let parts = req.map(|(_, p, _)| p);
    let registrations = for_parent_table(parent_model.table);
    if registrations.is_empty() {
        return Ok(Vec::new());
    }

    let mut panels = Vec::with_capacity(registrations.len());
    for inline in registrations {
        let Some(child_model) = find_model_by_table(inline.child_table) else {
            continue;
        };
        if child_model.field_by_column(inline.fk_column).is_none() {
            continue;
        }

        let display_fields = resolve_render_fields(child_model, inline);
        let pk_field = child_model.primary_key();
        let order_pk: Vec<OrderItem> = pk_field
            .map(|pk| OrderItem::Column {
                column: pk.column,
                desc: false,
                nulls: NullsOrder::Default,
            })
            .into_iter()
            .collect();

        // One row past the window tells whether any are left out.
        let (can_add, can_delete) = panel_rights(req, child_model);
        let (cap, extra) = row_window(if can_add { inline.extra } else { 0 });
        let (mut rows, fetched) = visible_child_rows(
            pool,
            SelectQuery {
                order_by: order_pk,
                limit: Some(cap as i64 + 1),
                ..SelectQuery::by_pk(child_model, inline.fk_column, parent_pk.clone())
            },
            parts,
        )
        .await?;
        let fk_name = child_model
            .field_by_column(inline.fk_column)
            .map_or(inline.fk_column, |f| f.name);
        let more_rows_filter = cut_rows(
            &mut rows,
            fetched,
            cap,
            &[(fk_name, parent_pk.to_display_string())],
        );

        let pins = [inline.fk_column];
        let prefix = formset_prefix(parent_model.table, child_model.table, &pins);
        let initial_forms = rows.len();
        let locked = inline_locks(
            child_model,
            inline.readonly_fields,
            &pins,
            req.map(|(s, ..)| s),
        );
        let (total_forms, rendered_rows) = form_panel_rows(
            child_model,
            &display_fields,
            req.map(|(s, _, fk)| (s.config.admin_prefix.as_str(), fk)),
            (&prefix, &locked),
            &rows,
            (blank_rows(extra, inline.max_num, fetched), can_delete),
            submitted,
        );

        let mut field_labels: Vec<String> = display_fields
            .iter()
            .map(|f| crate::admin::render::caption(f))
            .collect();
        // Append a Delete column only when there's something to delete.
        if initial_forms > 0 && can_delete {
            field_labels.push("Delete".to_owned());
        }

        let label = if inline.label.is_empty() {
            child_model.name.to_owned()
        } else {
            inline.label.to_owned()
        };

        panels.push(InlineFormPanel {
            label,
            child_table: child_model.table.to_owned(),
            kind: match inline.kind {
                InlineKind::Tabular => "tabular".to_owned(),
                InlineKind::Stacked => "stacked".to_owned(),
            },
            prefix,
            total_forms,
            initial_forms,
            max_num: inline.max_num,
            field_labels,
            rows: rendered_rows,
            more_rows_filter,
        });
    }
    Ok(panels)
}

/// A refused POST: what was typed, and why it was refused.
#[derive(Clone, Copy)]
pub(crate) struct Submitted<'a> {
    pub(crate) form: &'a HashMap<String, String>,
    pub(crate) refusal: &'a FormRefusal,
}

/// Rendered rows of one editable panel and its TOTAL_FORMS. With a
/// refused POST in `submitted`, the rows show what was typed, not the stored
/// values. Typed rows are matched to stored ones by PK; a typed row whose
/// row is gone shows as an error, so its values land on no other row.
fn form_panel_rows(
    child: &'static ModelSchema,
    display_fields: &[&'static FieldSchema],
    fk_choices: Option<(&str, &FkChoices)>,
    (prefix, locked): (&str, &[&str]),
    rows: &[serde_json::Value],
    (extra, can_delete): (usize, bool),
    submitted: Option<Submitted<'_>>,
) -> (usize, Vec<serde_json::Value>) {
    let initial_forms = rows.len();
    let child_cfg = &admin_config_or_default(child);
    let pk_field = child.primary_key();
    let pk_field_name = pk_field.map_or("id", |p| p.name);
    let refusal = submitted.map(|s| s.refusal);
    let submitted = submitted.map(|s| s.form);
    // Only a POST that carried this panel's formset replaces its values.
    let posted = submitted.and_then(|form| {
        let total = crate::forms::formset::total_forms(form, prefix).ok()?;
        Some(PostedSlots::new(form, prefix, pk_field_name, total))
    });
    let total_forms = posted.as_ref().map_or(initial_forms + extra, |p| {
        (initial_forms + p.new.len()).min(crate::forms::formset::MAX_FORMS)
    });
    let fk = |f: &FieldSchema| {
        let (admin_prefix, choices) = fk_choices?;
        choices.widget(admin_prefix, child, f, total_forms)
    };
    // `slot` is the posted index; `None` keeps the stored value.
    let typed = |slot: Option<usize>, f: &FieldSchema, kind: WriteKind| -> Option<String> {
        let form = submitted.filter(|_| f.accepts_input(kind) && !locked.contains(&f.name))?;
        let row = format!("{prefix}-{}-", slot?);
        if says_no_value(child_cfg, f, form, &row) {
            return Some(String::new());
        }
        if kind == WriteKind::Update && keeps_stored(child_cfg, f, form, &row) {
            return None;
        }
        // An unchecked box is not sent: missing means blank.
        Some(
            form.get(&format!("{row}{}", f.name))
                .cloned()
                .unwrap_or_default(),
        )
    };
    // The input at `idx` as it was posted at `slot`, marked if refused.
    let marked = |html: String, slot: Option<usize>, idx: usize, f: &FieldSchema| -> String {
        let (Some(slot), Some(refusal)) = (slot, refusal) else {
            return html;
        };
        let (posted, name) = (
            format!("{prefix}-{slot}-{}", f.name),
            format!("{prefix}-{idx}-{}", f.name),
        );
        let typed_secret = is_secret_field(child_cfg, f)
            && submitted.is_some_and(|form| form.get(&posted).is_some_and(|v| !v.is_empty()));
        refusal.mark(html, &posted, &name, typed_secret)
    };
    let mut rendered_rows: Vec<serde_json::Value> = Vec::with_capacity(total_forms);
    for (idx, row) in rows.iter().enumerate() {
        let pk_text = row_pk_text(row, pk_field);
        let slot = posted.as_ref().and_then(|p| p.slot_of(&pk_text));
        let cells: Vec<serde_json::Value> = display_fields
            .iter()
            .map(|f| {
                // Route through the same formatter the main change form
                // uses, so DateTime/Json/Array values are normalised to
                // what each `<input>` accepts.
                let raw_str = typed(slot, f, WriteKind::Update)
                    .unwrap_or_else(|| crate::admin::render::render_value_for_input_json(row, f));
                let mut input_html = render_prefixed_input(
                    child_cfg,
                    f,
                    &raw_str,
                    (prefix, idx, WriteKind::Update),
                    locked.contains(&f.name),
                    fk(f),
                );
                // After a refused save, the mark of what was shown first.
                let mark = match (slot, submitted) {
                    (Some(slot), Some(form)) => form
                        .get(&format!("{prefix}-{slot}-{}", mark_key(f)))
                        .cloned(),
                    _ => Some(shown_mark(f, Some(&raw_str))),
                };
                let editable = f.accepts_input(WriteKind::Update)
                    && !locked.contains(&f.name)
                    && !is_secret_field(child_cfg, f);
                if let Some(mark) = mark.filter(|_| editable) {
                    input_html.push_str(&format!(
                        r#"<input type="hidden" name="{}-{idx}-{}" value="{}">"#,
                        html_escape(prefix),
                        mark_key(f),
                        html_escape(&mark),
                    ));
                }
                serde_json::json!({
                    "label": crate::admin::render::caption(f),
                    "input_html": marked(input_html, slot, idx, f),
                })
            })
            .collect();
        // Hidden PK input keeps the row identifiable through the
        // round-trip even if the operator changes nothing else.
        let hidden_pk = format!(
            r#"<input type="hidden" name="{p}-{i}-{n}" value="{v}">"#,
            p = html_escape(prefix),
            i = idx,
            n = html_escape(pk_field_name),
            v = html_escape(&pk_text),
        );
        let deleting = slot.is_some_and(|s| posted.as_ref().is_some_and(|p| p.deleting(s)));
        let delete_input_html = if can_delete {
            format!(
                r#"<input type="checkbox" name="{p}-{i}-DELETE" value="on"{c}>"#,
                p = html_escape(prefix),
                i = idx,
                c = if deleting { " checked" } else { "" },
            )
        } else {
            String::new()
        };
        rendered_rows.push(serde_json::json!({
            "pk": pk_text,
            "cells": cells,
            "hidden_pk": hidden_pk,
            "delete_input_html": delete_input_html,
        }));
    }
    // Typed rows not in the fetched window: shown, never posted again.
    if let Some(p) = &posted {
        let shown: HashSet<String> = rows.iter().map(|r| row_pk_text(r, pk_field)).collect();
        for (slot, pk) in &p.existing {
            if shown.contains(pk) || p.deleting(*slot) {
                continue;
            }
            rendered_rows.push(serde_json::json!({
                "pk": pk,
                // Not proof of a delete: the list is capped, and a PK
                // may be posted in another spelling.
                "error": format!(
                    "Row {pk} is not in this list (deleted, or past the rows shown here); \
                     its changes were not saved."
                ),
                "cells": [],
                "hidden_pk": "",
                "delete_input_html": "",
            }));
        }
    }
    // Blank rows for adding new children. No hidden PK (the POST
    // handler treats absence as "INSERT") and no DELETE box.
    for idx in initial_forms..total_forms {
        let slot = posted
            .as_ref()
            .and_then(|p| p.new.get(idx - initial_forms).copied());
        let cells: Vec<serde_json::Value> = display_fields
            .iter()
            .map(|f| {
                let raw_str = typed(slot, f, WriteKind::Insert).unwrap_or_default();
                let input_html = render_prefixed_input(
                    child_cfg,
                    f,
                    &raw_str,
                    (prefix, idx, WriteKind::Insert),
                    locked.contains(&f.name),
                    fk(f),
                );
                serde_json::json!({
                    "label": crate::admin::render::caption(f),
                    "input_html": marked(input_html, slot, idx, f),
                })
            })
            .collect();
        rendered_rows.push(serde_json::json!({
            "pk": "",
            "cells": cells,
            "hidden_pk": "",
            "delete_input_html": "",
            // Under the Delete column there is nothing to delete yet.
            "delete_column": initial_forms > 0 && can_delete,
        }));
    }
    (total_forms, rendered_rows)
}

/// A posted formset's slots, split as [`plan_post`] reads them.
struct PostedSlots<'a> {
    form: &'a HashMap<String, String>,
    prefix: &'a str,
    /// Slots of existing rows, with the PK each was posted for.
    existing: Vec<(usize, String)>,
    /// Slots of new rows, in order.
    new: Vec<usize>,
}

impl<'a> PostedSlots<'a> {
    fn new(
        form: &'a HashMap<String, String>,
        prefix: &'a str,
        pk_name: &str,
        total: usize,
    ) -> Self {
        let initial = crate::forms::formset::initial_forms(form, prefix);
        let (mut existing, mut new) = (Vec::new(), Vec::new());
        for slot in 0..total {
            let pk = form
                .get(&format!("{prefix}-{slot}-{pk_name}"))
                .map_or("", String::as_str);
            if slot_is_new(initial, slot, pk) {
                new.push(slot);
            } else {
                existing.push((slot, pk.trim().to_owned()));
            }
        }
        Self {
            form,
            prefix,
            existing,
            new,
        }
    }

    /// The slot posted for the existing row `pk`.
    fn slot_of(&self, pk: &str) -> Option<usize> {
        self.existing.iter().find(|(_, p)| p == pk).map(|(s, _)| *s)
    }

    fn deleting(&self, slot: usize) -> bool {
        self.form
            .get(&format!("{}-{slot}-DELETE", self.prefix))
            .is_some_and(|v| !v.is_empty())
    }
}

/// The key of a field's mark in a posted row; no field name holds a `-`.
fn mark_key(field: &FieldSchema) -> String {
    format!("shown-{}", field.name)
}

/// A digest of what an existing row's input shows, posted back beside it: the
/// same digest of the posted value means the user did not touch the field.
/// Unsigned: a forged one only makes the user's own field written or not.
fn shown_mark(field: &FieldSchema, raw: Option<&str>) -> String {
    use sha2::{Digest as _, Sha256};
    let text = super::views::lf(raw.unwrap_or_default());
    let text = if field.ty == crate::core::FieldType::String {
        // A textarea drops its first line break.
        text.strip_prefix('\n').unwrap_or(&text).to_owned()
    } else {
        // A browser may spell the same value another way.
        crate::forms::parse_form_value(field, raw).map_or(text, |v| format!("{v:?}"))
    };
    crate::hex::hex_encode(&Sha256::digest(text.as_bytes())[..16])
}

/// Whether posted slot `idx` is a new row: past INITIAL_FORMS, or without
/// it, one with no PK.
fn slot_is_new(initial: Option<usize>, idx: usize, raw_pk: &str) -> bool {
    initial.map_or(raw_pk.trim().is_empty(), |n| idx >= n)
}

/// Wrap `super::render::render_input` so the generated `name=` /
/// `id=` attributes are prefix-mangled into the FormSet
/// `<prefix>-<idx>-<field>` shape. We accomplish this with a
/// `str::replace` on the rendered HTML — `render_input` always emits
/// `name="<field>"` and `id="<field>"`, so the substitution is
/// uniquely targetable.
fn render_prefixed_input(
    cfg: &crate::core::AdminConfig,
    field: &FieldSchema,
    value: &str,
    (prefix, idx, kind): (&str, usize, crate::core::WriteKind),
    locked: bool,
    fk: Option<FkWidget<'_>>,
) -> String {
    // A locked, auto or generated column is shown, never input; a secret only as set or not.
    if locked || !field.accepts_input(kind) {
        let shown = if is_secret_field(cfg, field) || super::helpers::stores_secret_key(field) {
            super::helpers::render_secret_value(Some(&serde_json::Value::String(value.to_owned())))
        } else {
            html_escape(value)
        };
        return format!(r#"<span class="readonly">{shown}</span>"#);
    }
    // No add-row input is `required`: the server ignores an untouched row and
    // refuses a half-filled one. A choices select gets an empty option there,
    // so an untouched row does not post its first choice.
    let field = &FieldSchema {
        nullable: field.nullable || (kind == WriteKind::Insert && field.choices.is_some()),
        blank: field.blank || kind == WriteKind::Insert,
        ..*field
    };
    // The child's widget overrides apply; a secret is never echoed (#1861).
    let base = if is_secret_field(cfg, field) {
        crate::admin::render::render_secret_input(field, false, false)
    } else {
        let widget = widget_override(cfg, field);
        let id = format!("{prefix}-{idx}-{}", field.name);
        let mut html = crate::admin::render::render_fk_input(field, value, false, widget, &id, fk);
        if kind == WriteKind::Update {
            html.push_str(&crate::admin::render::keep_box(field, value, widget));
        }
        html
    };
    let target_name = format!(r#"name="{}""#, field.name);
    let new_name = format!(r#"name="{prefix}-{idx}-{}""#, field.name);
    let target_id = format!(r#"id="{}""#, field.name);
    let new_id = format!(r#"id="{prefix}-{idx}-{}""#, field.name);
    let html = base
        .replacen(&target_name, &new_name, 1)
        .replacen(&target_id, &new_id, 1);
    let boxes = [
        crate::admin::render::empty_key(field),
        crate::admin::render::keep_key(field),
    ];
    boxes.iter().fold(html, |html, key| {
        html.replacen(
            &format!(r#"name="{key}""#),
            &format!(r#"name="{prefix}-{idx}-{key}""#),
            1,
        )
    })
}

/// Whether the panel offers blank rows and Delete boxes: what the save
/// would refuse is not shown. The public no-request helpers show both.
fn panel_rights(
    req: Option<(&AppState, &Parts, &FkChoices)>,
    child: &'static ModelSchema,
) -> (bool, bool) {
    let Some((state, parts, _)) = req else {
        return (true, true);
    };
    let table = child.table;
    let add = state.can_add(table)
        && crate::auth::object_permissions::is_allowed(table, "add", parts, None);
    (add, state.can_delete(table))
}

// ============================================================ POST processing

/// Child rows an inline may show: inside the queryset hooks and passing
/// the child's `view` object-permission hook (#1717). `None` parts (the
/// public no-request helpers) leaves them unscoped. Rows carry every
/// scalar field, as the detail view's hooks see them. Also returns how
/// many rows the query fetched before the hook dropped any.
async fn visible_child_rows(
    pool: &Pool,
    query: SelectQuery,
    parts: Option<&Parts>,
) -> Result<(Vec<serde_json::Value>, usize), ExecError> {
    let child = query.model;
    let fields: Vec<&'static FieldSchema> = child.scalar_fields().collect();
    let Some(parts) = parts else {
        let rows = select_rows_as_json(&query, &fields, pool).await?;
        let fetched = rows.len();
        return Ok((rows, fetched));
    };
    let query = SelectQuery {
        where_clause: RowScope::of(child, parts).constrain(query.where_clause),
        ..query
    };
    let mut rows = select_rows_as_json(&query, &fields, pool).await?;
    let fetched = rows.len();
    rows.retain(|row| {
        crate::auth::object_permissions::is_allowed(child.table, "view", parts, Some(row))
    });
    Ok((rows, fetched))
}

/// The columns that tie a child row to its parent, with this parent's values.
struct ParentScope(Vec<(&'static str, SqlValue)>);

impl ParentScope {
    /// `pk = <pk>` AND every pin: a PK under another parent matches nothing.
    fn row_where(&self, pk_column: &'static str, pk: SqlValue) -> WhereExpr {
        let mut filters = vec![Filter::new(pk_column, Op::Eq, pk)];
        filters.extend(self.filters());
        WhereExpr::and_predicates(filters)
    }

    /// Every child row of this parent.
    fn all_where(&self) -> WhereExpr {
        WhereExpr::and_predicates(self.filters().collect())
    }

    fn filters(&self) -> impl Iterator<Item = Filter> + '_ {
        self.0
            .iter()
            .map(|(column, value)| Filter::new(column, Op::Eq, value.clone()))
    }

    fn columns(&self) -> Vec<&'static str> {
        self.0.iter().map(|(c, _)| *c).collect()
    }
}

/// The FormSet prefix of one inline, for render and POST alike: the child
/// table, plus the pin columns when another inline on the parent shows it.
fn formset_prefix(parent_table: &str, child_table: &str, pins: &[&str]) -> String {
    let fk = for_parent_table(parent_table)
        .iter()
        .filter(|i| i.child_table == child_table)
        .count();
    let generic = generic_for_parent_table(parent_table)
        .iter()
        .filter(|i| i.child_table == child_table)
        .count();
    if fk + generic > 1 {
        format!("{child_table}-{}", pins.join("-"))
    } else {
        child_table.to_owned()
    }
}

/// Child fields an inline row never writes: the parent pins, the inline's
/// and the child's read-only fields, and superuser-only ones on add or
/// change. Without a request every superuser-only field is locked.
fn inline_locks(
    child: &'static ModelSchema,
    inline_readonly: &[&'static str],
    pins: &[&str],
    state: Option<&AppState>,
) -> Vec<&'static str> {
    use crate::auth::object_permissions::{superuser_fields, AdminWrite};
    let mut out: Vec<&'static str> = child
        .scalar_fields()
        .filter(|f| pins.contains(&f.column))
        .map(|f| f.name)
        .collect();
    out.extend_from_slice(inline_readonly);
    for action in [AdminWrite::Add, AdminWrite::Change] {
        match state {
            Some(state) => out.extend(state.locked_fields(child, action).all()),
            None => {
                out.extend_from_slice(admin_config_or_default(child).readonly_fields);
                out.extend(superuser_fields(child.table, action));
            }
        }
    }
    out
}

/// The fields the inline rows of `parent`'s edit form take as input, with
/// their model: only of children this user may change.
pub(crate) fn editable_fields(
    state: &AppState,
    parent: &'static ModelSchema,
) -> Vec<(&'static ModelSchema, &'static FieldSchema)> {
    let mut out = Vec::new();
    let mut add = |child: &'static ModelSchema,
                   shown: Vec<&'static FieldSchema>,
                   readonly: &[&'static str],
                   pins: &[&str]| {
        let locked = inline_locks(child, readonly, pins, Some(state));
        out.extend(
            shown
                .into_iter()
                .filter(|f| f.accepts_input(WriteKind::Insert) && !locked.contains(&f.name))
                .map(|f| (child, f)),
        );
    };
    let child = |table: &str| lookup_model(state, table).filter(|_| !state.is_read_only(table));
    for i in for_parent_table(parent.table) {
        if let Some(c) = child(i.child_table) {
            let shown = resolve_render_fields(c, i);
            add(c, shown, i.readonly_fields, &[i.fk_column]);
        }
    }
    for i in generic_for_parent_table(parent.table) {
        if let Some(c) = child(i.child_table) {
            let shown = resolve_render_fields_generic(c, i);
            add(c, shown, i.readonly_fields, &[i.ct_column, i.pk_column]);
        }
    }
    out
}

/// One inline registration resolved for a parent row.
struct InlineTarget {
    child: &'static ModelSchema,
    /// The FormSet prefix its panel posts under.
    prefix: String,
    pk: &'static FieldSchema,
    /// Fields a row may write: not the PK, a pin, or a read-only field.
    writable: Vec<&'static FieldSchema>,
    scope: ParentScope,
    /// The child table's queryset-hook scope for this request.
    rows: RowScope,
    /// Secret field names: an empty one on an edit keeps the stored value.
    secrets: Vec<&'static str>,
    /// The registration's `max_num`.
    max_num: Option<usize>,
    /// Superuser-only fields on add, which an INSERT defaults.
    add_locked: Vec<&'static str>,
}

impl InlineTarget {
    #[allow(clippy::too_many_arguments)]
    fn new(
        parent_table: &str,
        child: &'static ModelSchema,
        display: &[&'static FieldSchema],
        inline_readonly: &[&'static str],
        max_num: Option<usize>,
        scope: ParentScope,
        state: &AppState,
        parts: &Parts,
    ) -> Option<Self> {
        let pk = child.primary_key()?;
        let cfg = admin_config_or_default(child);
        let pins = scope.columns();
        // An inline row may be added or changed: lock for both.
        let locked = inline_locks(child, inline_readonly, &pins, Some(state));
        let add = state.locked_fields(child, crate::auth::object_permissions::AdminWrite::Add);
        let secrets = display
            .iter()
            .filter(|f| is_secret_field(&cfg, f))
            .map(|f| f.name)
            .collect();
        let writable = display
            .iter()
            .copied()
            .filter(|f| {
                f.accepts_input(WriteKind::Update)
                    && f.column != pk.column
                    && !locked.contains(&f.name)
            })
            .collect();
        Some(Self {
            child,
            prefix: formset_prefix(parent_table, child.table, &pins),
            pk,
            writable,
            scope,
            rows: RowScope::of(child, parts),
            secrets,
            max_num,
            add_locked: add.superuser_only,
        })
    }

    /// `pk = <pk>` under this parent and inside the hook scope.
    fn row_where(&self, pk: SqlValue) -> WhereExpr {
        self.rows
            .constrain(self.scope.row_where(self.pk.column, pk))
    }

    /// Whether the user left `field` of an existing row as it was shown.
    fn untouched(&self, field: &FieldSchema, row: &HashMap<String, String>) -> bool {
        row.get(&mark_key(field))
            .is_some_and(|mark| *mark == shown_mark(field, row.get(field.name).map(String::as_str)))
    }

    /// `edit` drops an empty secret and each untouched field, so what is
    /// stored now stays; an add leaves an unsent defaulted field to its column default.
    fn values(
        &self,
        row: &HashMap<String, String>,
        edit: bool,
    ) -> Result<Vec<(&'static str, SqlValue)>, crate::forms::FormError> {
        self.writable
            .iter()
            .filter(|f| {
                if edit {
                    !(self.untouched(f, row)
                        || self.secrets.contains(&f.name)
                            && row.get(f.name).is_none_or(String::is_empty))
                } else {
                    !crate::forms::blank_takes_default(f, row.get(f.name).map(String::as_str))
                }
            })
            .map(|f| {
                let value = crate::forms::parse_form_value(f, row.get(f.name).map(String::as_str))?;
                Ok((f.column, value))
            })
            .collect()
    }

    /// The step a row's own page runs before its write. A hook sees the parent
    /// pins, but cannot move the row to another parent.
    async fn derive(
        &self,
        state: &AppState,
        parts: &Parts,
        before: Option<&serde_json::Value>,
        values: &mut Vec<(&'static str, SqlValue)>,
    ) -> Result<(), String> {
        let pins = self.scope.columns();
        values.extend(self.scope.0.iter().cloned());
        super::views::derive_and_check(state, parts, self.child, before, values).await?;
        values.retain(|(c, _)| !pins.contains(c));
        Ok(())
    }

    /// The stored rows for `pks` in two reads at most: those under
    /// this parent, then which of the rest exist under another.
    async fn fetch_own_many(
        &self,
        pool: &Pool,
        parts: &Parts,
        pks: Vec<SqlValue>,
    ) -> Result<OwnRows, ExecError> {
        let mut out = OwnRows(HashMap::new());
        if pks.is_empty() {
            return Ok(out);
        }
        let in_pks = |pks: Vec<SqlValue>| Filter::new(self.pk.column, Op::In, SqlValue::List(pks));
        let mut filters = vec![in_pks(pks.clone())];
        filters.extend(self.scope.filters());
        let fields: Vec<&'static FieldSchema> = self.child.scalar_fields().collect();
        let query = SelectQuery {
            where_clause: self.rows.constrain(WhereExpr::and_predicates(filters)),
            ..SelectQuery::new(self.child)
        };
        for row in select_rows_as_json(&query, &fields, pool).await? {
            let visible = crate::auth::object_permissions::is_allowed(
                self.child.table,
                "view",
                parts,
                Some(&row),
            );
            let key = pk_key(&row, self.pk);
            out.0
                .insert(key, if visible { Own::Row(row) } else { Own::Foreign });
        }
        let rest: Vec<SqlValue> = pks
            .into_iter()
            .filter(|pk| !out.0.contains_key(&pk.to_display_string()))
            .collect();
        if rest.is_empty() {
            return Ok(out);
        }
        let any_parent = SelectQuery {
            where_clause: WhereExpr::Predicate(in_pks(rest)),
            ..SelectQuery::new(self.child)
        };
        for row in select_rows_as_json(&any_parent, &[self.pk], pool).await? {
            out.0.insert(pk_key(&row, self.pk), Own::Foreign);
        }
        Ok(out)
    }

    /// `true` when every submitted value equals the stored one, read
    /// the way the edit form renders it. A typed secret is always a
    /// change: comparing it would make the skip a guessing oracle.
    fn unchanged(&self, before: &serde_json::Value, values: &[(&'static str, SqlValue)]) -> bool {
        values.iter().all(|(column, submitted)| {
            let Some(f) = self.writable.iter().find(|f| f.column == *column) else {
                return false;
            };
            if self.secrets.contains(&f.name) {
                return false;
            }
            let stored = crate::admin::render::render_value_for_input_json(before, f);
            crate::forms::parse_form_value(f, Some(&stored)).is_ok_and(|v| v == *submitted)
        })
    }
}

/// A child PK's stored row as [`InlineTarget::fetch_own_many`] read it.
enum Own {
    Row(serde_json::Value),
    /// Under another parent, or hidden by the `view` hook.
    Foreign,
}

/// Prefetched child rows keyed by PK text; an absent key is a gone row.
struct OwnRows(HashMap<String, Own>);

impl OwnRows {
    /// The stored row, when it is this parent's and visible.
    fn stored(&self, pk: &SqlValue) -> Option<&serde_json::Value> {
        match self.0.get(&pk.to_display_string()) {
            Some(Own::Row(row)) => Some(row),
            _ => None,
        }
    }

    /// The child row under this parent; `None` when no row has this PK.
    ///
    /// # Errors
    /// [`AdminError::RowNotFound`] when the PK belongs to another parent
    /// or the `view` hook refuses the row.
    fn get(
        &self,
        child: &'static ModelSchema,
        pk: &SqlValue,
        raw_pk: &str,
    ) -> Result<Option<serde_json::Value>, AdminError> {
        match self.0.get(&pk.to_display_string()) {
            Some(Own::Row(row)) => Ok(Some(row.clone())),
            Some(Own::Foreign) => Err(AdminError::RowNotFound {
                table: child.table.to_owned(),
                pk: raw_pk.to_owned(),
            }),
            None => Ok(None),
        }
    }
}

/// A fetched row's PK text; rows are keyed by field name.
fn row_pk_text(row: &serde_json::Value, pk: Option<&FieldSchema>) -> String {
    pk.map_or_else(
        || row.get("id").map(stringify_pk).unwrap_or_default(),
        |pk| pk_key(row, pk),
    )
}

/// A fetched row's PK as [`SqlValue::to_display_string`] spells it.
fn pk_key(row: &serde_json::Value, pk: &FieldSchema) -> String {
    row.get(pk.name)
        .or_else(|| row.get(pk.column))
        .map(stringify_pk)
        .unwrap_or_default()
}

/// An inline row's FK values, checked after the plan loop.
struct PendingLink {
    /// How the refusal names the row: its slot number or its PK.
    row: String,
    slot: usize,
    values: Vec<(&'static str, SqlValue)>,
    /// An update's PK and stored row.
    stored: Option<(SqlValue, serde_json::Value)>,
}

/// Why [`plan_post`] refused the inline rows.
pub(crate) enum InlinePlanError {
    /// A gate or lookup error: the response is the error's own.
    Admin(AdminError),
    /// An edited child row was deleted after the page loaded, a row
    /// failed to parse (#2339), or the rows would pass `max_num`. The
    /// form re-renders with this message.
    Rejected(FormRefusal),
    /// A malformed or oversized management form (#1892). The form re-renders.
    BadFormset(crate::forms::formset::FormSetError),
}

impl From<AdminError> for InlinePlanError {
    fn from(e: AdminError) -> Self {
        Self::Admin(e)
    }
}

impl From<ExecError> for InlinePlanError {
    fn from(e: ExecError) -> Self {
        Self::Admin(e.into())
    }
}

/// Inline writes that passed the child tables' admin gates. Every
/// UPDATE and DELETE is keyed on the parent; every INSERT pins it.
pub(crate) struct InlinePlan {
    targets: Vec<TargetPlan>,
    /// The parent row, locked in the save tx before any `max_num` recount.
    parent: (&'static ModelSchema, SqlValue),
}

/// One inline's writes: existing rows first, then inserts.
struct TargetPlan {
    child: &'static ModelSchema,
    pk: &'static FieldSchema,
    accounts: AccountRemoval,
    existing: Vec<InlineWrite>,
    inserts: Vec<InlineInsert>,
    /// `max_num` and every live row of the parent, recounted in the save tx.
    cap: Option<(usize, WhereExpr)>,
}

/// Every child row is audited, as on its own page.
enum InlineWrite {
    Update {
        query: crate::core::UpdateQuery,
        /// Re-read after the write to check the row is still in scope.
        pk: SqlValue,
        /// The row the plan was checked against.
        before: serde_json::Value,
        audit: ChildAudit,
        /// An extra host's claim, as on its own page.
        #[cfg(feature = "tenancy")]
        claims: crate::tenancy::org_host::AdminClaims,
        at: RowAt,
    },
    Delete {
        query: InlineRemove,
        pk: SqlValue,
    },
}

/// One child row an inline write touches, for its admin signals.
pub(crate) enum ChildSignal {
    Save {
        table: &'static str,
        pk: String,
        change: bool,
    },
    Delete {
        table: &'static str,
        pk: String,
    },
}

impl ChildSignal {
    /// `admin_pre_*` when `pre`, else `admin_post_*`.
    pub(crate) async fn send(self, pre: bool, state: &AppState) {
        use crate::orm::signals::admin::{self as sig, AdminDeleteContext, AdminSaveContext};
        let tenant = state.config.tenant.clone();
        match self {
            Self::Save { table, pk, change } => {
                let ctx = AdminSaveContext::new(table, pk, change).with_tenant(tenant);
                if pre {
                    sig::send_admin_pre_save(ctx).await;
                } else {
                    sig::send_admin_post_save(ctx).await;
                }
            }
            Self::Delete { table, pk } => {
                let ctx = AdminDeleteContext::new(table, pk).with_tenant(tenant);
                if pre {
                    sig::send_admin_pre_delete(ctx).await;
                } else {
                    sig::send_admin_post_delete(ctx).await;
                }
            }
        }
    }
}

impl InlinePlan {
    /// Extra hosts the plan writes, locked before the save reads anything.
    #[cfg(feature = "tenancy")]
    pub(crate) fn extra_hosts(&self) -> Vec<String> {
        let mut out = Vec::new();
        for t in &self.targets {
            for w in &t.existing {
                if let InlineWrite::Update { claims, .. } = w {
                    out.extend(claims.extra_host().map(str::to_owned));
                }
            }
            out.extend(
                t.inserts
                    .iter()
                    .filter_map(|i| i.claims.extra_host().map(str::to_owned)),
            );
        }
        out
    }

    /// Whether the plan writes any row of `table`.
    #[cfg(any(feature = "tenancy", feature = "admin-staff"))]
    pub(crate) fn writes(&self, table: &str) -> bool {
        self.targets
            .iter()
            .any(|t| t.child.table == table && !(t.existing.is_empty() && t.inserts.is_empty()))
    }

    /// The rows this plan will write, for `admin_pre_*`; a new row's PK is
    /// empty unless the form typed it.
    pub(crate) fn planned_rows(&self) -> Vec<ChildSignal> {
        let mut out = Vec::new();
        for t in &self.targets {
            let table = t.child.table;
            for w in &t.existing {
                out.push(match w {
                    InlineWrite::Update { pk, .. } => ChildSignal::Save {
                        table,
                        pk: pk.to_display_string(),
                        change: true,
                    },
                    InlineWrite::Delete { pk, .. } => ChildSignal::Delete {
                        table,
                        pk: pk.to_display_string(),
                    },
                });
            }
            for i in &t.inserts {
                let pk = i
                    .query
                    .columns
                    .iter()
                    .position(|c| *c == t.pk.column)
                    .map(|n| i.query.values[n].to_display_string())
                    .unwrap_or_default();
                out.push(ChildSignal::Save {
                    table,
                    pk,
                    change: false,
                });
            }
        }
        out
    }
}

/// A `soft_delete` child is stamped, as the main delete does (#2453).
enum InlineRemove {
    Hard {
        query: crate::core::DeleteQuery,
        /// The reached tables whose codename the user lacks, read at plan time.
        denied: Vec<(&'static str, Cascaded)>,
    },
    Soft(crate::core::UpdateQuery),
}

impl InlineRemove {
    fn where_clause(&self) -> &WhereExpr {
        match self {
            Self::Hard { query, .. } => &query.where_clause,
            Self::Soft(q) => &q.where_clause,
        }
    }

    /// The first table a hard delete would reach that this user may not
    /// delete from or change, as the parent's own delete checks.
    async fn cascade_refusal(
        &self,
        tx: &mut crate::sql::PoolTx<'_>,
        parts: &Parts,
    ) -> Result<Option<(&'static str, Cascaded)>, ExecError> {
        let Self::Hard { query, denied } = self else {
            return Ok(None);
        };
        let at = (parts, crate::auth::object_permissions::Hooks::All);
        let rows = query.where_clause.clone();
        crate::auth::object_permissions::cascade::cascade_refusal(tx, at, query.model, rows, denied)
            .await
    }

    fn op(&self) -> crate::orm::audit::AuditOp {
        match self {
            Self::Hard { .. } => crate::orm::audit::AuditOp::Delete,
            Self::Soft(_) => crate::orm::audit::AuditOp::SoftDelete,
        }
    }

    async fn run(&self, tx: &mut crate::sql::PoolTx<'_>) -> Result<u64, ExecError> {
        match self {
            Self::Hard { query, .. } => crate::sql::delete_tx(query, tx).await,
            Self::Soft(q) => crate::sql::update_tx(q, tx).await,
        }
    }
}

struct InlineInsert {
    query: crate::core::InsertQuery,
    /// The audit form of the new row.
    audit: HashMap<String, String>,
    #[cfg(feature = "tenancy")]
    claims: crate::tenancy::org_host::AdminClaims,
    at: RowAt,
}

/// What a child UPDATE's audit entry diffs its locked row against.
struct ChildAudit {
    pk: String,
    form: HashMap<String, String>,
}

/// Check every submitted inline row (FK and generic) against the child
/// table's admin gates and build its write. Writes nothing.
///
/// A row per FormSet slot: a slot past `INITIAL_FORMS` (or, without it, an
/// empty PK) with content → INSERT; an existing row with the DELETE box →
/// DELETE, without it → UPDATE. A row whose values fail to parse
/// refuses the whole POST.
///
/// Only the fields the user changed are written, see [`shown_mark`].
/// An unchanged existing row is skipped: no gate, no write. Deleting a
/// row that is already gone counts as done.
///
/// # Errors
/// [`AdminError::ReadOnly`] or [`AdminError::Forbidden`] when a child
/// gate refuses a row; [`AdminError::RowNotFound`] when a submitted child
/// PK is under another parent or hidden by its `view` hook; [`InlinePlanError::Rejected`] when an edited
/// row no longer exists, a row fails to parse, or the rows would pass `max_num`.
pub(crate) async fn plan_post(
    state: &AppState,
    parts: &Parts,
    parent_model: &'static ModelSchema,
    parent_pk: &SqlValue,
    form: &HashMap<String, String>,
) -> Result<InlinePlan, InlinePlanError> {
    let mut plan = InlinePlan {
        targets: Vec::new(),
        parent: (parent_model, parent_pk.clone()),
    };
    for target in inline_targets(state, parts, parent_model, parent_pk).await? {
        plan_target(state, parts, &target, form, &mut plan).await?;
    }
    Ok(plan)
}

/// Every inline on `parent_model` whose child table this admin shows.
async fn inline_targets(
    state: &AppState,
    parts: &Parts,
    parent_model: &'static ModelSchema,
    parent_pk: &SqlValue,
) -> Result<Vec<InlineTarget>, ExecError> {
    let mut out = Vec::new();
    for inline in for_parent_table(parent_model.table) {
        let Some(child) = lookup_model(state, inline.child_table) else {
            continue;
        };
        if child.field_by_column(inline.fk_column).is_none() {
            continue;
        }
        let scope = ParentScope(vec![(inline.fk_column, parent_pk.clone())]);
        let display = resolve_render_fields(child, inline);
        out.extend(InlineTarget::new(
            parent_model.table,
            child,
            &display,
            inline.readonly_fields,
            inline.max_num,
            scope,
            state,
            parts,
        ));
    }

    let generic = generic_for_parent_table(parent_model.table);
    if generic.is_empty() {
        return Ok(out);
    }
    let Some(ct_id) = resolve_ct_id_for_schema(&state.pool, parent_model).await? else {
        return Ok(out);
    };
    let parent_pk_i64 = match parent_pk {
        SqlValue::I64(v) => *v,
        SqlValue::I32(v) => i64::from(*v),
        SqlValue::I16(v) => i64::from(*v),
        _ => return Ok(out),
    };
    for inline in generic {
        let Some(child) = lookup_model(state, inline.child_table) else {
            continue;
        };
        if child.field_by_column(inline.ct_column).is_none()
            || child.field_by_column(inline.pk_column).is_none()
        {
            continue;
        }
        let scope = ParentScope(vec![
            (inline.ct_column, SqlValue::I64(ct_id)),
            (inline.pk_column, SqlValue::I64(parent_pk_i64)),
        ]);
        let display = resolve_render_fields_generic(child, inline);
        out.extend(InlineTarget::new(
            parent_model.table,
            child,
            &display,
            inline.readonly_fields,
            inline.max_num,
            scope,
            state,
            parts,
        ));
    }
    Ok(out)
}

async fn plan_target(
    state: &AppState,
    parts: &Parts,
    target: &InlineTarget,
    form: &HashMap<String, String>,
    plan: &mut InlinePlan,
) -> Result<(), InlinePlanError> {
    let table = target.child.table;
    let prefix = target.prefix.as_str();
    // Messages name the model, as the parent's do.
    let name = target.child.name;
    // No management form: the panel was not rendered, nothing to do.
    let total_forms = match crate::forms::formset::total_forms(form, prefix) {
        Ok(n) => n,
        Err(crate::forms::formset::FormSetError::MissingTotalForms(_)) => return Ok(()),
        Err(e) => return Err(InlinePlanError::BadFormset(e)),
    };
    let refused = |action: &'static str| AdminError::Forbidden {
        table: table.to_owned(),
        action,
    };
    let read_only = || AdminError::ReadOnly {
        table: table.to_owned(),
    };
    // Never skipped quietly: the user must see the row is not saved (#2339).
    let at = |slot: usize, row: &str| RowAt {
        row: row.to_owned(),
        prefix: prefix.to_owned(),
        slot,
    };
    let refused_row = |idx: usize, row: &str, why: FormRefusal| {
        InlinePlanError::Rejected(why.in_row(name, &at(idx, row)))
    };
    let bad_row = |idx: usize, e: crate::forms::FormError| {
        let why = FormRefusal::of_value(target.child, &e);
        refused_row(idx, &(idx + 1).to_string(), why)
    };
    // Checked again by the write, which no longer knows the row.
    let bad_limits = |idx: usize, row: &str, e: crate::core::QueryError| {
        refused_row(idx, row, FormRefusal::of_limits(target.child, &e))
    };

    // Slots past INITIAL_FORMS are new rows, so a typed natural PK
    // inserts rather than updates (#1717).
    let initial = crate::forms::formset::initial_forms(form, prefix);
    let natural_pk = (!target.pk.auto).then_some(target.pk);
    let cfg = admin_config_or_default(target.child);
    let mut out = TargetPlan {
        child: target.child,
        pk: target.pk,
        accounts: AccountRemoval::of(&state.pool, target.child).await?,
        existing: Vec::new(),
        inserts: Vec::new(),
        cap: None,
    };
    let is_new = |idx: usize, raw_pk: &str| slot_is_new(initial, idx, raw_pk);
    let rows = crate::forms::formset::row_payloads(form, prefix, total_forms);
    // Every existing row's stored state in one read, not one per row.
    let existing_raw: Vec<String> = rows
        .iter()
        .enumerate()
        .filter_map(|(idx, row)| {
            let raw_pk = row.get(target.pk.name)?;
            (!is_new(idx, raw_pk)).then(|| raw_pk.clone())
        })
        .collect();
    // Each key as the row stores it (a SQLite UUID may be TEXT).
    let stored: HashMap<&str, SqlValue> = super::helpers::parse_keys(
        state,
        target.child,
        target.pk,
        existing_raw.iter().map(String::as_str),
    )
    .await?
    .into_iter()
    .collect();
    let own = target
        .fetch_own_many(&state.pool, parts, stored.values().cloned().collect())
        .await?;
    // Distinct PKs: a repeated DELETE slot removes one row (#1717).
    let mut deleted: HashSet<String> = HashSet::new();
    // FK links to check, in row order: one read per target after the loop.
    let mut links: Vec<PendingLink> = Vec::new();
    // Async: a derived-field hook may hash a password off the runtime.
    let planned: Result<(), InlinePlanError> = async {
        for (idx, mut row) in rows.into_iter().enumerate() {
            let raw_pk = row.get(target.pk.name).cloned().unwrap_or_default();
            let delete_flag = row
                .get("DELETE")
                .is_some_and(|s| s == "on" || s == "true" || s == "1");

            if is_new(idx, &raw_pk) {
                // Blank extra rows stay blank; a range or colour input always posts a value.
                let has_content = target
                    .writable
                    .iter()
                    .chain(&natural_pk)
                    .filter(|f| !always_posts(&cfg, f))
                    .any(|f| row.get(f.name).is_some_and(|s| !s.trim().is_empty()));
                if !has_content || delete_flag {
                    continue;
                }
                if !state.can_add(table) {
                    return Err(read_only().into());
                }
                if !crate::auth::object_permissions::is_allowed(table, "add", parts, None) {
                    return Err(refused("add").into());
                }
                let shown = (idx + 1).to_string();
                super::views::settle_posted(target.child, &mut row, None);
                let mut values = target.values(&row, false).map_err(|e| bad_row(idx, e))?;
                #[cfg(feature = "tenancy")]
                let claims = crate::tenancy::org_host::AdminClaims::of(table, &mut values, None)
                    .map_err(|e| refused_row(idx, &shown, e.to_string().into()))?;
                if let Some(pk) = natural_pk {
                    if let Some(why) = FormRefusal::unreachable_key(pk, &raw_pk) {
                        return Err(refused_row(idx, &shown, why));
                    }
                    let value =
                        crate::forms::parse_pk_string(pk, &raw_pk).map_err(|e| bad_row(idx, e))?;
                    values.push((pk.column, value));
                }
                crate::auth::object_permissions::default_locked_flags(
                    target.child,
                    &target.add_locked,
                    &mut values,
                );
                target
                    .derive(state, parts, None, &mut values)
                    .await
                    .map_err(|e| refused_row(idx, &shown, e.into()))?;
                links.push(PendingLink {
                    row: shown.clone(),
                    slot: idx,
                    values: values.clone(),
                    stored: None,
                });
                let (mut columns, mut sql_values): (Vec<&'static str>, Vec<SqlValue>) =
                    values.into_iter().unzip();
                for (column, value) in &target.scope.0 {
                    columns.push(column);
                    sql_values.push(value.clone());
                }
                // Schema-driven INSERT: nothing else supplies these (#1464).
                crate::forms::stamp_auto_timestamps(target.child, &mut columns, &mut sql_values);
                // MySQL cannot read back a DB-default UUID key; the scope re-read needs it.
                if target.pk.auto && !columns.contains(&target.pk.column) {
                    if let crate::core::FieldType::Uuid = target.pk.ty {
                        columns.push(target.pk.column);
                        sql_values.push(SqlValue::Uuid(uuid::Uuid::now_v7()));
                    }
                }
                let audit = {
                    let written: Vec<(&'static str, SqlValue)> = columns
                        .iter()
                        .copied()
                        .zip(sql_values.iter().cloned())
                        .collect();
                    // The pins are not form input; the snapshot still names the parent.
                    let mut row = row.clone();
                    for (column, value) in &target.scope.0 {
                        if let Some(f) = target.child.field_by_column(column) {
                            row.insert(f.name.to_owned(), value.to_display_string());
                        }
                    }
                    super::audit::audit_form(target.child, &cfg, &row, &written)
                };
                // The new PK feeds the scope re-read, audit entry and `admin_post_save`.
                let mut query = crate::core::InsertQuery::new(target.child, columns, sql_values);
                query.returning = vec![target.pk.column];
                query.validate().map_err(|e| bad_limits(idx, &shown, e))?;
                out.inserts.push(InlineInsert {
                    query,
                    audit,
                    #[cfg(feature = "tenancy")]
                    claims,
                    at: at(idx, &shown),
                });
                continue;
            }

            let pk = match stored.get(raw_pk.as_str()) {
                Some(key) => key.clone(),
                None => crate::forms::parse_pk_string(target.pk, &raw_pk)
                    .map_err(|e| bad_row(idx, e))?,
            };

            if delete_flag {
                if !state.can_delete(table) {
                    return Err(read_only().into());
                }
                if !deleted.insert(pk.to_display_string()) {
                    continue;
                }
                let Some(before) = own.get(target.child, &pk, &raw_pk)? else {
                    continue;
                };
                if !crate::auth::object_permissions::is_allowed(
                    table,
                    "delete",
                    parts,
                    Some(&before),
                ) {
                    return Err(refused("delete").into());
                }
                // `row_where` holds the live-rows scope, so a stamp lands once.
                let query = match target.child.soft_delete_column {
                    Some(col) => {
                        let stamp = SqlValue::DateTime(chrono::Utc::now());
                        let set = vec![crate::core::Assignment::new(col, stamp)];
                        InlineRemove::Soft(crate::core::UpdateQuery::new(
                            target.child,
                            set,
                            target.row_where(pk.clone()),
                        ))
                    }
                    None => InlineRemove::Hard {
                        query: crate::core::DeleteQuery::new(target.child, target.row_where(pk.clone())),
                        denied: super::views::cascade_denied(state, target.child),
                    },
                };
                out.existing.push(InlineWrite::Delete { query, pk });
                continue;
            }

            super::views::settle_posted(target.child, &mut row, own.stored(&pk));
            let mut values = target.values(&row, true).map_err(|e| bad_row(idx, e))?;
            let shown = target.writable.iter().any(|f| target.untouched(f, &row));
            if values.is_empty() && !shown {
                continue;
            }
            let Some(before) = own.get(target.child, &pk, &raw_pk)? else {
                return Err(InlinePlanError::Rejected(format!(
                "{name} row {raw_pk} was deleted after this page loaded. Reload the page and try again."
            ).into()));
            };
            // Nothing touched: another user's edit meanwhile stays.
            if values.is_empty() {
                continue;
            }
            #[cfg(feature = "tenancy")]
            let claims =
                crate::tenancy::org_host::AdminClaims::of(table, &mut values, Some(&before))
                    .map_err(|e| refused_row(idx, &raw_pk, e.to_string().into()))?;
            super::views::keep_echoed_lossy(target.child, &row, Some(&before), &mut values);
            if target.unchanged(&before, &values) {
                continue;
            }
            if state.is_read_only(table) {
                return Err(read_only().into());
            }
            if !crate::auth::object_permissions::is_allowed(table, "change", parts, Some(&before)) {
                return Err(refused("change").into());
            }
            crate::forms::stamp_auto_now(target.child, &mut values);
            target
                .derive(state, parts, Some(&before), &mut values)
                .await
                .map_err(|e| refused_row(idx, &raw_pk, e.into()))?;
            links.push(PendingLink {
                row: raw_pk.clone(),
                slot: idx,
                values: values.clone(),
                stored: Some((pk.clone(), before.clone())),
            });
            let audit = ChildAudit {
                pk: pk.to_display_string(),
                form: super::audit::audit_form(target.child, &cfg, &row, &values),
            };
            let set = values
                .into_iter()
                .map(|(column, value)| crate::core::Assignment::new(column, value))
                .collect();
            let query =
                crate::core::UpdateQuery::new(target.child, set, target.row_where(pk.clone()));
            query.validate().map_err(|e| bad_limits(idx, &raw_pk, e))?;
            out.existing.push(InlineWrite::Update {
                query,
                pk,
                before,
                audit,
                #[cfg(feature = "tenancy")]
                claims,
                at: at(idx, &raw_pk),
            });
        }
        Ok(())
    }
    .await;
    // Rows before a refused one were checked first, so check their links first.
    let writes: Vec<super::queryset_hooks::LinkedWrite<'_>> = links
        .iter()
        .map(|l| super::queryset_hooks::LinkedWrite {
            values: &l.values,
            stored: l.stored.as_ref().map(|(pk, _)| (target.pk, pk)),
            held: l.stored.as_ref().map(|(_, row)| row),
        })
        .collect();
    if let Some((i, why)) =
        super::views::hidden_fk_refusal(state, parts, target.child, &writes).await?
    {
        return Err(refused_row(links[i].slot, &links[i].row, why));
    }
    planned?;
    // `max_num` caps the rows a POST that adds any may leave (#1717):
    // every live row of the parent, not only those the hooks show.
    if let Some(max) = target.max_num.filter(|_| !out.inserts.is_empty()) {
        let live =
            crate::orm::soft_delete::compose_with_active(target.child, target.scope.all_where());
        let count = crate::core::CountQuery {
            model: target.child,
            where_clause: live.clone(),
            search: None,
            source: None,
        };
        let existing = usize::try_from(crate::sql::count_rows_pool(&count, &state.pool).await?)
            .unwrap_or(usize::MAX);
        let deletes = out
            .existing
            .iter()
            .filter(|w| matches!(w, InlineWrite::Delete { .. }))
            .count();
        let deletes_needed = existing
            .saturating_add(out.inserts.len())
            .saturating_sub(max);
        out.cap = Some((max, live));
        if deletes_needed > deletes {
            return Err(InlinePlanError::Rejected(
                format!("{name} allows at most {max} rows here.").into(),
            ));
        }
    }
    plan.targets.push(out);
    Ok(())
}

/// Why [`apply_plan_tx`] failed; the whole edit rolls back (#2339).
pub(crate) enum InlineApplyError {
    /// The database refused a write to `child`.
    Write {
        child: &'static ModelSchema,
        error: ExecError,
        /// The row, when the write of one row was refused.
        at: Option<RowAt>,
    },
    /// A delete the inserts needed to stay within `max_num` removed nothing.
    MaxNum { child: &'static ModelSchema },
    /// A hook refused the locked row, or a written row left the child's scope or failed `add`.
    Forbidden {
        child: &'static ModelSchema,
        action: &'static str,
    },
    /// The save would leave no active operator.
    Accounts(String),
    /// A child's hard delete would reach rows of `table` the user may not delete or change.
    Cascade { table: &'static str, how: Cascaded },
    /// A routing value another tenant holds.
    #[cfg(feature = "tenancy")]
    Claim {
        child: &'static ModelSchema,
        error: crate::tenancy::org_host::ClaimError,
    },
}

/// Run a checked plan in the parent's `tx`; the caller rolls back on error.
/// Audit entries go in `tx` for an `audit(...)` child, else to the caller for after the commit.
pub(crate) async fn apply_plan_tx(
    tx: &mut crate::sql::PoolTx<'static>,
    parts: &Parts,
    plan: InlinePlan,
) -> Result<InlineApplied, InlineApplyError> {
    use super::views::Written;
    use crate::orm::audit::{AuditOp, DiffEmit, RowDiffWrite};
    let mut after_commit = Vec::new();
    // The rows written, for `admin_post_*` after the commit.
    let mut written_rows = Vec::new();
    // Concurrent saves of this parent queue here, so each recount sees the last commit.
    if let Some(first) = plan.targets.iter().find(|t| t.cap.is_some()) {
        let (model, pk) = plan.parent;
        if let Some(pk_field) = model.primary_key() {
            let parent = SelectQuery {
                lock_mode: Some(crate::core::LockMode {
                    silent_on_sqlite: true,
                    ..crate::core::LockMode::default()
                }),
                ..SelectQuery::by_pk(model, pk_field.column, pk)
            };
            crate::sql::select_one_row_as_json_tx(tx, &parent, &[pk_field])
                .await
                .map_err(|error| InlineApplyError::Write {
                    child: first.child,
                    error,
                    at: None,
                })?;
        }
    }
    for target in plan.targets {
        let child = target.child;
        let table = child.table;
        let refused = |error| InlineApplyError::Write {
            child,
            error,
            at: None,
        };
        let refused_at = |error, at| InlineApplyError::Write {
            child,
            error,
            at: Some(at),
        };
        let fields: Vec<&'static FieldSchema> = child.scalar_fields().collect();
        // Locked in `tx`, so an entry records the row the write changes.
        let locked = |where_clause: &WhereExpr| SelectQuery {
            where_clause: where_clause.clone(),
            lock_mode: Some(crate::core::LockMode {
                silent_on_sqlite: true,
                ..crate::core::LockMode::default()
            }),
            ..SelectQuery::new(child)
        };
        let mut entries: Vec<crate::orm::audit::PendingEntry> = Vec::new();
        // Judged after every write of this target: one row may replace another.
        let mut left: Vec<AccountsLeft> = Vec::new();
        for write in target.existing {
            match write {
                InlineWrite::Update {
                    query,
                    pk,
                    before,
                    audit,
                    #[cfg(feature = "tenancy")]
                    claims,
                    at,
                } => {
                    // `change` judged again on the row locked here, as the parent's edit.
                    if crate::auth::object_permissions::Hooks::All.judges(table, Some("change"))
                        && lock_judged_row(tx, parts, locked(&query.where_clause), "change")
                            .await?
                            .is_none()
                    {
                        continue;
                    }
                    let rows = std::slice::from_ref(&before);
                    left.push(AccountsLeft::lock(tx, table, rows).await.map_err(refused)?);
                    let written = crate::orm::audit::update_one_with_row_diff_tx(
                        tx,
                        &query,
                        locked(&query.where_clause),
                        &fields,
                        |row| {
                            super::audit::admin_audit_diff_entry(child, &audit.pk, row, &audit.form)
                        },
                        DiffEmit::Deferred,
                    )
                    .await
                    .map_err(|e| refused_at(e, at))?;
                    if let RowDiffWrite::Written { deferred } = written {
                        let key = pk.to_display_string();
                        #[cfg(feature = "tenancy")]
                        claim_written(tx, child, &claims, &pk).await?;
                        admit_written(tx, parts, child, target.pk, pk, Written::Edited).await?;
                        entries.extend(deferred);
                        written_rows.push(ChildSignal::Save {
                            table,
                            pk: key,
                            change: true,
                        });
                    }
                }
                // Gone or hidden: deleted or moved since the plan was checked.
                InlineWrite::Delete { query, pk } => {
                    let select = locked(query.where_clause());
                    let Some(row) = lock_judged_row(tx, parts, select, "delete").await? else {
                        continue;
                    };
                    if let Some((table, how)) =
                        query.cascade_refusal(tx, parts).await.map_err(refused)?
                    {
                        return Err(InlineApplyError::Cascade { table, how });
                    }
                    let (rows, pks) = (std::slice::from_ref(&row), std::slice::from_ref(&pk));
                    left.push(
                        target
                            .accounts
                            .before(tx, table, rows, pks)
                            .await
                            .map_err(refused)?,
                    );
                    if query.run(tx).await.map_err(refused)? == 0 {
                        continue;
                    }
                    let pk = pk.to_display_string();
                    entries.push(super::audit::admin_row_snapshot_entry(
                        child,
                        pk.clone(),
                        query.op(),
                        &row,
                        None,
                    ));
                    written_rows.push(ChildSignal::Delete { table, pk });
                }
            }
        }
        // Recount in `tx`, after the deletes: a delete that removed nothing
        // frees no room, and a racing save's rows count. MySQL needs a locking
        // pk read to see the latest commit; elsewhere a plain COUNT does.
        if let Some((max, live)) = &target.cap {
            let live_rows = if tx.dialect().plain_reads_see_snapshot() {
                crate::sql::select_rows_as_json_tx(tx, &locked(live), &[target.pk])
                    .await
                    .map_err(refused)?
                    .len()
            } else {
                let count = crate::core::CountQuery {
                    model: child,
                    where_clause: live.clone(),
                    search: None,
                    source: None,
                };
                let n = crate::sql::count_rows_on(&mut *tx, &count)
                    .await
                    .map_err(refused)?;
                usize::try_from(n).unwrap_or(usize::MAX)
            };
            if live_rows.saturating_add(target.inserts.len()) > *max {
                return Err(InlineApplyError::MaxNum { child });
            }
        }
        for insert in target.inserts {
            let (pk, entry) = crate::orm::audit::insert_one_with_entry_tx(
                tx,
                &insert.query,
                target.pk,
                |pk| {
                    let pk = pk.to_display_string();
                    super::audit::admin_audit_entry(child, &pk, AuditOp::Create, &insert.audit)
                },
                DiffEmit::Deferred,
            )
            .await
            .map_err(|e| refused_at(e, insert.at))?;
            entries.extend(entry);
            let key = pk.to_display_string();
            #[cfg(feature = "tenancy")]
            claim_written(tx, child, &insert.claims, &pk).await?;
            admit_written(tx, parts, child, target.pk, pk, Written::Created).await?;
            written_rows.push(ChildSignal::Save {
                table,
                pk: key,
                change: false,
            });
        }
        for accounts in left {
            if let Some(why) = accounts.check(tx).await.map_err(refused)? {
                return Err(InlineApplyError::Accounts(why));
            }
        }
        // As on the child's own page: in `tx` for an `audit(...)` child,
        // else best-effort after the commit.
        match DiffEmit::for_model(child) {
            DiffEmit::InTx if !entries.is_empty() => {
                crate::orm::audit::emit_in_tx(tx, &entries)
                    .await
                    .map_err(refused)?;
            }
            DiffEmit::InTx => {}
            DiffEmit::Deferred => after_commit.extend(entries),
        }
    }
    Ok(InlineApplied {
        signals: written_rows,
        audit: after_commit,
    })
}

/// What a committed inline save still owes: its `admin_post_*` signals and
/// the best-effort audit entries of children without `audit(...)`.
pub(crate) struct InlineApplied {
    pub(crate) signals: Vec<ChildSignal>,
    pub(crate) audit: Vec<crate::orm::audit::PendingEntry>,
}

/// An extra host written inline is checked as on its own page.
#[cfg(feature = "tenancy")]
async fn claim_written(
    tx: &mut crate::sql::PoolTx<'_>,
    child: &'static ModelSchema,
    claims: &crate::tenancy::org_host::AdminClaims,
    pk: &SqlValue,
) -> Result<(), InlineApplyError> {
    claims
        .after_write(tx, pk)
        .await
        .map_err(|error| InlineApplyError::Claim { child, error })
}

/// The row `select` reads, locked in `tx` and judged for `action` by the
/// parent's rule: `None` when gone or hidden, a 403 when refused.
async fn lock_judged_row(
    tx: &mut crate::sql::PoolTx<'_>,
    parts: &Parts,
    select: SelectQuery,
    action: &'static str,
) -> Result<Option<serde_json::Value>, InlineApplyError> {
    let child = select.model;
    let judged = crate::auth::object_permissions::Hooks::All
        .judge_locked_rows(tx, parts, select, Some(action))
        .await
        .map_err(|error| InlineApplyError::Write {
            child,
            error,
            at: None,
        })?;
    // Its only error is the 403.
    let rows = super::views::admitted_rows(parts, child, judged, (action, None))
        .map_err(|_| InlineApplyError::Forbidden { child, action })?;
    Ok(rows.into_iter().next())
}

/// The plan only saw the row before the write; re-check what was written.
async fn admit_written(
    tx: &mut crate::sql::PoolTx<'_>,
    parts: &Parts,
    child: &'static ModelSchema,
    pk_field: &'static FieldSchema,
    pk: SqlValue,
    written: super::views::Written,
) -> Result<(), InlineApplyError> {
    match super::views::admits_written(tx, parts, child, pk_field, pk, written).await {
        Ok(true) => Ok(()),
        Ok(false) => Err(InlineApplyError::Forbidden {
            child,
            action: written.action(),
        }),
        Err(error) => Err(InlineApplyError::Write {
            child,
            error,
            at: None,
        }),
    }
}

// ============================================================ Editable generic rendering (issue #243)

/// As [`render_form_for_parent`] but for generic inlines (#243).
/// Mirrors the editable inline shape — hidden child PK + DELETE box
/// on existing rows, `extra` blank rows below — except the WHERE
/// uses the parent's ContentType id + PK pair.
///
/// # Errors
/// As [`render_generic_for_parent`].
pub async fn render_form_generic_for_parent(
    pool: &Pool,
    parent_model: &'static ModelSchema,
    parent_pk: SqlValue,
) -> Result<Vec<InlineFormPanel>, ExecError> {
    render_form_generic_for_parent_in(pool, parent_model, parent_pk, None, None).await
}

/// [`render_form_generic_for_parent`] as [`render_form_for_parent_in`] scopes it.
pub(crate) async fn render_form_generic_for_parent_in(
    pool: &Pool,
    parent_model: &'static ModelSchema,
    parent_pk: SqlValue,
    req: Option<(&AppState, &Parts, &FkChoices)>,
    submitted: Option<Submitted<'_>>,
) -> Result<Vec<InlineFormPanel>, ExecError> {
    let parts = req.map(|(_, p, _)| p);
    let registrations = generic_for_parent_table(parent_model.table);
    if registrations.is_empty() {
        return Ok(Vec::new());
    }
    let Some(ct_id) = resolve_ct_id_for_schema(pool, parent_model).await? else {
        return Ok(Vec::new());
    };
    let parent_pk_i64 = match &parent_pk {
        SqlValue::I64(v) => *v,
        SqlValue::I32(v) => i64::from(*v),
        SqlValue::I16(v) => i64::from(*v),
        _ => return Ok(Vec::new()),
    };

    let mut panels = Vec::with_capacity(registrations.len());
    for inline in registrations {
        let Some(child_model) = find_model_by_table(inline.child_table) else {
            continue;
        };
        if child_model.field_by_column(inline.ct_column).is_none()
            || child_model.field_by_column(inline.pk_column).is_none()
        {
            continue;
        }

        let display_fields = resolve_render_fields_generic(child_model, inline);
        let pk_field = child_model.primary_key();
        let order_pk: Vec<OrderItem> = pk_field
            .map(|pk| OrderItem::Column {
                column: pk.column,
                desc: false,
                nulls: NullsOrder::Default,
            })
            .into_iter()
            .collect();

        // #562 — composite AND (ct + pk); struct-update over ::new.
        let (can_add, can_delete) = panel_rights(req, child_model);
        let (cap, extra) = row_window(if can_add { inline.extra } else { 0 });
        let (mut rows, fetched) = visible_child_rows(
            pool,
            SelectQuery {
                where_clause: WhereExpr::And(vec![
                    WhereExpr::Predicate(Filter {
                        column: inline.ct_column,
                        op: Op::Eq,
                        value: SqlValue::I64(ct_id),
                    }),
                    WhereExpr::Predicate(Filter {
                        column: inline.pk_column,
                        op: Op::Eq,
                        value: SqlValue::I64(parent_pk_i64),
                    }),
                ]),
                order_by: order_pk,
                limit: Some(cap as i64 + 1),
                ..SelectQuery::new(child_model)
            },
            parts,
        )
        .await?;
        let name_of = |column: &'static str| {
            child_model
                .field_by_column(column)
                .map_or(column, |f| f.name)
        };
        let more_rows_filter = cut_rows(
            &mut rows,
            fetched,
            cap,
            &[
                (name_of(inline.ct_column), ct_id.to_string()),
                (name_of(inline.pk_column), parent_pk_i64.to_string()),
            ],
        );

        let pins = [inline.ct_column, inline.pk_column];
        let prefix = formset_prefix(parent_model.table, child_model.table, &pins);
        let initial_forms = rows.len();
        let locked = inline_locks(
            child_model,
            inline.readonly_fields,
            &pins,
            req.map(|(s, ..)| s),
        );
        let (total_forms, rendered_rows) = form_panel_rows(
            child_model,
            &display_fields,
            req.map(|(s, _, fk)| (s.config.admin_prefix.as_str(), fk)),
            (&prefix, &locked),
            &rows,
            (blank_rows(extra, inline.max_num, fetched), can_delete),
            submitted,
        );

        let mut field_labels: Vec<String> = display_fields
            .iter()
            .map(|f| crate::admin::render::caption(f))
            .collect();
        // Append a Delete column only when there's something to delete.
        if initial_forms > 0 && can_delete {
            field_labels.push("Delete".to_owned());
        }

        let label = if inline.label.is_empty() {
            child_model.name.to_owned()
        } else {
            inline.label.to_owned()
        };

        panels.push(InlineFormPanel {
            label,
            child_table: child_model.table.to_owned(),
            kind: match inline.kind {
                InlineKind::Tabular => "tabular".to_owned(),
                InlineKind::Stacked => "stacked".to_owned(),
            },
            prefix,
            total_forms,
            initial_forms,
            max_num: inline.max_num,
            field_labels,
            rows: rendered_rows,
            more_rows_filter,
        });
    }
    Ok(panels)
}

// Pre-rendered cells go into the template with `| safe`, so they are escaped here.
use crate::text::html_escape;

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(crate::Model, Debug)]
    #[rustango(table = "inl_ct_parent", app = "inl_ct")]
    #[allow(dead_code)]
    pub struct CtParent {
        #[rustango(primary_key)]
        pub id: i64,
    }

    /// A generic inline resolves its parent's content type from the cache.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn parent_content_type_lookup_is_cached() {
        use crate::core::Model as _;
        let pool = Pool::Sqlite(
            crate::sql::SqlitePool::connect("sqlite::memory:")
                .await
                .unwrap(),
        );
        crate::orm::contenttypes::ensure_seeded(&pool)
            .await
            .unwrap();
        let first = resolve_ct_id_for_schema(&pool, CtParent::SCHEMA)
            .await
            .unwrap();
        assert!(first.is_some());
        let (again, queries) = crate::testkit::assertions::QueryCounter::scope(async {
            let id = resolve_ct_id_for_schema(&pool, CtParent::SCHEMA)
                .await
                .unwrap();
            (id, crate::testkit::assertions::QueryCounter::current())
        })
        .await;
        assert_eq!((again, queries), (first, 0));
    }

    #[test]
    fn cut_rows_links_the_rest_only_past_the_cap() {
        let mut rows = vec![serde_json::json!({}); 3];
        let filter = [
            ("content_type", "4".to_owned()),
            ("object_id", "7".to_owned()),
        ];
        assert_eq!(cut_rows(&mut rows, 3, 3, &filter), None);
        assert_eq!(
            cut_rows(&mut rows, 3, 2, &filter).as_deref(),
            Some("content_type=4&object_id=7")
        );
        assert_eq!(rows.len(), 2);
        // The view hook dropped a row of a full fetch: still more to see.
        assert!(cut_rows(&mut rows, 3, 2, &filter).is_some());
        assert_eq!(blank_rows(2, Some(4), 3), 1);
        assert_eq!(blank_rows(2, Some(4), 5), 0);
        assert_eq!(blank_rows(2, None, 5), 2);
        assert_eq!(row_window(5000), (0, crate::forms::formset::MAX_FORMS));
    }

    #[test]
    fn html_escape_quotes_and_brackets() {
        assert_eq!(
            html_escape("<a href='x'>&"),
            "&lt;a href=&#x27;x&#x27;&gt;&amp;"
        );
    }

    #[test]
    fn render_cell_text_handles_primitives() {
        assert_eq!(render_cell_text(&serde_json::Value::Null), "");
        assert_eq!(render_cell_text(&serde_json::json!(42)), "42");
        assert_eq!(render_cell_text(&serde_json::json!(true)), "true");
        assert_eq!(
            render_cell_text(&serde_json::json!("hi <b>")),
            "hi &lt;b&gt;"
        );
    }

    /// A read-only secret shows only whether it is set, never its value.
    #[test]
    fn a_read_only_secret_is_not_echoed() {
        let f = FieldSchema {
            name: "password_hash",
            column: "password_hash",
            ty: crate::core::FieldType::String,
            nullable: false,
            primary_key: false,
            auto: false,
            auto_now: false,
            unique: false,
            max_length: None,
            min: None,
            max: None,
            default: None,
            relation: None,
            generated_as: Some("'x'"),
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
        };
        let cfg = crate::core::AdminConfig::DEFAULT;
        let html =
            render_prefixed_input(&cfg, &f, "s3cret", ("c", 0, WriteKind::Update), false, None);
        assert!(!html.contains("s3cret"), "{html}");
        assert!(html.contains("<em>set</em>"), "{html}");
    }

    /// A posted row outside the capped window may still exist: the
    /// message does not call it deleted.
    #[test]
    fn a_posted_row_outside_the_window_is_not_called_deleted() {
        let form: HashMap<String, String> = [
            ("c-TOTAL_FORMS", "1"),
            ("c-INITIAL_FORMS", "1"),
            ("c-0-id", "1002"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
        let child = <crate::orm::contenttypes::ContentType as crate::core::Model>::SCHEMA;
        let refusal = FormRefusal::from("no".to_owned());
        let submitted = Submitted {
            form: &form,
            refusal: &refusal,
        };
        let (_, rows) = form_panel_rows(
            child,
            &[],
            None,
            ("c", &[]),
            &[],
            (0, true),
            Some(submitted),
        );
        let error = rows[0]["error"].as_str().expect("an error row");
        assert!(error.contains("1002"), "{error}");
        assert!(!error.contains("was deleted"), "{error}");
    }

    #[test]
    fn stringify_pk_supports_numeric_and_string_keys() {
        assert_eq!(stringify_pk(&serde_json::json!(7)), "7");
        assert_eq!(stringify_pk(&serde_json::json!("INV-1")), "INV-1");
        assert_eq!(stringify_pk(&serde_json::json!(null)), "");
    }
}
